//! Shared engine plumbing: run context (error accounting, stop conditions, progress, fault gate),
//! scoped worker harness with panic capture, parameter parsing and small utilities.

use hypsicare_core::testing::{FaultInjection, FaultInjector, FaultKind};
use hypsicare_core::{
    CancelToken, Coverage, Score, TestMismatch, TestProgress, TestResult, TestRunId, TestSink, TestSpec, Timestamp,
    Verdict,
};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Maximum number of mismatches stored in a [`TestResult`] and forwarded to the sink individually.
/// The true total is always in [`Verdict::VerifiedErrors`].
pub const MISMATCH_CAP: usize = 1000;

/// How often a supervising loop wakes up to check stop conditions and emit progress.
pub(crate) const TICK: Duration = Duration::from_millis(20);

/// Fault-injection gate configuration of an engine instance.
///
/// The gate is open when the test-harness flag is set, or `HYPSICARE_ALLOW_FAULT_INJECTION=1` is in
/// the environment (or the explicit override value passed to [`FaultGate::with_env`] says so).
#[derive(Debug, Clone, Default)]
pub struct FaultGate {
    /// The test-harness flag.
    pub harness: bool,
    /// Replaces the real environment variable (for deterministic tests); `None` uses the real env.
    pub env_override: Option<Option<String>>,
}

impl FaultGate {
    /// A gate opened by the harness flag.
    #[must_use]
    pub fn harness(open: bool) -> Self {
        Self { harness: open, env_override: None }
    }

    /// Pins the environment value seen by the gate (`None` = variable unset).
    #[must_use]
    pub fn with_env(mut self, value: Option<&str>) -> Self {
        self.env_override = Some(value.map(str::to_owned));
        self
    }

    /// Extracts and gates the `inject_fault` parameter.
    ///
    /// # Errors
    /// A human-readable reason when injection was requested but refused or malformed.
    pub fn extract(&self, params: &serde_json::Value) -> Result<Option<FaultInjection>, String> {
        let res = match &self.env_override {
            Some(env) => FaultInjection::from_params_with_env(params, env.as_deref(), self.harness),
            None => FaultInjection::from_params(params, self.harness),
        };
        res.map_err(|e| e.to_string())
    }
}

/// Parses engine parameters from `spec.params`; `null` and `{}` give the default.
///
/// Unknown keys are rejected (a misspelt `size` must not silently fall back to a default size).
/// The one key every engine accepts regardless of its own parameters is `inject_fault`, which is
/// handled (and gated) by [`FaultGate::extract`] and removed here before the strict parse.
///
/// # Errors
/// The serde error text when the parameters are malformed or contain unknown keys.
pub(crate) fn parse_params<T: DeserializeOwned + Default>(spec: &TestSpec) -> Result<T, String> {
    if spec.params.is_null() {
        return Ok(T::default());
    }
    let mut params = spec.params.clone();
    if let Some(obj) = params.as_object_mut() {
        obj.remove("inject_fault");
    }
    serde_json::from_value(params).map_err(|e| format!("invalid parameters: {e}"))
}

/// `1 worker`, `3 workers`: a number with the words that fit it.
pub(crate) fn counted<N: std::fmt::Display + PartialEq + From<u8>>(n: N, one: &str, many: &str) -> String {
    format!("{n} {}", if n == N::from(1) { one } else { many })
}

/// Best-effort text of a panic payload.
#[must_use]
pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic with a non-string payload".to_owned()
    }
}

/// Mutable state shared by the workers and the supervising thread of one engine run.
pub(crate) struct RunCtx<'a> {
    pub(crate) run: TestRunId,
    pub(crate) spec: &'a TestSpec,
    pub(crate) started: Timestamp,
    pub(crate) t0: Instant,
    sink: &'a dyn TestSink,
    errors: AtomicU64,
    first_error_ns: AtomicU64,
    mismatches: Mutex<Vec<TestMismatch>>,
    stop_flag: AtomicBool,
    stop_reason: Mutex<Option<String>>,
    failure: Mutex<Option<String>>,
    notes: Mutex<Vec<String>>,
    injector: Mutex<Option<FaultInjector>>,
    fault_configured: bool,
    fault_cfg: Option<FaultInjection>,
    /// The planned duration (`spec.duration_limit`) elapsed. Whether that is a normal end is the
    /// engine's decision (open-ended engines only), never implied here.
    duration_reached: AtomicBool,
    /// Nanoseconds after `t0` at which the planned-duration clock starts (set-up work excluded).
    plan_offset_ns: AtomicU64,
}

const NO_ERROR: u64 = u64::MAX;

/// Interruption reason used when the planned duration ends fixed-size work before it is done.
pub(crate) const PLANNED_DURATION_REASON: &str = "planned duration reached before the work finished";

impl<'a> RunCtx<'a> {
    pub(crate) fn new(spec: &'a TestSpec, sink: &'a dyn TestSink, fault: Option<FaultInjection>) -> Self {
        Self {
            run: TestRunId::generate(),
            spec,
            started: Timestamp::now(),
            t0: Instant::now(),
            sink,
            errors: AtomicU64::new(0),
            first_error_ns: AtomicU64::new(NO_ERROR),
            mismatches: Mutex::new(Vec::new()),
            stop_flag: AtomicBool::new(false),
            stop_reason: Mutex::new(None),
            failure: Mutex::new(None),
            notes: Mutex::new(Vec::new()),
            injector: Mutex::new(fault.map(FaultInjection::injector)),
            fault_configured: fault.is_some(),
            fault_cfg: fault,
            duration_reached: AtomicBool::new(false),
            plan_offset_ns: AtomicU64::new(0),
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.t0.elapsed()
    }

    pub(crate) fn errors(&self) -> u64 {
        self.errors.load(Ordering::SeqCst)
    }

    /// Records a verified mismatch: counts it, remembers the time of the first one, forwards it to
    /// the sink (capped) and applies the error stop conditions.
    pub(crate) fn report(&self, worker: u32, location: String, expected: String, actual: String, detail: String) {
        self.report_lazy(worker, || (location, expected, actual, detail));
    }

    /// Like [`RunCtx::report`] but only builds the text (`location`, `expected`, `actual`, `detail`)
    /// when the mismatch will actually be itemised, so a completely bad region stays cheap.
    pub(crate) fn report_lazy(&self, worker: u32, build: impl FnOnce() -> (String, String, String, String)) {
        let n = self.errors.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let ns = u64::try_from(self.t0.elapsed().as_nanos()).unwrap_or(u64::MAX - 1);
            let _ = self.first_error_ns.compare_exchange(NO_ERROR, ns, Ordering::SeqCst, Ordering::SeqCst);
        }
        if (n as usize) < MISMATCH_CAP {
            let (location, expected, actual, detail) = build();
            let m = TestMismatch { ts: Timestamp::now(), worker, location, expected, actual, detail };
            self.sink.mismatch(m.clone());
            self.mismatches.lock().push(m);
        }
        // Tell the runner the true running total, which keeps counting past the itemisation cap, so a
        // global `max_errors` takes effect at once instead of at the next progress update.
        self.sink.errors_total(n + 1);
        if self.spec.stop.errors_exceeded(n + 1) {
            self.request_stop("error stop condition reached");
        }
    }

    /// Asks every worker to stop; the first reason wins.
    pub(crate) fn request_stop(&self, reason: &str) {
        let mut r = self.stop_reason.lock();
        if r.is_none() {
            *r = Some(reason.to_owned());
        }
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    /// Starts the planned-duration clock now. Engines with a slow set-up phase (reference
    /// computation, allocation) call this when the real workload begins, so set-up does not eat
    /// the planned time. `stop.max_duration` and time-to-first-error keep counting from the start.
    pub(crate) fn start_planned_clock(&self) {
        let ns = u64::try_from(self.t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.plan_offset_ns.store(ns, Ordering::SeqCst);
    }

    /// `true` once the planned duration has elapsed (the workers were stopped because of it).
    pub(crate) fn duration_reached(&self) -> bool {
        self.duration_reached.load(Ordering::SeqCst)
    }

    /// Records that the test itself could not run correctly and stops everything.
    pub(crate) fn fail(&self, reason: impl Into<String>) {
        let mut f = self.failure.lock();
        if f.is_none() {
            *f = Some(reason.into());
        }
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    pub(crate) fn note(&self, s: impl Into<String>) {
        let s = s.into();
        self.sink.note(s.clone());
        self.notes.lock().push(s);
    }

    /// Adds a note only to the final result (not streamed).
    pub(crate) fn result_note(&self, s: impl Into<String>) {
        self.notes.lock().push(s.into());
    }

    /// `true` when workers must stop: cancelled, stop flag set, or a duration limit reached.
    /// Duration handling: `spec.duration_limit` is the planned length; reaching it stops the
    /// workers and sets [`RunCtx::duration_reached`], but it is only a *completion* for engines
    /// that are open-ended by design and have done verified work (they say so through the
    /// `natural_end` argument of [`RunCtx::finish`]). `stop.max_duration` is an early-stop condition.
    pub(crate) fn should_stop(&self, cancel: &CancelToken) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) || cancel.is_cancelled() {
            return true;
        }
        self.check_durations()
    }

    /// Like [`RunCtx::should_stop`] but ignores the planned duration (whose clock has not started
    /// yet): for set-up work such as computing reference results. User cancellation, error stop
    /// conditions and `stop.max_duration` still apply.
    pub(crate) fn should_stop_setup(&self, cancel: &CancelToken) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) || cancel.is_cancelled() {
            return true;
        }
        self.check_max_duration()
    }

    fn check_max_duration(&self) -> bool {
        if let Some(m) = self.spec.stop.max_duration
            && self.t0.elapsed() >= m
        {
            self.request_stop("max_duration stop condition reached");
            return true;
        }
        false
    }

    fn check_durations(&self) -> bool {
        if self.check_max_duration() {
            return true;
        }
        let el = self.t0.elapsed();
        if let Some(d) = self.spec.duration_limit
            && el.saturating_sub(Duration::from_nanos(self.plan_offset_ns.load(Ordering::Relaxed))) >= d
        {
            self.duration_reached.store(true, Ordering::SeqCst);
            self.request_stop(PLANNED_DURATION_REASON);
            return true;
        }
        false
    }

    /// Fault-injection hook: call once per verified operation.
    pub(crate) fn fault(&self) -> Option<FaultKind> {
        self.injector.lock().as_mut().and_then(FaultInjector::on_op)
    }

    /// The failure reason if the run has been marked failed.
    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.lock().clone()
    }

    /// The configured fault kind (whether or not it has fired yet).
    pub(crate) fn fault_kind(&self) -> Option<FaultKind> {
        self.fault_cfg.map(|f| f.kind)
    }

    pub(crate) fn fault_configured(&self) -> bool {
        self.fault_configured
    }

    pub(crate) fn progress(&self, phase: impl Into<String>, fraction: Option<f32>, metrics: Vec<(String, f64)>) {
        self.sink.progress(TestProgress {
            run: self.run.clone(),
            ts: Timestamp::now(),
            fraction: fraction.map(|f| if f.is_finite() { f.clamp(0.0, 1.0) } else { 0.0 }),
            phase: phase.into(),
            errors: self.errors(),
            metrics,
        });
    }

    /// Fraction of the planned duration elapsed, if a planned duration exists.
    pub(crate) fn duration_fraction(&self) -> Option<f32> {
        self.spec.duration_limit.map(|d| {
            let el =
                self.t0.elapsed().saturating_sub(Duration::from_nanos(self.plan_offset_ns.load(Ordering::Relaxed)));
            if d.is_zero() { 1.0 } else { (el.as_secs_f64() / d.as_secs_f64()).min(1.0) as f32 }
        })
    }

    /// Builds the final result. `natural_end` is the engine's own statement that it finished what
    /// it set out to do: the whole fixed workload, or, for an open-ended engine stopped by its
    /// planned duration, at least one complete verified unit of work. Being stopped (user,
    /// stop condition, planned duration before the work finished) is never a completion.
    pub(crate) fn finish(
        &self,
        cancel: &CancelToken,
        natural_end: bool,
        coverage: Option<Coverage>,
        scores: Vec<Score>,
    ) -> TestResult {
        let errors = self.errors();
        let failure = self.failure.lock().clone();
        let stop_reason = self.stop_reason.lock().clone();
        let completed = natural_end;
        let interrupted_reason = || {
            stop_reason.clone().unwrap_or_else(|| match cancel.reason() {
                Some(hypsicare_core::CancelReason::DeadlineExceeded) => "deadline exceeded".to_owned(),
                _ => "cancelled".to_owned(),
            })
        };
        let mut notes = self.notes.lock().clone();
        let verdict = if let Some(reason) = failure {
            Verdict::Failed { reason }
        } else if errors > 0 {
            if !completed {
                notes.push(format!("run ended early ({}) after verified errors", interrupted_reason()));
            }
            Verdict::VerifiedErrors { count: errors }
        } else if completed && self.injector.lock().as_ref().is_some_and(|i| !i.has_fired()) {
            Verdict::Failed {
                reason: "fault injection was requested but never fired (after_ops is beyond the operations this run \
                         performs), so the detection path was not exercised"
                    .to_owned(),
            }
        } else if completed {
            Verdict::CompletedNoErrors
        } else {
            Verdict::Interrupted { reason: interrupted_reason() }
        };
        if errors as usize > MISMATCH_CAP {
            notes.push(format!("{errors} mismatches in total; only the first {MISMATCH_CAP} are itemised"));
        }
        let first = self.first_error_ns.load(Ordering::SeqCst);
        let mut result =
            TestResult::with_verdict(self.run.clone(), self.spec.clone(), self.started, Timestamp::now(), verdict);
        result.time_to_first_error = (first != NO_ERROR).then(|| Duration::from_nanos(first));
        result.mismatches = self.mismatches.lock().clone();
        result.coverage = coverage;
        result.scores = scores;
        result.notes = notes;
        if self.fault_configured {
            FaultInjection::mark_result(&mut result);
        }
        result
    }

    /// A result for a test that could not start (`Unsupported`).
    pub(crate) fn unsupported(&self, reason: impl Into<String>) -> TestResult {
        let mut r = TestResult::with_verdict(
            self.run.clone(),
            self.spec.clone(),
            self.started,
            Timestamp::now(),
            Verdict::Unsupported { reason: reason.into() },
        );
        r.notes = self.notes.lock().clone();
        if self.fault_configured {
            FaultInjection::mark_result(&mut r);
        }
        r
    }

    /// A result for a test that failed to run correctly.
    pub(crate) fn failed(&self, reason: impl Into<String>) -> TestResult {
        let mut r = TestResult::with_verdict(
            self.run.clone(),
            self.spec.clone(),
            self.started,
            Timestamp::now(),
            Verdict::Failed { reason: reason.into() },
        );
        r.notes = self.notes.lock().clone();
        if self.fault_configured {
            FaultInjection::mark_result(&mut r);
        }
        r
    }
}

/// Builds an `Unsupported` result without a [`RunCtx`] (used for refused fault injection and bad parameters).
pub(crate) fn early_result(spec: &TestSpec, verdict: Verdict, notes: Vec<String>) -> TestResult {
    let now = Timestamp::now();
    let mut r = TestResult::with_verdict(TestRunId::generate(), spec.clone(), now, now, verdict);
    r.notes = notes;
    r
}

/// Runs `workers` closures on scoped threads, each wrapped in `catch_unwind`. While they run the
/// calling thread invokes `tick` every [`TICK`]. A panicking worker fails the run (message kept) and
/// stops its siblings; spawn failures do likewise. Returns when every worker has ended.
pub(crate) fn run_workers<W, T>(ctx: &RunCtx<'_>, workers: usize, work: W, mut tick: T)
where
    W: Fn(usize) + Sync,
    T: FnMut(),
{
    let done = AtomicUsize::new(0);
    let spawned = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for idx in 0..workers {
            let work = &work;
            let done = &done;
            let ctx_ref = ctx;
            let res = std::thread::Builder::new().name(format!("hyp-worker-{idx}")).spawn_scoped(scope, move || {
                let r = catch_unwind(AssertUnwindSafe(|| work(idx)));
                if let Err(p) = r {
                    ctx_ref.fail(format!("worker {idx} panicked: {}", panic_message(p.as_ref())));
                }
                done.fetch_add(1, Ordering::SeqCst);
            });
            match res {
                Ok(_) => {
                    spawned.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => {
                    ctx.fail(format!("could not spawn worker thread {idx}: {e}"));
                    break;
                }
            }
        }
        while done.load(Ordering::SeqCst) < spawned.load(Ordering::SeqCst) {
            tick();
            std::thread::sleep(TICK);
        }
    });
}

/// Allocates a `Vec<T>` of `len` copies of `fill` without aborting on allocation failure.
pub(crate) fn try_vec<T: Clone>(len: usize, fill: T) -> Result<Vec<T>, String> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|e| format!("could not allocate {len} elements: {e}"))?;
    v.resize(len, fill);
    Ok(v)
}

/// Number of CPUs the process may run on (affinity-aware), at least 1.
#[must_use]
pub fn allowed_cpu_count() -> usize {
    allowed_cpus().len().max(1)
}

/// CPU indices this process is allowed to run on (empty only if the affinity mask cannot be read).
#[must_use]
pub fn allowed_cpus() -> Vec<usize> {
    match rustix::thread::sched_getaffinity(None) {
        Ok(set) => (0..rustix::thread::CpuSet::MAX_CPU).filter(|&i| set.is_set(i)).collect(),
        Err(_) => std::thread::available_parallelism().map(|n| (0..n.get()).collect()).unwrap_or_default(),
    }
}

/// Pins the calling thread to one CPU.
///
/// # Errors
/// The OS error text when the mask cannot be applied (for example a restricted cpuset).
pub fn pin_current_thread(cpu: usize) -> Result<(), String> {
    let mut set = rustix::thread::CpuSet::new();
    if cpu >= rustix::thread::CpuSet::MAX_CPU {
        return Err(format!("cpu index {cpu} out of range"));
    }
    set.set(cpu);
    rustix::thread::sched_setaffinity(None, &set).map_err(|e| format!("sched_setaffinity({cpu}) failed: {e}"))
}

/// The CPU the calling thread last ran on, from `/proc/thread-self/stat` (`None` when unreadable).
#[must_use]
pub fn current_cpu() -> Option<usize> {
    let s = std::fs::read_to_string("/proc/thread-self/stat").ok()?;
    // The command name may contain spaces and parentheses; fields resume after the last ')'.
    let rest = &s[s.rfind(')')? + 1..];
    // After ')' field 3 (state) is index 0, so processor (field 39) is index 36.
    rest.split_whitespace().nth(36)?.parse().ok()
}

/// Number of worker threads for a spec and an explanatory note when a budget reduced the request.
///
/// `ResourceBudget::workers` is an upper bound: an explicit request (`requested`, the engine
/// parameter) can lower the count below it but never raise it. Without either, CPUs scaled by the
/// budget intensity (at least 1).
pub(crate) fn worker_plan(spec: &TestSpec, requested: Option<usize>, cpus: usize) -> (usize, Option<String>) {
    let cpus = cpus.max(1);
    let mut note = None;
    let n = match (requested, spec.budget.workers) {
        (Some(r), Some(b)) => {
            if r > b {
                let asked = counted(r, "worker", "workers");
                note = Some(format!("requested {asked} reduced to the resource budget of {b}"));
            }
            r.min(b)
        }
        (Some(n), None) | (None, Some(n)) => n,
        (None, None) => {
            let scaled = (cpus as f64 * f64::from(spec.budget.clamped_intensity())).ceil() as usize;
            scaled.max(1)
        }
    };
    (n.clamp(1, 1024), note)
}

/// Worker count of the CPU stress test. In per-core mode one worker is pinned to each of the first
/// `workers` allowed CPUs (default: all of them); the resource budget caps it like everywhere else.
pub(crate) fn stress_worker_plan(
    spec: &TestSpec,
    requested: Option<usize>,
    per_core: bool,
    cpus: usize,
) -> (usize, Option<String>) {
    if !per_core {
        return worker_plan(spec, requested, cpus);
    }
    let cpus = cpus.max(1);
    let base = requested.unwrap_or(cpus).clamp(1, cpus);
    match spec.budget.workers {
        Some(b) if base > b => {
            let cores = counted(b.max(1), "core", "cores");
            (b.max(1), Some(format!("per-core cycling limited to {cores} by the resource budget")))
        }
        _ => (base, None),
    }
}

/// Number of worker threads for a spec (see [`worker_plan`]).
pub(crate) fn worker_count(spec: &TestSpec, requested: Option<usize>, cpus: usize) -> usize {
    worker_plan(spec, requested, cpus).0
}

/// Reads one `Key:  <n> kB` line of `/proc/meminfo` (through `root`) as bytes.
pub(crate) fn meminfo_bytes(root: &hypsicare_core::SysRoot, key: &str) -> hypsicare_core::Reading<u64> {
    use hypsicare_core::{Reading, Unavailable};
    root.read_to_string("/proc/meminfo").and_then(|text| {
        let prefix = format!("{key}:");
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix(&prefix) {
                let digits = rest.trim().trim_end_matches("kB").trim();
                return match digits.parse::<u64>() {
                    Ok(kb) => Reading::new(kb.saturating_mul(1024)),
                    Err(_) => Reading::missing_with(Unavailable::Error, format!("unparsable {key} in /proc/meminfo")),
                };
            }
        }
        Reading::missing_with(Unavailable::Unsupported, format!("no {key} line in /proc/meminfo"))
    })
}

/// Formats a `u64` as `0x` + 16 hex digits.
pub(crate) fn hex64(v: u64) -> String {
    format!("0x{v:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{CollectingSink, TestKind};

    #[test]
    fn meminfo_parsing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("proc")).unwrap();
        std::fs::write(dir.path().join("proc/meminfo"), "MemTotal:  1000 kB\nMemAvailable:   abc kB\n").unwrap();
        let root = hypsicare_core::SysRoot::new(dir.path());
        assert_eq!(meminfo_bytes(&root, "MemTotal"), hypsicare_core::Reading::new(1000 * 1024));
        assert!(meminfo_bytes(&root, "MemAvailable").is_unavailable());
        assert!(meminfo_bytes(&root, "SwapFree").is_unavailable());
        assert!(meminfo_bytes(&hypsicare_core::SysRoot::new(dir.path().join("none")), "MemTotal").is_unavailable());
    }

    #[test]
    fn report_tracks_first_error_and_cap() {
        let spec = TestSpec::new(TestKind::Ram, "t");
        let sink = CollectingSink::new();
        let ctx = RunCtx::new(&spec, &sink, None);
        for i in 0..(MISMATCH_CAP + 5) {
            ctx.report(0, format!("loc{i}"), "e".into(), "a".into(), String::new());
        }
        let r = ctx.finish(&CancelToken::new(), true, None, vec![]);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: (MISMATCH_CAP + 5) as u64 });
        assert_eq!(r.mismatches.len(), MISMATCH_CAP);
        assert!(r.time_to_first_error.is_some());
        assert!(r.notes.iter().any(|n| n.contains("itemised")));
        assert_eq!(sink.mismatches().len(), MISMATCH_CAP);
        let totals = sink.errors_totals();
        assert_eq!(totals.len(), MISMATCH_CAP + 5, "one running total per error, including past the cap");
        assert_eq!(totals.last(), Some(&((MISMATCH_CAP + 5) as u64)));
    }

    #[test]
    fn verdict_mapping() {
        let spec = TestSpec::new(TestKind::Ram, "t");
        let ctx = RunCtx::new(&spec, &hypsicare_core::NullSink, None);
        let cancel = CancelToken::new();
        assert!(matches!(ctx.finish(&cancel, false, None, vec![]).verdict, Verdict::Interrupted { .. }));
        assert_eq!(ctx.finish(&cancel, true, None, vec![]).verdict, Verdict::CompletedNoErrors);
        ctx.fail("boom");
        assert_eq!(ctx.finish(&cancel, true, None, vec![]).verdict, Verdict::Failed { reason: "boom".into() });
    }

    #[test]
    fn worker_panic_is_captured() {
        let spec = TestSpec::new(TestKind::CpuStress, "t");
        let ctx = RunCtx::new(&spec, &hypsicare_core::NullSink, None);
        run_workers(
            &ctx,
            2,
            |i| {
                if i == 1 {
                    panic!("kaboom");
                }
            },
            || {},
        );
        let r = ctx.finish(&CancelToken::new(), true, None, vec![]);
        match r.verdict {
            Verdict::Failed { reason } => assert!(reason.contains("kaboom"), "{reason}"),
            v => panic!("unexpected {v:?}"),
        }
    }

    #[test]
    fn fault_gate_closed_and_open() {
        let params = serde_json::json!({"inject_fault": {"after_ops": 1, "kind": "BitFlip"}});
        assert!(FaultGate::harness(false).with_env(None).extract(&params).is_err());
        assert!(FaultGate::harness(true).with_env(None).extract(&params).unwrap().is_some());
        assert!(FaultGate::harness(false).with_env(Some("1")).extract(&params).unwrap().is_some());
        assert!(FaultGate::default().with_env(None).extract(&serde_json::json!({})).unwrap().is_none());
    }

    #[test]
    fn cpu_helpers() {
        assert!(allowed_cpu_count() >= 1);
        let _ = current_cpu();
        assert_eq!(panic_message(&"x"), "x");
        assert_eq!(panic_message(&String::from("y")), "y");
        assert!(try_vec::<u8>(16, 0).is_ok());
        assert!(try_vec::<u64>(usize::MAX / 8, 0).is_err());
    }

    #[test]
    fn worker_count_scales() {
        let mut spec = TestSpec::new(TestKind::CpuStress, "t");
        spec.budget = hypsicare_core::ResourceBudget::with_intensity(1.0);
        assert_eq!(worker_count(&spec, None, 8), 8);
        spec.budget.intensity = 0.5;
        assert_eq!(worker_count(&spec, None, 8), 4);
        spec.budget.workers = Some(2);
        assert_eq!(worker_count(&spec, None, 8), 2);
        // The budget is an upper bound: a larger explicit request is capped, a smaller one is honoured.
        assert_eq!(worker_count(&spec, Some(3), 8), 2);
        assert_eq!(worker_count(&spec, Some(1), 8), 1);
        assert!(worker_plan(&spec, Some(3), 8).1.is_some_and(|n| n.contains("budget")));
        assert!(worker_plan(&spec, Some(2), 8).1.is_none());
        spec.budget.workers = None;
        assert_eq!(worker_count(&spec, Some(3), 8), 3);
    }

    #[test]
    fn unknown_parameter_keys_are_rejected_but_inject_fault_passes() {
        #[derive(Debug, Default, serde::Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct P {
            size_bytes: u64,
        }
        let mut spec = TestSpec::new(TestKind::Ram, "t");
        spec.params = serde_json::json!({"size": 16});
        let e = parse_params::<P>(&spec).unwrap_err();
        assert!(e.contains("unknown field"), "{e}");
        spec.params = serde_json::json!({"size_bytes": 16, "inject_fault": {"after_ops": 1, "kind": "BitFlip"}});
        assert_eq!(parse_params::<P>(&spec).unwrap().size_bytes, 16);
    }

    #[test]
    fn planned_duration_is_not_a_completion() {
        let mut spec = TestSpec::new(TestKind::Ram, "t");
        spec.duration_limit = Some(Duration::ZERO);
        let ctx = RunCtx::new(&spec, &hypsicare_core::NullSink, None);
        let cancel = CancelToken::new();
        assert!(ctx.should_stop(&cancel));
        assert!(ctx.duration_reached());
        let r = ctx.finish(&cancel, false, None, vec![]);
        assert!(
            matches!(r.verdict, Verdict::Interrupted { ref reason } if reason == PLANNED_DURATION_REASON),
            "{:?}",
            r.verdict
        );
    }

    proptest::proptest! {
        #[test]
        fn meminfo_parser_never_panics_and_only_reads_well_formed_lines(text in "\\PC{0,200}") {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("proc")).unwrap();
            std::fs::write(dir.path().join("proc/meminfo"), &text).unwrap();
            let root = hypsicare_core::SysRoot::new(dir.path());
            if let hypsicare_core::Reading::Value(v) = meminfo_bytes(&root, "MemTotal") {
                proptest::prop_assert!(text.contains("MemTotal:"));
                proptest::prop_assert_eq!(v % 1024, 0);
            }
        }
    }
}
