//! The data seam of the Network view: what it needs from the machine, behind one small trait.
//!
//! The UI thread never calls these methods; the view runs them as background jobs. Two implementations
//! exist: [`super::live::LiveNet`] (the real `hypsicare-net` crate) and [`super::demo::DemoNet`] (synthetic,
//! deterministic, used for `--demo` and in the tests).

use hypsicare_core::{CancelToken, Missing, TestMismatch, TestProgress, TestResult, TestSink, Verdict};
use hypsicare_net::http::Url;
use hypsicare_net::{GuidedConfig, GuidedReport, NetworkSnapshot, ThroughputConfig, ThroughputReport};
use parking_lot::Mutex;
use std::sync::Arc;

/// A finished guided test: the verdict record and the full report the lanes are drawn from.
#[derive(Debug, Clone)]
pub(crate) struct GuidedOutcome {
    /// The test record (verdict, scores, notes, findings).
    pub result: TestResult,
    /// Per-lane measurements, stages and findings.
    pub report: GuidedReport,
}

/// A finished throughput test.
#[derive(Debug, Clone)]
pub(crate) struct ThroughputOutcome {
    /// The test record.
    pub result: TestResult,
    /// Per-direction measurements and the responsiveness figure.
    pub report: ThroughputReport,
}

/// A request that could not produce a report: the record explains why (`Unsupported`, `Failed`, ...).
fn no_report(result: &TestResult, what: &str) -> Missing {
    match &result.verdict {
        Verdict::Unsupported { reason } => Missing::unsupported(reason.clone()),
        Verdict::Failed { reason } => Missing::error(reason.clone()),
        other => Missing::error(format!("the {what} produced no report ({other:?})")),
    }
}

impl GuidedOutcome {
    /// Pairs a result with its report, or explains why there is no report.
    pub(crate) fn new(result: TestResult, report: Option<GuidedReport>) -> Result<Self, Missing> {
        match report {
            Some(report) => Ok(Self { result, report }),
            None => Err(no_report(&result, "guided test")),
        }
    }
}

impl ThroughputOutcome {
    /// Pairs a result with its report, or explains why there is no report.
    pub(crate) fn new(result: TestResult, report: Option<ThroughputReport>) -> Result<Self, Missing> {
        match report {
            Some(report) => Ok(Self { result, report }),
            None => Err(no_report(&result, "throughput test")),
        }
    }
}

/// What a running test last reported.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ProgressState {
    /// Completed fraction, when the test knows it.
    pub fraction: Option<f32>,
    /// Current phase text.
    pub phase: String,
    /// Errors counted so far.
    pub errors: u64,
}

/// A [`TestSink`] the UI can poll: the job writes, the view reads every frame.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    state: Mutex<ProgressState>,
}

impl Progress {
    /// The latest progress.
    pub(crate) fn get(&self) -> ProgressState {
        self.state.lock().clone()
    }

    /// Forgets the previous run.
    pub(crate) fn reset(&self) {
        *self.state.lock() = ProgressState::default();
    }
}

impl TestSink for Progress {
    fn progress(&self, p: TestProgress) {
        *self.state.lock() = ProgressState { fraction: p.fraction, phase: p.phase, errors: p.errors };
    }
    fn mismatch(&self, _m: TestMismatch) {}
    fn note(&self, _s: String) {}
}

/// Everything the Network view asks of the machine.
pub(crate) trait NetProvider: Send + Sync {
    /// `"live"` or `"demo"`.
    fn label(&self) -> &'static str;

    /// Reads interfaces, Wi-Fi, routes, DNS configuration and local sockets. Sends no packet.
    fn snapshot(&self) -> Result<NetworkSnapshot, Missing>;

    /// The configuration the guided test starts from (the view sets destination and duration on it).
    fn guided_base(&self) -> GuidedConfig {
        GuidedConfig::default()
    }

    /// The configuration the throughput test starts from (the view sets the endpoints on it).
    fn throughput_base(&self) -> ThroughputConfig {
        ThroughputConfig::default()
    }

    /// Runs the guided test to the end or until `cancel` fires.
    fn run_guided(
        &self,
        cfg: GuidedConfig,
        cancel: &CancelToken,
        sink: &dyn TestSink,
    ) -> Result<GuidedOutcome, Missing>;

    /// Runs the throughput test to the end or until `cancel` fires.
    fn run_throughput(
        &self,
        cfg: ThroughputConfig,
        cancel: &CancelToken,
        sink: &dyn TestSink,
    ) -> Result<ThroughputOutcome, Missing>;

    /// What the provider was asked to do so far (the demo records it for the tests; the live provider keeps
    /// no log).
    fn calls(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The verdict of checking a user-typed URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UrlCheck {
    /// The field is empty: nothing will be contacted.
    Empty,
    /// A usable URL (trimmed).
    Valid(String),
    /// Not usable, with the reason in the words of the backend's parser.
    Invalid(String),
}

/// Checks `input` with the backend's own parser so the view never accepts what the test would refuse.
pub(crate) fn check_url(input: &str) -> UrlCheck {
    let s = input.trim();
    if s.is_empty() {
        return UrlCheck::Empty;
    }
    match Url::parse(s) {
        Ok(_) => UrlCheck::Valid(s.to_string()),
        Err(e) => UrlCheck::Invalid(e.to_string()),
    }
}

/// `host:port` of a validated URL for confirmations and lane titles.
pub(crate) fn url_authority(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => {
            let default = if u.tls { 443 } else { 80 };
            let host = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
            if u.port == default { host } else { format!("{host}:{}", u.port) }
        }
        Err(_) => "invalid address".to_string(),
    }
}

/// What the panels of the view share: the provider and the latest snapshot (if one arrived).
pub(crate) struct Env<'a> {
    /// Where tests run.
    pub provider: &'a Arc<dyn NetProvider>,
    /// The latest interface, route and DNS snapshot.
    pub snapshot: Option<&'a NetworkSnapshot>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::Timestamp;

    #[test]
    fn urls_are_checked_with_the_backends_parser() {
        assert_eq!(check_url("   "), UrlCheck::Empty);
        assert_eq!(check_url(" https://example.test/a "), UrlCheck::Valid("https://example.test/a".into()));
        assert!(matches!(check_url("ftp://x"), UrlCheck::Invalid(_)));
        assert!(matches!(check_url("https://user:pw@host/"), UrlCheck::Invalid(_)));
        assert!(matches!(check_url("http://exa mple/"), UrlCheck::Invalid(_)));
        assert!(matches!(check_url(&format!("http://{}", "a".repeat(5000))), UrlCheck::Invalid(_)));
        assert!(matches!(check_url("http://\u{202e}evil/"), UrlCheck::Invalid(_)));
    }

    #[test]
    fn the_authority_hides_default_ports_and_brackets_ipv6() {
        assert_eq!(url_authority("https://example.test/x"), "example.test");
        assert_eq!(url_authority("http://example.test:8080/x"), "example.test:8080");
        assert_eq!(url_authority("http://[::1]:9000/"), "[::1]:9000");
        assert_eq!(url_authority("nonsense"), "invalid address");
    }

    #[test]
    fn progress_is_replaced_by_each_update_and_can_be_reset() {
        let p = Progress::default();
        p.progress(TestProgress {
            run: hypsicare_core::TestRunId("r".into()),
            ts: Timestamp::new(0, 0),
            fraction: Some(0.5),
            phase: "probing".into(),
            errors: 1,
            metrics: Vec::new(),
        });
        assert_eq!(p.get(), ProgressState { fraction: Some(0.5), phase: "probing".into(), errors: 1 });
        p.reset();
        assert_eq!(p.get(), ProgressState::default());
    }
}
