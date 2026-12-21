//! The throughput test ([`TestKind::NetThroughput`]): download and upload speed plus responsiveness under load.
//!
//! **Nothing is contacted by default.** The user must supply a download URL and/or an upload URL of a server they
//! chose (any HTTP(S) server that serves a large body for `GET` and accepts `POST` bodies of arbitrary size;
//! many speed-test and self-hosted endpoints qualify). There are no built-in public endpoints.
//!
//! Method:
//! * **Idle**: latency probes to the gateway and to the endpoint's address while nothing else runs.
//! * **Download**: one `GET`, body bytes counted from the first body byte; stops at the byte cap, the time cap or
//!   the end of the body, whichever comes first.
//! * **Upload**: sequential `POST` requests of adaptive size, each on its own connection; throughput is computed
//!   from bytes the server *acknowledged* with a response (bytes merely handed to the kernel are shown only in the
//!   time series, because socket buffers make them look faster than the network). Includes per-request connection
//!   setup and TCP slow start, so it is a conservative figure.
//! * While each direction runs, the same latency probes run concurrently ("loaded"). The difference to idle is the
//!   queueing delay the transfer causes (bufferbloat). The **responsiveness score** is round trips per minute
//!   (`60000 / loaded median ms`) with a grade from the added delay and loss.
//!
//! Hard limits: at most 256 MiB and 60 s per direction regardless of configuration.

use crate::dns::resolve_host;
use crate::dnsconf::read_dns_config;
use crate::guided::{ProbeRole, ProbeRun};
use crate::http::{ChunkedDecoder, Method, Url, build_request, parse_response_head};
use crate::probe::{ProbeMethod, Prober, SeriesConfig, make_prober_scoped, run_probe_series};
use crate::routes::RouteTable;
use crate::stages::{StageOptions, StageReport, establish, read_head};
use crate::stats::{LatencySummary, find_outages, summarize};
use crate::tls::TrustConfig;
use crate::util::clamp_f64;
use hypsicare_core::{
    CancelToken, CommandRunner, Confidence, Finding, Missing, Novelty, Reading, Score, Severity, SysRoot, TestKind,
    TestProgress, TestResult, TestRunId, TestSink, TestSpec, Timestamp, Unavailable, Verdict,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Absolute byte ceiling per direction.
pub const HARD_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Absolute time ceiling per direction, seconds.
pub const HARD_MAX_SECS: f64 = 60.0;

/// Configuration, stored in `TestSpec::params`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThroughputConfig {
    /// `http(s)` URL serving a large body for `GET`.
    pub download_url: Option<String>,
    /// `http(s)` URL accepting `POST` bodies.
    pub upload_url: Option<String>,
    /// Byte cap per direction (clamped to 64 KiB..=256 MiB).
    pub max_bytes_per_direction: u64,
    /// Time cap per direction in seconds (clamped to 1..=60).
    pub max_secs_per_direction: f64,
    /// Idle latency measurement before the transfers, seconds (clamped to 0.5..=30).
    pub idle_secs: f64,
    /// Gateway override; default is the default route's next hop.
    pub gateway: Option<IpAddr>,
    /// TCP port for gateway probes when ICMP is not used.
    pub gateway_tcp_port: u16,
    /// Probe method preference.
    pub probe_method: ProbeMethod,
    /// Gap between latency probes in milliseconds (clamped to 50..=2000).
    pub probe_interval_ms: u64,
    /// Width of one time-series bin in milliseconds (clamped to 100..=2000).
    pub bin_ms: u64,
    /// Resolver override; default is the machine's configuration.
    pub dns_servers: Vec<SocketAddr>,
    /// Certificate trust settings.
    pub trust: TrustConfig,
}

impl Default for ThroughputConfig {
    fn default() -> Self {
        Self {
            download_url: None,
            upload_url: None,
            max_bytes_per_direction: 32 * 1024 * 1024,
            max_secs_per_direction: 10.0,
            idle_secs: 2.0,
            gateway: None,
            gateway_tcp_port: 80,
            probe_method: ProbeMethod::Auto,
            probe_interval_ms: 200,
            bin_ms: 250,
            dns_servers: Vec::new(),
            trust: TrustConfig::default(),
        }
    }
}

/// Phase of the test (passed to a prober factory so tests can script idle vs loaded latency).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThroughputPhase {
    /// No transfer running.
    Idle,
    /// Download in progress.
    Download,
    /// Upload in progress.
    Upload,
}

/// Factory for probe backends per role, address and phase (see [`crate::guided::ProberFactory`]).
pub type PhaseProberFactory = Arc<dyn Fn(ProbeRole, IpAddr, ThroughputPhase) -> Option<Box<dyn Prober>> + Send + Sync>;

/// One point of the throughput time series.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ThroughputPoint {
    /// Milliseconds since the transfer started.
    pub t_ms: u64,
    /// Rate during the bin ending at `t_ms`, in bits per second.
    pub bits_per_sec: f64,
}

/// Why a transfer ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    /// The body (or all upload requests) completed within the caps.
    Completed,
    /// The byte cap was reached.
    ByteCap,
    /// The time cap was reached.
    TimeCap,
    /// The user cancelled.
    Cancelled,
    /// The server (or the network) closed the connection before the announced body was complete: fewer bytes
    /// arrived than `Content-Length` promised, or a chunked body ended without its terminating chunk. This is a
    /// network or server symptom, never a clean completion.
    ConnectionClosedEarly,
}

/// Result of one direction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectionResult {
    /// Endpoint host (not the full URL, which may carry tokens in the query).
    pub host: String,
    /// Bytes counted (download: body bytes received; upload: bytes acknowledged by the server).
    pub bytes: u64,
    /// Measured duration in milliseconds (download: first body byte to last; upload: first request to last ack).
    pub duration_ms: f64,
    /// Mean rate in bits per second over `duration_ms`.
    pub mean_bits_per_sec: f64,
    /// Highest bin rate in bits per second.
    pub peak_bits_per_sec: f64,
    /// Time series (upload bins count bytes handed to the kernel; see the module docs).
    pub points: Vec<ThroughputPoint>,
    /// Why the transfer ended.
    pub stopped_by: StopReason,
    /// Connection stages (DNS, TCP, TLS, first byte) of the first connection.
    pub stages: StageReport,
    /// Upload only: bytes written but not acknowledged when the run ended.
    pub unacknowledged_bytes: u64,
    /// Latency while this transfer ran.
    pub loaded: Vec<LoadedLatency>,
}

/// Latency to one target while a transfer ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadedLatency {
    /// Which target.
    pub role: ProbeRole,
    /// The probe run.
    pub run: ProbeRun,
}

/// Idle latency to one target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdleLatency {
    /// Which target.
    pub role: ProbeRole,
    /// The probe run.
    pub run: ProbeRun,
}

/// Responsiveness grade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grade {
    /// Under 30 ms added delay and no meaningful loss.
    Good,
    /// 30 to 100 ms added.
    Fair,
    /// Over 100 ms added, or loss under load of 2% or more.
    Poor,
}

/// Idle versus loaded latency, condensed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Responsiveness {
    /// Target the score is based on (the destination if probed, else the gateway).
    pub basis: ProbeRole,
    /// Direction with the worst result.
    pub worst_phase: ThroughputPhase,
    /// Idle median round trip.
    pub idle_p50_ms: f64,
    /// Loaded median round trip in the worst direction.
    pub loaded_p50_ms: f64,
    /// `loaded_p50 - idle_p50` (never negative).
    pub added_ms: f64,
    /// Round trips per minute under load: `60000 / loaded_p50_ms`.
    pub rpm: f64,
    /// Highest loss under load over every loaded phase and both targets.
    pub loaded_loss_pct: f64,
    /// Phases in which the basis target answered none of its probes under load. For such a phase
    /// `loaded_p50_ms` is the probe timeout (a lower bound, not a measurement) and the grade is `Poor`.
    #[serde(default)]
    pub lost_all_phases: Vec<ThroughputPhase>,
    /// Grade.
    pub grade: Grade,
}

/// Everything the throughput test measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThroughputReport {
    /// Run id.
    pub run: TestRunId,
    /// Start.
    pub started: Timestamp,
    /// End.
    pub ended: Timestamp,
    /// Download result or why none.
    pub download: Reading<DirectionResult>,
    /// Upload result or why none.
    pub upload: Reading<DirectionResult>,
    /// Idle latency before the transfers.
    pub idle: Vec<IdleLatency>,
    /// Condensed responsiveness (needs idle and at least one loaded series with answers).
    pub responsiveness: Reading<Responsiveness>,
    /// Cancelled by the user.
    pub cancelled: bool,
    /// Free-form facts (caps applied, trust store info).
    pub notes: Vec<String>,
}

/// The test.
pub struct NetThroughputTest {
    spec: TestSpec,
    config: ThroughputConfig,
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    factory: Option<PhaseProberFactory>,
    last: Option<ThroughputReport>,
}

impl std::fmt::Debug for NetThroughputTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetThroughputTest").field("config", &self.config).finish_non_exhaustive()
    }
}

struct Caps {
    bytes: u64,
    secs: f64,
    bin: Duration,
    interval: Duration,
}

impl NetThroughputTest {
    /// With the real `/proc`, `/etc` and command runner.
    #[must_use]
    pub fn new(config: ThroughputConfig) -> Self {
        Self::with_environment(config, SysRoot::real(), Arc::new(hypsicare_core::RealCommandRunner::new()))
    }

    /// With a fixture root and scripted runner.
    #[must_use]
    pub fn with_environment(config: ThroughputConfig, root: SysRoot, runner: Arc<dyn CommandRunner>) -> Self {
        let mut spec = TestSpec::new(TestKind::NetThroughput, "Network throughput test");
        spec.params = serde_json::to_value(&config).unwrap_or(serde_json::Value::Null);
        let per = clamp_f64(config.max_secs_per_direction, 1.0, HARD_MAX_SECS);
        spec.duration_limit = Some(Duration::from_secs_f64(clamp_f64(config.idle_secs, 0.5, 30.0) + 2.0 * per + 20.0));
        spec.budget.workers = Some(1);
        spec.budget.memory_bytes = Some(8 * 1024 * 1024);
        Self { spec, config, root, runner, factory: None, last: None }
    }

    /// From a spec whose `params` hold a [`ThroughputConfig`].
    ///
    /// # Errors
    /// The JSON error text for unparsable params.
    pub fn from_spec(spec: &TestSpec) -> Result<Self, String> {
        let cfg: ThroughputConfig =
            if spec.params.is_null() || spec.params.as_object().is_some_and(serde_json::Map::is_empty) {
                ThroughputConfig::default()
            } else {
                serde_json::from_value(spec.params.clone())
                    .map_err(|e| format!("invalid throughput-test parameters: {e}"))?
            };
        let mut t = Self::new(cfg);
        t.spec = spec.clone();
        Ok(t)
    }

    /// Replaces the latency-probe backend.
    #[must_use]
    pub fn with_prober_factory(mut self, f: PhaseProberFactory) -> Self {
        self.factory = Some(f);
        self
    }

    /// The last run's full report.
    #[must_use]
    pub fn last_report(&self) -> Option<&ThroughputReport> {
        self.last.as_ref()
    }

    fn caps(&self) -> Caps {
        Caps {
            bytes: self.config.max_bytes_per_direction.clamp(64 * 1024, HARD_MAX_BYTES),
            secs: clamp_f64(self.config.max_secs_per_direction, 1.0, HARD_MAX_SECS),
            bin: Duration::from_millis(self.config.bin_ms.clamp(100, 2000)),
            interval: Duration::from_millis(self.config.probe_interval_ms.clamp(50, 2000)),
        }
    }

    /// Runs and returns the report. URLs must already be validated by the caller (see `DiagnosticTest::run`).
    #[allow(clippy::too_many_lines)]
    pub fn run_report(&self, run: &TestRunId, cancel: &CancelToken, sink: &dyn TestSink) -> ThroughputReport {
        let started = Timestamp::now();
        let caps = self.caps();
        let mut notes = vec![format!(
            "caps per direction: {} bytes, {:.0} s (hard limits {} bytes, {} s)",
            caps.bytes, caps.secs, HARD_MAX_BYTES, HARD_MAX_SECS
        )];
        let dl_url = self.config.download_url.as_deref().and_then(|u| Url::parse(u).ok());
        let ul_url = self.config.upload_url.as_deref().and_then(|u| Url::parse(u).ok());

        let dns_cfg = read_dns_config(&self.root, Some(&*self.runner));
        let resolvers: Vec<SocketAddr> = if self.config.dns_servers.is_empty() {
            let t = dns_cfg.probe_socket_addrs(&self.root, 53);
            notes.extend(t.skipped);
            t.addrs
        } else {
            self.config.dns_servers.clone()
        };
        let stage_opts =
            StageOptions { resolvers: resolvers.clone(), trust: self.config.trust.clone(), ..StageOptions::default() };

        // Latency probe targets: gateway and the first endpoint's address.
        let gw: Option<crate::routes::GatewayTarget> =
            RouteTable::read(&self.root).gateway_target(&self.root, self.config.gateway, None).into_value();
        let probe_url = dl_url.as_ref().or(ul_url.as_ref());
        let dest: Option<(IpAddr, u16)> = probe_url.and_then(|u| {
            u.ip_literal()
                .or_else(|| {
                    resolve_host(&resolvers, &u.host, Duration::from_secs(2), cancel).addresses.first().copied()
                })
                .map(|ip| (ip, u.port))
        });
        if probe_url.is_some() && dest.is_none() {
            notes.push(
                "endpoint name did not resolve before the test; latency under load measured against the gateway only"
                    .to_string(),
            );
        }
        let mut targets: Vec<(ProbeRole, IpAddr, u16, u32)> = Vec::new();
        if let Some(g) = gw {
            targets.push((ProbeRole::Gateway, g.address, self.config.gateway_tcp_port, g.scope_id));
        } else {
            notes.push("no default gateway: gateway latency not measured".to_string());
        }
        if let Some((ip, port)) = dest {
            targets.push((ProbeRole::Destination, ip, port, 0));
        }

        let origin = Instant::now();
        let phase_probe = |phase: ThroughputPhase,
                           token: &CancelToken,
                           duration: Duration|
         -> Vec<(ProbeRole, ProbeRun)> {
            std::thread::scope(|scope| {
                let hs: Vec<_> = targets
                    .iter()
                    .map(|&(role, addr, port, scope_id)| {
                        scope.spawn(move || -> Option<(ProbeRole, ProbeRun)> {
                            let (mut prober, note) = match self.factory.as_ref().and_then(|f| f(role, addr, phase)) {
                                Some(p) => (p, "caller-supplied probe backend".to_string()),
                                None => {
                                    let c =
                                        make_prober_scoped(&self.root, addr, scope_id, self.config.probe_method, port)
                                            .ok()?;
                                    (c.prober, c.note)
                                }
                            };
                            let method = prober.method();
                            let cfg = SeriesConfig {
                                interval: caps.interval,
                                timeout: Duration::from_millis(1000),
                                duration,
                            };
                            let out = run_probe_series(&mut *prober, cfg, origin, token, &mut |_| {});
                            let summary = summarize(&out.samples);
                            let outages = find_outages(&out.samples, 3);
                            Some((
                                role,
                                ProbeRun {
                                    address: addr,
                                    method,
                                    method_note: note,
                                    summary,
                                    outages,
                                    samples: out.samples,
                                    samples_thinned: false,
                                    refused: out.refused,
                                    unreachable: out.unreachable,
                                    local_errors: out.errors,
                                },
                            ))
                        })
                    })
                    .collect();
                hs.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
            })
        };

        let prog = |frac: f32, phase: &str| {
            sink.progress(TestProgress {
                run: run.clone(),
                ts: Timestamp::now(),
                fraction: Some(frac),
                phase: phase.to_string(),
                errors: 0,
                metrics: Vec::new(),
            });
        };

        // --- idle ------------------------------------------------------------------------------------------
        prog(0.0, "idle latency");
        let idle: Vec<IdleLatency> = if targets.is_empty() || cancel.is_cancelled() {
            Vec::new()
        } else {
            phase_probe(
                ThroughputPhase::Idle,
                cancel,
                Duration::from_secs_f64(clamp_f64(self.config.idle_secs, 0.5, 30.0)),
            )
            .into_iter()
            .map(|(role, run)| IdleLatency { role, run })
            .collect()
        };

        // --- download / upload -----------------------------------------------------------------------------
        let loaded_run = |phase: ThroughputPhase,
                          label: &str,
                          f: &dyn Fn(&CancelToken, &AtomicU64) -> Result<TransferOutcome, Missing>,
                          frac: f32|
         -> Reading<DirectionResult> {
            if cancel.is_cancelled() {
                return Reading::missing_with(Unavailable::NotSampled, "cancelled before this phase");
            }
            prog(frac, label);
            let phase_token = cancel.child();
            let counter = AtomicU64::new(0);
            let (xfer, loaded) = std::thread::scope(|scope| {
                let probes = scope.spawn(|| phase_probe(phase, &phase_token, Duration::from_secs(3600)));
                let r = f(cancel, &counter);
                phase_token.cancel(); // stops the probes
                (r, probes.join().unwrap_or_default())
            });
            match xfer {
                Ok(o) => Reading::Value(
                    o.into_result(loaded.into_iter().map(|(role, run)| LoadedLatency { role, run }).collect()),
                ),
                Err(m) => Reading::Unavailable(m),
            }
        };

        let download = match &dl_url {
            Some(u) => loaded_run(
                ThroughputPhase::Download,
                "download",
                &|c, ctr| do_download(u, &stage_opts, &caps, c, ctr),
                0.25,
            ),
            None => Reading::missing_with(Unavailable::NotPresent, "no download URL configured"),
        };
        let upload = match &ul_url {
            Some(u) => {
                loaded_run(ThroughputPhase::Upload, "upload", &|c, ctr| do_upload(u, &stage_opts, &caps, c, ctr), 0.65)
            }
            None => Reading::missing_with(Unavailable::NotPresent, "no upload URL configured"),
        };
        prog(1.0, "done");

        let responsiveness = compute_responsiveness(&idle, &download, &upload);
        ThroughputReport {
            run: run.clone(),
            started,
            ended: Timestamp::now(),
            download,
            upload,
            idle,
            responsiveness,
            cancelled: cancel.is_cancelled(),
            notes,
        }
    }
}

/// Raw output of one transfer before latency data is attached.
struct TransferOutcome {
    host: String,
    bytes: u64,
    duration: Duration,
    marks: Vec<(u64, u64)>,
    stopped_by: StopReason,
    stages: StageReport,
    unacked: u64,
}

impl TransferOutcome {
    fn into_result(self, loaded: Vec<LoadedLatency>) -> DirectionResult {
        let points = rates_from_marks(&self.marks);
        let secs = self.duration.as_secs_f64();
        let mean = if secs > 0.0 { self.bytes as f64 * 8.0 / secs } else { 0.0 };
        let peak = points.iter().map(|p| p.bits_per_sec).fold(0.0_f64, f64::max).max(if self.marks.len() < 2 {
            mean
        } else {
            0.0
        });
        DirectionResult {
            host: self.host,
            bytes: self.bytes,
            duration_ms: secs * 1000.0,
            mean_bits_per_sec: mean,
            peak_bits_per_sec: peak,
            points,
            stopped_by: self.stopped_by,
            stages: self.stages,
            unacknowledged_bytes: self.unacked,
            loaded,
        }
    }
}

/// Converts cumulative `(t_ms, total_bytes)` marks into per-bin rates in bits/s.
#[must_use]
pub fn rates_from_marks(marks: &[(u64, u64)]) -> Vec<ThroughputPoint> {
    marks
        .windows(2)
        .filter_map(|w| {
            let dt = w[1].0.checked_sub(w[0].0).filter(|d| *d > 0)?;
            let db = w[1].1.checked_sub(w[0].1)?;
            Some(ThroughputPoint { t_ms: w[1].0, bits_per_sec: db as f64 * 8.0 / (dt as f64 / 1000.0) })
        })
        .collect()
}

fn fail_stage(rep: &StageReport) -> Missing {
    let (kind, stage) =
        rep.failed_stage.map_or((Unavailable::Error, "connection"), |s| (Unavailable::Error, s.label()));
    let detail = rep.failed_stage.map_or_else(|| "connection failed".to_string(), |s| rep.stage(s).detail.clone());
    Missing::with_detail(kind, format!("{stage} stage failed: {detail}"))
}

fn do_download(
    url: &Url,
    opts: &StageOptions,
    caps: &Caps,
    cancel: &CancelToken,
    counter: &AtomicU64,
) -> Result<TransferOutcome, Missing> {
    let (conn, stages) = establish(url, opts, cancel);
    let Some(mut conn) = conn else { return Err(fail_stage(&stages)) };
    let phase_end = Instant::now() + Duration::from_secs_f64(caps.secs);
    conn.set_deadline(Instant::now() + Duration::from_secs(10));
    conn.write_all(&build_request(Method::Get, url, None))
        .and_then(|()| conn.flush())
        .map_err(|e| Missing::error(format!("sending request failed: {e}")))?;
    let (_, head, rest) = read_head(&mut conn).map_err(|e| Missing::error(format!("response head: {e}")))?;
    let head = parse_response_head(&head).ok_or_else(|| Missing::error("endpoint did not answer with HTTP/1.x"))?;
    if !(200..300).contains(&head.status) {
        return Err(Missing::error(format!("endpoint answered HTTP {} (redirects are not followed)", head.status)));
    }
    conn.set_deadline(phase_end);
    let t0 = Instant::now();
    // Chunked bodies are decoded so framing bytes never count as throughput.
    let mut chunks = head.chunked.then(ChunkedDecoder::new);
    let mut total = match chunks.as_mut() {
        Some(d) => d.feed(&rest),
        None => rest.len() as u64,
    };
    if chunks.as_ref().is_some_and(ChunkedDecoder::is_malformed) {
        return Err(Missing::error("download failed: malformed chunked encoding"));
    }
    let mut marks: Vec<(u64, u64)> = vec![(0, total)];
    let mut last_mark = t0;
    let mut buf = vec![0_u8; 64 * 1024];
    let stopped_by = loop {
        if total >= caps.bytes {
            break StopReason::ByteCap;
        }
        if head.content_length.is_some_and(|cl| total >= cl) || chunks.as_ref().is_some_and(ChunkedDecoder::is_complete)
        {
            break StopReason::Completed;
        }
        match conn.read(&mut buf) {
            Ok(0) => {
                // EOF is a clean end only for a close-delimited body; with a known length it must have arrived.
                let complete = match (&chunks, head.content_length) {
                    (Some(d), _) => d.is_complete(),
                    (None, Some(cl)) => total >= cl,
                    (None, None) => true,
                };
                break if complete { StopReason::Completed } else { StopReason::ConnectionClosedEarly };
            }
            Ok(n) => {
                total = match chunks.as_mut() {
                    Some(d) => {
                        d.feed(&buf[..n]);
                        if d.is_malformed() {
                            return Err(Missing::error("download failed: malformed chunked encoding"));
                        }
                        d.payload_bytes()
                    }
                    None => total + n as u64,
                };
                counter.store(total, Ordering::Relaxed);
                if last_mark.elapsed() >= caps.bin {
                    last_mark = Instant::now();
                    marks.push((u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX), total));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break StopReason::TimeCap,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => break StopReason::Cancelled,
            Err(e) => return Err(Missing::error(format!("download interrupted: {e}"))),
        }
    };
    let duration = t0.elapsed();
    marks.push((u64::try_from(duration.as_millis()).unwrap_or(u64::MAX), total));
    Ok(TransferOutcome { host: url.host.clone(), bytes: total, duration, marks, stopped_by, stages, unacked: 0 })
}

fn do_upload(
    url: &Url,
    opts: &StageOptions,
    caps: &Caps,
    cancel: &CancelToken,
    counter: &AtomicU64,
) -> Result<TransferOutcome, Missing> {
    let phase_end = Instant::now() + Duration::from_secs_f64(caps.secs);
    let chunk: Vec<u8> = (0..32 * 1024_usize).map(|i| (i % 251) as u8).collect();
    let t0 = Instant::now();
    let (mut acked, mut written_total, mut unacked) = (0_u64, 0_u64, 0_u64);
    let mut marks: Vec<(u64, u64)> = vec![(0, 0)];
    let mut last_mark = t0;
    let mut first_stages: Option<StageReport> = None;
    let mut last_ack = t0;
    let mut next_size: u64 = 256 * 1024;
    let stopped_by = loop {
        if cancel.is_cancelled() {
            break StopReason::Cancelled;
        }
        let remaining_bytes = caps.bytes.saturating_sub(acked);
        if remaining_bytes < 64 * 1024 {
            break StopReason::ByteCap;
        }
        let remaining_time = phase_end.saturating_duration_since(Instant::now());
        if remaining_time < Duration::from_millis(200) {
            break StopReason::TimeCap;
        }
        let size = next_size.clamp(64 * 1024, 8 * 1024 * 1024).min(remaining_bytes);
        let (conn, stages) = establish(url, opts, cancel);
        if first_stages.is_none() {
            first_stages = Some(stages.clone());
        }
        let Some(mut conn) = conn else {
            if acked == 0 {
                return Err(fail_stage(&stages));
            }
            break StopReason::TimeCap;
        };
        conn.set_deadline(phase_end + Duration::from_secs(2));
        let req_start = Instant::now();
        if conn.write_all(&build_request(Method::Post, url, Some(size))).is_err() {
            if acked == 0 {
                return Err(Missing::error("sending the upload request failed"));
            }
            break StopReason::TimeCap;
        }
        let mut sent = 0_u64;
        let mut aborted: Option<StopReason> = None;
        while sent < size {
            if Instant::now() >= phase_end {
                aborted = Some(StopReason::TimeCap);
                break;
            }
            let n = usize::try_from((size - sent).min(chunk.len() as u64)).unwrap_or(chunk.len());
            match conn.write(&chunk[..n]) {
                Ok(w) => {
                    sent += w as u64;
                    written_total += w as u64;
                    counter.store(written_total, Ordering::Relaxed);
                    if last_mark.elapsed() >= caps.bin {
                        last_mark = Instant::now();
                        marks.push((u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX), written_total));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    aborted = Some(StopReason::Cancelled);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    aborted = Some(StopReason::TimeCap);
                    break;
                }
                Err(e) => {
                    if acked == 0 {
                        return Err(Missing::error(format!("upload failed: {e}")));
                    }
                    aborted = Some(StopReason::TimeCap);
                    break;
                }
            }
        }
        if let Some(why) = aborted {
            unacked += sent;
            break why;
        }
        let _ = conn.flush();
        match read_head(&mut conn) {
            Ok((_, head, _)) => match parse_response_head(&head) {
                Some(h) if (200..300).contains(&h.status) => {
                    acked += size;
                    last_ack = Instant::now();
                    let secs = req_start.elapsed().as_secs_f64().max(0.001);
                    let rate = size as f64 / secs;
                    next_size = (rate * phase_end.saturating_duration_since(Instant::now()).as_secs_f64() * 0.4) as u64;
                }
                Some(h) => return Err(Missing::error(format!("endpoint answered HTTP {} to the upload", h.status))),
                None => return Err(Missing::error("endpoint did not answer the upload with HTTP/1.x")),
            },
            Err(e) => {
                if acked == 0 {
                    return Err(Missing::error(format!("no response to the upload: {e}")));
                }
                unacked += size;
                break if e == "cancelled" { StopReason::Cancelled } else { StopReason::TimeCap };
            }
        }
    };
    marks.push((u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX), written_total));
    if acked == 0 {
        return Err(Missing::with_detail(
            Unavailable::NotSampled,
            "no upload request was acknowledged before the limits were reached",
        ));
    }
    let stopped_by =
        if stopped_by == StopReason::ByteCap || acked >= caps.bytes { StopReason::ByteCap } else { stopped_by };
    Ok(TransferOutcome {
        host: url.host.clone(),
        bytes: acked,
        duration: last_ack.duration_since(t0),
        marks,
        stopped_by,
        stages: first_stages.ok_or_else(|| Missing::error("no upload connection was attempted"))?,
        unacked,
    })
}

/// Per-probe timeout of the latency series (see `phase_probe`); the lower bound reported for a phase in which
/// every probe was lost.
const LOADED_PROBE_TIMEOUT_MS: f64 = 1000.0;

fn compute_responsiveness(
    idle: &[IdleLatency],
    download: &Reading<DirectionResult>,
    upload: &Reading<DirectionResult>,
) -> Reading<Responsiveness> {
    // Every loaded series that sent probes counts, including one that lost them all: dropping it would turn
    // "the destination went dark under load" into a flattering gateway-only score.
    let series = |role: ProbeRole| -> Vec<(ThroughputPhase, &LatencySummary)> {
        [(ThroughputPhase::Download, download), (ThroughputPhase::Upload, upload)]
            .into_iter()
            .filter_map(|(phase, r)| {
                let l = r.value()?.loaded.iter().find(|l| l.role == role)?;
                (l.run.summary.sent > 0).then_some((phase, &l.run.summary))
            })
            .collect()
    };
    let idle_p50 = |role: ProbeRole| idle.iter().find(|i| i.role == role)?.run.summary.p50_ms.value().copied();
    // The basis is the destination whenever it has an idle baseline and any loaded probes, answered or not.
    let basis = [ProbeRole::Destination, ProbeRole::Gateway]
        .into_iter()
        .find(|role| idle_p50(*role).is_some() && !series(*role).is_empty());
    let Some(basis) = basis else {
        return Reading::missing_with(
            Unavailable::NotSampled,
            "needs idle latency plus latency under load to at least one target; one of them had no probes or no answered idle probes",
        );
    };
    let base_idle = idle_p50(basis).unwrap_or(0.0);
    let loaded = series(basis);
    let lost_all_phases: Vec<ThroughputPhase> =
        loaded.iter().filter(|(_, s)| s.received == 0).map(|(p, _)| *p).collect();
    // The worst phase is a total-loss phase if any, else the one with the highest median.
    let answered_worst = loaded
        .iter()
        .filter(|(_, s)| s.p50_ms.is_value())
        .max_by(|a, b| {
            a.1.p50_ms.value().copied().unwrap_or(0.0).total_cmp(&b.1.p50_ms.value().copied().unwrap_or(0.0))
        })
        .map(|(p, s)| (*p, s.p50_ms.value().copied().unwrap_or(0.0)));
    let (phase, loaded_p50) = match (lost_all_phases.first(), answered_worst) {
        (Some(p), _) => (*p, LOADED_PROBE_TIMEOUT_MS.max(answered_worst.map_or(0.0, |(_, v)| v))),
        (None, Some((p, v))) => (p, v),
        (None, None) => unreachable!("a series with sent > 0 either answered or lost everything"),
    };
    // Loss is the maximum over every loaded series of both targets, not just the slowest phase of the basis.
    let loss = [ProbeRole::Destination, ProbeRole::Gateway]
        .into_iter()
        .flat_map(series)
        .map(|(_, s)| s.loss_pct.value().copied().unwrap_or(if s.received == 0 { 100.0 } else { 0.0 }))
        .fold(0.0_f64, f64::max);
    let added = (loaded_p50 - base_idle).max(0.0);
    let grade = if added >= 100.0 || loss >= 2.0 || !lost_all_phases.is_empty() {
        Grade::Poor
    } else if added >= 30.0 {
        Grade::Fair
    } else {
        Grade::Good
    };
    Reading::Value(Responsiveness {
        basis,
        worst_phase: phase,
        idle_p50_ms: base_idle,
        loaded_p50_ms: loaded_p50,
        added_ms: added,
        // Sub-0.1 ms medians are below timer resolution; clamp so the figure stays finite and serialisable.
        rpm: 60_000.0 / loaded_p50.max(0.1),
        loaded_loss_pct: loss,
        lost_all_phases,
        grade,
    })
}

fn score(name: &str, value: f64, unit: &str, higher: bool) -> Option<Score> {
    value.is_finite().then(|| Score { name: name.to_string(), value, unit: unit.to_string(), higher_is_better: higher })
}

impl hypsicare_core::DiagnosticTest for NetThroughputTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        let unsupported = |spec: &TestSpec, why: String| {
            TestResult::with_verdict(
                run.clone(),
                spec.clone(),
                started,
                Timestamp::now(),
                Verdict::Unsupported { reason: why },
            )
        };
        if self.config.download_url.is_none() && self.config.upload_url.is_none() {
            return unsupported(
                &self.spec,
                "no endpoint configured: set a download URL and/or an upload URL. Nothing was contacted.".to_string(),
            );
        }
        for (what, u) in [("download", &self.config.download_url), ("upload", &self.config.upload_url)] {
            if let Some(Err(e)) = u.as_deref().map(Url::parse) {
                return unsupported(&self.spec, format!("{what} URL rejected: {e}. Nothing was contacted."));
            }
        }
        let report = self.run_report(&run, cancel, sink);
        let any_ok = report.download.is_value() || report.upload.is_value();
        // Problems that make a "completed" run untrustworthy: a configured direction that failed outright while
        // the other worked, and a download the server cut short.
        let mut problems: Vec<(String, String, String)> = Vec::new();
        for (name, configured, r) in [
            ("download", self.config.download_url.is_some(), &report.download),
            ("upload", self.config.upload_url.is_some(), &report.upload),
        ] {
            if let (true, Some(m)) = (configured, r.missing_reason()) {
                problems.push((name.to_string(), "transfer completes".to_string(), format!("failed: {}", m.detail)));
            }
            if let Some(d) = r.value().filter(|d| d.stopped_by == StopReason::ConnectionClosedEarly) {
                problems.push((
                    name.to_string(),
                    "complete body".to_string(),
                    format!("connection closed early after {} bytes", d.bytes),
                ));
            }
        }
        let verdict = if report.cancelled {
            Verdict::Interrupted { reason: "cancelled by user".to_string() }
        } else if !any_ok {
            let why = report
                .download
                .missing_reason()
                .or(report.upload.missing_reason())
                .map(|m| m.detail.clone())
                .unwrap_or_default();
            Verdict::Failed { reason: format!("no transfer completed: {why}") }
        } else if problems.is_empty() {
            Verdict::CompletedNoErrors
        } else {
            Verdict::ProblemsDetected { count: problems.len() as u64 }
        };
        sink.progress(TestProgress {
            run: run.clone(),
            ts: Timestamp::now(),
            fraction: Some(1.0),
            phase: "done".to_string(),
            // Transfer problems are not deterministic known-answer mismatches, so they are not "errors" here.
            errors: 0,
            metrics: Vec::new(),
        });
        let mut res = TestResult::with_verdict(run, self.spec.clone(), report.started, report.ended, verdict);
        for (name, expected, actual) in &problems {
            res.findings.push(Finding {
                id: format!("net.throughput.{name}"),
                title: format!("{name} transfer problem"),
                confidence: Confidence::Verified,
                severity: Severity::Warning,
                summary: format!("{name}: expected {expected}, but {actual}"),
                evidence: Vec::new(),
                missing: Vec::new(),
                next_tests: vec!["Repeat the transfer, or run the guided network test to locate the fault".to_string()],
                novelty: Novelty::New,
            });
            res.notes.push(format!("{name}: expected {expected}, but {actual}"));
        }
        let mut scores: Vec<Option<Score>> = Vec::new();
        for (name, d) in [("download", report.download.value()), ("upload", report.upload.value())] {
            if let Some(d) = d {
                scores.push(score(&format!("{name}.mean"), d.mean_bits_per_sec / 1e6, "Mbit/s", true));
                scores.push(score(&format!("{name}.peak"), d.peak_bits_per_sec / 1e6, "Mbit/s", true));
                scores.push(score(&format!("{name}.bytes"), d.bytes as f64, "B", true));
                for l in &d.loaded {
                    let tag = match l.role {
                        ProbeRole::Gateway => "gateway",
                        ProbeRole::Destination => "destination",
                    };
                    if let Some(v) = l.run.summary.p50_ms.value() {
                        scores.push(score(&format!("{name}.loaded_rtt_p50.{tag}"), *v, "ms", false));
                    }
                    if let Some(v) = l.run.summary.loss_pct.value() {
                        scores.push(score(&format!("{name}.loaded_loss.{tag}"), *v, "%", false));
                    }
                }
            }
        }
        for i in &report.idle {
            let tag = match i.role {
                ProbeRole::Gateway => "gateway",
                ProbeRole::Destination => "destination",
            };
            if let Some(v) = i.run.summary.p50_ms.value() {
                scores.push(score(&format!("idle_rtt_p50.{tag}"), *v, "ms", false));
            }
        }
        if let Some(r) = report.responsiveness.value() {
            scores.push(score("responsiveness.rpm", r.rpm, "RPM", true));
            scores.push(score("responsiveness.added_latency", r.added_ms, "ms", false));
        }
        res.scores = scores.into_iter().flatten().collect();
        if let Some(r) = report.responsiveness.value() {
            res.notes.push(format!(
                "responsiveness {:?}: +{:.0} ms under {:?} load ({:.0} RPM, basis {:?})",
                r.grade, r.added_ms, r.worst_phase, r.rpm, r.basis
            ));
        } else if let Some(m) = report.responsiveness.missing_reason() {
            res.notes.push(format!("responsiveness not computed: {}", m.detail));
        }
        for (n, r) in [("download", &report.download), ("upload", &report.upload)] {
            if let Some(m) = r.missing_reason() {
                res.notes.push(format!("{n}: {}", m.detail));
            }
            if let Some(d) = r.value() {
                let tls = d
                    .stages
                    .tls
                    .as_ref()
                    .map_or(String::new(), |t| format!(", TLS {}", t.version.value().map_or("?", String::as_str)));
                res.notes.push(format!(
                    "{n}: {} bytes in {:.0} ms, stopped by {:?}{tls}",
                    d.bytes, d.duration_ms, d.stopped_by
                ));
            }
        }
        res.notes.extend(report.notes.iter().cloned());
        self.last = Some(report);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{ProbeResult, ScriptedProber};
    use crate::testkit::{FakeDns, HttpKnobs, TcpServer, TestPki, http_handler};
    use hypsicare_core::{DiagnosticTest, NullSink, ScriptedCommandRunner};
    use std::net::Ipv4Addr;

    /// A root that does not exist: every `/proc`, `/etc` read is `Unavailable`, so nothing is discovered.
    fn env() -> (SysRoot, Arc<ScriptedCommandRunner>) {
        (SysRoot::new("/nonexistent-hypsicare-test-root"), Arc::new(ScriptedCommandRunner::new()))
    }

    fn cfg() -> ThroughputConfig {
        ThroughputConfig {
            idle_secs: 0.5,
            max_secs_per_direction: 2.0,
            max_bytes_per_direction: 512 * 1024,
            probe_interval_ms: 50,
            bin_ms: 100,
            probe_method: ProbeMethod::Tcp,
            trust: TrustConfig { use_system_roots: false, extra_roots_pem: Vec::new() },
            ..ThroughputConfig::default()
        }
    }

    fn test_for(c: ThroughputConfig) -> NetThroughputTest {
        let (root, runner) = env();
        NetThroughputTest::with_environment(c, root, runner)
    }

    fn rtt_script(ms: u64) -> Box<dyn Prober> {
        Box::new(ScriptedProber::new(vec![ProbeResult::Reply(Duration::from_millis(ms))]))
    }

    #[test]
    fn nothing_is_contacted_without_an_endpoint() {
        let srv = TcpServer::start(|_| {});
        let mut t = test_for(cfg());
        let r = t.run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Unsupported { ref reason } if reason.contains("Nothing was contacted")),
            "{:?}",
            r.verdict
        );
        assert_eq!(srv.accepted.load(Ordering::Relaxed), 0);
        // A rejected URL is also refused before any network activity.
        let mut t = test_for(ThroughputConfig { download_url: Some("ftp://x/".into()), ..cfg() });
        assert!(matches!(t.run(&CancelToken::new(), &NullSink).verdict, Verdict::Unsupported { .. }));
    }

    #[test]
    fn download_rate_is_measured_and_capped_by_bytes() {
        let knobs = Arc::new(HttpKnobs::default());
        knobs.rate_bps.store(2_000_000, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs));
        let c = ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/104857600", srv.addr().port())),
            max_bytes_per_direction: 1_000_000,
            ..cfg()
        };
        let mut t = test_for(c);
        let res = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(res.verdict, Verdict::CompletedNoErrors, "{:?}", res.notes);
        let d = t.last_report().unwrap().download.value().unwrap().clone();
        assert_eq!(d.stopped_by, StopReason::ByteCap);
        assert!(d.bytes >= 1_000_000 && d.bytes <= 1_000_000 + 80 * 1024, "{}", d.bytes);
        let mbps = d.mean_bits_per_sec / 1e6;
        assert!((10.0..=20.0).contains(&mbps), "expected about 16 Mbit/s, got {mbps}");
        assert!(d.points.len() >= 3 && d.peak_bits_per_sec >= d.mean_bits_per_sec * 0.9);
        assert!(res.scores.iter().any(|s| s.name == "download.mean" && s.value > 5.0));
        assert!(d.stages.failed_stage.is_none());
    }

    #[test]
    fn time_cap_stops_a_slow_transfer() {
        let knobs = Arc::new(HttpKnobs::default());
        knobs.rate_bps.store(100_000, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs));
        let c = ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/50000000", srv.addr().port())),
            max_secs_per_direction: 1.0,
            max_bytes_per_direction: HARD_MAX_BYTES,
            ..cfg()
        };
        let mut t = test_for(c);
        let t0 = Instant::now();
        t.run(&CancelToken::new(), &NullSink);
        assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
        let d = t.last_report().unwrap().download.value().unwrap().clone();
        assert_eq!(d.stopped_by, StopReason::TimeCap);
        assert!((d.duration_ms - 1000.0).abs() < 400.0, "{}", d.duration_ms);
        assert!(d.bytes < 400_000);
    }

    #[test]
    fn upload_counts_only_acknowledged_bytes() {
        let knobs = Arc::new(HttpKnobs::default());
        knobs.rate_bps.store(1_000_000, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs.clone()));
        let c = ThroughputConfig {
            upload_url: Some(format!("http://127.0.0.1:{}/upload", srv.addr().port())),
            max_bytes_per_direction: 400_000,
            ..cfg()
        };
        let mut t = test_for(c);
        let res = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(res.verdict, Verdict::CompletedNoErrors, "{:?}", res.notes);
        let u = t.last_report().unwrap().upload.value().unwrap().clone();
        assert!(u.bytes >= 256 * 1024 && u.bytes <= 400_000, "{}", u.bytes);
        assert_eq!(
            u.bytes + u.unacknowledged_bytes,
            knobs.uploaded.load(Ordering::Relaxed).max(u.bytes),
            "server saw {} bytes",
            knobs.uploaded.load(Ordering::Relaxed)
        );
        let mbps = u.mean_bits_per_sec / 1e6;
        assert!((3.0..=12.0).contains(&mbps), "expected about 8 Mbit/s, got {mbps}");
    }

    #[test]
    fn https_download_with_test_root_and_untrusted_failure() {
        let dns = FakeDns::start(&[("tls.test", Ipv4Addr::LOCALHOST)]);
        let pki = TestPki::new(&["tls.test"]);
        let srv = TcpServer::start_tls(&pki, http_handler(Arc::new(HttpKnobs::default())));
        let url = format!("https://tls.test:{}/bytes/200000", srv.addr().port());
        let mut c = ThroughputConfig { download_url: Some(url), dns_servers: vec![dns.addr()], ..cfg() };
        c.trust.extra_roots_pem = vec![pki.cert_pem()];
        let mut t = test_for(c.clone());
        let res = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(res.verdict, Verdict::CompletedNoErrors, "{:?}", res.notes);
        let d = t.last_report().unwrap().download.value().unwrap().clone();
        assert_eq!(d.bytes, 200_000);
        assert_eq!(d.stopped_by, StopReason::Completed);
        assert!(d.stages.tls.as_ref().unwrap().verified);
        // Without the root the transfer is refused and the reason is data.
        c.trust.extra_roots_pem.clear();
        let mut t = test_for(c);
        let res = t.run(&CancelToken::new(), &NullSink);
        assert!(matches!(res.verdict, Verdict::Failed { ref reason } if reason.contains("TLS")), "{:?}", res.verdict);
    }

    #[test]
    fn responsiveness_compares_idle_and_loaded_latency() {
        let knobs = Arc::new(HttpKnobs::default());
        knobs.rate_bps.store(2_000_000, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs));
        let c = ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/10000000", srv.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            max_bytes_per_direction: 700_000,
            ..cfg()
        };
        let factory: PhaseProberFactory =
            Arc::new(|_, _, phase| Some(rtt_script(if phase == ThroughputPhase::Idle { 10 } else { 85 })));
        let mut t = test_for(c).with_prober_factory(factory);
        let res = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(res.verdict, Verdict::CompletedNoErrors);
        let r = t.last_report().unwrap().responsiveness.value().unwrap().clone();
        assert_eq!(r.basis, ProbeRole::Destination);
        assert_eq!(r.worst_phase, ThroughputPhase::Download);
        assert!((r.added_ms - 75.0).abs() < 1.0, "{}", r.added_ms);
        assert_eq!(r.grade, Grade::Fair);
        assert!((r.rpm - 60_000.0 / 85.0).abs() < 1.0);
        assert!(res.scores.iter().any(|s| s.name == "responsiveness.rpm"));
        let rep = t.last_report().unwrap();
        assert_eq!(rep.idle.len(), 2, "gateway and destination are both probed idle");
        assert!(rep.download.value().unwrap().loaded.iter().all(|l| l.run.summary.sent > 3));
    }

    // ---- regressions for the review of the throughput test ---------------------------------------------------

    fn synth_run(rtts: &[Option<f64>]) -> ProbeRun {
        let samples: Vec<crate::stats::ProbeSample> = rtts
            .iter()
            .enumerate()
            .map(|(i, r)| crate::stats::ProbeSample { at_ms: i as u64 * 50, rtt_ms: *r })
            .collect();
        ProbeRun {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            method: crate::probe::ProbeMethodUsed::Custom,
            method_note: String::new(),
            summary: summarize(&samples),
            outages: find_outages(&samples, 3),
            samples,
            samples_thinned: false,
            refused: 0,
            unreachable: 0,
            local_errors: vec![],
        }
    }

    fn synth_stages() -> StageReport {
        StageReport {
            host: "h".into(),
            port: 80,
            tls_requested: false,
            stages: vec![],
            addresses: vec![],
            connected_addr: None,
            tls: None,
            http_status: None,
            failed_stage: None,
            notes: vec![],
            dns_attempts: vec![],
        }
    }

    fn synth_dir(loaded: Vec<(ProbeRole, Vec<Option<f64>>)>) -> Reading<DirectionResult> {
        Reading::Value(DirectionResult {
            host: "h".into(),
            bytes: 1,
            duration_ms: 1.0,
            mean_bits_per_sec: 8.0,
            peak_bits_per_sec: 8.0,
            points: vec![],
            stopped_by: StopReason::Completed,
            stages: synth_stages(),
            unacknowledged_bytes: 0,
            loaded: loaded.into_iter().map(|(role, r)| LoadedLatency { role, run: synth_run(&r) }).collect(),
        })
    }

    fn synth_idle(ms: f64) -> Vec<IdleLatency> {
        [ProbeRole::Gateway, ProbeRole::Destination]
            .into_iter()
            .map(|role| IdleLatency { role, run: synth_run(&[Some(ms); 20]) })
            .collect()
    }

    #[test]
    fn total_loss_of_the_destination_under_load_is_poor_not_hidden_behind_the_gateway() {
        let dl = synth_dir(vec![(ProbeRole::Gateway, vec![Some(10.0); 20]), (ProbeRole::Destination, vec![None; 20])]);
        let r = compute_responsiveness(&synth_idle(10.0), &dl, &Reading::missing(Unavailable::NotPresent))
            .into_value()
            .unwrap();
        assert_eq!(r.basis, ProbeRole::Destination, "must not silently switch to the gateway");
        assert_eq!(r.grade, Grade::Poor);
        assert!((r.loaded_loss_pct - 100.0).abs() < 1e-9, "{}", r.loaded_loss_pct);
        assert_eq!(r.lost_all_phases, vec![ThroughputPhase::Download]);
        assert!(r.loaded_p50_ms >= LOADED_PROBE_TIMEOUT_MS && r.rpm.is_finite());
    }

    #[test]
    fn loss_in_the_phase_that_is_not_slowest_still_grades_the_run() {
        // Download: p50 40 ms, no loss. Upload: p50 35 ms, 30% loss.
        let dl = synth_dir(vec![(ProbeRole::Destination, vec![Some(40.0); 20])]);
        let mut up_series: Vec<Option<f64>> = vec![Some(35.0); 14];
        up_series.extend(vec![None; 6]);
        let ul = synth_dir(vec![(ProbeRole::Destination, up_series)]);
        let r = compute_responsiveness(&synth_idle(10.0), &dl, &ul).into_value().unwrap();
        assert_eq!(r.worst_phase, ThroughputPhase::Download, "slowest median is still reported");
        assert!((r.loaded_loss_pct - 30.0).abs() < 1e-9);
        assert_eq!(r.grade, Grade::Poor, "30% loss under load must not be graded Fair");
        // And a clean run stays Fair/Good by latency alone.
        let clean = compute_responsiveness(
            &synth_idle(10.0),
            &dl,
            &synth_dir(vec![(ProbeRole::Destination, vec![Some(35.0); 20])]),
        )
        .into_value()
        .unwrap();
        assert_eq!(clean.grade, Grade::Fair);
    }

    #[test]
    fn destination_blackout_under_load_through_the_whole_test() {
        let knobs = Arc::new(HttpKnobs::default());
        knobs.rate_bps.store(2_000_000, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs));
        let c = ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/10000000", srv.addr().port())),
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            max_bytes_per_direction: 700_000,
            ..cfg()
        };
        let factory: PhaseProberFactory = Arc::new(|role, _, phase| match (role, phase) {
            (ProbeRole::Destination, ThroughputPhase::Download) => {
                Some(Box::new(ScriptedProber::new(vec![ProbeResult::Timeout])) as Box<dyn Prober>)
            }
            _ => Some(rtt_script(10)),
        });
        let mut t = test_for(c).with_prober_factory(factory);
        let res = t.run(&CancelToken::new(), &NullSink);
        let r = t.last_report().unwrap().responsiveness.value().unwrap().clone();
        assert_eq!((r.basis, r.grade), (ProbeRole::Destination, Grade::Poor), "{r:?}");
        assert!(res.notes.iter().any(|n| n.contains("Poor")));
    }

    /// A server that answers with a chunked body of `chunks` x 1000 bytes, with or without the final chunk.
    fn chunked_server(chunks: usize, finish: bool) -> TcpServer {
        TcpServer::start(move |s| {
            let mut head = Vec::new();
            let mut b = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if !matches!(s.read(&mut b), Ok(1)) {
                    return;
                }
                head.push(b[0]);
            }
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
            for _ in 0..chunks {
                let _ = s.write_all(b"3E8\r\n");
                let _ = s.write_all(&[0x5A; 1000]);
                let _ = s.write_all(b"\r\n");
            }
            if finish {
                let _ = s.write_all(b"0\r\n\r\n");
            }
        })
    }

    #[test]
    fn chunked_framing_bytes_are_not_counted_and_truncation_is_detected() {
        let srv = chunked_server(20, true);
        let mut t = test_for(ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/x", srv.addr().port())),
            ..cfg()
        });
        let res = t.run(&CancelToken::new(), &NullSink);
        let d = t.last_report().unwrap().download.value().unwrap().clone();
        assert_eq!(d.bytes, 20_000, "payload only, no chunk-size lines or terminators");
        assert_eq!(d.stopped_by, StopReason::Completed);
        assert_eq!(res.verdict, Verdict::CompletedNoErrors);

        let cut = chunked_server(20, false);
        let mut t = test_for(ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/x", cut.addr().port())),
            ..cfg()
        });
        let res = t.run(&CancelToken::new(), &NullSink);
        let d = t.last_report().unwrap().download.value().unwrap().clone();
        assert_eq!(d.stopped_by, StopReason::ConnectionClosedEarly);
        assert_eq!(d.bytes, 20_000);
        assert!(matches!(res.verdict, Verdict::ProblemsDetected { count: 1 }), "{:?}", res.verdict);
    }

    #[test]
    fn a_download_the_server_cuts_short_is_not_a_clean_completion() {
        let knobs = Arc::new(HttpKnobs::default());
        let origin = TcpServer::start(http_handler(knobs));
        let proxy = crate::testkit::LossyTcpProxy::start(origin.addr());
        proxy.knobs.cut_after_bytes.store(100_000, Ordering::Relaxed);
        let sink = hypsicare_core::CollectingSink::new();
        let mut t = test_for(ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/4000000", proxy.addr().port())),
            max_bytes_per_direction: HARD_MAX_BYTES,
            ..cfg()
        });
        let res = t.run(&CancelToken::new(), &sink);
        let d = t.last_report().unwrap().download.value().unwrap().clone();
        assert_eq!(d.stopped_by, StopReason::ConnectionClosedEarly, "{d:?}");
        assert!(d.bytes < 4_000_000 && d.bytes > 0);
        assert!(matches!(res.verdict, Verdict::ProblemsDetected { count: 1 }), "{:?}", res.verdict);
        assert!(res.mismatches.is_empty() && sink.mismatches().is_empty(), "not a known-answer mismatch");
        assert_eq!(sink.progress_events().last().unwrap().errors, 0);
        assert_eq!(res.findings.len(), 1);
        assert!(res.findings[0].summary.contains("closed early"), "{:?}", res.findings);
    }

    #[test]
    fn one_failed_direction_is_not_a_clean_pass() {
        let origin = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let mut t = test_for(ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/200000", origin.addr().port())),
            // The server answers 404 to this path on POST, so the configured upload direction fails outright.
            upload_url: Some(format!("http://127.0.0.1:{}/nope", origin.addr().port())),
            max_bytes_per_direction: 200_000,
            ..cfg()
        });
        let res = t.run(&CancelToken::new(), &NullSink);
        let rep = t.last_report().unwrap();
        assert!(rep.download.is_value() && rep.upload.is_unavailable(), "{:?}", rep.upload);
        assert!(matches!(res.verdict, Verdict::ProblemsDetected { count: 1 }), "{:?}", res.verdict);
        assert_eq!(res.findings[0].id, "net.throughput.upload");
        assert!(res.mismatches.is_empty());
    }

    #[test]
    fn responsiveness_needs_both_idle_and_loaded_data() {
        assert!(
            compute_responsiveness(
                &[],
                &Reading::missing(Unavailable::NotPresent),
                &Reading::missing(Unavailable::NotPresent)
            )
            .is_unavailable()
        );
    }

    #[test]
    fn cancel_during_download_is_prompt() {
        let knobs = Arc::new(HttpKnobs::default());
        knobs.rate_bps.store(50_000, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs));
        let c = ThroughputConfig {
            download_url: Some(format!("http://127.0.0.1:{}/bytes/90000000", srv.addr().port())),
            max_secs_per_direction: 30.0,
            max_bytes_per_direction: HARD_MAX_BYTES,
            idle_secs: 0.5,
            ..cfg()
        };
        let mut t = test_for(c);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(900));
            c2.cancel();
        });
        let t0 = Instant::now();
        let res = t.run(&cancel, &NullSink);
        h.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(1700), "{:?}", t0.elapsed());
        assert!(matches!(res.verdict, Verdict::Interrupted { .. }));
    }

    #[test]
    fn config_roundtrips_and_clamps() {
        let c = ThroughputConfig { max_bytes_per_direction: u64::MAX, max_secs_per_direction: 1e9, ..cfg() };
        let t = test_for(c);
        let caps = t.caps();
        assert_eq!(caps.bytes, HARD_MAX_BYTES);
        assert!((caps.secs - HARD_MAX_SECS).abs() < f64::EPSILON);
        let back = NetThroughputTest::from_spec(t.spec()).unwrap();
        assert_eq!(back.config, t.config);
        let mut bad = TestSpec::new(TestKind::NetThroughput, "x");
        bad.params = serde_json::json!({"idle_secs": "soon"});
        assert!(NetThroughputTest::from_spec(&bad).is_err());
        let c = ThroughputConfig { max_secs_per_direction: f64::NAN, ..cfg() };
        assert!((test_for(c).caps().secs - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn rate_series_from_marks() {
        let p = rates_from_marks(&[(0, 0), (100, 12_500), (200, 37_500), (200, 40_000), (300, 30_000)]);
        assert_eq!(p.len(), 2, "zero-width and decreasing bins are skipped");
        assert!((p[0].bits_per_sec - 1_000_000.0).abs() < 1.0);
        assert!((p[1].bits_per_sec - 2_000_000.0).abs() < 1.0);
    }
}
