#[cfg(test)]
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sc_observability_types::v2::FlushError;
use sc_observability_types::{
    DiagnosticSummary, ErrorContext, FileCount, MaintenanceHealthReport, MaintenanceWorkerState,
    Remediation, Timestamp, WriterState,
};

use crate::sinks::JsonlFileSink;
use crate::{LogEvent, RetainedLogPolicy, SinkRegistration, constants, error_codes};

/// Per-pass retained-log maintenance counters recorded by the writer thread.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MaintenancePassStats {
    pub(crate) rotated_files: u64,
    pub(crate) pruned_files: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct WriterHealthSnapshot {
    pub(crate) queue_depth: u64,
    pub(crate) queue_capacity: u64,
    pub(crate) queue_high_water_mark: u64,
    pub(crate) queue_full_drops_total: u64,
    pub(crate) writer_state: WriterState,
    pub(crate) last_writer_error: Option<DiagnosticSummary>,
    pub(crate) maintenance: Option<MaintenanceHealthReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TryEnqueueError {
    Full,
    Disconnected,
}

/// Failure possible from the blocking sender path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockingEnqueueError {
    Disconnected,
}

pub(crate) type DiagnosticAdmitter =
    Arc<dyn Fn(LogEvent) -> Result<(), TryEnqueueError> + Send + Sync>;

pub(crate) struct WriterRuntime {
    sender: mpsc::SyncSender<WriterCommand>,
    // `mpsc::Receiver` is not Sync. Shutdown receives completion through
    // shared runtime state, so this mutex supplies that synchronization.
    done_rx: Mutex<mpsc::Receiver<()>>,
    join_handle: JoinHandle<()>,
    writer_tracker: Arc<WriterTracker>,
    maintenance_tracker: Option<Arc<MaintenanceTracker>>,
    #[cfg(test)]
    test_pass_signal: Option<Arc<TestPassDelaySignal>>,
}

impl WriterRuntime {
    #[cfg_attr(
        test,
        expect(
            clippy::too_many_arguments,
            reason = "writer runtime construction bundles sink ownership, queue state, health trackers, and test-only harness hooks at one runtime boundary"
        )
    )]
    pub(crate) fn try_new(
        sinks: Vec<SinkRegistration>,
        file_sink: Option<Arc<JsonlFileSink>>,
        policy: RetainedLogPolicy,
        queue_capacity: usize,
        dropped_events_total: Arc<AtomicU64>,
        last_error: Arc<Mutex<Option<DiagnosticSummary>>>,
        #[cfg(test)] test_pass_delay: Option<Duration>,
        #[cfg(test)] test_pass_signal: Option<Arc<TestPassDelaySignal>>,
        #[cfg(test)] writer_start_should_fail: bool,
    ) -> std::io::Result<Self> {
        #[cfg(test)]
        if writer_start_should_fail {
            return Err(std::io::Error::other("injected writer start failure"));
        }
        let writer_tracker = Arc::new(WriterTracker::new(queue_capacity));
        let maintenance_tracker = file_sink
            .as_ref()
            .map(|_| Arc::new(MaintenanceTracker::new()));
        let (sender, receiver) = mpsc::sync_channel(queue_capacity);
        let (done_tx, done_rx) = mpsc::channel();

        let worker_writer_tracker = writer_tracker.clone();
        let worker_maintenance_tracker = maintenance_tracker.clone();
        #[cfg(test)]
        let shutdown_test_pass_signal = test_pass_signal.clone();
        let join_handle = thread::Builder::new()
            .name("sc-observability-writer".to_string())
            .spawn(move || {
                writer_worker(
                    receiver,
                    done_tx,
                    sinks,
                    file_sink,
                    policy,
                    worker_writer_tracker,
                    worker_maintenance_tracker,
                    dropped_events_total,
                    last_error,
                    #[cfg(test)]
                    test_pass_delay,
                    #[cfg(test)]
                    test_pass_signal,
                );
            })?;

        Ok(Self {
            sender,
            done_rx: Mutex::new(done_rx),
            join_handle,
            writer_tracker,
            maintenance_tracker,
            #[cfg(test)]
            test_pass_signal: shutdown_test_pass_signal,
        })
    }

    pub(crate) fn enqueue_blocking(&self, event: LogEvent) -> Result<(), BlockingEnqueueError> {
        self.writer_tracker.record_enqueue();
        self.sender.send(WriterCommand::Log(event)).map_err(|_| {
            self.writer_tracker.record_write_completion(1);
            BlockingEnqueueError::Disconnected
        })?;
        Ok(())
    }

    pub(crate) fn enqueue_nonblocking(&self, event: LogEvent) -> Result<(), TryEnqueueError> {
        enqueue_nonblocking(&self.sender, &self.writer_tracker, event)
    }

    pub(crate) fn diagnostic_admitter(&self) -> DiagnosticAdmitter {
        let sender = self.sender.clone();
        let tracker = self.writer_tracker.clone();
        Arc::new(move |event| enqueue_nonblocking(&sender, &tracker, event))
    }

    pub(crate) fn record_queue_full_drop(&self) -> DiagnosticSummary {
        self.writer_tracker.record_queue_full_drop()
    }

    /// Flushes every record queued before this call, within `timeout`.
    ///
    /// The limit covers both waits: for room in the queue and for the writer to finish.
    pub(crate) fn flush_with_timeout(&self, timeout: Duration) -> Result<(), FlushError> {
        // `None` when the deadline is past what `Instant` can hold: then there is no limit.
        let deadline = Instant::now().checked_add(timeout);
        let (tx, rx) = mpsc::channel();
        self.enqueue_flush(tx, timeout, deadline)?;
        let left = deadline.map_or(timeout, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        match rx.recv_timeout(left) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(summary)) => Err(FlushError::Drain {
                context: Box::new(
                    ErrorContext::new(
                        error_codes::LOGGER_FLUSH_FAILED,
                        "writer flush failed",
                        Remediation::recoverable(
                            "inspect the writer-thread flush failure",
                            [
                                "inspect logger.health().last_writer_error",
                                "retry the flush after the writer recovers",
                            ],
                        ),
                    )
                    .cause(summary.message.clone()),
                ),
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(flush_timed_out(timeout)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(FlushError::Drain {
                context: Box::new(ErrorContext::new(
                    error_codes::LOGGER_WRITER_DEGRADED,
                    "writer thread disconnected during flush",
                    Remediation::recoverable(
                        "inspect logger writer-thread health",
                        [
                            "inspect logger.health().writer_state",
                            "inspect logger.health().last_writer_error",
                        ],
                    ),
                )),
            }),
        }
    }

    /// Queues a flush request, waiting for room in the queue until `deadline` at the latest.
    ///
    /// `SyncSender` has no stable send with a time limit, and a plain `send` waits for as long as
    /// the queue stays full, which is forever when a sink never returns.
    fn enqueue_flush(
        &self,
        done: mpsc::Sender<Result<(), DiagnosticSummary>>,
        timeout: Duration,
        deadline: Option<Instant>,
    ) -> Result<(), FlushError> {
        let mut command = WriterCommand::Flush(done);
        loop {
            command = match self.sender.try_send(command) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(command)) => command,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(FlushError::Drain {
                        context: Box::new(ErrorContext::new(
                            error_codes::LOGGER_WRITER_DEGRADED,
                            "writer thread is not available for flush",
                            Remediation::recoverable(
                                "inspect logger writer-thread health",
                                [
                                    "inspect logger.health().writer_state",
                                    "inspect logger.health().last_writer_error",
                                ],
                            ),
                        )),
                    });
                }
            };
            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Err(flush_timed_out(timeout));
            }
            thread::sleep(left.map_or(constants::FLUSH_ADMISSION_RETRY, |left| {
                left.min(constants::FLUSH_ADMISSION_RETRY)
            }));
        }
    }

    pub(crate) fn shutdown_with_timeout(self, timeout: Duration) -> (WriterHealthSnapshot, bool) {
        drop(self.sender);

        let mut timed_out = false;
        match self
            .done_rx
            .lock()
            .expect("writer done receiver poisoned")
            .recv_timeout(timeout)
        {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                self.writer_tracker.record_shutdown_timeout(timeout);
                #[cfg(test)]
                if let Some(signal) = self.test_pass_signal.as_ref() {
                    signal.record_shutdown_timeout();
                }
                if let Some(tracker) = self.maintenance_tracker.as_ref() {
                    tracker.record_failure(&ErrorContext::new(
                        error_codes::LOGGER_SHUTDOWN_TIMED_OUT,
                        format!("maintenance did not stop within {}ms", timeout.as_millis()),
                        Remediation::recoverable(
                            "inspect maintenance shutdown timing",
                            [
                                "inspect logger.health().maintenance",
                                "inspect logger.health().last_writer_error",
                            ],
                        ),
                    ));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.writer_tracker
                    .record_writer_failure(&ErrorContext::new(
                        error_codes::LOGGER_WRITER_DEGRADED,
                        "writer thread completion channel disconnected during shutdown",
                        Remediation::recoverable(
                            "restart the logger runtime",
                            [
                                "inspect writer-thread shutdown state",
                                "recreate the logger instance",
                            ],
                        ),
                    ));
            }
        }

        if !timed_out && self.join_handle.join().is_err() {
            self.writer_tracker
                .record_writer_failure(&ErrorContext::new(
                    error_codes::LOGGER_WRITER_DEGRADED,
                    "writer thread panicked during shutdown",
                    Remediation::recoverable(
                        "restart the logger runtime",
                        [
                            "inspect writer-thread panic context",
                            "recreate the logger instance",
                        ],
                    ),
                ));
        }

        (
            snapshot_from_trackers(&self.writer_tracker, self.maintenance_tracker.as_ref()),
            timed_out,
        )
    }

    pub(crate) fn snapshot(&self) -> WriterHealthSnapshot {
        snapshot_from_trackers(&self.writer_tracker, self.maintenance_tracker.as_ref())
    }

    #[cfg(feature = "v1")]
    pub(crate) fn maintenance_active(&self) -> bool {
        self.maintenance_tracker
            .as_ref()
            .is_some_and(|tracker| tracker.pass_active())
    }

    #[cfg(test)]
    pub(crate) fn test_pass_signal(&self) -> Option<&Arc<TestPassDelaySignal>> {
        self.test_pass_signal.as_ref()
    }
}

fn flush_timed_out(timeout: Duration) -> FlushError {
    FlushError::Drain {
        context: Box::new(ErrorContext::new(
            error_codes::LOGGER_WRITER_DEGRADED,
            format!(
                "writer thread did not complete flush within {}ms",
                timeout.as_millis()
            ),
            Remediation::recoverable(
                "inspect logger writer-thread health",
                [
                    "inspect logger.health().writer_state",
                    "inspect logger.health().last_writer_error",
                    "retry the flush after the writer recovers",
                ],
            ),
        )),
    }
}

fn enqueue_nonblocking(
    sender: &mpsc::SyncSender<WriterCommand>,
    tracker: &WriterTracker,
    event: LogEvent,
) -> Result<(), TryEnqueueError> {
    tracker.record_enqueue();
    sender
        .try_send(WriterCommand::Log(event))
        .map_err(|error| match error {
            mpsc::TrySendError::Full(_) => {
                tracker.record_write_completion(1);
                TryEnqueueError::Full
            }
            mpsc::TrySendError::Disconnected(_) => {
                tracker.record_write_completion(1);
                TryEnqueueError::Disconnected
            }
        })
}

fn snapshot_from_trackers(
    writer_tracker: &WriterTracker,
    maintenance_tracker: Option<&Arc<MaintenanceTracker>>,
) -> WriterHealthSnapshot {
    WriterHealthSnapshot {
        queue_depth: writer_tracker.queue_depth(),
        queue_capacity: writer_tracker.queue_capacity(),
        queue_high_water_mark: writer_tracker.queue_high_water_mark(),
        queue_full_drops_total: writer_tracker.queue_full_drops_total(),
        writer_state: writer_tracker.state(),
        last_writer_error: writer_tracker.last_error(),
        maintenance: maintenance_tracker.map(|tracker| tracker.snapshot()),
    }
}

/// Best-effort queue/writer snapshot source for `LoggingHealthReport`.
///
/// Reads may observe transient inconsistency across concurrently mutating
/// counters because queue depth, state, and last-error fields are updated by the
/// writer thread without a single global snapshot lock.
pub(crate) struct WriterTracker {
    queue_depth: AtomicU64,
    queue_capacity: u64,
    queue_high_water_mark: AtomicU64,
    queue_full_drops_total: AtomicU64,
    // MUTEX: The writer changes state on failures and shutdown; read-mostly health snapshots use this RwLock without gaining a global snapshot.
    state: RwLock<WriterState>,
    // MUTEX: Failures replace the latest diagnostic while health snapshots clone it read-mostly; this RwLock covers only this field.
    last_error: RwLock<Option<DiagnosticSummary>>,
    shutdown_timeout_recorded: AtomicBool,
}

impl WriterTracker {
    fn new(queue_capacity: usize) -> Self {
        Self {
            queue_depth: AtomicU64::new(0),
            queue_capacity: queue_capacity as u64,
            queue_high_water_mark: AtomicU64::new(0),
            queue_full_drops_total: AtomicU64::new(0),
            state: RwLock::new(WriterState::Running),
            last_error: RwLock::new(None),
            shutdown_timeout_recorded: AtomicBool::new(false),
        }
    }

    fn record_enqueue(&self) {
        let depth = self.queue_depth.fetch_add(1, Ordering::SeqCst) + 1;
        self.queue_high_water_mark
            .fetch_max(depth, Ordering::SeqCst);
    }

    fn record_write_completion(&self, completed: usize) {
        self.queue_depth
            .fetch_sub(completed as u64, Ordering::SeqCst);
    }

    fn record_queue_full_drop(&self) -> DiagnosticSummary {
        self.queue_full_drops_total.fetch_add(1, Ordering::SeqCst);
        DiagnosticSummary::from(
            ErrorContext::new(
                error_codes::LOGGER_QUEUE_FULL,
                "writer queue is full",
                Remediation::recoverable(
                    "reduce logging pressure or increase queue capacity",
                    [
                        "inspect logger.health().queue_depth",
                        "inspect logger.health().queue_high_water_mark",
                    ],
                ),
            )
            .diagnostic(),
        )
    }

    fn record_writer_failure(&self, error: &ErrorContext) -> DiagnosticSummary {
        let summary = DiagnosticSummary::from(error.diagnostic());
        *self.state.write().expect("writer state poisoned") = WriterState::Degraded;
        *self.last_error.write().expect("writer last_error poisoned") = Some(summary.clone());
        summary
    }

    fn record_shutdown_timeout(&self, timeout: Duration) -> DiagnosticSummary {
        self.shutdown_timeout_recorded.store(true, Ordering::SeqCst);
        let summary = DiagnosticSummary::from(
            ErrorContext::new(
                error_codes::LOGGER_SHUTDOWN_TIMED_OUT,
                format!(
                    "writer thread did not stop within {}ms",
                    timeout.as_millis()
                ),
                Remediation::recoverable(
                    "inspect writer-thread shutdown timing",
                    [
                        "inspect logger.health().queue_depth",
                        "inspect logger.health().last_writer_error",
                    ],
                ),
            )
            .diagnostic(),
        );
        *self.state.write().expect("writer state poisoned") = WriterState::Degraded;
        *self.last_error.write().expect("writer last_error poisoned") = Some(summary.clone());
        summary
    }

    fn mark_stopped(&self) {
        if !self.shutdown_timeout_recorded.load(Ordering::SeqCst) {
            let mut state = self.state.write().expect("writer state poisoned");
            if *state == WriterState::Running {
                *state = WriterState::Stopped;
            }
        }
    }

    fn queue_depth(&self) -> u64 {
        self.queue_depth.load(Ordering::SeqCst)
    }

    fn queue_capacity(&self) -> u64 {
        self.queue_capacity
    }

    fn queue_high_water_mark(&self) -> u64 {
        self.queue_high_water_mark.load(Ordering::SeqCst)
    }

    fn queue_full_drops_total(&self) -> u64 {
        self.queue_full_drops_total.load(Ordering::SeqCst)
    }

    fn state(&self) -> WriterState {
        *self.state.read().expect("writer state poisoned")
    }

    fn last_error(&self) -> Option<DiagnosticSummary> {
        self.last_error
            .read()
            .expect("writer last_error poisoned")
            .clone()
    }
}

/// Best-effort maintenance snapshot source for `LoggingHealthReport`.
///
/// Reads may observe transient inconsistency across concurrently mutating
/// timestamps, counters, and degraded-state transitions because maintenance
/// updates occur on the writer thread without a single global snapshot lock.
pub(crate) struct MaintenanceTracker {
    #[cfg(feature = "v1")]
    pass_active: AtomicBool,
    // MUTEX: The writer updates this after each pass and health snapshots read it read-mostly; this lock does not make the whole report atomic.
    last_pass_at: RwLock<Option<Timestamp>>,
    // MUTEX: Failure writes replace the latest diagnostic while health snapshots clone it read-mostly; this lock covers only this field.
    last_error: RwLock<Option<DiagnosticSummary>>,
    // MUTEX: Maintenance transitions update this state while health reads it frequently; this RwLock does not make the report atomic.
    state: RwLock<MaintenanceWorkerState>,
    rotated_files_total: AtomicU64,
    pruned_files_total: AtomicU64,
}

impl MaintenanceTracker {
    fn new() -> Self {
        Self {
            #[cfg(feature = "v1")]
            pass_active: AtomicBool::new(false),
            last_pass_at: RwLock::new(None),
            last_error: RwLock::new(None),
            state: RwLock::new(MaintenanceWorkerState::Running),
            rotated_files_total: AtomicU64::new(0),
            pruned_files_total: AtomicU64::new(0),
        }
    }

    pub(crate) fn snapshot(&self) -> MaintenanceHealthReport {
        MaintenanceHealthReport {
            state: *self.state.read().expect("maintenance state poisoned"),
            last_pass_at: *self
                .last_pass_at
                .read()
                .expect("maintenance last_pass_at poisoned"),
            rotated_files_total: FileCount::try_from_u64(
                self.rotated_files_total.load(Ordering::SeqCst),
            )
            .expect("maintenance rotated-files count should fit usize"),
            pruned_files_total: FileCount::try_from_u64(
                self.pruned_files_total.load(Ordering::SeqCst),
            )
            .expect("maintenance pruned-files count should fit usize"),
            last_error: self
                .last_error
                .read()
                .expect("maintenance last_error poisoned")
                .clone(),
        }
    }

    fn record_pass(&self, stats: MaintenancePassStats) {
        self.rotated_files_total
            .fetch_add(stats.rotated_files, Ordering::SeqCst);
        self.pruned_files_total
            .fetch_add(stats.pruned_files, Ordering::SeqCst);
        *self
            .last_pass_at
            .write()
            .expect("maintenance last_pass_at poisoned") = Some(Timestamp::now_utc());
        *self.state.write().expect("maintenance state poisoned") = MaintenanceWorkerState::Running;
    }

    #[cfg(feature = "v1")]
    fn mark_pass_active(&self, active: bool) {
        self.pass_active.store(active, Ordering::SeqCst);
    }

    #[cfg(feature = "v1")]
    fn pass_active(&self) -> bool {
        self.pass_active.load(Ordering::SeqCst)
    }

    fn record_failure(&self, error: &ErrorContext) {
        let summary = DiagnosticSummary::from(error.diagnostic());
        *self.state.write().expect("maintenance state poisoned") = MaintenanceWorkerState::Degraded;
        *self
            .last_error
            .write()
            .expect("maintenance last_error poisoned") = Some(summary);
    }

    fn mark_stopped(&self) {
        *self.state.write().expect("maintenance state poisoned") = MaintenanceWorkerState::Stopped;
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "the queue intentionally carries owned log events so producers can hand off complete records to the writer thread"
)]
enum WriterCommand {
    Log(LogEvent),
    Flush(mpsc::Sender<Result<(), DiagnosticSummary>>),
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the writer thread takes ownership of its handles for the full spawned lifetime"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the worker entry point wires queue state, sink ownership, and health trackers into one spawned runtime boundary"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the worker loop intentionally keeps queue admission, flush barriers, and maintenance scheduling together to preserve shutdown ordering"
)]
fn writer_worker(
    receiver: mpsc::Receiver<WriterCommand>,
    done_tx: mpsc::Sender<()>,
    sinks: Vec<SinkRegistration>,
    file_sink: Option<Arc<JsonlFileSink>>,
    policy: RetainedLogPolicy,
    writer_tracker: Arc<WriterTracker>,
    maintenance_tracker: Option<Arc<MaintenanceTracker>>,
    dropped_events_total: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<DiagnosticSummary>>>,
    #[cfg(test)] test_pass_delay: Option<Duration>,
    #[cfg(test)] test_pass_signal: Option<Arc<TestPassDelaySignal>>,
) {
    let mut batch = Vec::with_capacity(constants::DEFAULT_LOG_BATCH_SIZE);
    let mut pending_flush = Vec::new();
    let mut next_maintenance_at = Instant::now() + policy.maintenance_cadence.as_duration();

    loop {
        let timeout = if batch.is_empty() {
            file_sink
                .as_ref()
                .map(|_| next_maintenance_at.saturating_duration_since(Instant::now()))
        } else {
            Some(constants::DEFAULT_WRITER_BATCH_TIMEOUT)
        };

        let message_result = match timeout {
            Some(duration) => receiver.recv_timeout(duration),
            None => receiver
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };

        match message_result {
            Ok(command) => {
                handle_command(command, &mut batch, &mut pending_flush);
                while batch.len() < constants::DEFAULT_LOG_BATCH_SIZE {
                    match receiver.try_recv() {
                        Ok(command) => handle_command(command, &mut batch, &mut pending_flush),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            flush_batch(
                                &mut batch,
                                &sinks,
                                &writer_tracker,
                                dropped_events_total.as_ref(),
                                last_error.as_ref(),
                            );
                            flush_sinks(
                                &sinks,
                                &writer_tracker,
                                last_error.as_ref(),
                                &mut pending_flush,
                            );
                            run_maintenance_if_due(
                                file_sink.as_ref(),
                                maintenance_tracker.as_ref(),
                                &policy,
                                &mut next_maintenance_at,
                                #[cfg(test)]
                                test_pass_delay,
                                #[cfg(test)]
                                test_pass_signal.as_ref(),
                            );
                            writer_tracker.mark_stopped();
                            if let Some(tracker) = maintenance_tracker.as_ref() {
                                tracker.mark_stopped();
                            }
                            let _ = done_tx.send(());
                            return;
                        }
                    }
                }

                if batch.len() >= constants::DEFAULT_LOG_BATCH_SIZE || !pending_flush.is_empty() {
                    flush_batch(
                        &mut batch,
                        &sinks,
                        &writer_tracker,
                        dropped_events_total.as_ref(),
                        last_error.as_ref(),
                    );
                    flush_sinks(
                        &sinks,
                        &writer_tracker,
                        last_error.as_ref(),
                        &mut pending_flush,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                flush_batch(
                    &mut batch,
                    &sinks,
                    &writer_tracker,
                    dropped_events_total.as_ref(),
                    last_error.as_ref(),
                );
                flush_sinks(
                    &sinks,
                    &writer_tracker,
                    last_error.as_ref(),
                    &mut pending_flush,
                );
                run_maintenance_if_due(
                    file_sink.as_ref(),
                    maintenance_tracker.as_ref(),
                    &policy,
                    &mut next_maintenance_at,
                    #[cfg(test)]
                    test_pass_delay,
                    #[cfg(test)]
                    test_pass_signal.as_ref(),
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                flush_batch(
                    &mut batch,
                    &sinks,
                    &writer_tracker,
                    dropped_events_total.as_ref(),
                    last_error.as_ref(),
                );
                flush_sinks(
                    &sinks,
                    &writer_tracker,
                    last_error.as_ref(),
                    &mut pending_flush,
                );
                run_maintenance_if_due(
                    file_sink.as_ref(),
                    maintenance_tracker.as_ref(),
                    &policy,
                    &mut next_maintenance_at,
                    #[cfg(test)]
                    test_pass_delay,
                    #[cfg(test)]
                    test_pass_signal.as_ref(),
                );
                writer_tracker.mark_stopped();
                if let Some(tracker) = maintenance_tracker.as_ref() {
                    tracker.mark_stopped();
                }
                let _ = done_tx.send(());
                return;
            }
        }
    }
}

fn handle_command(
    command: WriterCommand,
    batch: &mut Vec<LogEvent>,
    pending_flush: &mut Vec<mpsc::Sender<Result<(), DiagnosticSummary>>>,
) {
    match command {
        WriterCommand::Log(event) => batch.push(event),
        WriterCommand::Flush(sender) => pending_flush.push(sender),
    }
}

fn flush_batch(
    batch: &mut Vec<LogEvent>,
    sinks: &[SinkRegistration],
    writer_tracker: &WriterTracker,
    dropped_events_total: &AtomicU64,
    last_error: &Mutex<Option<DiagnosticSummary>>,
) {
    if batch.is_empty() {
        return;
    }

    for event in batch.drain(..) {
        for registration in sinks {
            if registration
                .filter
                .as_ref()
                .is_some_and(|filter| !filter.accepts(&event))
            {
                continue;
            }

            if let Err(error) = registration.sink.write(&event) {
                dropped_events_total.fetch_add(1, Ordering::SeqCst);
                let summary = writer_tracker.record_writer_failure(&ErrorContext::new(
                    error_codes::LOGGER_WRITER_DEGRADED,
                    "writer-thread sink write failed",
                    Remediation::recoverable(
                        "inspect sink health and writer runtime state",
                        [
                            "inspect logger.health().sink_statuses",
                            "inspect logger.health().last_writer_error",
                        ],
                    ),
                ));
                *last_error.lock().expect("logger last_error poisoned") =
                    Some(DiagnosticSummary::from(error.diagnostic()));
                let _ = summary;
            }
        }
        writer_tracker.record_write_completion(1);
    }
}

fn flush_sinks(
    sinks: &[SinkRegistration],
    writer_tracker: &WriterTracker,
    last_error: &Mutex<Option<DiagnosticSummary>>,
    pending_flush: &mut Vec<mpsc::Sender<Result<(), DiagnosticSummary>>>,
) {
    let mut first_error = None;

    for registration in sinks {
        if let Err(error) = registration.sink.flush() {
            if first_error.is_none() {
                first_error = Some(DiagnosticSummary::from(error.diagnostic()));
            }
            let _ = writer_tracker.record_writer_failure(&ErrorContext::new(
                error_codes::LOGGER_WRITER_DEGRADED,
                "writer-thread sink flush failed",
                Remediation::recoverable(
                    "inspect sink health and retry the flush after recovery",
                    [
                        "inspect logger.health().sink_statuses",
                        "inspect logger.health().last_writer_error",
                    ],
                ),
            ));
            *last_error.lock().expect("logger last_error poisoned") =
                Some(DiagnosticSummary::from(error.diagnostic()));
        }
    }

    for sender in pending_flush.drain(..) {
        let _ = sender.send(match &first_error {
            Some(summary) => Err(summary.clone()),
            None => Ok(()),
        });
    }
}

fn run_maintenance_if_due(
    file_sink: Option<&Arc<JsonlFileSink>>,
    maintenance_tracker: Option<&Arc<MaintenanceTracker>>,
    policy: &RetainedLogPolicy,
    next_maintenance_at: &mut Instant,
    #[cfg(test)] test_pass_delay: Option<Duration>,
    #[cfg(test)] test_pass_signal: Option<&Arc<TestPassDelaySignal>>,
) {
    let Some(file_sink) = file_sink else {
        return;
    };

    if Instant::now() < *next_maintenance_at {
        return;
    }

    if let Some(tracker) = maintenance_tracker {
        #[cfg(feature = "v1")]
        tracker.mark_pass_active(true);
        #[cfg(test)]
        maybe_run_test_delay(
            #[cfg(test)]
            test_pass_delay,
            #[cfg(test)]
            test_pass_signal,
        );
        match file_sink.perform_maintenance(policy) {
            Ok(stats) => tracker.record_pass(stats),
            Err(error) => tracker.record_failure(error.context()),
        }
        #[cfg(feature = "v1")]
        tracker.mark_pass_active(false);
    } else {
        #[cfg(test)]
        maybe_run_test_delay(
            #[cfg(test)]
            test_pass_delay,
            #[cfg(test)]
            test_pass_signal,
        );
    }

    *next_maintenance_at = Instant::now() + policy.maintenance_cadence.as_duration();
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct TestPassDelaySignal {
    active: AtomicBool,
    block_until_released: AtomicBool,
    released: AtomicBool,
    wait_timed_out: AtomicBool,
    shutdown_timeout_recorded: AtomicBool,
    level_stopping: AtomicBool,
    gate: Mutex<()>,
    changed: Condvar,
}

#[cfg(test)]
pub(crate) struct TestPassDelayReleaseGuard(Arc<TestPassDelaySignal>);

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestPassDelayWait {
    NotBlocked,
    Released,
    #[cfg(feature = "v1")]
    TimedOut,
}

#[cfg(test)]
impl Drop for TestPassDelayReleaseGuard {
    fn drop(&mut self) {
        self.0.release_delay();
    }
}

#[cfg(test)]
impl TestPassDelaySignal {
    fn set_active(&self, active: bool) {
        let _gate = self.gate.lock().expect("test gate poisoned");
        self.active.store(active, Ordering::SeqCst);
        self.changed.notify_all();
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub(crate) fn block_delay_until_released(&self) {
        let _gate = self.gate.lock().expect("test gate poisoned");
        self.released.store(false, Ordering::SeqCst);
        self.wait_timed_out.store(false, Ordering::SeqCst);
        self.block_until_released.store(true, Ordering::SeqCst);
    }

    pub(crate) fn release_on_drop(self: &Arc<Self>) -> TestPassDelayReleaseGuard {
        TestPassDelayReleaseGuard(self.clone())
    }

    pub(crate) fn wait_until_released(&self) -> TestPassDelayWait {
        if !self.block_until_released.load(Ordering::SeqCst) {
            return TestPassDelayWait::NotBlocked;
        }

        let mut gate = self.gate.lock().expect("test gate poisoned");
        while !self.released.load(Ordering::SeqCst) {
            gate = self.changed.wait(gate).expect("test gate poisoned");
        }
        self.block_until_released.store(false, Ordering::SeqCst);
        TestPassDelayWait::Released
    }

    #[cfg(feature = "v1")]
    pub(crate) fn wait_until_released_for(&self, timeout: Duration) -> TestPassDelayWait {
        if !self.block_until_released.load(Ordering::SeqCst) {
            return TestPassDelayWait::NotBlocked;
        }

        let deadline = Instant::now() + timeout;
        let mut gate = self.gate.lock().expect("test gate poisoned");
        while !self.released.load(Ordering::SeqCst) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.wait_timed_out.store(true, Ordering::SeqCst);
                self.block_until_released.store(false, Ordering::SeqCst);
                return TestPassDelayWait::TimedOut;
            }
            let (next_gate, timeout) = self
                .changed
                .wait_timeout(gate, remaining)
                .expect("test gate poisoned");
            gate = next_gate;
            if timeout.timed_out() && !self.released.load(Ordering::SeqCst) {
                self.wait_timed_out.store(true, Ordering::SeqCst);
                self.block_until_released.store(false, Ordering::SeqCst);
                return TestPassDelayWait::TimedOut;
            }
        }
        self.block_until_released.store(false, Ordering::SeqCst);
        TestPassDelayWait::Released
    }

    pub(crate) fn release_delay(&self) {
        let _gate = self.gate.lock().expect("test gate poisoned");
        self.released.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    fn record_shutdown_timeout(&self) {
        let _gate = self.gate.lock().expect("test gate poisoned");
        self.shutdown_timeout_recorded.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    pub(crate) fn shutdown_timeout_recorded(&self) -> bool {
        self.shutdown_timeout_recorded.load(Ordering::SeqCst)
    }

    pub(crate) fn record_level_stopping(&self) {
        let _gate = self.gate.lock().expect("test gate poisoned");
        self.level_stopping.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    #[cfg(feature = "v1")]
    pub(crate) fn level_stopping(&self) -> bool {
        self.level_stopping.load(Ordering::SeqCst)
    }

    pub(crate) fn wait_for_state(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&Self) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let mut gate = self.gate.lock().expect("test gate poisoned");
        while !predicate(self) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next_gate, _) = self
                .changed
                .wait_timeout(gate, remaining)
                .expect("test gate poisoned");
            gate = next_gate;
        }
        true
    }

    #[cfg(feature = "v1")]
    pub(crate) fn wait_timed_out(&self) -> bool {
        self.wait_timed_out.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
fn maybe_run_test_delay(
    test_pass_delay: Option<Duration>,
    test_pass_signal: Option<&Arc<TestPassDelaySignal>>,
) {
    let Some(delay) = test_pass_delay else {
        return;
    };

    if let Some(signal) = test_pass_signal {
        signal.set_active(true);
        match signal.wait_until_released() {
            TestPassDelayWait::NotBlocked => thread::sleep(delay),
            TestPassDelayWait::Released => {}
            #[cfg(feature = "v1")]
            TestPassDelayWait::TimedOut => {
                panic!("test maintenance delay release gate timed out")
            }
        }
        signal.set_active(false);
    } else {
        thread::sleep(delay);
    }
}
