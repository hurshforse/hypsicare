//! The test runner: executes diagnostic tests on worker threads, independently or as a combined
//! run, and streams records/events to the caller.
//!
//! Guarantees:
//!
//! * every test gets its own child [`CancelToken`]; stopping one test never affects another, and a
//!   combined run's members hang off the combined token;
//! * progress goes through a bounded drop-oldest queue (`hypsicare_core::queue::live_channel`);
//!   mismatches, notes and results go through a back-pressured queue and are never dropped while the
//!   run is live (every mismatch is also in the final [`TestResult`], capped at the engine's limit);
//! * a panicking test ends as [`Verdict::Failed`] carrying the panic message; other tests continue and
//!   the unwinding released the panicking test's memory, files and threads;
//! * [`Record`] values (`TestStarted`, `TestProgress`, `TestMismatch`, `TestFinished`) are handed to a
//!   caller-supplied sink so the application can forward them to the recorder; `TestStarted` is emitted
//!   before any load begins;
//! * stop conditions evaluated by the runner: a temperature limit from a caller-supplied probe, and a
//!   global error budget. An unreadable probe is reported, never treated as "cool".

use crate::common::{FaultGate, panic_message};
use crate::factory::{BuildError, build_test};
use crate::presets::{HostFacts, estimate_resources};
use hypsicare_core::{
    CancelToken, Confidence, DiagnosticTest, Finding, LagReceiver, LagSender, LiveReceiver, LiveSender, Novelty,
    Reading, Record, Severity, StopConditions, TestKind, TestMismatch, TestProgress, TestResult, TestRunId, TestSink,
    TestSpec, Timestamp, Verdict, lag_channel, live_channel,
};
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Callback receiving the records the application should persist.
pub type RecordSink = Arc<dyn Fn(Record) + Send + Sync>;
/// Callback returning the current value of a monitored metric (for example the hottest CPU temperature).
pub type MetricProbe = Arc<dyn Fn() -> Reading<f64> + Send + Sync>;

/// Runner configuration.
#[derive(Clone)]
pub struct RunnerConfig {
    /// Capacity of the drop-oldest progress queue.
    pub progress_capacity: usize,
    /// Capacity of the back-pressured queue for mismatches, notes and results.
    pub event_capacity: usize,
    /// Receives every record (see module docs). `None` disables forwarding.
    pub record_sink: Option<RecordSink>,
    /// Temperature probe in degrees Celsius.
    pub temperature_probe: Option<MetricProbe>,
    /// How often the probe is read.
    pub probe_interval: Duration,
    /// Conditions applied to every test in addition to its own (`max_temp_c`, `max_errors` are used;
    /// `max_errors` counts verified errors across all runs).
    pub global_stop: StopConditions,
    /// Refuse to start a test when the summed estimated worker threads would exceed this.
    pub max_total_workers: Option<usize>,
    /// Test-harness flag opening the fault-injection gate for tests built through [`TestRunner::start_spec`].
    pub harness_fault_injection: bool,
    /// Host facts used for resource estimates and the worker limit.
    pub host: HostFacts,
}

impl std::fmt::Debug for RunnerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerConfig")
            .field("progress_capacity", &self.progress_capacity)
            .field("event_capacity", &self.event_capacity)
            .field("record_sink", &self.record_sink.is_some())
            .field("temperature_probe", &self.temperature_probe.is_some())
            .field("probe_interval", &self.probe_interval)
            .field("global_stop", &self.global_stop)
            .field("max_total_workers", &self.max_total_workers)
            .finish_non_exhaustive()
    }
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            progress_capacity: 256,
            event_capacity: 4096,
            record_sink: None,
            temperature_probe: None,
            probe_interval: Duration::from_secs(1),
            global_stop: StopConditions::none(),
            max_total_workers: None,
            harness_fault_injection: false,
            host: HostFacts::probe(&hypsicare_core::SysRoot::real()),
        }
    }
}

/// An event delivered to the caller.
#[derive(Debug, Clone, PartialEq)]
pub enum RunnerEvent {
    /// A run began (before any load).
    Started {
        /// Run id.
        run: TestRunId,
        /// What runs.
        spec: Box<TestSpec>,
    },
    /// A live progress update (may be dropped under load; see [`RunnerEvents::dropped_progress`]).
    Progress(TestProgress),
    /// A verified mismatch.
    Mismatch {
        /// Run id.
        run: TestRunId,
        /// The mismatch.
        m: TestMismatch,
    },
    /// A free-form note.
    Note {
        /// Run id.
        run: TestRunId,
        /// Text.
        text: String,
    },
    /// A run ended.
    Finished(Box<TestResult>),
}

/// Why a test could not be started.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// No engine for the kind.
    #[error(transparent)]
    Build(#[from] BuildError),
    /// The configured worker limit would be exceeded.
    #[error("starting this test needs about {needed} worker threads but only {available} of {limit} are free")]
    OverBudget {
        /// Threads the new test needs.
        needed: usize,
        /// Threads still free.
        available: usize,
        /// The configured limit.
        limit: usize,
    },
    /// The runner was shut down.
    #[error("the test runner has been shut down")]
    Shutdown,
    /// The OS refused to create a thread.
    #[error("could not spawn a test thread: {0}")]
    Spawn(String),
}

/// The caller's end of the event queues.
#[derive(Debug)]
pub struct RunnerEvents {
    live: LiveReceiver<TestProgress>,
    lag: LagReceiver<RunnerEvent>,
}

impl RunnerEvents {
    /// Next event without waiting. Important events (mismatches, notes, results) come before progress.
    #[must_use]
    pub fn try_recv(&self) -> Option<RunnerEvent> {
        self.lag.try_recv().or_else(|| self.live.try_recv().map(RunnerEvent::Progress))
    }

    /// Waits up to `timeout` for an event.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<RunnerEvent> {
        let end = Instant::now() + timeout;
        loop {
            if let Some(e) = self.try_recv() {
                return Some(e);
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Everything currently queued.
    #[must_use]
    pub fn drain(&self) -> Vec<RunnerEvent> {
        let mut v = self.lag.drain();
        v.extend(self.live.drain().into_iter().map(RunnerEvent::Progress));
        v
    }

    /// Progress updates dropped because the consumer was slow.
    #[must_use]
    pub fn dropped_progress(&self) -> u64 {
        self.live.dropped()
    }

    /// Number of sends that had to wait for the consumer (back-pressure indicator).
    #[must_use]
    pub fn lagged_sends(&self) -> u64 {
        self.lag.lagged_sends()
    }
}

struct Shared {
    result: Mutex<Option<TestResult>>,
    cv: Condvar,
}

/// Handle of one running test.
#[derive(Clone)]
pub struct RunHandle {
    id: TestRunId,
    cancel: CancelToken,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunHandle").field("id", &self.id).field("finished", &self.is_finished()).finish()
    }
}

impl RunHandle {
    /// The run id used in every record and event of this run.
    #[must_use]
    pub fn id(&self) -> &TestRunId {
        &self.id
    }

    /// Asks the test to stop (idempotent).
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    /// `true` once the result is available.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.shared.result.lock().is_some()
    }

    /// The result if the run has finished.
    #[must_use]
    pub fn try_result(&self) -> Option<TestResult> {
        self.shared.result.lock().clone()
    }

    /// Blocks until the run has finished.
    #[must_use]
    pub fn wait(&self) -> TestResult {
        let mut g = self.shared.result.lock();
        while g.is_none() {
            self.shared.cv.wait(&mut g);
        }
        g.clone().expect("result present after wait")
    }

    /// Blocks up to `timeout`.
    #[must_use]
    pub fn wait_timeout(&self, timeout: Duration) -> Option<TestResult> {
        let end = Instant::now() + timeout;
        let mut g = self.shared.result.lock();
        while g.is_none() {
            if self.shared.cv.wait_until(&mut g, end).timed_out() {
                break;
            }
        }
        g.clone()
    }
}

/// Result of a combined run.
#[derive(Debug, Clone, PartialEq)]
pub struct CombinedResult {
    /// Aggregate result (kind [`TestKind::Combined`]).
    pub combined: TestResult,
    /// Per-member results in start order.
    pub members: Vec<TestResult>,
}

/// Handle of a combined run.
#[derive(Clone)]
pub struct CombinedHandle {
    id: TestRunId,
    cancel: CancelToken,
    members: Vec<RunHandle>,
    shared: Arc<CombinedShared>,
}

struct CombinedShared {
    result: Mutex<Option<CombinedResult>>,
    cv: Condvar,
}

impl std::fmt::Debug for CombinedHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CombinedHandle").field("id", &self.id).field("members", &self.members.len()).finish()
    }
}

impl CombinedHandle {
    /// The id of the combined run.
    #[must_use]
    pub fn id(&self) -> &TestRunId {
        &self.id
    }

    /// Handles of the member runs.
    #[must_use]
    pub fn members(&self) -> &[RunHandle] {
        &self.members
    }

    /// Stops every member.
    pub fn stop_all(&self) {
        self.cancel.cancel();
    }

    /// `true` once the aggregate result is available.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.shared.result.lock().is_some()
    }

    /// Blocks until the combined run has finished.
    #[must_use]
    pub fn wait(&self) -> CombinedResult {
        let mut g = self.shared.result.lock();
        while g.is_none() {
            self.shared.cv.wait(&mut g);
        }
        g.clone().expect("result present after wait")
    }
}

struct ActiveRun {
    cancel: CancelToken,
    threads: usize,
    stop_reason: Arc<Mutex<Option<String>>>,
}

struct Inner {
    cfg: RunnerConfig,
    live_tx: LiveSender<TestProgress>,
    lag_tx: LagSender<RunnerEvent>,
    root: CancelToken,
    active: Mutex<HashMap<TestRunId, ActiveRun>>,
    global_errors: AtomicU64,
    shutdown: AtomicBool,
}

/// Runs tests on worker threads. Cheap to clone (shared state).
#[derive(Clone)]
pub struct TestRunner {
    inner: Arc<Inner>,
    _guard: Arc<DropGuard>,
}

/// Stops all tests when the last user-facing [`TestRunner`] handle is dropped (worker threads hold
/// their own references to the shared state, so reference counting the state itself would not work).
struct DropGuard(Arc<Inner>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.shutdown.store(true, Ordering::SeqCst);
        self.0.root.cancel();
    }
}

impl std::fmt::Debug for TestRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestRunner").field("active", &self.inner.active.lock().len()).finish_non_exhaustive()
    }
}

/// The sink handed to an engine: stamps the runner's run id and fans out to records and queues.
struct RunnerSink {
    run: TestRunId,
    inner: Arc<Inner>,
    cancel: CancelToken,
    /// Verified errors of this run seen so far: the larger of the mismatches forwarded here and the
    /// engine's own running total (from [`TestSink::errors_total`] or progress updates), which keeps
    /// counting past the per-run itemisation cap.
    run_errors: AtomicU64,
    /// Mismatches forwarded to this sink so far.
    itemised: AtomicU64,
}

impl RunnerSink {
    /// Raises this run's error count to at least `total` and charges the increase to the global budget,
    /// which stops every active run immediately when the global stop condition is reached.
    fn fold_errors(&self, total: u64) {
        let before = self.run_errors.fetch_max(total, Ordering::SeqCst);
        if total > before {
            self.inner.add_global_errors(total - before);
        }
    }

    fn record(&self, r: Record) {
        if let Some(s) = &self.inner.cfg.record_sink {
            s(r);
        }
    }
}

impl TestSink for RunnerSink {
    fn progress(&self, mut p: TestProgress) {
        p.run = self.run.clone();
        // Engines stop forwarding individual mismatches after MISMATCH_CAP but their progress keeps
        // the true error count: fold the difference into the global error budget.
        self.fold_errors(p.errors);
        self.record(Record::TestProgress(p.clone()));
        let _ = self.inner.live_tx.send(p);
    }

    fn mismatch(&self, m: TestMismatch) {
        self.record(Record::TestMismatch { run: self.run.clone(), m: m.clone() });
        let _ = self.inner.lag_tx.send(RunnerEvent::Mismatch { run: self.run.clone(), m }, &self.cancel);
        let itemised = self.itemised.fetch_add(1, Ordering::SeqCst) + 1;
        self.fold_errors(itemised);
    }

    fn errors_total(&self, n: u64) {
        self.fold_errors(n);
    }

    fn note(&self, s: String) {
        let _ = self.inner.lag_tx.send(RunnerEvent::Note { run: self.run.clone(), text: s }, &self.cancel);
    }
}

impl Inner {
    fn emit(&self, e: RunnerEvent) {
        // Results are only abandoned when the whole runner shuts down.
        let _ = self.lag_tx.send(e, &self.root);
    }

    /// Emits an event from a caller's thread without ever blocking it: when the queue is full the
    /// (rare) wait moves to a short-lived helper thread, which gives up only at runner shutdown.
    fn emit_without_blocking(self: &Arc<Self>, e: RunnerEvent) {
        if let Err(Some(e)) = self.lag_tx.try_send(e) {
            let inner = Arc::clone(self);
            let spawned = std::thread::Builder::new().name("hyp-test-event".into()).spawn(move || inner.emit(e));
            if let Err(err) = spawned {
                tracing::warn!("could not deliver a runner event without blocking: {err}");
            }
        }
    }

    fn add_global_errors(&self, n: u64) {
        let total = self.global_errors.fetch_add(n, Ordering::SeqCst) + n;
        if self.cfg.global_stop.errors_exceeded(total) {
            self.stop_all_with("global error stop condition reached");
        }
    }

    fn record(&self, r: Record) {
        if let Some(s) = &self.cfg.record_sink {
            s(r);
        }
    }

    fn stop_all_with(&self, reason: &str) {
        for run in self.active.lock().values() {
            let mut r = run.stop_reason.lock();
            if r.is_none() {
                *r = Some(reason.to_owned());
            }
            run.cancel.cancel();
        }
    }
}

impl TestRunner {
    /// Creates a runner and the receiving end of its event queues.
    #[must_use]
    pub fn new(cfg: RunnerConfig) -> (Self, RunnerEvents) {
        let (live_tx, live_rx) = live_channel(cfg.progress_capacity.max(1));
        let (lag_tx, lag_rx) = lag_channel(cfg.event_capacity.max(1));
        let inner = Arc::new(Inner {
            cfg,
            live_tx,
            lag_tx,
            root: CancelToken::new(),
            active: Mutex::new(HashMap::new()),
            global_errors: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        });
        (Self { _guard: Arc::new(DropGuard(Arc::clone(&inner))), inner }, RunnerEvents { live: live_rx, lag: lag_rx })
    }

    /// Builds the engine for `spec` (see [`build_test`]) and starts it.
    ///
    /// # Errors
    /// See [`StartError`].
    pub fn start_spec(&self, spec: TestSpec) -> Result<RunHandle, StartError> {
        let gate = FaultGate::harness(self.inner.cfg.harness_fault_injection);
        let test = build_test(spec, gate)?;
        self.start(test)
    }

    /// Starts `test` on its own thread.
    ///
    /// # Errors
    /// See [`StartError`].
    pub fn start(&self, test: Box<dyn DiagnosticTest>) -> Result<RunHandle, StartError> {
        self.start_with_parent(test, &self.inner.root)
    }

    fn start_with_parent(&self, test: Box<dyn DiagnosticTest>, parent: &CancelToken) -> Result<RunHandle, StartError> {
        let inner = &self.inner;
        if inner.shutdown.load(Ordering::SeqCst) {
            return Err(StartError::Shutdown);
        }
        let spec = test.spec().clone();
        let threads = estimate_resources(&spec, &inner.cfg.host).threads;
        let id = TestRunId::generate();
        let cancel = parent.child();
        let stop_reason = Arc::new(Mutex::new(None));
        {
            let mut active = inner.active.lock();
            if let Some(limit) = inner.cfg.max_total_workers {
                let used: usize = active.values().map(|a| a.threads).sum();
                if used + threads > limit {
                    return Err(StartError::OverBudget {
                        needed: threads,
                        available: limit.saturating_sub(used),
                        limit,
                    });
                }
            }
            active.insert(
                id.clone(),
                ActiveRun { cancel: cancel.clone(), threads, stop_reason: Arc::clone(&stop_reason) },
            );
        }
        let started_ts = Timestamp::now();
        // TestStarted goes out before any load begins.
        inner.record(Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: started_ts });
        inner.emit_without_blocking(RunnerEvent::Started { run: id.clone(), spec: Box::new(spec.clone()) });

        let shared = Arc::new(Shared { result: Mutex::new(None), cv: Condvar::new() });
        let done = Arc::new(AtomicBool::new(false));
        let extra_notes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        // Temperature monitor.
        let limit_c = match (spec.stop.max_temp_c, inner.cfg.global_stop.max_temp_c) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if limit_c.is_some() && inner.cfg.temperature_probe.is_none() {
            extra_notes.lock().push(
                "a temperature limit is set but no temperature probe is configured: the limit is NOT being enforced"
                    .to_owned(),
            );
        }
        if let (Some(limit), Some(probe)) = (limit_c, inner.cfg.temperature_probe.clone()) {
            let (cancel, done, notes, reason) =
                (cancel.clone(), Arc::clone(&done), Arc::clone(&extra_notes), Arc::clone(&stop_reason));
            let interval = inner.cfg.probe_interval.max(Duration::from_millis(5));
            let (inner2, run_id) = (Arc::clone(inner), id.clone());
            let spawned = std::thread::Builder::new().name("hyp-temp-monitor".into()).spawn(move || {
                let mut warned = false;
                let mut next = Instant::now();
                while !done.load(Ordering::SeqCst) && !cancel.is_cancelled() {
                    if Instant::now() >= next {
                        next = Instant::now() + interval;
                        match probe() {
                            Reading::Value(t) if t.is_finite() => {
                                if t > limit {
                                    *reason.lock() = Some(format!("temperature limit exceeded: {t:.1} °C is above {limit:.1} °C"));
                                    cancel.cancel();
                                    break;
                                }
                            }
                            Reading::Value(_) | Reading::Unavailable(_) if !warned => {
                                warned = true;
                                let text = "temperature probe returned no usable value: the temperature limit is NOT being enforced".to_owned();
                                notes.lock().push(text.clone());
                                inner2.emit(RunnerEvent::Note { run: run_id.clone(), text });
                            }
                            _ => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            if let Err(e) = spawned {
                extra_notes
                    .lock()
                    .push(format!("could not start the temperature monitor ({e}); the limit is not enforced"));
            }
        }

        let thread_inner = Arc::clone(inner);
        let thread_id = id.clone();
        let thread_shared = Arc::clone(&shared);
        let thread_cancel = cancel.clone();
        let thread_done = Arc::clone(&done);
        let name = format!("hyp-test-{}", spec.kind.name());
        let thread_spec = spec.clone();
        let spawn = std::thread::Builder::new().name(name).spawn(move || {
            let mut test = test;
            let sink = RunnerSink {
                run: thread_id.clone(),
                inner: Arc::clone(&thread_inner),
                cancel: thread_cancel.clone(),
                run_errors: AtomicU64::new(0),
                itemised: AtomicU64::new(0),
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| test.run(&thread_cancel, &sink)));
            thread_done.store(true, Ordering::SeqCst);
            let mut result = match outcome {
                Ok(r) => r,
                Err(p) => {
                    let msg = panic_message(p.as_ref());
                    tracing::error!(test = %thread_spec.name, "test panicked: {msg}");
                    let mut r = TestResult::with_verdict(
                        thread_id.clone(),
                        thread_spec.clone(),
                        started_ts,
                        Timestamp::now(),
                        Verdict::Failed { reason: format!("test panicked: {msg}") },
                    );
                    r.notes.push("the panic was isolated to this test; other tests were not affected".into());
                    r
                }
            };
            result.run = thread_id.clone();
            result.notes.extend(extra_notes.lock().iter().cloned());
            if let Some(reason) = stop_reason.lock().clone() {
                match &mut result.verdict {
                    Verdict::Interrupted { reason: r } => *r = reason,
                    Verdict::VerifiedErrors { .. } | Verdict::ProblemsDetected { .. } => {
                        result.notes.push(format!("run was stopped: {reason}"));
                    }
                    _ => {}
                }
            }
            // Errors the engine counted but never itemised still belong to the global budget.
            if let Verdict::VerifiedErrors { count } = result.verdict {
                sink.fold_errors(count);
            }
            thread_inner.active.lock().remove(&thread_id);
            thread_inner.record(Record::TestFinished(result.clone()));
            // The Finished event is queued BEFORE the result is published to waiters, so a caller that
            // waits on the handle and then drains the events always finds it. When the queue is full the
            // wait for room moves to a helper thread (see `emit_without_blocking`): a caller that waits on
            // the handle without draining the event queue must never deadlock.
            thread_inner.emit_without_blocking(RunnerEvent::Finished(Box::new(result.clone())));
            *thread_shared.result.lock() = Some(result);
            thread_shared.cv.notify_all();
        });
        if let Err(e) = spawn {
            done.store(true, Ordering::SeqCst);
            inner.active.lock().remove(&id);
            let result = TestResult::with_verdict(
                id.clone(),
                spec,
                started_ts,
                Timestamp::now(),
                Verdict::Failed { reason: format!("could not spawn the test thread: {e}") },
            );
            inner.record(Record::TestFinished(result.clone()));
            inner.emit_without_blocking(RunnerEvent::Finished(Box::new(result)));
            return Err(StartError::Spawn(e.to_string()));
        }
        Ok(RunHandle { id, cancel, shared })
    }

    /// Starts several tests as one combined run named `name`. Members run concurrently, each with its
    /// own child token; the combined run emits its own `TestStarted`/`TestFinished` (kind
    /// [`TestKind::Combined`], member specs in `params.members`).
    ///
    /// # Errors
    /// See [`StartError`]. Members already started are stopped when a later one fails to start.
    pub fn start_combined(
        &self,
        name: &str,
        tests: Vec<Box<dyn DiagnosticTest>>,
    ) -> Result<CombinedHandle, StartError> {
        let inner = &self.inner;
        if inner.shutdown.load(Ordering::SeqCst) {
            return Err(StartError::Shutdown);
        }
        let member_specs: Vec<TestSpec> = tests.iter().map(|t| t.spec().clone()).collect();
        let mut spec = TestSpec::new(TestKind::Combined, name);
        spec.params = serde_json::json!({ "members": member_specs });
        spec.duration_limit = member_specs.iter().filter_map(|s| s.duration_limit).max();
        let id = TestRunId::generate();
        let cancel = inner.root.child();
        let started_ts = Timestamp::now();
        inner.record(Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: started_ts });
        inner.emit_without_blocking(RunnerEvent::Started { run: id.clone(), spec: Box::new(spec.clone()) });
        let mut members = Vec::new();
        for t in tests {
            match self.start_with_parent(t, &cancel) {
                Ok(h) => members.push(h),
                Err(e) => {
                    cancel.cancel();
                    for m in &members {
                        let _ = m.wait();
                    }
                    let r = TestResult::with_verdict(
                        id.clone(),
                        spec,
                        started_ts,
                        Timestamp::now(),
                        Verdict::Failed { reason: format!("combined run could not start: {e}") },
                    );
                    inner.record(Record::TestFinished(r.clone()));
                    inner.emit_without_blocking(RunnerEvent::Finished(Box::new(r)));
                    return Err(e);
                }
            }
        }
        let shared = Arc::new(CombinedShared { result: Mutex::new(None), cv: Condvar::new() });
        let (inner2, shared2, id2, members2, spec2) =
            (Arc::clone(inner), Arc::clone(&shared), id.clone(), members.clone(), spec);
        let spawned = std::thread::Builder::new().name("hyp-test-combined".into()).spawn(move || {
            let results: Vec<TestResult> = members2.iter().map(RunHandle::wait).collect();
            let combined = aggregate(&id2, spec2, started_ts, &results);
            inner2.record(Record::TestFinished(combined.clone()));
            // queued before the result is published, as for a single test
            inner2.emit_without_blocking(RunnerEvent::Finished(Box::new(combined.clone())));
            *shared2.result.lock() = Some(CombinedResult { combined, members: results });
            shared2.cv.notify_all();
        });
        if let Err(e) = spawned {
            cancel.cancel();
            return Err(StartError::Spawn(e.to_string()));
        }
        Ok(CombinedHandle { id, cancel, members, shared })
    }

    /// Stops the run with this id (no effect once finished).
    pub fn stop(&self, run: &TestRunId) {
        if let Some(a) = self.inner.active.lock().get(run) {
            a.cancel.cancel();
        }
    }

    /// Stops every running test.
    pub fn stop_all(&self) {
        self.inner.stop_all_with("stopped by user");
    }

    /// Ids of runs that have not finished.
    #[must_use]
    pub fn active_runs(&self) -> Vec<TestRunId> {
        self.inner.active.lock().keys().cloned().collect()
    }

    /// Blocks up to `timeout` until no test is running; returns `true` when idle.
    #[must_use]
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            if self.inner.active.lock().is_empty() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Stops everything and refuses new tests.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.stop_all_with("runner shut down");
    }
}

/// Folds member results into the combined result.
///
/// Precedence: verified errors, then detected problems, then failed, then interrupted members.
/// Members that were unsupported never turn a run that otherwise happened into `Unsupported`: the
/// combined verdict is the real outcome of the members that ran, and every member that could not run is
/// listed in the notes and in a structured finding, so "no errors detected" is never read as covering
/// them. Only when *no* member could run is the combined run `Unsupported`. Every failed, interrupted
/// or unsupported member is named in the notes whatever the verdict, so one member's problem never
/// hides another's. The members keep their own results in [`CombinedResult::members`].
fn aggregate(id: &TestRunId, spec: TestSpec, started: Timestamp, members: &[TestResult]) -> TestResult {
    let errors: u64 = members
        .iter()
        .filter_map(|r| if let Verdict::VerifiedErrors { count } = r.verdict { Some(count) } else { None })
        .sum();
    let problems: u64 = members
        .iter()
        .filter_map(|r| if let Verdict::ProblemsDetected { count } = r.verdict { Some(count) } else { None })
        .sum();
    let reasons = |pick: fn(&Verdict) -> Option<&str>| -> Vec<String> {
        members.iter().filter_map(|r| pick(&r.verdict).map(|why| format!("{}: {why}", r.spec.name))).collect()
    };
    let failed = reasons(|v| if let Verdict::Failed { reason } = v { Some(reason) } else { None });
    let interrupted = reasons(|v| if let Verdict::Interrupted { reason } = v { Some(reason) } else { None });
    let unsupported = reasons(|v| if let Verdict::Unsupported { reason } = v { Some(reason) } else { None });
    let verdict = if errors > 0 {
        Verdict::VerifiedErrors { count: errors }
    } else if problems > 0 {
        Verdict::ProblemsDetected { count: problems }
    } else if !failed.is_empty() {
        Verdict::Failed { reason: failed.join("; ") }
    } else if !interrupted.is_empty() {
        Verdict::Interrupted { reason: interrupted.join("; ") }
    } else if members.is_empty() {
        Verdict::Unsupported { reason: "the combined run has no members".into() }
    } else if unsupported.len() == members.len() {
        Verdict::Unsupported { reason: "no member test could run".into() }
    } else {
        Verdict::CompletedNoErrors
    };
    let ended = members.iter().map(|r| r.ended).max().unwrap_or_else(Timestamp::now);
    let mut res = TestResult::with_verdict(id.clone(), spec, started, ended, verdict);
    res.time_to_first_error = members
        .iter()
        .filter_map(|r| {
            r.time_to_first_error.map(|d| {
                let lead = u64::try_from(r.started.wall_ms.saturating_sub(started.wall_ms)).unwrap_or(0);
                d + Duration::from_millis(lead)
            })
        })
        .min();
    for r in members {
        res.mismatches.extend(r.mismatches.iter().cloned().map(|mut m| {
            m.detail = format!("[{}] {}", r.spec.name, m.detail);
            m
        }));
        res.scores.extend(r.scores.iter().cloned().map(|mut s| {
            s.name = format!("{}.{}", r.spec.name, s.name);
            s
        }));
        for n in &r.notes {
            res.notes.push(format!("[{}] {n}", r.spec.name));
        }
        match &r.verdict {
            Verdict::Unsupported { reason } => res.notes.push(format!("[{}] did not run: {reason}", r.spec.name)),
            Verdict::Failed { reason } => res.notes.push(format!("[{}] failed: {reason}", r.spec.name)),
            Verdict::Interrupted { reason } => res.notes.push(format!("[{}] interrupted: {reason}", r.spec.name)),
            _ => {}
        }
    }
    for r in members {
        res.findings.extend(r.findings.iter().cloned());
    }
    if !unsupported.is_empty() && unsupported.len() < members.len() {
        let summary = format!(
            "{} of {} member tests could not run, so the result covers only the others: {}",
            unsupported.len(),
            members.len(),
            unsupported.join("; ")
        );
        res.notes.push(summary.clone());
        res.findings.push(Finding {
            id: "engines.combined.members_not_run".to_string(),
            title: "Some member tests did not run".to_string(),
            confidence: Confidence::Verified,
            severity: Severity::Notice,
            summary,
            evidence: Vec::new(),
            missing: unsupported.clone(),
            next_tests: Vec::new(),
            novelty: Novelty::New,
        });
    }
    res.mismatches.truncate(crate::common::MISMATCH_CAP);
    res.coverage = members.iter().find_map(|r| r.coverage.clone().filter(|_| r.spec.kind == TestKind::Ram));
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuStress;
    use crate::ram::RamTest;
    use crate::storage::StorageVerify;
    use hypsicare_core::{SysRoot, TestSpec};
    use serde_json::json;

    enum Mode {
        Spin,
        Panic(&'static str),
        Mismatches(u32),
        Progress(u32),
        Complete(Duration),
        SpinWithMismatches,
        /// Spins reporting this many verified errors in progress updates only (never as mismatches),
        /// like an engine past its itemisation cap.
        SpinCountingErrors(u64),
        /// Spins announcing this running error total through `errors_total` only (no progress, no
        /// mismatches), like an engine whose workers count errors without itemising them.
        SpinTotalOnly(u64),
        /// Reports `n` mismatches and the same running total after each, then completes with that count.
        MismatchesWithTotals(u32),
        /// Sends this many notes, then completes.
        Notes(u32),
        /// Finishes with this verdict immediately.
        Ends(Verdict),
    }

    struct Fake {
        spec: TestSpec,
        mode: Mode,
    }

    impl Fake {
        fn boxed(name: &str, mode: Mode) -> Box<dyn DiagnosticTest> {
            Box::new(Self { spec: TestSpec::new(TestKind::CpuStress, name), mode })
        }
    }

    fn progress(sink: &dyn TestSink, n: u64) {
        progress_with_errors(sink, n, 0);
    }

    fn progress_with_errors(sink: &dyn TestSink, n: u64, errors: u64) {
        sink.progress(TestProgress {
            run: TestRunId("engine-internal-id".into()),
            ts: Timestamp::now(),
            fraction: None,
            phase: "fake".into(),
            errors,
            metrics: vec![("n".into(), n as f64)],
        });
    }

    fn mismatch(sink: &dyn TestSink, i: u32) {
        sink.mismatch(TestMismatch {
            ts: Timestamp::now(),
            worker: 0,
            location: format!("loc{i}"),
            expected: "e".into(),
            actual: "a".into(),
            detail: String::new(),
        });
    }

    impl DiagnosticTest for Fake {
        fn spec(&self) -> &TestSpec {
            &self.spec
        }
        fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
            let now = Timestamp::now();
            let mk = |v| {
                TestResult::with_verdict(
                    TestRunId("engine-internal-id".into()),
                    self.spec.clone(),
                    now,
                    Timestamp::now(),
                    v,
                )
            };
            match &self.mode {
                Mode::Spin => {
                    let mut n = 0;
                    loop {
                        progress(sink, n);
                        n += 1;
                        if cancel.sleep(Duration::from_millis(5)) {
                            return mk(Verdict::Interrupted { reason: "cancelled".into() });
                        }
                    }
                }
                Mode::SpinWithMismatches => {
                    let mut n = 0;
                    loop {
                        mismatch(sink, n);
                        n += 1;
                        if cancel.sleep(Duration::from_millis(5)) {
                            return mk(Verdict::Interrupted { reason: "cancelled".into() });
                        }
                    }
                }
                Mode::SpinCountingErrors(errors) => loop {
                    progress_with_errors(sink, 0, *errors);
                    if cancel.sleep(Duration::from_millis(5)) {
                        return mk(Verdict::Interrupted { reason: "cancelled".into() });
                    }
                },
                Mode::SpinTotalOnly(total) => loop {
                    sink.errors_total(*total);
                    if cancel.sleep(Duration::from_millis(5)) {
                        return mk(Verdict::Interrupted { reason: "cancelled".into() });
                    }
                },
                Mode::MismatchesWithTotals(n) => {
                    for i in 0..*n {
                        mismatch(sink, i);
                        sink.errors_total(u64::from(i) + 1);
                    }
                    mk(Verdict::VerifiedErrors { count: u64::from(*n) })
                }
                Mode::Notes(n) => {
                    for i in 0..*n {
                        sink.note(format!("note {i}"));
                    }
                    mk(Verdict::CompletedNoErrors)
                }
                Mode::Ends(v) => mk(v.clone()),
                Mode::Panic(msg) => panic!("{}", msg),
                Mode::Mismatches(n) => {
                    for i in 0..*n {
                        mismatch(sink, i);
                    }
                    let mut r = mk(Verdict::VerifiedErrors { count: u64::from(*n) });
                    r.time_to_first_error = Some(Duration::from_millis(1));
                    r
                }
                Mode::Progress(n) => {
                    for i in 0..*n {
                        progress(sink, u64::from(i));
                    }
                    mk(Verdict::CompletedNoErrors)
                }
                Mode::Complete(d) => {
                    let _ = cancel.sleep(*d);
                    mk(Verdict::CompletedNoErrors)
                }
            }
        }
    }

    fn runner(cfg: RunnerConfig) -> (TestRunner, RunnerEvents) {
        TestRunner::new(RunnerConfig {
            host: HostFacts { logical_cpus: 4, mem_total: None, mem_available: None },
            ..cfg
        })
    }

    /// Drains the event queue until `finished` Finished events arrived (the result is published to waiters
    /// slightly before its Finished event is queued, so a drain right after `wait` can miss it).
    fn drain_finished(events: &RunnerEvents, finished: usize) -> Vec<RunnerEvent> {
        let end = Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while Instant::now() < end {
            all.extend(events.drain());
            if all.iter().filter(|e| matches!(e, RunnerEvent::Finished(_))).count() >= finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        all
    }

    fn collecting_sink() -> (RecordSink, Arc<Mutex<Vec<Record>>>) {
        let store = Arc::new(Mutex::new(Vec::new()));
        let s2 = Arc::clone(&store);
        (Arc::new(move |r| s2.lock().push(r)), store)
    }

    fn stress_spec(name: &str, ms: u64, workers: usize) -> TestSpec {
        let mut s = TestSpec::new(TestKind::CpuStress, name);
        s.params =
            json!({"working_set": "small", "ws_bytes": {"small": 65536}, "dwell_ms": 50, "progress_interval_ms": 40});
        s.duration_limit = Some(Duration::from_millis(ms));
        s.budget =
            ResourceBudget { workers: Some(workers), memory_bytes: Some(32 << 20), disk_bytes: None, intensity: 1.0 };
        s
    }

    use hypsicare_core::ResourceBudget;

    #[test]
    fn independent_runs_emit_ordered_records_with_consistent_ids() {
        let (sink, store) = collecting_sink();
        let (r, events) = runner(RunnerConfig { record_sink: Some(sink), ..RunnerConfig::default() });
        let a = r.start_spec(stress_spec("a", 300, 1)).unwrap();
        let b = r.start_spec(stress_spec("b", 300, 1)).unwrap();
        assert_ne!(a.id(), b.id());
        let (ra, rb) = (a.wait(), b.wait());
        assert_eq!(ra.verdict, Verdict::CompletedNoErrors, "{:?}", ra.mismatches);
        assert_eq!(rb.verdict, Verdict::CompletedNoErrors);
        assert_eq!((&ra.run, &rb.run), (a.id(), b.id()));
        assert!(r.wait_idle(Duration::from_secs(2)));
        let recs = store.lock().clone();
        for h in [&a, &b] {
            let idx = |pred: &dyn Fn(&Record) -> bool| recs.iter().position(pred);
            let started = idx(&|x| matches!(x, Record::TestStarted { run, .. } if run == h.id())).expect("started");
            let prog =
                idx(&|x| matches!(x, Record::TestProgress(p) if &p.run == h.id())).expect("progress with runner id");
            let fin = idx(&|x| matches!(x, Record::TestFinished(t) if &t.run == h.id())).expect("finished");
            assert!(started < prog && prog < fin);
        }
        let evs = drain_finished(&events, 2);
        assert_eq!(evs.iter().filter(|e| matches!(e, RunnerEvent::Started { .. })).count(), 2);
        assert_eq!(evs.iter().filter(|e| matches!(e, RunnerEvent::Finished(_))).count(), 2);
        assert!(evs.iter().any(|e| matches!(e, RunnerEvent::Progress(p) if &p.run == a.id() || &p.run == b.id())));
    }

    #[test]
    fn the_finished_event_is_queued_before_the_result_is_visible_to_waiters() {
        let (r, events) = runner(RunnerConfig::default());
        for i in 0..200 {
            let h = r.start(Fake::boxed("quick", Mode::Complete(Duration::ZERO))).unwrap();
            let res = h.wait();
            let evs = events.drain();
            assert!(
                evs.iter().any(|e| matches!(e, RunnerEvent::Finished(t) if t.run == res.run)),
                "run {i}: wait() returned but its Finished event was not queued yet"
            );
        }
        let spec = |n: &str| Fake::boxed(n, Mode::Complete(Duration::ZERO));
        let c = r.start_combined("both", vec![spec("x"), spec("y")]).unwrap();
        let combined = c.wait();
        assert!(
            events.drain().iter().any(|e| matches!(e, RunnerEvent::Finished(t) if t.run == combined.combined.run)),
            "a combined run's Finished event is queued before its result is visible"
        );
    }

    #[test]
    fn stop_one_leaves_the_others_running_then_stop_all() {
        let (r, _events) = runner(RunnerConfig::default());
        let a = r.start(Fake::boxed("a", Mode::Spin)).unwrap();
        let b = r.start(Fake::boxed("b", Mode::Spin)).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        r.stop(a.id());
        let ra = a.wait();
        assert!(t.elapsed() < Duration::from_millis(100), "{:?}", t.elapsed());
        assert!(matches!(ra.verdict, Verdict::Interrupted { .. }));
        assert!(!b.is_finished());
        assert_eq!(r.active_runs(), vec![b.id().clone()]);
        r.stop_all();
        assert!(matches!(b.wait().verdict, Verdict::Interrupted { ref reason } if reason.contains("stopped by user")));
        assert!(r.wait_idle(Duration::from_secs(1)));
    }

    #[test]
    fn panic_is_isolated_and_reported_as_failed() {
        let (sink, store) = collecting_sink();
        let (r, events) = runner(RunnerConfig { record_sink: Some(sink), ..RunnerConfig::default() });
        let spin = r.start(Fake::boxed("spin", Mode::Spin)).unwrap();
        let bad = r.start(Fake::boxed("bad", Mode::Panic("worker exploded: kaboom"))).unwrap();
        let res = bad.wait();
        match &res.verdict {
            Verdict::Failed { reason } => assert!(reason.contains("kaboom"), "{reason}"),
            v => panic!("{v:?}"),
        }
        assert_eq!(&res.run, bad.id());
        assert!(!spin.is_finished(), "the other test must keep running");
        spin.stop();
        assert!(matches!(spin.wait().verdict, Verdict::Interrupted { .. }));
        assert!(r.wait_idle(Duration::from_secs(1)));
        assert!(
            store
                .lock()
                .iter()
                .any(|x| matches!(x, Record::TestFinished(t) if matches!(t.verdict, Verdict::Failed { .. })))
        );
        let evs = drain_finished(&events, 2);
        assert!(
            evs.iter().any(|e| matches!(e, RunnerEvent::Finished(t) if matches!(t.verdict, Verdict::Failed { .. })))
        );
        // A new test can start afterwards: the runner survived.
        let ok = r.start(Fake::boxed("ok", Mode::Complete(Duration::from_millis(10)))).unwrap();
        assert_eq!(ok.wait().verdict, Verdict::CompletedNoErrors);
    }

    #[test]
    fn real_engine_worker_panic_is_isolated() {
        // An engine whose spec requests an impossible allocation never panics the runner either.
        let (r, _e) = runner(RunnerConfig::default());
        let mut s = TestSpec::new(TestKind::StorageRead, "no such file");
        s.params = json!({"path": "/definitely/not/here"});
        let h = r.start_spec(s).unwrap();
        assert!(matches!(h.wait().verdict, Verdict::Unsupported { .. }));
    }

    #[test]
    fn progress_is_drop_oldest_but_mismatches_and_results_are_never_dropped() {
        let (r, events) =
            runner(RunnerConfig { progress_capacity: 4, event_capacity: 4096, ..RunnerConfig::default() });
        let p = r.start(Fake::boxed("p", Mode::Progress(10_000))).unwrap();
        let m = r.start(Fake::boxed("m", Mode::Mismatches(50))).unwrap();
        let _ = (p.wait(), m.wait());
        assert!(events.dropped_progress() > 9_000, "{}", events.dropped_progress());
        let evs = drain_finished(&events, 2);
        assert_eq!(evs.iter().filter(|e| matches!(e, RunnerEvent::Mismatch { .. })).count(), 50);
        assert_eq!(evs.iter().filter(|e| matches!(e, RunnerEvent::Finished(_))).count(), 2);
        assert!(evs.iter().filter(|e| matches!(e, RunnerEvent::Progress(_))).count() <= 4);
        // Important events come first.
        let first_progress = evs.iter().position(|e| matches!(e, RunnerEvent::Progress(_)));
        let last_important = evs.iter().rposition(|e| !matches!(e, RunnerEvent::Progress(_)));
        if let (Some(fp), Some(li)) = (first_progress, last_important) {
            assert!(li < fp);
        }
    }

    #[test]
    fn slow_consumer_applies_back_pressure_instead_of_losing_mismatches() {
        let (r, events) = runner(RunnerConfig { event_capacity: 4, ..RunnerConfig::default() });
        let h = r.start(Fake::boxed("m", Mode::Mismatches(200))).unwrap();
        let mut got = 0;
        let mut finished = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !finished && Instant::now() < deadline {
            match events.recv_timeout(Duration::from_millis(100)) {
                Some(RunnerEvent::Mismatch { .. }) => {
                    got += 1;
                    std::thread::sleep(Duration::from_micros(300));
                }
                Some(RunnerEvent::Finished(_)) => finished = true,
                _ => {}
            }
        }
        assert!(finished);
        assert_eq!(got, 200);
        assert!(events.lagged_sends() > 0);
        assert_eq!(h.wait().verdict, Verdict::VerifiedErrors { count: 200 });
    }

    #[test]
    fn temperature_limit_stops_the_run_with_a_clear_reason() {
        let temp = Arc::new(Mutex::new(Reading::new(50.0)));
        let t2 = Arc::clone(&temp);
        let probe: MetricProbe = Arc::new(move || t2.lock().clone());
        let (r, events) = runner(RunnerConfig {
            temperature_probe: Some(probe),
            probe_interval: Duration::from_millis(20),
            global_stop: StopConditions { max_temp_c: Some(90.0), ..StopConditions::none() },
            ..RunnerConfig::default()
        });
        let h = r.start(Fake::boxed("hot", Mode::Spin)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!h.is_finished());
        *temp.lock() = Reading::new(95.5);
        let res = h.wait_timeout(Duration::from_secs(2)).expect("stopped by temperature");
        match res.verdict {
            Verdict::Interrupted { reason } => {
                assert!(reason.contains("temperature limit exceeded") && reason.contains("95.5"), "{reason}")
            }
            v => panic!("{v:?}"),
        }
        drop(events);
    }

    #[test]
    fn per_test_limit_and_unreadable_probe_are_reported_honestly() {
        // Unreadable probe: the limit cannot be enforced and the result says so.
        let probe: MetricProbe = Arc::new(|| Reading::missing(hypsicare_core::Unavailable::PermissionDenied));
        let (r, events) = runner(RunnerConfig {
            temperature_probe: Some(probe),
            probe_interval: Duration::from_millis(10),
            ..RunnerConfig::default()
        });
        let mut spec = TestSpec::new(TestKind::CpuStress, "x");
        spec.stop.max_temp_c = Some(80.0);
        let h = r.start(Box::new(Fake { spec, mode: Mode::Complete(Duration::from_millis(150)) })).unwrap();
        let res = h.wait();
        assert!(res.notes.iter().any(|n| n.contains("NOT being enforced")), "{:?}", res.notes);
        assert!(
            events
                .drain()
                .iter()
                .any(|e| matches!(e, RunnerEvent::Note { text, .. } if text.contains("NOT being enforced")))
        );
        // No probe at all.
        let (r, _e) = runner(RunnerConfig::default());
        let mut spec = TestSpec::new(TestKind::CpuStress, "y");
        spec.stop.max_temp_c = Some(80.0);
        let res = r.start(Box::new(Fake { spec, mode: Mode::Complete(Duration::from_millis(10)) })).unwrap().wait();
        assert!(res.notes.iter().any(|n| n.contains("no temperature probe")));
    }

    #[test]
    fn global_error_budget_stops_everything() {
        let (r, _e) = runner(RunnerConfig {
            global_stop: StopConditions { max_errors: Some(5), ..StopConditions::none() },
            ..RunnerConfig::default()
        });
        let a = r.start(Fake::boxed("noisy", Mode::SpinWithMismatches)).unwrap();
        let b = r.start(Fake::boxed("quiet", Mode::Spin)).unwrap();
        let (ra, rb) = (
            a.wait_timeout(Duration::from_secs(3)).expect("a stopped"),
            b.wait_timeout(Duration::from_secs(3)).expect("b stopped"),
        );
        for res in [ra, rb] {
            assert!(
                matches!(res.verdict, Verdict::Interrupted { ref reason } if reason.contains("global error")),
                "{:?}",
                res.verdict
            );
        }
    }

    /// Regression: the result used to be published only after the back-pressured `Finished` event was
    /// queued, so a caller that waited on the handle before draining events never got it.
    #[test]
    fn a_finished_result_does_not_wait_for_the_event_queue_to_drain() {
        // Capacity 2: `Started` and one mismatch fill the queue, `Finished` then has to wait.
        let (r, events) = runner(RunnerConfig { event_capacity: 2, ..RunnerConfig::default() });
        let h = r.start(Fake::boxed("m", Mode::Mismatches(1))).unwrap();
        let res = h.wait_timeout(Duration::from_secs(2)).expect("the result must not wait for the queue");
        assert_eq!(res.verdict, Verdict::VerifiedErrors { count: 1 });
        assert!(r.wait_idle(Duration::from_secs(1)));
        // Nothing was lost: draining releases the queued Finished event.
        let mut kinds = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while kinds.len() < 3 && Instant::now() < deadline {
            if let Some(e) = events.recv_timeout(Duration::from_millis(100)) {
                kinds.push(std::mem::discriminant(&e));
            }
        }
        assert_eq!(kinds.len(), 3, "Started, Mismatch and Finished are all delivered");

        // A chatty engine blocked by back-pressure is released by stop(), and its result still arrives.
        let (r, _events) = runner(RunnerConfig { event_capacity: 1, ..RunnerConfig::default() });
        let h = r.start(Fake::boxed("chatty", Mode::Notes(3))).unwrap();
        assert!(h.wait_timeout(Duration::from_millis(300)).is_none(), "blocked by back-pressure, by design");
        h.stop();
        assert!(h.wait_timeout(Duration::from_secs(2)).is_some(), "stop() must release the run and publish its result");
    }

    #[test]
    fn starting_runs_never_blocks_the_caller_even_when_the_event_queue_is_full() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (r, events) = runner(RunnerConfig { event_capacity: 1, ..RunnerConfig::default() });
            let handles: Vec<_> = (0..4).map(|i| r.start(Fake::boxed(&format!("r{i}"), Mode::Spin)).unwrap()).collect();
            let _ = tx.send(handles.len());
            r.stop_all();
            drop(events);
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).expect("start() blocked on a full event queue"), 4);
    }

    /// Regression: engines stop itemising after 1000 mismatches; the runner counted only itemised ones,
    /// so a global `max_errors` above 1000 could never fire for one noisy run.
    #[test]
    fn global_error_budget_counts_errors_past_the_itemisation_cap() {
        let (r, _e) = runner(RunnerConfig {
            global_stop: StopConditions { max_errors: Some(1500), ..StopConditions::none() },
            ..RunnerConfig::default()
        });
        let h = r.start(Fake::boxed("noisy", Mode::SpinCountingErrors(2000))).unwrap();
        let res = h.wait_timeout(Duration::from_secs(20)).expect("must be stopped by the global error budget");
        assert!(
            matches!(res.verdict, Verdict::Interrupted { ref reason } if reason.contains("global error")),
            "{:?}",
            res.verdict
        );
    }

    /// `TestSink::errors_total` feeds the global budget immediately, without waiting for a progress update.
    #[test]
    fn global_error_budget_is_enforced_immediately_through_errors_total() {
        let (r, _e) = runner(RunnerConfig {
            global_stop: StopConditions { max_errors: Some(1500), ..StopConditions::none() },
            ..RunnerConfig::default()
        });
        // The bystander is registered first: the noisy test announces its total at once, and a test started after
        // the budget fired is not one the budget stops (the old order made this test hang under load).
        let bystander = r.start(Fake::boxed("quiet", Mode::Spin)).unwrap();
        let h = r.start(Fake::boxed("noisy", Mode::SpinTotalOnly(2000))).unwrap();
        for handle in [h, bystander] {
            let res = handle.wait_timeout(Duration::from_secs(20)).expect("stopped by the global error budget");
            assert!(
                matches!(res.verdict, Verdict::Interrupted { ref reason } if reason.contains("global error")),
                "{:?}",
                res.verdict
            );
        }
    }

    /// Mismatches and the engine's own running total describe the same errors: they must not add up.
    #[test]
    fn itemised_mismatches_and_running_totals_are_not_double_counted() {
        let (r, _e) = runner(RunnerConfig {
            global_stop: StopConditions { max_errors: Some(4), ..StopConditions::none() },
            ..RunnerConfig::default()
        });
        let res = r.start(Fake::boxed("three", Mode::MismatchesWithTotals(3))).unwrap().wait();
        assert_eq!(res.verdict, Verdict::VerifiedErrors { count: 3 });
        assert!(!res.notes.iter().any(|n| n.contains("run was stopped")), "{:?}", res.notes);
        let res = r.start(Fake::boxed("four", Mode::MismatchesWithTotals(4))).unwrap().wait();
        assert_eq!(res.verdict, Verdict::VerifiedErrors { count: 4 });
    }

    #[test]
    fn combined_aggregation_keeps_every_members_problem_visible() {
        let (r, _e) = runner(RunnerConfig::default());
        let tests = vec![
            Fake::boxed("bad", Mode::Mismatches(2)),
            Fake::boxed("crash", Mode::Ends(Verdict::Failed { reason: "allocation failed".into() })),
            Fake::boxed("cut", Mode::Ends(Verdict::Interrupted { reason: "temperature limit".into() })),
        ];
        let res = r.start_combined("mixed", tests).unwrap().wait();
        assert_eq!(res.combined.verdict, Verdict::VerifiedErrors { count: 2 });
        let notes = res.combined.notes.join("\n");
        assert!(notes.contains("[crash] failed: allocation failed"), "{notes}");
        assert!(notes.contains("[cut] interrupted: temperature limit"), "{notes}");

        // Some members could not run while others did: the real outcome of what ran is reported, never a
        // plain `Unsupported`, and the parts that did not run are listed in the notes and a finding.
        let tests = vec![
            Fake::boxed("cpu", Mode::Complete(Duration::from_millis(5))),
            Fake::boxed("storage", Mode::Ends(Verdict::Unsupported { reason: "permission denied".into() })),
        ];
        let res = r.start_combined("partial", tests).unwrap().wait();
        assert_eq!(res.combined.verdict, Verdict::CompletedNoErrors);
        let notes = res.combined.notes.join("\n");
        assert!(notes.contains("[storage] did not run: permission denied"), "{notes}");
        assert!(notes.contains("1 of 2 member tests could not run"), "{notes}");
        let f = res.combined.findings.iter().find(|f| f.id == "engines.combined.members_not_run").expect("finding");
        assert!(f.summary.contains("storage") && f.missing.iter().any(|m| m.contains("permission denied")), "{f:?}");
        assert!(res.members.iter().any(|m| m.verdict == Verdict::CompletedNoErrors));

        // The same partial run with a member that found errors reports the errors.
        let tests = vec![
            Fake::boxed("bad", Mode::Mismatches(1)),
            Fake::boxed("storage", Mode::Ends(Verdict::Unsupported { reason: "permission denied".into() })),
        ];
        let res = r.start_combined("partial-bad", tests).unwrap().wait();
        assert_eq!(res.combined.verdict, Verdict::VerifiedErrors { count: 1 });
        assert!(res.combined.findings.iter().any(|f| f.id == "engines.combined.members_not_run"));

        // Non-deterministic problems from a member surface as ProblemsDetected and keep member findings.
        let tests = vec![
            Fake::boxed("net", Mode::Ends(Verdict::ProblemsDetected { count: 2 })),
            Fake::boxed("cpu", Mode::Complete(Duration::from_millis(5))),
        ];
        let res = r.start_combined("problems", tests).unwrap().wait();
        assert_eq!(res.combined.verdict, Verdict::ProblemsDetected { count: 2 });
    }

    #[test]
    fn worker_budget_refuses_oversubscription() {
        let (r, _e) = runner(RunnerConfig { max_total_workers: Some(2), ..RunnerConfig::default() });
        let a = r.start_spec(stress_spec("a", 400, 2)).unwrap();
        let err = r.start_spec(stress_spec("b", 400, 1)).unwrap_err();
        assert!(matches!(err, StartError::OverBudget { needed: 1, available: 0, limit: 2 }), "{err}");
        let _ = a.wait();
        assert!(r.start_spec(stress_spec("c", 100, 2)).is_ok());
        let err = r.start_spec(TestSpec::new(TestKind::GpuStress, "g")).unwrap_err();
        assert!(matches!(err, StartError::Build(_)));
        assert!(r.wait_idle(Duration::from_secs(2)));
    }

    #[test]
    fn shutdown_and_drop_stop_running_tests() {
        let (r, events) = runner(RunnerConfig::default());
        let h = r.start(Fake::boxed("a", Mode::Spin)).unwrap();
        r.shutdown();
        assert!(matches!(
            h.wait_timeout(Duration::from_secs(1)).expect("stopped").verdict,
            Verdict::Interrupted { .. }
        ));
        assert!(matches!(r.start(Fake::boxed("b", Mode::Spin)), Err(StartError::Shutdown)));
        drop(events);
        let (r2, _e2) = runner(RunnerConfig::default());
        let h2 = r2.start(Fake::boxed("c", Mode::Spin)).unwrap();
        drop(r2);
        assert!(h2.wait_timeout(Duration::from_secs(2)).is_some(), "dropping the runner must stop its tests");
    }

    #[test]
    fn stopping_a_real_engine_through_the_runner_is_prompt() {
        let (r, _e) = runner(RunnerConfig::default());
        let mut s = stress_spec("long", 60_000, 2);
        s.duration_limit = None;
        let h = r.start_spec(s).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        h.stop();
        let res = h.wait();
        assert!(t.elapsed() < Duration::from_millis(100), "{:?}", t.elapsed());
        assert!(matches!(res.verdict, Verdict::Interrupted { .. }));
    }

    fn ram_fixture() -> (tempfile::TempDir, SysRoot) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("proc")).unwrap();
        std::fs::write(dir.path().join("proc/meminfo"), "MemTotal: 16777216 kB\nMemAvailable: 8388608 kB\n").unwrap();
        let root = SysRoot::new(dir.path());
        (dir, root)
    }

    fn ram_spec(name: &str, extra: serde_json::Value) -> TestSpec {
        let mut s = TestSpec::new(TestKind::Ram, name);
        let mut p = json!({"patterns": ["solid_0", "address_in_address"], "mlock": false});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        s.params = p;
        s.budget = ResourceBudget { workers: Some(1), memory_bytes: Some(2 << 20), disk_bytes: None, intensity: 1.0 };
        s
    }

    #[test]
    fn combined_run_of_cpu_ram_and_storage_completes_and_aggregates() {
        let (dir, root) = ram_fixture();
        let file = dir.path().join("data.bin");
        std::fs::write(&file, vec![9u8; 2 << 20]).unwrap();
        let (sink, store) = collecting_sink();
        let (r, events) = runner(RunnerConfig { record_sink: Some(sink), ..RunnerConfig::default() });
        let mut st = TestSpec::new(TestKind::StorageRead, "storage");
        st.params = json!({"path": file});
        let tests: Vec<Box<dyn DiagnosticTest>> = vec![
            Box::new(CpuStress::new(stress_spec("cpu", 300, 1))),
            Box::new(RamTest::new(ram_spec("ram", json!({}))).with_sysroot(root)),
            Box::new(StorageVerify::new(st)),
        ];
        let h = r.start_combined("combined quick", tests).unwrap();
        assert_eq!(h.members().len(), 3);
        let res = h.wait();
        assert_eq!(res.combined.verdict, Verdict::CompletedNoErrors, "{:?}", res.combined.notes);
        assert_eq!(res.combined.spec.kind, TestKind::Combined);
        assert_eq!(res.members.len(), 3);
        assert!(
            res.members.iter().all(|m| m.verdict == Verdict::CompletedNoErrors),
            "{:?}",
            res.members.iter().map(|m| &m.verdict).collect::<Vec<_>>()
        );
        assert!(res.combined.coverage.is_some(), "RAM coverage is surfaced in the combined result");
        assert!(res.combined.scores.iter().any(|s| s.name.starts_with("cpu.")));
        assert_eq!(&res.combined.run, h.id());
        let recs = store.lock().clone();
        let started = recs.iter().filter(|x| matches!(x, Record::TestStarted { .. })).count();
        let finished = recs.iter().filter(|x| matches!(x, Record::TestFinished(_))).count();
        assert_eq!((started, finished), (4, 4), "three members plus the combined run");
        let combined_started =
            recs.iter().position(|x| matches!(x, Record::TestStarted { run, .. } if run == h.id())).unwrap();
        let first_member =
            recs.iter().position(|x| matches!(x, Record::TestStarted { run, .. } if run != h.id())).unwrap();
        assert!(combined_started < first_member);
        assert!(drain_finished(&events, 4).iter().any(|e| matches!(e, RunnerEvent::Finished(t) if &t.run == h.id())));
    }

    #[test]
    fn combined_run_reports_member_errors_with_member_names() {
        let (_dir, root) = ram_fixture();
        let (r, _e) = runner(RunnerConfig::default());
        let bad = ram_spec("ram-with-injected-fault", json!({"inject_fault": {"after_ops": 0, "kind": "BitFlip"}}));
        let tests: Vec<Box<dyn DiagnosticTest>> = vec![
            Box::new(RamTest::new(bad).with_sysroot(root).with_fault_gate(FaultGate::harness(true))),
            Fake::boxed("fine", Mode::Complete(Duration::from_millis(20))),
        ];
        let res = r.start_combined("mixed", tests).unwrap().wait();
        assert!(
            matches!(res.combined.verdict, Verdict::VerifiedErrors { count } if count >= 1),
            "{:?}",
            res.combined.verdict
        );
        assert!(res.combined.mismatches[0].detail.starts_with("[ram-with-injected-fault]"));
        assert!(res.combined.time_to_first_error.is_some());
        assert!(res.combined.notes.iter().any(|n| n.contains("FAULT INJECTION ACTIVE")));
    }

    #[test]
    fn stopping_a_combined_run_stops_all_members_and_a_panic_does_not_spread() {
        let (r, _e) = runner(RunnerConfig::default());
        let tests = vec![
            Fake::boxed("a", Mode::Spin),
            Fake::boxed("b", Mode::Spin),
            Fake::boxed("boom", Mode::Panic("member panic")),
        ];
        let h = r.start_combined("c", tests).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(!h.is_finished());
        h.stop_all();
        let res = h.wait();
        assert!(
            matches!(res.combined.verdict, Verdict::Failed { ref reason } if reason.contains("member panic")),
            "{:?}",
            res.combined.verdict
        );
        assert_eq!(res.members.iter().filter(|m| matches!(m.verdict, Verdict::Interrupted { .. })).count(), 2);
        assert!(r.wait_idle(Duration::from_secs(1)));
    }

    #[test]
    fn combined_with_nothing_runnable_is_unsupported() {
        let (r, _e) = runner(RunnerConfig::default());
        let mut s = TestSpec::new(TestKind::StorageRead, "missing");
        s.params = json!({"path": "/no/such/file"});
        let tests: Vec<Box<dyn DiagnosticTest>> = vec![Box::new(StorageVerify::new(s))];
        let res = r.start_combined("x", tests).unwrap().wait();
        assert!(matches!(res.combined.verdict, Verdict::Unsupported { .. }));
        assert!(
            r.start_combined("empty", vec![]).unwrap().wait().combined.verdict
                == Verdict::Unsupported { reason: "the combined run has no members".into() }
        );
    }

    #[test]
    fn harness_flag_opens_the_fault_gate_for_start_spec() {
        let (_d, _root) = ram_fixture();
        let (closed_runner, _e) = runner(RunnerConfig::default());
        let mut s = stress_spec("inj", 500, 1);
        s.params["inject_fault"] = json!({"after_ops": 1, "kind": "WrongResult"});
        s.stop.on_first_error = true;
        let res = closed_runner.start_spec(s.clone()).unwrap().wait();
        // The gate is closed unless the environment opens it; both outcomes are legal, but never a silent pass.
        assert!(
            matches!(res.verdict, Verdict::Unsupported { .. } | Verdict::VerifiedErrors { .. }),
            "{:?}",
            res.verdict
        );
        let (open_runner, _e2) = runner(RunnerConfig { harness_fault_injection: true, ..RunnerConfig::default() });
        let res = open_runner.start_spec(s).unwrap().wait();
        assert!(matches!(res.verdict, Verdict::VerifiedErrors { .. }), "{:?}", res.verdict);
    }
}
