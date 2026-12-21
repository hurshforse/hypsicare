//! The network tests on the shared test runner.
//!
//! The guided and the throughput test run as prebuilt [`DiagnosticTest`]s on the same runner as every other
//! test ([`crate::services::testctl::TestsClient::start_prebuilt`]). So the top-bar chip lists them,
//! *Stop all* and Ctrl+. reach them, the runner forwards `TestStarted` before the probing begins, and a
//! result that arrives while another view is shown is still adopted (toast, Results, badge, recorder) by the
//! services pump. The panel only keeps a [`NetRunHandle`] to find its own run again and to take the full
//! report the lanes are drawn from.

use crate::services::Services;
use hypsicare_core::{
    CancelToken, DiagnosticTest, Finding, Missing, TestResult, TestRunId, TestSink, TestSpec, Timestamp, Unavailable,
    Verdict,
};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The key in a run's spec parameters that carries the panel's token.
pub(super) const TOKEN_KEY: &str = "panel_token";

/// How long a started run may stay invisible (not pending, not running, not finished) before it counts as
/// one that never started.
const START_GRACE: Duration = Duration::from_secs(2);

/// What the test thread leaves for the panel: the full outcome or why there is none.
type Slot<T> = Arc<Mutex<Option<Result<T, Missing>>>>;

/// The work of a network test: runs against the runner's sink and cancel token.
pub(super) type Work<T> = Box<dyn FnOnce(&CancelToken, &dyn TestSink) -> Result<T, Missing> + Send>;

/// Forwards every report to two sinks: the runner's (live view, recorder) and the panel's own progress.
pub(super) struct Tee<'a>(pub(super) &'a dyn TestSink, pub(super) &'a dyn TestSink);

impl TestSink for Tee<'_> {
    fn progress(&self, p: hypsicare_core::TestProgress) {
        self.0.progress(p.clone());
        self.1.progress(p);
    }
    fn mismatch(&self, m: hypsicare_core::TestMismatch) {
        self.0.mismatch(m.clone());
        self.1.mismatch(m);
    }
    fn note(&self, s: String) {
        self.0.note(s.clone());
        self.1.note(s);
    }
    fn errors_total(&self, n: u64) {
        self.0.errors_total(n);
        self.1.errors_total(n);
    }
}

/// A network test as a runner test.
struct NetRun<T> {
    spec: TestSpec,
    work: Option<Work<T>>,
    slot: Slot<T>,
    result_of: fn(&T) -> &TestResult,
}

impl<T: Send> DiagnosticTest for NetRun<T> {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let started = Timestamp::now();
        let Some(work) = self.work.take() else {
            return TestResult::with_verdict(
                TestRunId::generate(),
                self.spec.clone(),
                started,
                Timestamp::now(),
                Verdict::Failed { reason: "the test was already run".into() },
            );
        };
        let outcome = work(cancel, sink);
        let mut result = match &outcome {
            Ok(o) => (self.result_of)(o).clone(),
            Err(e) => {
                let verdict = if cancel.is_cancelled() {
                    Verdict::Interrupted { reason: e.detail.clone() }
                } else if e.kind == Unavailable::Unsupported {
                    Verdict::Unsupported { reason: e.detail.clone() }
                } else {
                    Verdict::Failed { reason: e.to_string() }
                };
                TestResult::with_verdict(TestRunId::generate(), self.spec.clone(), started, Timestamp::now(), verdict)
            }
        };
        // the spec the run was started with (it carries the panel's token and the configuration)
        result.spec = self.spec.clone();
        *self.slot.lock() = Some(outcome);
        result
    }
}

/// Points every evidence link that names a test run at `run`.
///
/// The network engines write their own run id into the evidence of their findings; the runner then gives the
/// run another id, so the links would name a run that does not exist.
pub(super) fn rebind_evidence(findings: &mut [Finding], run: &TestRunId) {
    for f in findings {
        for ev in &mut f.evidence {
            if ev.test.is_some() {
                ev.test = Some(run.clone());
            }
        }
    }
}

enum Phase {
    /// Nothing was started (or the last run was taken).
    Idle,
    /// Started; waiting for the runner to finish it.
    Active { token: String, since: Instant, run: Option<TestRunId>, stop: bool },
}

/// A panel's handle on its run on the shared runner.
pub(super) struct NetRunHandle<T> {
    phase: Phase,
    slot: Slot<T>,
    value: Option<T>,
    error: Option<Missing>,
}

impl<T> Default for NetRunHandle<T> {
    fn default() -> Self {
        Self { phase: Phase::Idle, slot: Arc::default(), value: None, error: None }
    }
}

/// The token a spec carries, if any.
fn token_of(spec: &TestSpec) -> Option<&str> {
    spec.params.get(TOKEN_KEY).and_then(serde_json::Value::as_str)
}

impl<T: Send + 'static> NetRunHandle<T> {
    /// Starts `work` as the runner test `spec`. The spec's parameters become `config` plus a token.
    pub(super) fn start(
        &mut self,
        services: &mut Services,
        mut spec: TestSpec,
        config: serde_json::Value,
        work: Work<T>,
        result_of: fn(&T) -> &TestResult,
    ) {
        let token = TestRunId::generate().0;
        let mut params = match config {
            serde_json::Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        params.insert(TOKEN_KEY.into(), serde_json::Value::String(token.clone()));
        spec.params = serde_json::Value::Object(params);
        self.slot = Arc::default();
        self.value = None;
        self.error = None;
        let test = NetRun { spec, work: Some(work), slot: Arc::clone(&self.slot), result_of };
        self.phase = Phase::Active { token, since: Instant::now(), run: None, stop: false };
        services.tests.start_prebuilt(&services.slow_jobs, Box::new(test));
    }
}

impl<T> NetRunHandle<T> {
    /// `true` from the start until the result was taken in.
    pub(super) fn is_active(&self) -> bool {
        matches!(self.phase, Phase::Active { .. })
    }

    /// Asks the runner to stop the run (now, or as soon as it shows up in the runner's list).
    pub(super) fn stop(&mut self, services: &mut Services) {
        if let Phase::Active { run, stop, .. } = &mut self.phase {
            *stop = true;
            if let Some(r) = run.clone() {
                services.tests.stop(&r);
            }
        }
    }

    /// Why the last run produced no report.
    pub(super) fn error(&self) -> Option<&Missing> {
        self.error.as_ref()
    }

    /// Takes the report of a run that just ended (once).
    pub(super) fn take_value(&mut self) -> Option<T> {
        self.value.take()
    }

    /// Follows the run; call every frame. Returns `true` on the call in which the run ended, with either a
    /// value ([`NetRunHandle::take_value`]) or an error. The finished runner result is handed to `adopt`
    /// together with the value, so the panel shows exactly the record Results holds.
    pub(super) fn poll(&mut self, services: &mut Services, mut adopt: impl FnMut(&mut T, &TestResult)) -> bool {
        let Phase::Active { token, since, run, stop, .. } = &mut self.phase else { return false };
        if run.is_none()
            && let Some(r) = services.tests.running().iter().find(|r| token_of(&r.spec) == Some(token.as_str()))
        {
            *run = Some(r.run.clone());
        }
        if *stop && let Some(r) = run.clone() {
            services.tests.stop(&r);
            *stop = false;
        }
        let finished = services.tests.finished().find(|r| token_of(&r.spec) == Some(token.as_str())).cloned();
        let Some(result) = finished else {
            let gone = run.is_none()
                && !services.tests.starting()
                && since.elapsed() > START_GRACE
                && self.slot.lock().is_none();
            if gone {
                self.error = Some(Missing::error("the test could not start (see the notification)"));
                self.phase = Phase::Idle;
                return true;
            }
            return false;
        };
        self.phase = Phase::Idle;
        match self.slot.lock().take() {
            Some(Ok(mut v)) => {
                adopt(&mut v, &result);
                self.value = Some(v);
            }
            Some(Err(e)) => self.error = Some(e),
            None => self.error = Some(Missing::error("the test ended without a report")),
        }
        true
    }
}
