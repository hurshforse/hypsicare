//! Diagnostic test types: specs, verdicts, results, sinks, the [`DiagnosticTest`] trait and
//! the fault-injection gate.
//!
//! The central honesty rule: a test ends in a [`Verdict`] that never claims more than it
//! measured. `CompletedNoErrors` means "ran to completion, no errors detected", never "hardware OK".

use crate::availability::Reading;
use crate::cancel::CancelToken;
use crate::finding::Finding;
use crate::time::Timestamp;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

/// Which kind of test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum TestKind {
    /// CPU benchmark.
    CpuBench,
    /// CPU stress with result verification.
    CpuStress,
    /// RAM pattern test.
    Ram,
    /// Hypsi Bench 3D benchmark.
    GpuMooseBench,
    /// GPU stress.
    GpuStress,
    /// GPU compute with known-answer verification.
    GpuCompute,
    /// VRAM pattern test.
    Vram,
    /// Read-only storage scan.
    StorageRead,
    /// Mixed storage I/O on a test file.
    StorageIo,
    /// Storage write test (only with explicit user approval).
    StorageWrite,
    /// Guided network test.
    NetGuided,
    /// Network throughput test.
    NetThroughput,
    /// OS responsiveness / latency probe.
    OsResponsiveness,
    /// Several tests at once.
    Combined,
    /// A kind written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(TestKind);

impl TestKind {
    /// Stable snake_case name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::CpuBench => "cpu_bench",
            Self::CpuStress => "cpu_stress",
            Self::Ram => "ram",
            Self::GpuMooseBench => "gpu_moose_bench",
            Self::GpuStress => "gpu_stress",
            Self::GpuCompute => "gpu_compute",
            Self::Vram => "vram",
            Self::StorageRead => "storage_read",
            Self::StorageIo => "storage_io",
            Self::StorageWrite => "storage_write",
            Self::NetGuided => "net_guided",
            Self::NetThroughput => "net_throughput",
            Self::OsResponsiveness => "os_responsiveness",
            Self::Combined => "combined",
            Self::Unknown => "unknown",
        }
    }
}

/// Identity of one test run (unique within a recording).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TestRunId(pub String);

impl TestRunId {
    /// A fresh random id of the form `run-<16 hex digits>`.
    #[must_use]
    pub fn generate() -> Self {
        Self(format!("run-{:016x}", crate::time::random_u64()))
    }

    /// The id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TestRunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// When a test must stop on its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopConditions {
    /// Stop at the first verified error.
    pub on_first_error: bool,
    /// Stop after this many errors.
    pub max_errors: Option<u64>,
    /// Stop (and report `Interrupted`) if a monitored temperature exceeds this.
    #[serde(with = "crate::availability::wire_float::opt_float64")]
    pub max_temp_c: Option<f64>,
    /// Hard wall-clock limit.
    pub max_duration: Option<Duration>,
}

impl StopConditions {
    /// No stop conditions beyond completion and user cancellation.
    #[must_use]
    pub fn none() -> Self {
        Self { on_first_error: false, max_errors: None, max_temp_c: None, max_duration: None }
    }

    /// `true` if `errors` so far means the test must stop.
    #[must_use]
    pub fn errors_exceeded(&self, errors: u64) -> bool {
        (self.on_first_error && errors >= 1) || self.max_errors.is_some_and(|m| errors >= m)
    }

    /// `true` if `temp_c` (a present reading) exceeds the limit.
    #[must_use]
    pub fn temp_exceeded(&self, temp_c: f64) -> bool {
        self.max_temp_c.is_some_and(|m| temp_c > m)
    }
}

/// Resource limits for a test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceBudget {
    /// Worker threads (`None` = engine decides).
    pub workers: Option<usize>,
    /// Memory the test may allocate.
    pub memory_bytes: Option<u64>,
    /// Disk space the test may use.
    pub disk_bytes: Option<u64>,
    /// 0.0..=1.0 load intensity.
    #[serde(with = "crate::availability::wire_float::float32")]
    pub intensity: f32,
}

impl ResourceBudget {
    /// Budget with explicit intensity (clamped to 0..=1; NaN becomes 0) and no other limits.
    #[must_use]
    pub fn with_intensity(intensity: f32) -> Self {
        Self { workers: None, memory_bytes: None, disk_bytes: None, intensity: clamp_intensity(intensity) }
    }

    /// The intensity clamped to `0.0..=1.0` (NaN becomes 0).
    #[must_use]
    pub fn clamped_intensity(&self) -> f32 {
        clamp_intensity(self.intensity)
    }
}

fn clamp_intensity(v: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }
}

/// A fully specified test request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestSpec {
    /// What kind of test.
    pub kind: TestKind,
    /// Human name (preset name or user label).
    pub name: String,
    /// Engine-specific parameters. May hold the `inject_fault` key (see [`FaultInjection`]).
    pub params: serde_json::Value,
    /// Planned duration.
    pub duration_limit: Option<Duration>,
    /// Stop conditions.
    pub stop: StopConditions,
    /// Resource budget.
    pub budget: ResourceBudget,
}

impl TestSpec {
    /// A spec with empty params, no limits and half intensity. Callers adjust fields as needed.
    #[must_use]
    pub fn new(kind: TestKind, name: impl Into<String>) -> Self {
        Self {
            kind,
            name: name.into(),
            params: serde_json::Value::Object(serde_json::Map::new()),
            duration_limit: None,
            stop: StopConditions::none(),
            budget: ResourceBudget::with_intensity(0.5),
        }
    }
}

/// How a test ended.
///
/// Forward compatibility: a verdict written by a newer build that this build does not know decodes as
/// [`Verdict::Unknown`] holding the raw value (and serializes back to exactly that value). It is never
/// a decode error, because that would drop the whole `TestFinished` record and an older reader would
/// then report a test that finished as "interrupted". A *known* verdict whose body is malformed is
/// still an error. This relies on a self-describing storage encoding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Verdict {
    /// Ran to completion; "no errors detected", never "hardware OK".
    CompletedNoErrors,
    /// A deterministic mismatch against a known answer happened `count` times.
    VerifiedErrors {
        /// Total number of mismatches (the stored mismatch list is capped).
        count: u64,
    },
    /// Ran to completion and found problems that are *not* deterministic known-answer mismatches:
    /// packet loss, latency outages, suspected-only findings. `count` is the number of distinct problems
    /// (see [`TestResult::findings`] for the structured detail). Never claims the hardware is faulty.
    ProblemsDetected {
        /// Number of problems found.
        count: u64,
    },
    /// Stopped early: user stop, stop condition, shutdown, or crash (recovered as `Interrupted`).
    Interrupted {
        /// Why.
        reason: String,
    },
    /// The test itself could not run correctly (worker panic, allocation failure).
    Failed {
        /// Why.
        reason: String,
    },
    /// Prerequisites missing.
    Unsupported {
        /// What is missing.
        reason: String,
    },
    /// A verdict this build does not know (written by a newer version). Says nothing about the
    /// hardware: neither conclusive nor "no errors detected".
    #[serde(skip)]
    Unknown {
        /// The value exactly as it was stored.
        raw: serde_json::Value,
    },
}

impl Serialize for Verdict {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown { raw } => raw.serialize(serializer),
            _ => Self::serialize(self, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Verdict {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let raw = serde_json::Value::deserialize(deserializer)?;
        if crate::compat::has_known_tag(&raw, &VERDICT_TAGS) {
            Self::deserialize(raw).map_err(D::Error::custom)
        } else {
            Ok(Self::Unknown { raw })
        }
    }
}

/// Variant names of [`Verdict`] this build can decode.
const VERDICT_TAGS: [&str; 6] =
    ["CompletedNoErrors", "VerifiedErrors", "ProblemsDetected", "Interrupted", "Failed", "Unsupported"];

impl Verdict {
    /// `true` only for [`Verdict::CompletedNoErrors`]. Note this means "no errors detected".
    #[must_use]
    pub fn no_errors_detected(&self) -> bool {
        matches!(self, Self::CompletedNoErrors)
    }

    /// `true` for [`Verdict::VerifiedErrors`].
    #[must_use]
    pub fn has_errors(&self) -> bool {
        matches!(self, Self::VerifiedErrors { .. })
    }

    /// `true` for [`Verdict::ProblemsDetected`].
    #[must_use]
    pub fn has_problems(&self) -> bool {
        matches!(self, Self::ProblemsDetected { .. })
    }

    /// `true` if the test ran to completion and found anything wrong: either deterministic errors
    /// ([`Verdict::VerifiedErrors`]) or non-deterministic problems ([`Verdict::ProblemsDetected`]).
    #[must_use]
    pub fn found_anything(&self) -> bool {
        matches!(self, Self::VerifiedErrors { .. } | Self::ProblemsDetected { .. })
    }

    /// `true` if the test produced an answer about the hardware (completed, found errors, or found
    /// problems), as opposed to being interrupted, failing, or unsupported.
    #[must_use]
    pub fn is_conclusive(&self) -> bool {
        matches!(self, Self::CompletedNoErrors | Self::VerifiedErrors { .. } | Self::ProblemsDetected { .. })
    }

    /// The headline wording for UI and reports, including the count where there is one, for example
    /// `"Problems detected — 3"` or `"Errors detected — 2"`. Never says "pass" or "OK".
    #[must_use]
    pub fn headline(&self) -> String {
        match self {
            Self::VerifiedErrors { count } => format!("Errors detected \u{2014} {count}"),
            Self::ProblemsDetected { count } => format!("Problems detected \u{2014} {count}"),
            Self::CompletedNoErrors => "Completed, no errors detected".to_string(),
            Self::Interrupted { .. } => "Interrupted".to_string(),
            Self::Failed { .. } => "Test failed to run".to_string(),
            Self::Unsupported { .. } => "Unsupported".to_string(),
            Self::Unknown { .. } => "Unknown outcome (written by a newer version)".to_string(),
        }
    }

    /// Short label for UI and reports. Deliberately never says "pass" or "OK".
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::CompletedNoErrors => "completed, no errors detected",
            Self::VerifiedErrors { .. } => "errors detected",
            Self::ProblemsDetected { .. } => "problems detected",
            Self::Interrupted { .. } => "interrupted",
            Self::Failed { .. } => "test failed to run",
            Self::Unsupported { .. } => "unsupported",
            Self::Unknown { .. } => "unknown outcome (written by a newer version)",
        }
    }
}

/// How much of the target a test actually covered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    /// Bytes the test was asked to cover.
    pub requested_bytes: u64,
    /// Bytes actually covered.
    pub covered_bytes: u64,
    /// Bytes that could not be tested (locked pages, bad ranges, ...), if known.
    pub inaccessible_bytes: Reading<u64>,
    /// Explanation.
    pub note: String,
}

impl Coverage {
    /// Fraction of the request that was covered, or `None` when nothing was requested.
    #[must_use]
    pub fn fraction(&self) -> Option<f64> {
        (self.requested_bytes > 0).then(|| self.covered_bytes as f64 / self.requested_bytes as f64)
    }
}

/// One verified mismatch against a known answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestMismatch {
    /// When it was detected.
    pub ts: Timestamp,
    /// Worker index.
    pub worker: u32,
    /// Where (address, offset, LBA, kernel name, ...).
    pub location: String,
    /// Expected value (formatted).
    pub expected: String,
    /// Actual value (formatted).
    pub actual: String,
    /// Extra detail.
    pub detail: String,
}

/// Periodic progress report from a running test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestProgress {
    /// Which run.
    pub run: TestRunId,
    /// When.
    pub ts: Timestamp,
    /// Completed fraction 0..=1 when known.
    #[serde(with = "crate::availability::wire_float::opt_float32")]
    pub fraction: Option<f32>,
    /// Current phase description.
    pub phase: String,
    /// Errors so far.
    pub errors: u64,
    /// Live metrics (name, value).
    #[serde(with = "crate::availability::wire_float::named_floats")]
    pub metrics: Vec<(String, f64)>,
}

/// A named benchmark score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Score {
    /// Score name.
    pub name: String,
    /// Value.
    #[serde(with = "crate::availability::wire_float::float64")]
    pub value: f64,
    /// Unit text.
    pub unit: String,
    /// Direction of goodness.
    pub higher_is_better: bool,
}

/// Final outcome of a test run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestResult {
    /// Which run.
    pub run: TestRunId,
    /// The spec it ran with.
    pub spec: TestSpec,
    /// Start time.
    pub started: Timestamp,
    /// End time.
    pub ended: Timestamp,
    /// Verdict.
    pub verdict: Verdict,
    /// Time from start to the first verified error.
    pub time_to_first_error: Option<Duration>,
    /// Captured mismatches (capped; the true total is in the verdict).
    pub mismatches: Vec<TestMismatch>,
    /// Coverage, where meaningful.
    pub coverage: Option<Coverage>,
    /// Benchmark scores.
    pub scores: Vec<Score>,
    /// Free-form notes (always includes [`FAULT_INJECTION_NOTE`] when injection was active).
    pub notes: Vec<String>,
    /// Structured findings the test produced (for example network problems behind a
    /// [`Verdict::ProblemsDetected`]). Absent in results written by older versions.
    #[serde(default)]
    pub findings: Vec<Finding>,
}

impl TestResult {
    /// A result with the given verdict and no mismatches, coverage, scores, notes or findings. `ended` is the
    /// time the test really ended; it is explicit so that recovery code (which reconstructs an
    /// `Interrupted` result long after a crash) cannot stamp the analysis time as a measurement. A live
    /// engine passes `Timestamp::now()`; recovery passes the last record time it actually saw.
    #[must_use]
    pub fn with_verdict(
        run: TestRunId,
        spec: TestSpec,
        started: Timestamp,
        ended: Timestamp,
        verdict: Verdict,
    ) -> Self {
        Self {
            run,
            spec,
            started,
            ended,
            verdict,
            time_to_first_error: None,
            mismatches: Vec::new(),
            coverage: None,
            scores: Vec::new(),
            notes: Vec::new(),
            findings: Vec::new(),
        }
    }

    /// Shorthand for an `Unsupported` result that started and ended now.
    #[must_use]
    pub fn unsupported(run: TestRunId, spec: TestSpec, reason: impl Into<String>) -> Self {
        let now = Timestamp::now();
        Self::with_verdict(run, spec, now, now, Verdict::Unsupported { reason: reason.into() })
    }
}

/// Receives live output from a running test. Implementations must be cheap and must not block
/// (the GUI forwards into a bounded queue).
pub trait TestSink: Send + Sync {
    /// A progress update.
    fn progress(&self, p: TestProgress);
    /// A verified mismatch.
    fn mismatch(&self, m: TestMismatch);
    /// A free-form note.
    fn note(&self, s: String);
    /// The total number of verified errors found so far by the whole run, when an engine with several
    /// workers (or a combined run) knows it. A runner uses this to enforce a global `max_errors` stop
    /// condition immediately. Defaults to ignoring the value.
    fn errors_total(&self, _n: u64) {}
}

/// A test engine. `run` must poll `cancel` at least every 100 ms and must release all
/// resources on return, including on cancellation.
pub trait DiagnosticTest: Send {
    /// The spec this test was built with.
    fn spec(&self) -> &TestSpec;
    /// Runs to completion or until cancelled, always returning a result.
    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult;
}

/// A sink that discards everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullSink;

impl TestSink for NullSink {
    fn progress(&self, _p: TestProgress) {}
    fn mismatch(&self, _m: TestMismatch) {}
    fn note(&self, _s: String) {}
    fn errors_total(&self, _n: u64) {}
}

/// A sink that stores everything, for tests and for post-processing.
#[derive(Debug, Default)]
pub struct CollectingSink {
    progress: Mutex<Vec<TestProgress>>,
    mismatches: Mutex<Vec<TestMismatch>>,
    notes: Mutex<Vec<String>>,
    errors_total: Mutex<Vec<u64>>,
}

impl CollectingSink {
    /// An empty sink.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Progress updates received so far.
    #[must_use]
    pub fn progress_events(&self) -> Vec<TestProgress> {
        self.progress.lock().clone()
    }

    /// Mismatches received so far.
    #[must_use]
    pub fn mismatches(&self) -> Vec<TestMismatch> {
        self.mismatches.lock().clone()
    }

    /// Notes received so far.
    #[must_use]
    pub fn notes(&self) -> Vec<String> {
        self.notes.lock().clone()
    }

    /// Every [`TestSink::errors_total`] value received so far, in order.
    #[must_use]
    pub fn errors_totals(&self) -> Vec<u64> {
        self.errors_total.lock().clone()
    }
}

impl TestSink for CollectingSink {
    fn progress(&self, p: TestProgress) {
        self.progress.lock().push(p);
    }
    fn mismatch(&self, m: TestMismatch) {
        self.mismatches.lock().push(m);
    }
    fn note(&self, s: String) {
        self.notes.lock().push(s);
    }
    fn errors_total(&self, n: u64) {
        self.errors_total.lock().push(n);
    }
}

// ---------------------------------------------------------------------------------------
// Fault injection
// ---------------------------------------------------------------------------------------

/// Environment variable that allows fault injection outside the test harness.
pub const FAULT_INJECTION_ENV: &str = "HYPSICARE_ALLOW_FAULT_INJECTION";
/// Key inside `TestSpec::params` that carries a [`FaultInjection`].
pub const FAULT_INJECTION_PARAM: &str = "inject_fault";
/// Note every result produced with injection active must carry.
pub const FAULT_INJECTION_NOTE: &str = "FAULT INJECTION ACTIVE";

/// Start of the note of a benchmark or stress run whose view the user moved while frames were being timed.
/// Such a run drew a different picture, so its frame rates and frame times are not comparable with other runs.
pub const VIEW_MOVED_NOTE: &str = "VIEW MOVED DURING THE RUN";

/// `true` when a result's notes say the view was moved during the run (see [`VIEW_MOVED_NOTE`]).
#[must_use]
pub fn view_was_moved(notes: &[String]) -> bool {
    notes.iter().any(|n| n.starts_with(VIEW_MOVED_NOTE))
}

/// Start of the note that records which revision of the Hypsi Bench scene a result was drawn with; the number
/// follows (see `hypsicare_gpu::moose::scene::SCENE_REVISION`). Results made before it was recorded have no
/// such note. Older versions of the program read it as one more note.
pub const SCENE_REVISION_NOTE: &str = "Hypsi scene revision: ";

/// The scene revision a result's notes record; `None` when they record none.
#[must_use]
pub fn scene_revision(notes: &[String]) -> Option<u32> {
    notes.iter().find_map(|n| n.strip_prefix(SCENE_REVISION_NOTE)?.parse().ok())
}

/// Part of every note that says a run's GPU temperature limit was not, or not always, enforced because the
/// sensor gave no readings.
pub const GPU_LIMIT_NOT_ENFORCED: &str = "GPU temperature limit was NOT enforced";

/// `true` for a note that says some temperature limit was not enforced, in any of the engines' wordings
/// ([`GPU_LIMIT_NOT_ENFORCED`], "is NOT being enforced", "is not enforced").
#[must_use]
pub fn says_limit_not_enforced(note: &str) -> bool {
    let n = note.to_ascii_lowercase();
    n.contains("limit") && ["not enforced", "not being enforced"].iter().any(|w| n.contains(w))
}

/// What kind of fault to simulate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FaultKind {
    /// Flip one bit in data the engine is about to verify.
    BitFlip,
    /// Make one computation return a wrong result.
    WrongResult,
    /// Make one read return fewer bytes than requested.
    ShortRead,
    /// Make one write complete short.
    ShortWrite,
}

/// Self-verification fault: after `after_ops` operations, inject one fault of `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FaultInjection {
    /// Number of operations to let through before injecting.
    pub after_ops: u64,
    /// What to inject.
    pub kind: FaultKind,
}

/// Why fault injection was refused or malformed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FaultInjectionError {
    /// The gate is closed: neither the env var nor the harness flag is set.
    #[error("fault injection requested but not allowed: set {FAULT_INJECTION_ENV}=1 or run under the test harness")]
    NotAllowed,
    /// The `inject_fault` parameter could not be decoded.
    #[error("invalid inject_fault parameter: {0}")]
    Invalid(String),
}

impl FaultInjection {
    /// The pure gating rule: allowed iff the harness flag is set or the env value is exactly `"1"`.
    #[must_use]
    pub fn gate_allows(env_value: Option<&str>, harness_flag: bool) -> bool {
        harness_flag || env_value == Some("1")
    }

    /// Applies the gate using the real process environment.
    #[must_use]
    pub fn allowed(harness_flag: bool) -> bool {
        Self::gate_allows(std::env::var(FAULT_INJECTION_ENV).ok().as_deref(), harness_flag)
    }

    /// Extracts the optional `inject_fault` parameter from a spec's params, applying the gate with
    /// an explicit environment value (testable form of [`FaultInjection::from_params`]).
    ///
    /// # Errors
    /// [`FaultInjectionError::NotAllowed`] if the parameter is present but the gate is closed;
    /// [`FaultInjectionError::Invalid`] if it is present but malformed.
    pub fn from_params_with_env(
        params: &serde_json::Value,
        env_value: Option<&str>,
        harness_flag: bool,
    ) -> Result<Option<Self>, FaultInjectionError> {
        let Some(raw) = params.get(FAULT_INJECTION_PARAM) else {
            return Ok(None);
        };
        if raw.is_null() {
            return Ok(None);
        }
        if !Self::gate_allows(env_value, harness_flag) {
            return Err(FaultInjectionError::NotAllowed);
        }
        serde_json::from_value(raw.clone()).map(Some).map_err(|e| FaultInjectionError::Invalid(e.to_string()))
    }

    /// Extracts the optional `inject_fault` parameter, reading the real environment.
    ///
    /// # Errors
    /// See [`FaultInjection::from_params_with_env`].
    pub fn from_params(params: &serde_json::Value, harness_flag: bool) -> Result<Option<Self>, FaultInjectionError> {
        Self::from_params_with_env(params, std::env::var(FAULT_INJECTION_ENV).ok().as_deref(), harness_flag)
    }

    /// Adds [`FAULT_INJECTION_NOTE`] to a result (idempotent). Engines must call this for every
    /// result produced while injection was configured.
    pub fn mark_result(result: &mut TestResult) {
        if !result.notes.iter().any(|n| n == FAULT_INJECTION_NOTE) {
            result.notes.push(FAULT_INJECTION_NOTE.to_string());
        }
    }

    /// Starts tracking operations for this fault.
    #[must_use]
    pub fn injector(self) -> FaultInjector {
        FaultInjector { cfg: self, ops: 0, fired: false }
    }
}

/// Counts operations and fires the configured fault exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultInjector {
    cfg: FaultInjection,
    ops: u64,
    fired: bool,
}

impl FaultInjector {
    /// Call once per operation. Returns `Some(kind)` on the single operation (zero-based index
    /// `after_ops`) that must be corrupted, `None` otherwise.
    pub fn on_op(&mut self) -> Option<FaultKind> {
        let idx = self.ops;
        self.ops = self.ops.saturating_add(1);
        if !self.fired && idx >= self.cfg.after_ops {
            self.fired = true;
            Some(self.cfg.kind)
        } else {
            None
        }
    }

    /// `true` once the fault has been injected.
    #[must_use]
    pub fn has_fired(&self) -> bool {
        self.fired
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_scene_revision_and_the_unguarded_limit_are_read_from_notes() {
        let notes = |n: &str| vec!["Adapter: x".to_string(), n.to_string()];
        assert_eq!(super::scene_revision(&notes("Hypsi scene revision: 3")), Some(3));
        for n in ["Scene: 1920x1080", "Hypsi scene revision: next"] {
            assert_eq!(super::scene_revision(&notes(n)), None, "{n}");
        }
        for n in [
            "The 90 \u{b0}C GPU temperature limit was NOT enforced: no sensor.",
            "temperature probe returned no usable value: the temperature limit is NOT being enforced",
            "could not start the temperature monitor (x); the limit is not enforced",
        ] {
            assert!(super::says_limit_not_enforced(n), "{n}");
        }
        assert!(!super::says_limit_not_enforced("The stress run ended at its time limit of 60 s."));
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn verdict_semantics_never_say_ok() {
        assert!(Verdict::CompletedNoErrors.no_errors_detected());
        assert!(!Verdict::Interrupted { reason: "x".into() }.no_errors_detected());
        assert!(Verdict::VerifiedErrors { count: 3 }.has_errors());
        assert!(Verdict::VerifiedErrors { count: 3 }.is_conclusive());
        assert!(!Verdict::Failed { reason: "x".into() }.is_conclusive());
        for v in [
            Verdict::CompletedNoErrors,
            Verdict::VerifiedErrors { count: 1 },
            Verdict::ProblemsDetected { count: 1 },
            Verdict::Interrupted { reason: String::new() },
            Verdict::Failed { reason: String::new() },
            Verdict::Unsupported { reason: String::new() },
        ] {
            let l = v.label().to_lowercase();
            assert!(!l.contains("pass") && l != "ok" && !l.contains("healthy"), "{l}");
        }
    }

    #[test]
    fn problems_detected_is_conclusive_but_not_errors() {
        let v = Verdict::ProblemsDetected { count: 3 };
        assert!(v.is_conclusive() && v.has_problems() && v.found_anything());
        assert!(!v.has_errors() && !v.no_errors_detected());
        assert_eq!(v.headline(), "Problems detected \u{2014} 3");
        assert_eq!(Verdict::VerifiedErrors { count: 2 }.headline(), "Errors detected \u{2014} 2");
        assert_eq!(serde_json::to_string(&v).unwrap(), r#"{"ProblemsDetected":{"count":3}}"#);
        assert!(!Verdict::CompletedNoErrors.found_anything());
        for v in [
            Verdict::CompletedNoErrors,
            Verdict::Interrupted { reason: "r".into() },
            Verdict::Failed { reason: "r".into() },
            Verdict::Unsupported { reason: "r".into() },
        ] {
            let h = v.headline().to_lowercase();
            assert!(!h.contains("pass") && h != "ok" && !h.contains("healthy"), "{h}");
        }
    }

    #[test]
    fn findings_default_empty_for_old_results() {
        let mut r = TestResult::unsupported(TestRunId("r".into()), TestSpec::new(TestKind::NetGuided, "n"), "x");
        let mut v = serde_json::to_value(&r).unwrap();
        v.as_object_mut().unwrap().remove("findings");
        let back: TestResult = serde_json::from_value(v).unwrap();
        assert!(back.findings.is_empty());
        r.findings.push(Finding {
            id: "net.loss".into(),
            title: "Packet loss".into(),
            confidence: crate::finding::Confidence::Verified,
            severity: crate::event::Severity::Warning,
            summary: "s".into(),
            evidence: vec![],
            missing: vec![],
            next_tests: vec![],
            novelty: crate::finding::Novelty::New,
        });
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<TestResult>(&j).unwrap(), r);
    }

    #[test]
    fn errors_total_default_is_noop_and_collecting_sink_records() {
        struct Plain;
        impl TestSink for Plain {
            fn progress(&self, _p: TestProgress) {}
            fn mismatch(&self, _m: TestMismatch) {}
            fn note(&self, _s: String) {}
        }
        Plain.errors_total(5);
        let s = CollectingSink::new();
        s.errors_total(2);
        s.errors_total(3);
        assert_eq!(s.errors_totals(), vec![2, 3]);
    }

    #[test]
    fn stop_conditions() {
        let mut s = StopConditions::none();
        assert!(!s.errors_exceeded(1_000));
        s.on_first_error = true;
        assert!(!s.errors_exceeded(0) && s.errors_exceeded(1));
        let s = StopConditions { max_errors: Some(3), ..StopConditions::none() };
        assert!(!s.errors_exceeded(2) && s.errors_exceeded(3));
        let s = StopConditions { max_temp_c: Some(90.0), ..StopConditions::none() };
        assert!(!s.temp_exceeded(90.0) && s.temp_exceeded(90.1));
    }

    #[test]
    fn intensity_clamps() {
        assert_eq!(ResourceBudget::with_intensity(3.0).intensity, 1.0);
        assert_eq!(ResourceBudget::with_intensity(-1.0).intensity, 0.0);
        assert_eq!(ResourceBudget::with_intensity(f32::NAN).intensity, 0.0);
        let b = ResourceBudget { intensity: 9.0, ..ResourceBudget::with_intensity(0.2) };
        assert_eq!(b.clamped_intensity(), 1.0);
    }

    #[test]
    fn coverage_fraction() {
        let c = Coverage {
            requested_bytes: 0,
            covered_bytes: 0,
            inaccessible_bytes: Reading::not_sampled(),
            note: String::new(),
        };
        assert_eq!(c.fraction(), None);
        let c = Coverage { requested_bytes: 100, covered_bytes: 25, ..c };
        assert_eq!(c.fraction(), Some(0.25));
    }

    #[test]
    fn run_ids_are_unique_and_serde_round_trips() {
        let a = TestRunId::generate();
        let b = TestRunId::generate();
        assert_ne!(a, b);
        let spec = TestSpec::new(TestKind::Ram, "quick");
        let mut r = TestResult::with_verdict(
            a,
            spec,
            Timestamp::new(1, 2),
            Timestamp::new(3, 4),
            Verdict::VerifiedErrors { count: 2 },
        );
        r.coverage = Some(Coverage {
            requested_bytes: 10,
            covered_bytes: 9,
            inaccessible_bytes: Reading::missing(crate::availability::Unavailable::Unsupported),
            note: "n".into(),
        });
        r.scores.push(Score { name: "s".into(), value: 1.5, unit: "MB/s".into(), higher_is_better: true });
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<TestResult>(&j).unwrap(), r);
    }

    #[test]
    fn non_finite_scores_and_limits_round_trip() {
        let spec = {
            let mut s = TestSpec::new(TestKind::CpuBench, "b");
            s.stop.max_temp_c = Some(f64::INFINITY);
            s.budget.intensity = f32::NAN;
            s
        };
        let mut r = TestResult::with_verdict(
            TestRunId("r".into()),
            spec,
            Timestamp::new(1, 2),
            Timestamp::new(3, 4),
            Verdict::CompletedNoErrors,
        );
        r.scores.push(Score { name: "div0".into(), value: f64::INFINITY, unit: "x".into(), higher_is_better: true });
        r.scores.push(Score { name: "ok".into(), value: 2.5, unit: "x".into(), higher_is_better: true });
        let j = serde_json::to_string(&r).unwrap();
        let back: TestResult = serde_json::from_str(&j).unwrap_or_else(|e| panic!("{e}: {j}"));
        assert_eq!(back.scores[0].value, f64::INFINITY);
        assert_eq!(back.scores[1].value, 2.5);
        assert_eq!(back.spec.stop.max_temp_c, Some(f64::INFINITY));
        assert!(back.spec.budget.intensity.is_nan());
        // Finite values stay plain JSON numbers.
        assert!(j.contains("\"value\":2.5"));
    }

    #[test]
    fn unknown_verdict_round_trips_and_is_not_conclusive() {
        let v: Verdict = serde_json::from_str(r#"{"Inconclusive":{"reason":"x"}}"#).unwrap();
        assert!(matches!(v, Verdict::Unknown { .. }));
        assert!(!v.is_conclusive() && !v.has_errors() && !v.no_errors_detected());
        assert_eq!(serde_json::to_string(&v).unwrap(), r#"{"Inconclusive":{"reason":"x"}}"#);
        assert_eq!(serde_json::from_str::<Verdict>("\"CompletedNoErrors\"").unwrap(), Verdict::CompletedNoErrors);
        assert!(serde_json::from_str::<Verdict>(r#"{"Failed":{"reason":1}}"#).is_err());
        for known in [
            Verdict::CompletedNoErrors,
            Verdict::VerifiedErrors { count: 1 },
            Verdict::ProblemsDetected { count: 4 },
            Verdict::Interrupted { reason: "i".into() },
            Verdict::Failed { reason: "f".into() },
            Verdict::Unsupported { reason: "u".into() },
        ] {
            let j = serde_json::to_string(&known).unwrap();
            assert_eq!(serde_json::from_str::<Verdict>(&j).unwrap(), known);
        }
    }

    #[test]
    fn fault_gate_rule() {
        assert!(!FaultInjection::gate_allows(None, false));
        assert!(!FaultInjection::gate_allows(Some("0"), false));
        assert!(!FaultInjection::gate_allows(Some("true"), false));
        assert!(FaultInjection::gate_allows(Some("1"), false));
        assert!(FaultInjection::gate_allows(None, true));
    }

    #[test]
    fn fault_params_gated_and_parsed() {
        let p = json!({"inject_fault": {"after_ops": 5, "kind": "BitFlip"}});
        assert_eq!(FaultInjection::from_params_with_env(&p, None, false), Err(FaultInjectionError::NotAllowed));
        assert_eq!(
            FaultInjection::from_params_with_env(&p, Some("1"), false),
            Ok(Some(FaultInjection { after_ops: 5, kind: FaultKind::BitFlip }))
        );
        assert_eq!(
            FaultInjection::from_params_with_env(&p, None, true),
            Ok(Some(FaultInjection { after_ops: 5, kind: FaultKind::BitFlip }))
        );
        assert_eq!(FaultInjection::from_params_with_env(&json!({}), None, false), Ok(None));
        assert_eq!(FaultInjection::from_params_with_env(&json!({"inject_fault": null}), None, false), Ok(None));
        let bad = json!({"inject_fault": {"kind": "Nope"}});
        assert!(matches!(FaultInjection::from_params_with_env(&bad, None, true), Err(FaultInjectionError::Invalid(_))));
        // A refused request is refused even when malformed.
        assert_eq!(FaultInjection::from_params_with_env(&bad, None, false), Err(FaultInjectionError::NotAllowed));
    }

    #[test]
    fn injector_fires_once_at_the_right_op() {
        let mut inj = FaultInjection { after_ops: 2, kind: FaultKind::WrongResult }.injector();
        assert_eq!(inj.on_op(), None);
        assert_eq!(inj.on_op(), None);
        assert!(!inj.has_fired());
        assert_eq!(inj.on_op(), Some(FaultKind::WrongResult));
        assert!(inj.has_fired());
        assert_eq!(inj.on_op(), None);
        let mut immediate = FaultInjection { after_ops: 0, kind: FaultKind::BitFlip }.injector();
        assert_eq!(immediate.on_op(), Some(FaultKind::BitFlip));
    }

    #[test]
    fn mark_result_is_idempotent() {
        let mut r = TestResult::unsupported(TestRunId::generate(), TestSpec::new(TestKind::Ram, "x"), "n/a");
        FaultInjection::mark_result(&mut r);
        FaultInjection::mark_result(&mut r);
        assert_eq!(r.notes.iter().filter(|n| *n == FAULT_INJECTION_NOTE).count(), 1);
    }

    #[test]
    fn collecting_sink_stores() {
        let s = CollectingSink::new();
        s.note("a".into());
        s.progress(TestProgress {
            run: TestRunId("r".into()),
            ts: Timestamp::new(0, 0),
            fraction: Some(0.5),
            phase: "p".into(),
            errors: 0,
            metrics: vec![],
        });
        s.mismatch(TestMismatch {
            ts: Timestamp::new(0, 0),
            worker: 1,
            location: "l".into(),
            expected: "e".into(),
            actual: "a".into(),
            detail: String::new(),
        });
        assert_eq!((s.notes().len(), s.progress_events().len(), s.mismatches().len()), (1, 1, 1));
        NullSink.note("ignored".into());
    }
}
