//! The guided network test ([`TestKind::NetGuided`]).
//!
//! Three things are probed **concurrently** for the configured duration:
//!
//! 1. the **local gateway** (default route next hop, or an explicit override),
//! 2. **DNS**: direct UDP queries to every configured resolver (stub-aware, see [`crate::dnsconf`]), timing each
//!    answer and flagging NXDOMAIN hijacking,
//! 3. an optional **external destination** (a URL the user chose): the connection stages
//!    (DNS, TCP, TLS, first byte) once, then continuous reachability probes to the resolved address.
//!
//! A fourth watcher polls the routing table and the gateway's MAC for changes. [`crate::conclude`] turns the
//! measurements into [`Finding`]s that localise the problem (local link, DNS, upstream, destination).
//! Nothing is contacted that the user did not select or that is not already part of their own configuration
//! (their gateway and their configured resolvers); no packet contents are ever captured.

use crate::conclude::conclude;
use crate::dns::{DnsOutcome, DnsQueryResult, RecordType, query_udp};
use crate::dnsconf::{DnsConfig, read_dns_config};
use crate::http::{Method, Url};
use crate::probe::{
    ProbeMethod, ProbeMethodUsed, Prober, SeriesConfig, make_prober, make_prober_scoped, run_probe_series,
};
use crate::routes::{RouteChange, RouteTable, RouteWatcher};
use crate::stages::{StageOptions, StageReport, run_stages};
use crate::stats::{LatencySummary, Outage, ProbeSample, find_outages, summarize};
use crate::tls::TrustConfig;
use crate::util::clamp_f64;
use hypsicare_core::{
    CancelToken, CommandRunner, Finding, Missing, Reading, Score, SysRoot, TestKind, TestProgress, TestResult,
    TestRunId, TestSink, TestSpec, Timestamp, Unavailable, Verdict,
};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// User-facing configuration, stored in `TestSpec::params` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuidedConfig {
    /// External destination URL (`http://` or `https://`); `None` runs gateway and DNS checks only.
    pub destination: Option<String>,
    /// Probing duration in seconds (clamped to 2..=300).
    pub duration_secs: f64,
    /// Gap between reachability probes in milliseconds (clamped to 50..=5000).
    pub probe_interval_ms: u64,
    /// Per-probe timeout in milliseconds (clamped to 100..=5000).
    pub probe_timeout_ms: u64,
    /// Probe method preference.
    pub probe_method: ProbeMethod,
    /// Gateway override; default is the default route's next hop.
    pub gateway: Option<IpAddr>,
    /// Interface of the gateway override (only needed for an IPv6 link-local override that is not the default
    /// route's next hop, which cannot be probed without knowing its interface).
    pub gateway_iface: Option<String>,
    /// TCP port used when probing the gateway by TCP connect (a refusal still counts as an answer).
    pub gateway_tcp_port: u16,
    /// Resolver override (address and port); default is the machine's configuration.
    pub dns_servers: Vec<SocketAddr>,
    /// Name to resolve repeatedly; default is the destination host, else unique `.invalid` names.
    pub dns_query_name: Option<String>,
    /// Gap between DNS queries per resolver in milliseconds (clamped to 200..=10000).
    pub dns_interval_ms: u64,
    /// Route-table poll interval in milliseconds (clamped to 100..=5000).
    pub route_poll_ms: u64,
    /// Consecutive lost probes that make an outage.
    pub outage_min_probes: u64,
    /// Certificate trust settings for HTTPS destinations.
    pub trust: TrustConfig,
}

impl Default for GuidedConfig {
    fn default() -> Self {
        Self {
            destination: None,
            duration_secs: 20.0,
            probe_interval_ms: 250,
            probe_timeout_ms: 1000,
            probe_method: ProbeMethod::Auto,
            gateway: None,
            gateway_iface: None,
            gateway_tcp_port: 80,
            dns_servers: Vec::new(),
            dns_query_name: None,
            dns_interval_ms: 1000,
            route_poll_ms: 500,
            outage_min_probes: 3,
            trust: TrustConfig::default(),
        }
    }
}

/// Samples kept per series in the report (the summary always covers every probe).
const MAX_KEPT_SAMPLES: usize = 1500;

/// Result of probing one address.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeRun {
    /// The probed address.
    pub address: IpAddr,
    /// The method used.
    pub method: ProbeMethodUsed,
    /// Why this method (includes fallback reasons).
    pub method_note: String,
    /// Latency, loss and jitter over every probe sent.
    pub summary: LatencySummary,
    /// Outage intervals (milliseconds since test start).
    pub outages: Vec<Outage>,
    /// The raw series (thinned to at most 1500 entries, keeping outage boundaries, when longer; see `samples_thinned`).
    pub samples: Vec<ProbeSample>,
    /// `true` when `samples` is a thinned copy.
    pub samples_thinned: bool,
    /// Probes answered only by a TCP reset.
    pub refused: u64,
    /// Probes that failed with a local unreachable error.
    pub unreachable: u64,
    /// Distinct local errors (at most five).
    pub local_errors: Vec<String>,
}

/// Per-resolver DNS results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolverReport {
    /// Resolver.
    pub server: SocketAddr,
    /// `true` if this is a loopback address (a local stub/cache: measures the cache, not the network).
    pub is_local_stub: bool,
    /// Query count.
    pub queries: u64,
    /// Queries with a DNS-level answer (including NXDOMAIN/NODATA).
    pub answered: u64,
    /// Timeouts.
    pub timeouts: u64,
    /// SERVFAIL/REFUSED/malformed/I-O failures.
    pub failures: u64,
    /// Latency and loss over the queries (a failed query counts as lost).
    pub summary: LatencySummary,
    /// Outage intervals (consecutive failed queries).
    pub outages: Vec<Outage>,
    /// Name used for measurement.
    pub query_name: String,
    /// `true` when this resolver is reached through the default gateway (not loopback, and no connected route
    /// covers its address). A healthy answer from such a resolver proves traffic crosses the gateway.
    #[serde(default)]
    pub via_gateway: bool,
    /// The reserved-name check: `Some(true)` means the resolver invented an answer for a `.invalid` name.
    pub nxdomain_hijack: Reading<bool>,
}

/// Everything the guided test measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuidedReport {
    /// Test run id.
    pub run: TestRunId,
    /// Start (wall clock, boot clock).
    pub started: Timestamp,
    /// End.
    pub ended: Timestamp,
    /// Planned duration in seconds.
    pub planned_secs: f64,
    /// `true` if cancelled before the planned end.
    pub cancelled: bool,
    /// The gateway used and its probe results (or why there is none).
    pub gateway: Reading<ProbeRun>,
    /// Gateway interface (when known).
    pub gateway_iface: Option<String>,
    /// Resolvers probed.
    pub resolvers: Vec<ResolverReport>,
    /// Why DNS could not be probed, when it could not.
    pub dns_unavailable: Option<Missing>,
    /// DNS configuration observations (stub detection etc.).
    pub dns_notes: Vec<String>,
    /// Connection stages for the destination.
    pub stages: Reading<StageReport>,
    /// Reachability probes to the destination's address.
    pub destination: Reading<ProbeRun>,
    /// Route/gateway-MAC changes seen during the test.
    pub route_changes: Vec<RouteChange>,
    /// Conclusions with evidence.
    pub findings: Vec<Finding>,
}

impl GuidedReport {
    /// The report as JSON without the raw sample series (compact enough for a log line; the structured
    /// conclusions are also in `TestResult::findings`).
    #[must_use]
    pub fn compact_json(&self) -> String {
        let mut c = self.clone();
        for r in c.gateway.as_mut_value().into_iter().chain(c.destination.as_mut_value()) {
            r.samples.clear();
        }
        serde_json::to_string(&c).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
    }
}

trait ReadingExt<T> {
    fn as_mut_value(&mut self) -> Option<&mut T>;
}

impl<T> ReadingExt<T> for Reading<T> {
    fn as_mut_value(&mut self) -> Option<&mut T> {
        match self {
            Reading::Value(v) => Some(v),
            Reading::Unavailable(_) => None,
        }
    }
}

/// Shared live counters for progress reporting.
#[derive(Debug, Default)]
struct Live {
    gw_sent: AtomicU64,
    gw_recv: AtomicU64,
    dst_sent: AtomicU64,
    dst_recv: AtomicU64,
    dns_sent: AtomicU64,
    dns_ok: AtomicU64,
}

/// Thins a series to at most [`MAX_KEPT_SAMPLES`] entries, by priority: (1) the first and last sample and both
/// edges of every outage-like run (three or more consecutive lost probes), so outage boundaries survive even late
/// in a long run; (2) isolated losses; (3) evenly spaced samples for the remaining budget. A tier that does not fit
/// is spread evenly over the run instead of being cut off at its start.
fn thin(samples: &[ProbeSample]) -> (Vec<ProbeSample>, bool) {
    let n = samples.len();
    if n <= MAX_KEPT_SAMPLES {
        return (samples.to_vec(), false);
    }
    let lost = |i: usize| samples[i].rtt_ms.is_none();
    let mut edges: Vec<usize> = vec![0, n - 1];
    let mut isolated: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < n {
        if !lost(i) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && lost(i) {
            i += 1;
        }
        let end = i - 1;
        if end - start + 1 >= 3 {
            edges.extend([start.saturating_sub(1), start, end, (end + 1).min(n - 1)]);
        } else {
            isolated.extend(start..=end);
        }
    }
    edges.sort_unstable();
    edges.dedup();
    let mut keep = vec![false; n];
    fn mark(keep: &mut [bool], tier: &[usize], budget: usize) {
        if tier.len() <= budget {
            for &i in tier {
                keep[i] = true;
            }
        } else {
            for k in 0..budget {
                keep[tier[k * tier.len() / budget]] = true;
            }
        }
    }
    mark(&mut keep, &edges, MAX_KEPT_SAMPLES * 2 / 3);
    let used = keep.iter().filter(|k| **k).count();
    mark(&mut keep, &isolated, (MAX_KEPT_SAMPLES - used) / 2);
    let used = keep.iter().filter(|k| **k).count();
    let fill = MAX_KEPT_SAMPLES - used;
    for k in 0..fill {
        keep[k * n / fill] = true;
    }
    let kept: Vec<ProbeSample> = samples.iter().zip(&keep).filter(|(_, k)| **k).map(|(s, _)| *s).collect();
    debug_assert!(kept.len() <= MAX_KEPT_SAMPLES);
    (kept, true)
}

fn make_run(
    addr: IpAddr,
    method: ProbeMethodUsed,
    note: String,
    out: crate::probe::SeriesOutcome,
    min_outage: u64,
) -> ProbeRun {
    let (samples, samples_thinned) = thin(&out.samples);
    ProbeRun {
        address: addr,
        method,
        method_note: note,
        summary: summarize(&out.samples),
        outages: find_outages(&out.samples, min_outage),
        samples,
        samples_thinned,
        refused: out.refused,
        unreachable: out.unreachable,
        local_errors: out.errors,
    }
}

/// Factory that supplies a prober for `(role, address)`; used to inject scripted backends in tests or custom
/// transports in applications. Return `None` to use the built-in ICMP/TCP choice.
pub type ProberFactory = Arc<dyn Fn(ProbeRole, IpAddr) -> Option<Box<dyn Prober>> + Send + Sync>;

/// Which target a prober is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProbeRole {
    /// The local gateway.
    Gateway,
    /// The external destination.
    Destination,
}

/// The guided test.
pub struct NetGuidedTest {
    spec: TestSpec,
    config: GuidedConfig,
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    factory: Option<ProberFactory>,
    last: Option<GuidedReport>,
}

impl std::fmt::Debug for NetGuidedTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetGuidedTest").field("config", &self.config).field("has_report", &self.last.is_some()).finish()
    }
}

impl NetGuidedTest {
    /// Builds the test with the real `/proc`, `/sys`, `/etc` and the real command runner.
    #[must_use]
    pub fn new(config: GuidedConfig) -> Self {
        Self::with_environment(config, SysRoot::real(), Arc::new(hypsicare_core::RealCommandRunner::new()))
    }

    /// Builds the test against a fixture root and a (scripted) command runner.
    #[must_use]
    pub fn with_environment(config: GuidedConfig, root: SysRoot, runner: Arc<dyn CommandRunner>) -> Self {
        let mut spec = TestSpec::new(TestKind::NetGuided, "Guided network test");
        spec.params = serde_json::to_value(&config).unwrap_or(serde_json::Value::Null);
        spec.duration_limit = Some(Duration::from_secs_f64(clamp_f64(config.duration_secs, 2.0, 300.0) + 30.0));
        spec.budget.workers = Some(1);
        Self { spec, config, root, runner, factory: None, last: None }
    }

    /// Builds the test from a `TestSpec` whose `params` hold a [`GuidedConfig`]. Unparsable params yield an error
    /// string (the caller should report the test as `Unsupported`/`Failed`, never run with silent defaults).
    ///
    /// # Errors
    /// The JSON error text.
    pub fn from_spec(spec: &TestSpec) -> Result<Self, String> {
        let cfg: GuidedConfig = if spec.params.is_null()
            || spec.params.as_object().is_some_and(serde_json::Map::is_empty)
        {
            GuidedConfig::default()
        } else {
            serde_json::from_value(spec.params.clone()).map_err(|e| format!("invalid guided-test parameters: {e}"))?
        };
        let mut t = Self::new(cfg);
        t.spec = spec.clone();
        Ok(t)
    }

    /// Replaces the probe backend (tests, custom transports).
    #[must_use]
    pub fn with_prober_factory(mut self, f: ProberFactory) -> Self {
        self.factory = Some(f);
        self
    }

    /// The full report of the last run, with findings.
    #[must_use]
    pub fn last_report(&self) -> Option<&GuidedReport> {
        self.last.as_ref()
    }

    /// Runs the test and returns the full report (the [`hypsicare_core::DiagnosticTest`] impl wraps this).
    pub fn run_report(&self, run: &TestRunId, cancel: &CancelToken, sink: &dyn TestSink) -> GuidedReport {
        run_guided(&self.config, &self.root, &*self.runner, self.factory.as_ref(), run, cancel, sink)
    }
}

fn progress(sink: &dyn TestSink, run: &TestRunId, fraction: f32, phase: &str, live: &Live, errors: u64) {
    let g = |a: &AtomicU64| a.load(Ordering::Relaxed) as f64;
    sink.progress(TestProgress {
        run: run.clone(),
        ts: Timestamp::now(),
        fraction: Some(fraction.clamp(0.0, 1.0)),
        phase: phase.to_string(),
        errors,
        metrics: vec![
            ("gateway.sent".into(), g(&live.gw_sent)),
            ("gateway.answered".into(), g(&live.gw_recv)),
            ("destination.sent".into(), g(&live.dst_sent)),
            ("destination.answered".into(), g(&live.dst_recv)),
            ("dns.queries".into(), g(&live.dns_sent)),
            ("dns.answered".into(), g(&live.dns_ok)),
        ],
    });
}

#[allow(clippy::too_many_lines)]
fn run_guided(
    cfg: &GuidedConfig,
    root: &SysRoot,
    runner: &dyn CommandRunner,
    factory: Option<&ProberFactory>,
    run: &TestRunId,
    cancel: &CancelToken,
    sink: &dyn TestSink,
) -> GuidedReport {
    let started = Timestamp::now();
    let duration = Duration::from_secs_f64(clamp_f64(cfg.duration_secs, 2.0, 300.0));
    let interval = Duration::from_millis(cfg.probe_interval_ms.clamp(50, 5000));
    let timeout = Duration::from_millis(cfg.probe_timeout_ms.clamp(100, 5000));
    let series = SeriesConfig { interval, timeout, duration };
    let min_outage = cfg.outage_min_probes.max(1);
    let live = Live::default();

    // --- environment discovery (read-only) -----------------------------------------------------------------
    let table = RouteTable::read(root);
    let gw = table.gateway_target(root, cfg.gateway, cfg.gateway_iface.as_deref());
    let dns_cfg: DnsConfig = read_dns_config(root, Some(runner));
    let mut dns_notes = Vec::new();
    let resolvers: Vec<SocketAddr> = if cfg.dns_servers.is_empty() {
        let t = dns_cfg.probe_socket_addrs(root, 53);
        dns_notes.extend(t.skipped);
        t.addrs
    } else {
        dns_notes.push("resolvers supplied explicitly".to_string());
        cfg.dns_servers.clone()
    };
    if cfg.dns_servers.is_empty() && dns_cfg.manager == crate::dnsconf::ResolverManager::SystemdResolvedStub {
        match dns_cfg.upstream.value() {
            Some(up) if !up.is_empty() => {
                let servers = crate::util::counted(up.len() as u64, "upstream server", "upstream servers");
                dns_notes.push(format!("systemd-resolved stub in use; probing its {servers} directly"));
            }
            _ => dns_notes.push(
                "systemd-resolved stub in use and upstream servers unknown: queries measure the local cache, not the network"
                    .to_string(),
            ),
        }
    }
    let dns_unavailable = if resolvers.is_empty() {
        Some(
            dns_cfg
                .resolv_conf
                .missing_reason()
                .cloned()
                .unwrap_or_else(|| Missing::not_present("no DNS servers configured")),
        )
    } else {
        None
    };
    let dest_url: Result<Option<Url>, String> = match cfg.destination.as_deref() {
        None => Ok(None),
        Some(s) => Url::parse(s).map(Some).map_err(|e| e.to_string()),
    };
    let dns_name: Option<String> = cfg.dns_query_name.clone().or_else(|| {
        dest_url.as_ref().ok().and_then(|u| u.as_ref()).filter(|u| u.ip_literal().is_none()).map(|u| u.host.clone())
    });

    let t0 = Instant::now();
    let watcher_root = root.clone();

    let mut gateway_run: Reading<ProbeRun> = Reading::Unavailable(Missing::not_present("no default route"));
    let mut resolver_reports: Vec<ResolverReport> = Vec::new();
    let mut stage_report: Reading<StageReport> = Reading::Unavailable(Missing::not_present("no destination selected"));
    let mut dest_run: Reading<ProbeRun> = Reading::Unavailable(Missing::not_present("no destination selected"));
    let mut route_changes: Vec<RouteChange> = Vec::new();
    let mut cancelled_flag = false;
    let mut thread_panic: Option<String> = None;

    std::thread::scope(|scope| {
        // Gateway prober.
        let gw_handle = scope.spawn(|| -> (Reading<ProbeRun>, bool) {
            let (addr, scope_id) = match &gw {
                Reading::Value(v) => (v.address, v.scope_id),
                Reading::Unavailable(m) => return (Reading::Unavailable(m.clone()), false),
            };
            let choice = match factory.and_then(|f| f(ProbeRole::Gateway, addr)) {
                Some(p) => Ok((p, "caller-supplied probe backend".to_string())),
                None => make_prober_scoped(root, addr, scope_id, cfg.probe_method, cfg.gateway_tcp_port)
                    .map(|c| (c.prober, c.note)),
            };
            let (mut prober, note) = match choice {
                Ok(c) => c,
                Err(m) => return (Reading::Unavailable(m), false),
            };
            let method = prober.method();
            let out = run_probe_series(&mut *prober, series, t0, cancel, &mut |s| {
                live.gw_sent.fetch_add(1, Ordering::Relaxed);
                if s.rtt_ms.is_some() {
                    live.gw_recv.fetch_add(1, Ordering::Relaxed);
                }
            });
            let cancelled = out.cancelled;
            (Reading::Value(make_run(addr, method, note, out, min_outage)), cancelled)
        });

        // DNS prober: one thread per resolver keeps a slow resolver from delaying the others.
        let table = &table;
        let dns_handles: Vec<_> = resolvers
            .iter()
            .map(|&server| {
                let name = dns_name.clone();
                let live = &live;
                scope.spawn(move || {
                    probe_resolver(
                        server,
                        table.reaches_via_gateway(server.ip()),
                        name.as_deref(),
                        cfg,
                        duration,
                        t0,
                        cancel,
                        live,
                    )
                })
            })
            .collect();

        // Destination: stages first, then probes to the resolved address.
        let dst_handle = scope.spawn(|| -> (Reading<StageReport>, Reading<ProbeRun>) {
            let url = match &dest_url {
                Ok(Some(u)) => u.clone(),
                Ok(None) => {
                    return (
                        Reading::missing_with(Unavailable::NotPresent, "no destination selected"),
                        Reading::missing_with(Unavailable::NotPresent, "no destination selected"),
                    );
                }
                Err(e) => {
                    let m = Missing::with_detail(Unavailable::Error, format!("destination URL rejected: {e}"));
                    return (Reading::Unavailable(m.clone()), Reading::Unavailable(m));
                }
            };
            let opts =
                StageOptions { resolvers: resolvers.clone(), trust: cfg.trust.clone(), ..StageOptions::default() };
            let rep = run_stages(&url, Method::Head, &opts, cancel);
            let addr = rep.addresses.first().copied();
            let Some(addr) = addr else {
                let m = Missing::with_detail(
                    Unavailable::NotSampled,
                    "destination name did not resolve, so no address could be probed",
                );
                return (Reading::Value(rep), Reading::Unavailable(m));
            };
            if cancel.is_cancelled() {
                return (
                    Reading::Value(rep),
                    Reading::missing_with(Unavailable::NotSampled, "cancelled before probing"),
                );
            }
            let choice = match factory.and_then(|f| f(ProbeRole::Destination, addr)) {
                Some(p) => Ok((p, "caller-supplied probe backend".to_string())),
                None => make_prober(root, addr, cfg.probe_method, url.port).map(|c| (c.prober, c.note)),
            };
            let (mut prober, note) = match choice {
                Ok(c) => c,
                Err(m) => return (Reading::Value(rep), Reading::Unavailable(m)),
            };
            let method = prober.method();
            let remaining = duration.saturating_sub(t0.elapsed());
            let out =
                run_probe_series(&mut *prober, SeriesConfig { duration: remaining, ..series }, t0, cancel, &mut |s| {
                    live.dst_sent.fetch_add(1, Ordering::Relaxed);
                    if s.rtt_ms.is_some() {
                        live.dst_recv.fetch_add(1, Ordering::Relaxed);
                    }
                });
            (Reading::Value(rep), Reading::Value(make_run(addr, method, note, out, min_outage)))
        });

        // Route watcher.
        let route_handle = scope.spawn(|| -> Vec<RouteChange> {
            let mut w = RouteWatcher::new(&watcher_root);
            let poll = Duration::from_millis(cfg.route_poll_ms.clamp(100, 5000));
            let mut all = Vec::new();
            let end = Instant::now() + duration;
            while Instant::now() < end {
                if cancel.sleep(poll.min(end.saturating_duration_since(Instant::now()))) {
                    break;
                }
                all.extend(w.poll());
            }
            all
        });

        // Progress loop on this thread.
        while t0.elapsed() < duration && !cancel.is_cancelled() {
            progress(sink, run, (t0.elapsed().as_secs_f64() / duration.as_secs_f64()) as f32, "probing", &live, 0);
            if cancel.sleep(Duration::from_millis(200)) {
                break;
            }
        }

        match gw_handle.join() {
            Ok((g, c)) => {
                gateway_run = g;
                cancelled_flag |= c;
            }
            Err(_) => thread_panic = Some("gateway probe thread panicked".to_string()),
        }
        for h in dns_handles {
            match h.join() {
                Ok(r) => resolver_reports.push(r),
                Err(_) => thread_panic = Some("DNS probe thread panicked".to_string()),
            }
        }
        match dst_handle.join() {
            Ok((s, d)) => {
                stage_report = s;
                dest_run = d;
            }
            Err(_) => thread_panic = Some("destination probe thread panicked".to_string()),
        }
        match route_handle.join() {
            Ok(c) => route_changes = c,
            Err(_) => thread_panic = Some("route watcher thread panicked".to_string()),
        }
    });
    cancelled_flag |= cancel.is_cancelled();
    if let Some(p) = thread_panic {
        sink.note(p);
    }
    resolver_reports.sort_by_key(|r| r.server);
    let gateway_iface = gw.value().and_then(|g| g.iface.clone());
    let mut report = GuidedReport {
        run: run.clone(),
        started,
        ended: Timestamp::now(),
        planned_secs: duration.as_secs_f64(),
        cancelled: cancelled_flag,
        gateway: gateway_run,
        gateway_iface,
        resolvers: resolver_reports,
        dns_unavailable,
        dns_notes,
        stages: stage_report,
        destination: dest_run,
        route_changes,
        findings: Vec::new(),
    };
    report.findings = conclude(&report);
    // Detected faults are problems, not deterministic known-answer mismatches, so they are not counted as
    // verified errors in the live progress (a runner could otherwise stop on them as if memory were bad).
    progress(sink, run, 1.0, "done", &live, 0);
    report
}

#[allow(clippy::too_many_arguments)]
fn probe_resolver(
    server: SocketAddr,
    via_gateway: bool,
    name: Option<&str>,
    cfg: &GuidedConfig,
    duration: Duration,
    t0: Instant,
    cancel: &CancelToken,
    live: &Live,
) -> ResolverReport {
    let per_query = Duration::from_millis(cfg.probe_timeout_ms.clamp(100, 5000));
    let gap = Duration::from_millis(cfg.dns_interval_ms.clamp(200, 10_000));
    let (mut answered, mut timeouts, mut failures) = (0_u64, 0_u64, 0_u64);
    let mut samples: Vec<ProbeSample> = Vec::new();
    let nx_name = format!("hypsicare-nx-{:08x}.invalid", crate::dns::random_u32());
    let nx_check = if cancel.is_cancelled() {
        Reading::missing_with(Unavailable::NotSampled, "cancelled")
    } else {
        let r = query_udp(server, &nx_name, RecordType::A, per_query, cancel);
        match r.outcome {
            DnsOutcome::NxDomain | DnsOutcome::NoData => Reading::Value(false),
            DnsOutcome::Answer => Reading::Value(true),
            ref o => Reading::missing_with(Unavailable::NotSampled, format!("reserved-name check inconclusive: {o:?}")),
        }
    };
    let end = Instant::now() + duration.saturating_sub(t0.elapsed());
    let mut next = Instant::now();
    while Instant::now() < end && !cancel.is_cancelled() {
        if next > Instant::now() && cancel.sleep(next - Instant::now()) {
            break;
        }
        next += gap;
        let at_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let unique;
        let qname: &str = match name {
            Some(n) => n,
            None => {
                unique = format!("hypsicare-{:08x}.invalid", crate::dns::random_u32());
                &unique
            }
        };
        let r: DnsQueryResult = query_udp(server, qname, RecordType::A, per_query, cancel);
        if r.outcome == DnsOutcome::Cancelled {
            break;
        }
        live.dns_sent.fetch_add(1, Ordering::Relaxed);
        let ok = r.outcome.server_responded() && !matches!(r.outcome, DnsOutcome::ServerError(_));
        match &r.outcome {
            o if ok && !matches!(o, DnsOutcome::Timeout) => {
                answered += 1;
                live.dns_ok.fetch_add(1, Ordering::Relaxed);
            }
            DnsOutcome::Timeout => timeouts += 1,
            _ => failures += 1,
        }
        samples.push(ProbeSample { at_ms, rtt_ms: ok.then_some(r.elapsed_ms) });
    }
    ResolverReport {
        server,
        is_local_stub: server.ip().is_loopback(),
        via_gateway,
        queries: samples.len() as u64,
        answered,
        timeouts,
        failures,
        summary: summarize(&samples),
        outages: find_outages(&samples, cfg.outage_min_probes.max(1)),
        query_name: name.map_or_else(|| "(unique .invalid names)".to_string(), str::to_string),
        nxdomain_hijack: nx_check,
    }
}

fn score(name: &str, value: f64, unit: &str, higher_is_better: bool) -> Option<Score> {
    value.is_finite().then(|| Score { name: name.to_string(), value, unit: unit.to_string(), higher_is_better })
}

impl hypsicare_core::DiagnosticTest for NetGuidedTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        if let Some(Err(e)) = self.config.destination.as_deref().map(Url::parse) {
            return TestResult::with_verdict(
                run,
                self.spec.clone(),
                started,
                Timestamp::now(),
                Verdict::Unsupported { reason: format!("destination URL rejected: {e}") },
            );
        }
        let report = self.run_report(&run, cancel, sink);
        let mut res =
            TestResult::with_verdict(run, self.spec.clone(), report.started, report.ended, Verdict::CompletedNoErrors);
        let nothing_probed = report.gateway.is_unavailable()
            && report.resolvers.is_empty()
            && report.destination.is_unavailable()
            && report.stages.is_unavailable();
        let faults = crate::conclude::fault_findings(&report.findings);
        res.verdict = if report.cancelled {
            Verdict::Interrupted { reason: "cancelled by user".to_string() }
        } else if nothing_probed {
            Verdict::Unsupported {
                reason: "nothing could be probed: no default gateway, no DNS servers and no destination selected"
                    .to_string(),
            }
        } else if faults.is_empty() {
            Verdict::CompletedNoErrors
        } else {
            // A detected fault (verified or suspected, warning or worse) is not "no errors detected", but a
            // network problem is not a deterministic known-answer mismatch either.
            Verdict::ProblemsDetected { count: faults.len() as u64 }
        };
        if res.verdict.has_problems() {
            // The earliest outage interval of any probed target (milliseconds since the test started); absent when
            // the fault was not a timed outage (for example a certificate or HTTP status problem).
            let first_ms = report
                .gateway
                .value()
                .into_iter()
                .chain(report.destination.value())
                .flat_map(|r| r.outages.iter().map(|o| o.start_ms))
                .chain(report.resolvers.iter().flat_map(|r| r.outages.iter().map(|o| o.start_ms)))
                .min();
            if let Some(ms) = first_ms {
                res.notes.push(format!("first outage began {ms} ms into the test"));
            }
        }
        let mut scores: Vec<Option<Score>> = Vec::new();
        for (label, r) in [("gateway", report.gateway.value()), ("destination", report.destination.value())] {
            if let Some(r) = r {
                if let Some(v) = r.summary.loss_pct.value() {
                    scores.push(score(&format!("{label}.loss"), *v, "%", false));
                }
                if let Some(v) = r.summary.avg_ms.value() {
                    scores.push(score(&format!("{label}.rtt_avg"), *v, "ms", false));
                }
                if let Some(v) = r.summary.p95_ms.value() {
                    scores.push(score(&format!("{label}.rtt_p95"), *v, "ms", false));
                }
                if let Some(v) = r.summary.jitter_ms.value() {
                    scores.push(score(&format!("{label}.jitter"), *v, "ms", false));
                }
                scores.push(score(&format!("{label}.outages"), r.outages.len() as f64, "count", false));
            }
        }
        for r in &report.resolvers {
            let tag = format!("dns.{}", r.server.ip());
            if let Some(v) = r.summary.avg_ms.value() {
                scores.push(score(&format!("{tag}.resolve_avg"), *v, "ms", false));
            }
            if let Some(v) = r.summary.loss_pct.value() {
                scores.push(score(&format!("{tag}.failure_rate"), *v, "%", false));
            }
        }
        if let Some(st) = report.stages.value() {
            for s in &st.stages {
                if let Some(v) = s.elapsed_ms.value().filter(|_| s.status == crate::stages::StageStatus::Ok) {
                    scores.push(score(
                        &format!("destination.stage.{}", s.stage.label().replace(' ', "_")),
                        *v,
                        "ms",
                        false,
                    ));
                }
            }
        }
        scores.push(score("route_changes", report.route_changes.len() as f64, "count", false));
        res.scores = scores.into_iter().flatten().collect();
        for f in &report.findings {
            res.notes.push(format!("[{}] {}: {}", f.confidence_label(), f.title, f.summary));
        }
        res.findings = report.findings.clone();
        if let Some(g) = report.gateway.value() {
            res.notes.push(format!("gateway probed with {} ({})", g.method.label(), g.method_note));
        }
        if let Some(d) = report.destination.value() {
            res.notes.push(format!("destination probed with {} ({})", d.method.label(), d.method_note));
        }
        self.last = Some(report);
        res
    }
}

/// Small extension so notes can print a finding's confidence without depending on `Debug` formatting.
trait FindingExt {
    fn confidence_label(&self) -> &'static str;
}

impl FindingExt for Finding {
    fn confidence_label(&self) -> &'static str {
        match self.confidence {
            hypsicare_core::Confidence::Verified => "verified",
            hypsicare_core::Confidence::Suspected => "suspected",
            _ => "uncertain",
        }
    }
}

/// Loopback address constant used by documentation examples and tests.
#[allow(dead_code)]
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{ProbeResult, ScriptedProber};
    use crate::testkit::{FakeDns, HttpKnobs, LossyUdpProxy, TcpServer, TestPki, echo_handler, http_handler};
    use hypsicare_core::{CollectingSink, DiagnosticTest, ScriptedCommandRunner};

    struct Env {
        _dir: tempfile::TempDir,
        root: SysRoot,
        runner: Arc<ScriptedCommandRunner>,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let root = SysRoot::new(dir.path());
        Env { _dir: dir, root, runner: Arc::new(ScriptedCommandRunner::new()) }
    }

    fn base_cfg() -> GuidedConfig {
        GuidedConfig {
            duration_secs: 2.0,
            probe_interval_ms: 50,
            probe_timeout_ms: 150,
            probe_method: ProbeMethod::Tcp,
            dns_interval_ms: 200,
            route_poll_ms: 100,
            trust: TrustConfig { use_system_roots: false, extra_roots_pem: Vec::new() },
            ..GuidedConfig::default()
        }
    }

    fn scripted(role_script: Vec<(ProbeRole, Vec<ProbeResult>)>) -> ProberFactory {
        Arc::new(move |role, _| {
            role_script
                .iter()
                .find(|(r, _)| *r == role)
                .map(|(_, s)| Box::new(ScriptedProber::new(s.clone())) as Box<dyn Prober>)
        })
    }

    fn ok(ms: u64) -> ProbeResult {
        ProbeResult::Reply(Duration::from_millis(ms))
    }

    fn id_of(rep: &GuidedReport) -> &str {
        &rep.findings[0].id
    }

    fn run(env: &Env, cfg: GuidedConfig, factory: Option<ProberFactory>) -> (TestResult, GuidedReport) {
        let mut t = NetGuidedTest::with_environment(cfg, env.root.clone(), env.runner.clone());
        if let Some(f) = factory {
            t = t.with_prober_factory(f);
        }
        let sink = CollectingSink::new();
        let r = t.run(&CancelToken::new(), &sink);
        assert!(!sink.progress_events().is_empty());
        let rep = t.last_report().unwrap().clone();
        // Network problems are never verified known-answer mismatches: no mismatches, no verified errors in the
        // progress, and the verdict's problem count equals the number of fault findings it carries.
        assert!(!matches!(r.verdict, Verdict::VerifiedErrors { .. }));
        assert!(sink.mismatches().is_empty() && r.mismatches.is_empty());
        assert!(sink.progress_events().last().unwrap().errors == 0);
        assert!(r.time_to_first_error.is_none());
        assert_eq!(r.findings, rep.findings);
        let problems = match r.verdict {
            Verdict::ProblemsDetected { count } => count,
            _ => 0,
        };
        assert_eq!(problems as usize, crate::conclude::fault_findings(&r.findings).len());
        (r, rep)
    }

    #[test]
    fn healthy_path_end_to_end_on_loopback() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let gw = TcpServer::start(echo_handler);
        let web = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/bytes/16", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            gateway_tcp_port: gw.addr().port(),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let t = Instant::now();
        let (res, rep) = run(&e, cfg, None);
        assert!(t.elapsed() < Duration::from_secs(6));
        assert_eq!(res.verdict, Verdict::CompletedNoErrors);
        let g = rep.gateway.value().unwrap();
        assert_eq!(g.method, ProbeMethodUsed::TcpConnect { port: gw.addr().port() });
        assert!(g.summary.sent >= 20, "{}", g.summary.sent);
        assert_eq!(g.summary.loss_pct.value(), Some(&0.0));
        let d = rep.destination.value().unwrap();
        assert_eq!(d.summary.loss_pct.value(), Some(&0.0));
        assert_eq!(rep.stages.value().unwrap().http_status, Some(200));
        assert_eq!(rep.resolvers.len(), 1);
        assert!(rep.resolvers[0].answered >= 5 && rep.resolvers[0].timeouts == 0);
        assert_eq!(rep.resolvers[0].nxdomain_hijack.value(), Some(&false));
        assert_eq!(id_of(&rep), "net.guided.no_fault_observed");
        assert_eq!(
            rep.findings[0].confidence,
            hypsicare_core::Confidence::Suspected,
            "healthy windows are never 'verified OK'"
        );
        assert!(res.scores.iter().any(|s| s.name == "gateway.rtt_avg"));
        assert!(res.scores.iter().any(|s| s.name == "destination.stage.first_byte"));
        assert!(res.scores.iter().all(|s| s.value.is_finite()));
        assert!(!res.findings.is_empty() && res.findings == rep.findings);
        assert!(!res.notes.iter().any(|n| n.starts_with("net.guided.report=")), "the report hack is gone");
        // The report round-trips through JSON.
        let json = serde_json::to_string(&rep).unwrap();
        let back: GuidedReport = serde_json::from_str(&json).unwrap();
        // Floats may differ in the last ulp after a default serde_json round trip, so compare the textual findings.
        assert_eq!(back.findings, rep.findings);
    }

    #[test]
    fn gateway_outage_with_downstream_loss_is_a_verified_local_link_fault() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let web = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let mut dead = vec![ok(2); 8];
        dead.push(ProbeResult::Timeout);
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/bytes/1", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, dead.clone()), (ProbeRole::Destination, dead)]);
        let (_, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.local_link", "{:#?}", rep.findings);
        assert_eq!(rep.findings[0].confidence, hypsicare_core::Confidence::Verified);
        let g = rep.gateway.value().unwrap();
        assert!(g.outages.iter().any(|o| o.ongoing && o.lost_probes >= 3));
        assert!(rep.findings[0].evidence[0].description.contains("outage"));
        assert_eq!(rep.findings[0].evidence[0].test.as_ref(), Some(&rep.run));
    }

    #[test]
    fn gateway_loss_alone_is_not_blamed_when_traffic_flows() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let web = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/bytes/1", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ProbeResult::Timeout]), (ProbeRole::Destination, vec![ok(3)])]);
        let (_, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.gateway_probe_loss_only");
        assert_eq!(rep.findings[0].confidence, hypsicare_core::Confidence::Uncertain);
    }

    #[test]
    fn dead_resolvers_with_healthy_gateway_localise_to_dns() {
        let e = env();
        let silent = FakeDns::start_silent();
        let cfg = GuidedConfig {
            destination: Some("http://web.test:80/".to_string()),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![silent.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)])]);
        let (_, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.dns", "{:#?}", rep.findings);
        assert_eq!(rep.findings[0].confidence, hypsicare_core::Confidence::Verified);
        assert!(rep.resolvers[0].timeouts >= 5);
        assert!(rep.destination.is_unavailable());
        assert!(rep.stages.value().unwrap().failed_stage == Some(crate::stages::Stage::Dns));
    }

    #[test]
    fn lossy_udp_path_to_resolver_is_measured_as_loss() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let proxy = LossyUdpProxy::start(dns.addr());
        proxy.knobs.drop_every.store(2, std::sync::atomic::Ordering::Relaxed);
        let cfg = GuidedConfig {
            dns_query_name: Some("web.test".to_string()),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![proxy.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)])]);
        let (_, rep) = run(&e, cfg, Some(f));
        let r = &rep.resolvers[0];
        assert!(r.queries >= 6, "{}", r.queries);
        let loss = *r.summary.loss_pct.value().unwrap();
        assert!((30.0..=70.0).contains(&loss), "loss {loss}");
        assert!(r.timeouts >= 2);
        assert_eq!(id_of(&rep), "net.guided.dns");
    }

    #[test]
    fn upstream_loss_with_healthy_gateway_and_dns() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let web = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/bytes/1", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let mut lossy = vec![ok(20), ProbeResult::Timeout];
        lossy.extend(std::iter::repeat_n(ProbeResult::Timeout, 3));
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)]), (ProbeRole::Destination, lossy)]);
        let (_, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.upstream_or_destination", "{:#?}", rep.findings);
        assert!(rep.findings[0].missing.iter().any(|m| m.contains("only one external destination")));
    }

    #[test]
    fn untrusted_certificate_is_reported_as_destination_service_problem() {
        let e = env();
        let dns = FakeDns::start(&[("tls.test", Ipv4Addr::LOCALHOST)]);
        let pki = TestPki::new(&["tls.test"]);
        let srv = TcpServer::start_tls(&pki, http_handler(Arc::new(HttpKnobs::default())));
        let cfg = GuidedConfig {
            destination: Some(format!("https://tls.test:{}/bytes/1", srv.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)]), (ProbeRole::Destination, vec![ok(3)])]);
        let (_, rep) = run(&e, cfg.clone(), Some(f.clone()));
        assert_eq!(id_of(&rep), "net.guided.destination_service");
        assert!(rep.findings[0].summary.contains("certificate"));
        // With the root trusted, the same destination is fine.
        let trusted = GuidedConfig {
            trust: TrustConfig { use_system_roots: false, extra_roots_pem: vec![pki.cert_pem()] },
            ..cfg
        };
        let (_, rep) = run(&e, trusted, Some(f));
        assert_eq!(id_of(&rep), "net.guided.no_fault_observed", "{:#?}", rep.findings);
        assert!(rep.stages.value().unwrap().tls.as_ref().unwrap().verified);
    }

    #[test]
    fn a_verified_fault_is_never_reported_as_completed_without_errors() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let web = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let mut dead = vec![ok(2); 8];
        dead.push(ProbeResult::Timeout);
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/bytes/1", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, dead.clone()), (ProbeRole::Destination, dead)]);
        let (res, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.local_link");
        assert!(matches!(res.verdict, Verdict::ProblemsDetected { count } if count >= 1), "{:?}", res.verdict);
        assert!(!res.verdict.no_errors_detected() && !res.verdict.has_errors());
        assert!(res.findings.iter().any(|f| f.id == "net.guided.local_link"));
        assert!(
            res.notes.iter().any(|n| n.starts_with("first outage began ")),
            "{:?}: the first outage starts after the 8 good probes",
            res.notes
        );
        // An uncertain, notice-level observation does not turn a run into an error.
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/bytes/1", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ProbeResult::Timeout]), (ProbeRole::Destination, vec![ok(3)])]);
        let (res, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.gateway_probe_loss_only");
        assert_eq!(res.verdict, Verdict::CompletedNoErrors);
    }

    #[test]
    fn http_5xx_from_the_destination_is_reported() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        // A server that answers every request with 503.
        let web = TcpServer::start(|s| {
            let mut head = Vec::new();
            let mut b = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if !matches!(s.read(&mut b), Ok(1)) {
                    return;
                }
                head.push(b[0]);
            }
            let _ = s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let cfg = GuidedConfig {
            destination: Some(format!("http://web.test:{}/", web.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)]), (ProbeRole::Destination, vec![ok(3)])]);
        let (res, rep) = run(&e, cfg, Some(f));
        assert_eq!(rep.stages.value().unwrap().http_status, Some(503));
        assert_eq!(id_of(&rep), "net.guided.destination_http_error", "{:#?}", rep.findings);
        assert!(matches!(res.verdict, Verdict::ProblemsDetected { .. }));
    }

    #[test]
    fn a_misspelled_destination_is_reported_as_such_end_to_end() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let cfg = GuidedConfig {
            destination: Some("http://typo.test:80/".to_string()),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            dns_query_name: Some("web.test".to_string()),
            ..base_cfg()
        };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)])]);
        let (_, rep) = run(&e, cfg, Some(f));
        assert_eq!(id_of(&rep), "net.guided.destination_name_not_found", "{:#?}", rep.findings);
    }

    #[test]
    fn thinning_keeps_the_cap_and_late_outage_edges() {
        // 6000 probes: a flapping first half (every other probe lost) and one clean outage near the end.
        let mut s: Vec<ProbeSample> = (0..6000)
            .map(|i| ProbeSample { at_ms: i * 10, rtt_ms: if i < 3500 && i % 2 == 0 { None } else { Some(5.0) } })
            .collect();
        for x in s.iter_mut().skip(5000).take(300) {
            x.rtt_ms = None;
        }
        let (kept, thinned) = thin(&s);
        assert!(thinned);
        assert!(kept.len() <= MAX_KEPT_SAMPLES, "{} entries", kept.len());
        assert!(kept.windows(2).all(|w| w[0].at_ms < w[1].at_ms), "order preserved");
        let at = |ms: u64| kept.iter().find(|k| k.at_ms == ms);
        assert!(at(50_000).is_some_and(|k| k.rtt_ms.is_none()), "first lost probe of the late outage");
        assert!(at(52_990).is_some_and(|k| k.rtt_ms.is_none()), "last lost probe of the late outage");
        assert!(at(49_990).is_some_and(|k| k.rtt_ms.is_some()) && at(53_000).is_some_and(|k| k.rtt_ms.is_some()));
        assert!(at(0).is_some() && at(59_990).is_some());
        // Short series are untouched.
        let (same, thinned) = thin(&s[..100]);
        assert!(!thinned && same.len() == 100);
    }

    #[test]
    fn ipv6_link_local_gateway_without_a_known_interface_is_not_probed_and_not_blamed() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let p = e.root.path("/proc/net/ipv6_route");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 ghost0\n",
        )
        .unwrap();
        let cfg = GuidedConfig { dns_servers: vec![dns.addr()], dns_query_name: Some("web.test".into()), ..base_cfg() };
        let (_, rep) = run(&e, cfg, None);
        let m = rep.gateway.missing_reason().expect("gateway must not be probed without a scope");
        assert_eq!(m.kind, Unavailable::Unsupported, "{m:?}");
        assert!(m.detail.contains("link-local"));
        assert!(!rep.findings.iter().any(|f| f.id == "net.guided.local_link"), "{:#?}", rep.findings);
        assert!(rep.findings[0].missing.iter().any(|x| x.contains("gateway not probed")));
    }

    #[test]
    fn ipv6_link_local_gateway_probe_carries_the_scope_to_the_socket() {
        let e = env();
        let p = e.root.path("/proc/net/ipv6_route");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 ghost0\n",
        )
        .unwrap();
        // An interface index no machine has: the kernel refuses with ENODEV and, importantly, sends nothing.
        let q = e.root.path("/sys/class/net/ghost0/ifindex");
        std::fs::create_dir_all(q.parent().unwrap()).unwrap();
        std::fs::write(&q, "4000000\n").unwrap();
        let (_, rep) = run(&e, base_cfg(), None);
        let g = rep.gateway.value().expect("a scoped link-local gateway is probed");
        assert_eq!(g.address, "fe80::1".parse::<IpAddr>().unwrap());
        assert!(
            !g.local_errors.iter().any(|m| m.contains("Invalid argument")),
            "EINVAL means the scope id was dropped: {:?}",
            g.local_errors
        );
        assert_eq!(rep.gateway_iface.as_deref(), Some("ghost0"));
    }

    #[test]
    fn ipv6_link_local_resolvers_are_queried_with_their_scope_or_skipped_with_a_reason() {
        let e = env();
        let rc = e.root.path("/etc/resolv.conf");
        std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
        std::fs::write(&rc, "nameserver fe80::53%ghost0\nnameserver fe80::54\n").unwrap();
        let q = e.root.path("/sys/class/net/ghost0/ifindex");
        std::fs::create_dir_all(q.parent().unwrap()).unwrap();
        std::fs::write(&q, "4000000\n").unwrap();
        let (_, rep) = run(&e, base_cfg(), None);
        assert_eq!(rep.resolvers.len(), 1, "only the scoped resolver is queried: {:?}", rep.resolvers);
        let SocketAddr::V6(v6) = rep.resolvers[0].server else { panic!("expected IPv6") };
        assert_eq!(v6.scope_id(), 4_000_000);
        assert!(
            rep.dns_notes.iter().any(|n| n.contains("fe80::54") && n.contains("not probed")),
            "{:?}",
            rep.dns_notes
        );
        // A resolver report with a scoped address survives the JSON round trip (notes carry it compactly).
        let back: ResolverReport = serde_json::from_str(&serde_json::to_string(&rep.resolvers[0]).unwrap()).unwrap();
        assert_eq!(back.server, rep.resolvers[0].server);

        // Without any usable interface the resolver is skipped (not a DNS failure) and the reason is recorded.
        let e2 = env();
        let rc = e2.root.path("/etc/resolv.conf");
        std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
        std::fs::write(&rc, "nameserver fe80::54\n").unwrap();
        let (_, rep) = run(&e2, base_cfg(), None);
        assert!(rep.resolvers.is_empty() && rep.dns_unavailable.is_some());
        assert!(rep.dns_notes.iter().any(|n| n.contains("link-local")));
        assert!(!rep.findings.iter().any(|f| f.id.starts_with("net.guided.dns")), "{:#?}", rep.findings);

        // Same machine, but now the user also picked a destination: the DNS stage fails because there is nothing to
        // query, which must not be presented as a resolver outage or turn the run into an error verdict.
        let cfg = GuidedConfig { destination: Some("http://web.test:80/".to_string()), ..base_cfg() };
        let (res, rep) = run(&e2, cfg, None);
        assert!(rep.resolvers.is_empty());
        assert_eq!(rep.stages.value().unwrap().failed_stage, Some(crate::stages::Stage::Dns));
        assert!(
            !rep.findings.iter().any(|f| f.id == "net.guided.dns" || f.id == "net.guided.dns_partial"),
            "{:#?}",
            rep.findings
        );
        assert_eq!(rep.findings[0].id, "net.guided.dns_not_probed");
        assert_eq!(res.verdict, Verdict::CompletedNoErrors, "an uncertain finding is not a detected error");
        assert!(res.time_to_first_error.is_none());
    }

    /// Real sockets, real delays: a resolver behind a delaying, alternating-latency proxy shows up as RTT and
    /// jitter, and a mid-run blackhole shows up as an outage interval.
    #[test]
    fn delay_jitter_and_outage_over_real_sockets() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let proxy = LossyUdpProxy::start(dns.addr());
        proxy.knobs.delay_ms.store(40, Ordering::Relaxed);
        proxy.knobs.jitter_ms.store(60, Ordering::Relaxed);
        let cfg = GuidedConfig {
            duration_secs: 3.0,
            dns_query_name: Some("web.test".to_string()),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![proxy.addr()],
            outage_min_probes: 2,
            ..base_cfg()
        };
        let k = proxy.knobs.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1800));
            k.blackhole.store(true, Ordering::Relaxed);
        });
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)])]);
        let (_, rep) = run(&e, cfg, Some(f));
        h.join().unwrap();
        let r = &rep.resolvers[0];
        let avg = *r.summary.avg_ms.value().unwrap();
        assert!(avg >= 60.0, "alternating 40/100 ms must average above 60 ms, got {avg}");
        let min = *r.summary.min_ms.value().unwrap();
        let max = *r.summary.max_ms.value().unwrap();
        assert!(min >= 38.0 && max >= 95.0, "min {min} max {max}");
        assert!(r.summary.jitter_ms.value().is_some_and(|j| *j > 15.0), "{:?}", r.summary.jitter_ms);
        assert!(!r.outages.is_empty(), "the blackhole must show up as an outage: {r:?}");
        let o = r.outages.last().unwrap();
        assert!(o.ongoing && o.start_ms >= 1500, "{o:?}");
        assert!(r.timeouts >= 2);
    }

    #[test]
    fn route_change_during_the_test_is_a_finding() {
        if cfg!(target_endian = "big") {
            return;
        }
        let e = env();
        let route = |gw: &str| {
            format!(
                "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\neth0\t00000000\t{gw}\t0003\t0\t0\t100\t00000000\t0\t0\t0\n"
            )
        };
        let p = e.root.path("/proc/net/route");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, route("0101A8C0")).unwrap();
        let p2 = p.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            std::fs::write(&p2, route("0201A8C0")).unwrap();
        });
        let cfg = GuidedConfig { probe_method: ProbeMethod::Tcp, ..base_cfg() };
        let f = scripted(vec![(ProbeRole::Gateway, vec![ok(2)])]);
        let (res, rep) = run(&e, cfg, Some(f));
        h.join().unwrap();
        assert!(
            rep.route_changes.iter().any(|c| c.kind == crate::routes::RouteChangeKind::DefaultGatewayChanged),
            "{:?}",
            rep.route_changes
        );
        let f = res.findings.iter().find(|f| f.id == "net.guided.route_change").expect("the finding");
        let what = &f.evidence[0].description;
        assert!(what.contains("default gateway 192.168.1.1 via eth0 -> 192.168.1.2 via eth0"), "{what}");
        assert!(!res.notes.iter().any(|n| n.contains(what)), "said once, in the finding: {:?}", res.notes);
        assert_eq!(rep.gateway_iface.as_deref(), Some("eth0"));
    }

    #[test]
    fn nothing_to_probe_is_unsupported_not_passed() {
        let e = env();
        let (res, rep) = run(&e, base_cfg(), None);
        assert!(matches!(res.verdict, Verdict::Unsupported { .. }), "{:?}", res.verdict);
        assert_eq!(id_of(&rep), "net.guided.inconclusive");
        assert!(rep.gateway.is_unavailable() && rep.dns_unavailable.is_some());
    }

    #[test]
    fn bad_destination_url_is_unsupported_and_contacts_nothing() {
        let e = env();
        let mut t = NetGuidedTest::with_environment(
            GuidedConfig { destination: Some("http://u:p@host/".into()), ..base_cfg() },
            e.root.clone(),
            e.runner.clone(),
        );
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(
            matches!(r.verdict, Verdict::Unsupported { ref reason } if reason.contains("credentials")),
            "{:?}",
            r.verdict
        );
        assert!(e.runner.calls().is_empty());
    }

    #[test]
    fn cancellation_is_prompt_and_reports_interrupted() {
        let e = env();
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let cfg = GuidedConfig {
            duration_secs: 120.0,
            destination: Some("http://127.0.0.1:9/".into()),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            dns_servers: vec![dns.addr()],
            ..base_cfg()
        };
        let mut t = NetGuidedTest::with_environment(cfg, e.root.clone(), e.runner.clone())
            .with_prober_factory(scripted(vec![(ProbeRole::Gateway, vec![ok(2)])]));
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            c2.cancel();
        });
        let t0 = Instant::now();
        let r = t.run(&cancel, &hypsicare_core::NullSink);
        h.join().unwrap();
        let took = t0.elapsed();
        assert!(took < Duration::from_millis(1200), "cancel latency {took:?}");
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }));
        assert!(t.last_report().unwrap().cancelled);
    }

    #[test]
    fn from_spec_roundtrip_and_rejects_garbage() {
        let cfg = GuidedConfig {
            destination: Some("https://example.org/".into()),
            duration_secs: 5.0,
            ..GuidedConfig::default()
        };
        let t = NetGuidedTest::new(cfg.clone());
        let back = NetGuidedTest::from_spec(t.spec()).unwrap();
        assert_eq!(back.config, cfg);
        let mut spec = TestSpec::new(TestKind::NetGuided, "x");
        spec.params = serde_json::json!({"duration_secs": "ten"});
        assert!(NetGuidedTest::from_spec(&spec).is_err());
        spec.params = serde_json::json!({});
        assert_eq!(NetGuidedTest::from_spec(&spec).unwrap().config, GuidedConfig::default());
    }
}
