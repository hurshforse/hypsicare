//! The synthetic provider behind `--demo` and the tests.
//!
//! Every address is from a documentation range (RFC 5737 `192.0.2.0/24`, `198.51.100.0/24`), every name is
//! made up, nothing touches the machine or the network, and everything is deterministic. The data exercises
//! every data state and both happy and unhappy test outcomes:
//!
//! * the **destination decides the guided outcome**: a name containing `.invalid` fails in the DNS stage
//!   (name not found), one containing `healthy` is a clean run, anything else shows loss that starts at the
//!   gateway; no destination probes the gateway and DNS only;
//! * a **download URL containing `cut`** is closed early by the "server".

use super::provider::{GuidedOutcome, NetProvider, ThroughputOutcome, url_authority};
use hypsicare_core::{
    CancelToken, Missing, Reading, TestKind, TestProgress, TestResult, TestRunId, TestSink, TestSpec, Timestamp,
    Unavailable, Verdict,
};
use hypsicare_net::conclude::{conclude, fault_findings};
use hypsicare_net::conns::{Connection, ProcessRef, Proto, SockState, process_bandwidth};
use hypsicare_net::dns::{DnsOutcome, DnsQueryResult, RecordType};
use hypsicare_net::dnsconf::{DnsConfig, ResolvConf, ResolverManager};
use hypsicare_net::guided::{ProbeRole, ProbeRun, ResolverReport};
use hypsicare_net::iface::{AddrSource, IfAddr, IfCounters, InterfaceInfo, InterfaceKind, OperState};
use hypsicare_net::probe::ProbeMethodUsed;
use hypsicare_net::routes::{DefaultGateway, Route, RouteChange, RouteChangeKind, RouteTable};
use hypsicare_net::stages::{Stage, StageReport, StageResult, StageStatus};
use hypsicare_net::stats::{ProbeSample, find_outages, summarize};
use hypsicare_net::throughput::{
    DirectionResult, Grade, IdleLatency, LoadedLatency, Responsiveness, StopReason, ThroughputPhase, ThroughputPoint,
};
use hypsicare_net::wifi::{WifiInfo, WifiSource};
use hypsicare_net::{GuidedConfig, GuidedReport, NetworkSnapshot, ThroughputConfig, ThroughputReport};
use parking_lot::Mutex;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const GATEWAY: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const RESOLVER_A: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53));
const RESOLVER_B: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 54));
const DEST_ADDR: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

/// The synthetic provider. Cloning shares the call log.
#[derive(Debug, Clone)]
pub(crate) struct DemoNet {
    now_ms: i64,
    delay: Duration,
    fail_snapshot: bool,
    calls: Arc<Mutex<Vec<String>>>,
}

impl DemoNet {
    /// A provider whose "now" is `now_ms` and whose tests finish immediately.
    pub(crate) fn new(now_ms: i64) -> Self {
        Self { now_ms, delay: Duration::ZERO, fail_snapshot: false, calls: Arc::new(Mutex::new(Vec::new())) }
    }

    /// Tests take `delay` (cancel-aware) before they report, so a view can show a running test.
    pub(crate) fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// The snapshot read fails (the tests and the demo's unhappy path for the whole page).
    pub(crate) fn with_failing_snapshot(mut self) -> Self {
        self.fail_snapshot = true;
        self
    }

    fn log(&self, line: String) {
        self.calls.lock().push(line);
    }

    /// Waits `delay` in 20 ms steps; `false` when cancelled meanwhile.
    fn wait(&self, cancel: &CancelToken, sink: &dyn TestSink, run: &TestRunId, what: &str) -> bool {
        let steps = (self.delay.as_millis() / 20).max(1) as u64;
        if self.delay.is_zero() {
            return !cancel.is_cancelled();
        }
        for i in 0..steps {
            if cancel.is_cancelled() {
                return false;
            }
            sink.progress(TestProgress {
                run: run.clone(),
                ts: Timestamp::new(self.now_ms, 0),
                fraction: Some(i as f32 / steps as f32),
                phase: what.to_string(),
                errors: 0,
                metrics: Vec::new(),
            });
            std::thread::sleep(Duration::from_millis(20));
        }
        !cancel.is_cancelled()
    }
}

/// A deterministic pseudo random sequence in `0.0..1.0`.
fn lcg(seed: u64) -> impl FnMut() -> f64 {
    let mut s = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
    move || {
        s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((s >> 33) as f64) / ((1u64 << 31) as f64)
    }
}

fn addr(a: IpAddr, prefix: u8) -> IfAddr {
    IfAddr { address: a, prefix_len: Some(prefix), scope: Some("global".into()), source: AddrSource::FibTrieInferred }
}

fn counters(rx: u64, tx: u64, rx_err: u64, tx_err: u64, rx_drop: u64, tx_drop: u64) -> IfCounters {
    IfCounters {
        rx_bytes: Reading::Value(rx),
        tx_bytes: Reading::Value(tx),
        rx_packets: Reading::Value(rx / 900),
        tx_packets: Reading::Value(tx / 700),
        rx_errors: Reading::Value(rx_err),
        tx_errors: Reading::Value(tx_err),
        rx_dropped: Reading::Value(rx_drop),
        tx_dropped: Reading::Value(tx_drop),
    }
}

fn interfaces() -> Vec<InterfaceInfo> {
    fn virt<T>(why: &str) -> Reading<T> {
        Reading::missing_with(Unavailable::NotPresent, why.to_string())
    }
    let asleep = || Reading::missing_with(Unavailable::Asleep, "runtime-suspended; not woken just to read it");
    vec![
        InterfaceInfo {
            name: "enp5s0".into(),
            kind: InterfaceKind::Ethernet,
            operstate: Reading::Value(OperState::Up),
            carrier: Reading::Value(true),
            carrier_changes: Reading::Value(2),
            speed_mbps: Reading::Value(1000),
            duplex: Reading::Value("full".into()),
            mtu: Reading::Value(1500),
            mac: Reading::Value("02:00:5e:00:53:23".into()),
            driver: Reading::Value("r8169".into()),
            addresses: vec![addr(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 23)), 24)],
            counters: counters(6_700_000_000, 280_000_000, 0, 0, 14, 0),
        },
        InterfaceInfo {
            name: "wlp3s0".into(),
            kind: InterfaceKind::Wifi,
            operstate: Reading::Value(OperState::Up),
            carrier: Reading::Value(true),
            carrier_changes: Reading::Value(7),
            speed_mbps: Reading::missing_with(Unavailable::Unsupported, "a wireless link has no fixed speed"),
            duplex: Reading::missing_with(Unavailable::Unsupported, "a wireless link has no duplex setting"),
            mtu: Reading::Value(1500),
            mac: Reading::Value("02:00:5e:00:53:42".into()),
            driver: Reading::Value("iwlwifi".into()),
            addresses: vec![addr(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 41)), 24)],
            counters: counters(912_000_000, 61_000_000, 3, 1, 22, 4),
        },
        InterfaceInfo {
            name: "wlan0".into(),
            kind: InterfaceKind::Wifi,
            operstate: Reading::Value(OperState::Dormant),
            carrier: Reading::Value(false),
            carrier_changes: Reading::Value(0),
            speed_mbps: Reading::missing_with(Unavailable::Unsupported, "no link, so nothing was negotiated"),
            duplex: Reading::missing_with(Unavailable::Unsupported, "no link, so nothing was negotiated"),
            mtu: Reading::Value(1500),
            mac: Reading::Value("02:00:5e:00:53:77".into()),
            driver: Reading::Value("ath9k".into()),
            addresses: Vec::new(),
            counters: IfCounters {
                rx_bytes: Reading::Value(0),
                tx_bytes: Reading::Value(0),
                rx_packets: Reading::Value(0),
                tx_packets: Reading::Value(0),
                rx_errors: asleep(),
                tx_errors: asleep(),
                rx_dropped: asleep(),
                tx_dropped: asleep(),
            },
        },
        InterfaceInfo {
            name: "docker0".into(),
            kind: InterfaceKind::Bridge,
            operstate: Reading::Value(OperState::Up),
            carrier: Reading::Value(true),
            carrier_changes: Reading::Value(1),
            speed_mbps: virt("a bridge has no link speed"),
            duplex: virt("a bridge has no duplex setting"),
            mtu: Reading::Value(1500),
            mac: Reading::Value("02:00:5e:00:53:ab".into()),
            driver: virt("virtual device"),
            addresses: vec![addr(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 24)],
            counters: counters(12_000, 480_000, 0, 0, 0, 0),
        },
        InterfaceInfo {
            name: "lo".into(),
            kind: InterfaceKind::Loopback,
            operstate: Reading::Value(OperState::Unknown),
            carrier: Reading::Value(true),
            carrier_changes: Reading::Value(0),
            speed_mbps: virt("virtual device"),
            duplex: virt("virtual device"),
            mtu: Reading::Value(65536),
            mac: virt("a loopback device has no hardware address"),
            driver: virt("virtual device"),
            addresses: vec![addr(IpAddr::V4(Ipv4Addr::LOCALHOST), 8)],
            counters: counters(40_000_000, 40_000_000, 0, 0, 0, 0),
        },
    ]
}

fn wifi() -> Vec<WifiInfo> {
    fn iw<T>() -> Reading<T> {
        Reading::missing_with(Unavailable::ServiceAbsent, "iw")
    }
    vec![
        WifiInfo {
            iface: "wlp3s0".into(),
            connected: Reading::Value(true),
            ssid: Reading::Value("demo-network".into()),
            bssid: Reading::Value("02:00:5e:00:53:c1".into()),
            signal_dbm: Reading::Value(-61.0),
            link_quality_pct: Reading::Value(63.0),
            rx_bitrate_mbps: Reading::Value(433.3),
            tx_bitrate_mbps: Reading::Value(390.0),
            frequency_mhz: Reading::Value(5180),
            channel: Reading::Value(36),
            source: WifiSource::Both,
        },
        WifiInfo {
            iface: "wlan0".into(),
            connected: iw(),
            ssid: iw(),
            bssid: iw(),
            signal_dbm: Reading::missing_with(Unavailable::NotPresent, "not associated"),
            link_quality_pct: Reading::missing_with(Unavailable::NotPresent, "not associated"),
            rx_bitrate_mbps: iw(),
            tx_bitrate_mbps: iw(),
            frequency_mhz: iw(),
            channel: iw(),
            source: WifiSource::ProcNetWireless,
        },
    ]
}

fn route(iface: &str, dest: [u8; 4], prefix: u8, gw: Option<IpAddr>, metric: u32) -> Route {
    Route {
        iface: iface.into(),
        destination: IpAddr::V4(Ipv4Addr::from(dest)),
        prefix_len: prefix,
        gateway: gw,
        metric,
        flags: if gw.is_some() { 0x3 } else { 0x1 },
    }
}

fn connection(
    proto: Proto,
    local: ([u8; 4], u16),
    remote: ([u8; 4], u16),
    state: SockState,
    uid: u32,
    owner: Reading<ProcessRef>,
    queues: (u64, u64),
) -> Connection {
    Connection {
        proto,
        local: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(local.0)), local.1),
        remote: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(remote.0)), remote.1),
        state,
        tx_queue: queues.0,
        rx_queue: queues.1,
        uid,
        inode: 1000 + u64::from(local.1),
        owner,
    }
}

fn connections() -> Vec<Connection> {
    let own = |pid: u32, comm: &str| Reading::Value(ProcessRef { pid, comm: comm.into() });
    let other_user = || {
        Reading::missing_with(
            Unavailable::PermissionDenied,
            "the socket belongs to another user; process ownership is readable only by root",
        )
    };
    let closed = || Reading::missing_with(Unavailable::NotPresent, "the socket has no owner any more");
    vec![
        connection(
            Proto::Tcp4,
            ([192, 0, 2, 23], 51234),
            ([198, 51, 100, 7], 443),
            SockState::Established,
            1000,
            own(4242, "demo-browser"),
            (0, 0),
        ),
        connection(
            Proto::Tcp4,
            ([192, 0, 2, 23], 51240),
            ([198, 51, 100, 7], 443),
            SockState::Established,
            1000,
            own(4242, "demo-browser"),
            (0, 0),
        ),
        connection(
            Proto::Tcp4,
            ([192, 0, 2, 23], 40422),
            ([198, 51, 100, 22], 22),
            SockState::Established,
            1000,
            own(5150, "ssh"),
            (16, 0),
        ),
        connection(Proto::Tcp4, ([0, 0, 0, 0], 22), ([0, 0, 0, 0], 0), SockState::Listen, 0, other_user(), (0, 0)),
        connection(Proto::Tcp4, ([127, 0, 0, 1], 631), ([0, 0, 0, 0], 0), SockState::Listen, 0, other_user(), (0, 0)),
        connection(
            Proto::Tcp4,
            ([127, 0, 0, 1], 8384),
            ([0, 0, 0, 0], 0),
            SockState::Listen,
            1000,
            own(3100, "demo-sync"),
            (0, 0),
        ),
        connection(
            Proto::Tcp4,
            ([192, 0, 2, 23], 51002),
            ([198, 51, 100, 90], 443),
            SockState::TimeWait,
            0,
            closed(),
            (0, 0),
        ),
        connection(
            Proto::Tcp4,
            ([192, 0, 2, 23], 51100),
            ([198, 51, 100, 91], 80),
            SockState::CloseWait,
            1000,
            own(4242, "demo-browser"),
            (0, 312),
        ),
        connection(Proto::Udp4, ([0, 0, 0, 0], 5353), ([0, 0, 0, 0], 0), SockState::Close, 1001, other_user(), (0, 0)),
        connection(
            Proto::Udp4,
            ([192, 0, 2, 23], 68),
            ([192, 0, 2, 1], 67),
            SockState::Established,
            0,
            other_user(),
            (0, 0),
        ),
    ]
}

/// The synthetic machine: two Wi-Fi adapters (one associated, one dormant without `iw`), Ethernet, a bridge.
pub(crate) fn demo_snapshot(now_ms: i64) -> NetworkSnapshot {
    let v4 = vec![
        route("enp5s0", [0, 0, 0, 0], 0, Some(GATEWAY), 100),
        route("wlp3s0", [0, 0, 0, 0], 0, Some(GATEWAY), 600),
        route("enp5s0", [192, 0, 2, 0], 24, None, 100),
        route("wlp3s0", [192, 0, 2, 0], 24, None, 600),
        route("docker0", [198, 51, 100, 0], 24, None, 0),
    ];
    NetworkSnapshot {
        taken: Timestamp::new(now_ms, 0),
        interfaces: Reading::Value(interfaces()),
        wifi: Reading::Value(wifi()),
        routes: RouteTable {
            v4: Reading::Value(v4),
            v6: Reading::Unavailable(Missing::error(
                "reading /proc/net/ipv6_route failed: input/output error (synthetic)",
            )),
        },
        default_gateway: Reading::Value(DefaultGateway { address: GATEWAY, iface: "enp5s0".into(), metric: 100 }),
        gateway_mac: Reading::missing_with(Unavailable::NotPresent, "no neighbour entry for the gateway yet"),
        dns: DnsConfig {
            resolv_conf: Reading::Value(ResolvConf {
                nameservers: vec![RESOLVER_A, RESOLVER_B],
                ..ResolvConf::default()
            }),
            manager: ResolverManager::Static,
            upstream: Reading::missing_with(Unavailable::NotPresent, "resolv.conf lists the servers directly"),
            scopes: Default::default(),
        },
        connections: Some(Reading::Value(connections())),
        process_bandwidth: process_bandwidth(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    GatewayLoss,
    Healthy,
    NameNotFound,
}

fn scenario(dest: Option<&str>) -> Scenario {
    match dest {
        Some(d) if d.contains(".invalid") => Scenario::NameNotFound,
        Some(d) if d.contains("healthy") => Scenario::Healthy,
        _ => Scenario::GatewayLoss,
    }
}

/// A probe series: `n` probes `interval_ms` apart, base latency `base` with `spread`, every probe in
/// `lost` (by index range) lost, plus `scattered` single losses.
fn series(
    seed: u64,
    n: u64,
    interval_ms: u64,
    base: f64,
    spread: f64,
    lost: std::ops::Range<u64>,
    scattered: &[u64],
) -> Vec<ProbeSample> {
    let mut r = lcg(seed);
    (0..n)
        .map(|i| {
            let rtt = base + spread * r();
            let drop = lost.contains(&i) || scattered.contains(&i);
            ProbeSample { at_ms: i * interval_ms, rtt_ms: (!drop).then_some(rtt) }
        })
        .collect()
}

fn probe_run(address: IpAddr, method: ProbeMethodUsed, note: &str, samples: Vec<ProbeSample>) -> ProbeRun {
    ProbeRun {
        address,
        method,
        method_note: note.into(),
        summary: summarize(&samples),
        outages: find_outages(&samples, 3),
        samples,
        samples_thinned: false,
        refused: 0,
        unreachable: 0,
        local_errors: Vec::new(),
    }
}

fn resolver(server: IpAddr, seed: u64, lost: std::ops::Range<u64>) -> ResolverReport {
    let samples = series(seed, 20, 1000, 11.0, 9.0, lost, &[]);
    let s = summarize(&samples);
    ResolverReport {
        server: SocketAddr::new(server, 53),
        is_local_stub: false,
        via_gateway: false,
        queries: s.sent,
        answered: s.received,
        timeouts: s.sent - s.received,
        failures: 0,
        summary: s,
        outages: find_outages(&samples, 3),
        query_name: "demo-destination.example".into(),
        nxdomain_hijack: Reading::Value(false),
    }
}

fn stage(stage: Stage, status: StageStatus, ms: Option<f64>, detail: &str) -> StageResult {
    StageResult {
        stage,
        status,
        elapsed_ms: ms.map_or_else(|| Reading::missing_with(Unavailable::NotSampled, "stage not run"), Reading::Value),
        detail: detail.into(),
    }
}

fn stage_report(host: &str, tls: bool, nx: bool, resolver_addr: SocketAddr) -> StageReport {
    let (stages, failed, addresses, connected) = if nx {
        (
            vec![
                stage(Stage::Dns, StageStatus::Failed, Some(31.4), "the name does not exist (NXDOMAIN)"),
                stage(Stage::Tcp, StageStatus::Skipped, None, "no address to connect to"),
                stage(Stage::Tls, StageStatus::Skipped, None, "no connection"),
                stage(Stage::FirstByte, StageStatus::Skipped, None, "no connection"),
            ],
            Some(Stage::Dns),
            Vec::new(),
            None,
        )
    } else {
        (
            vec![
                stage(Stage::Dns, StageStatus::Ok, Some(14.2), "1 address"),
                stage(Stage::Tcp, StageStatus::Ok, Some(22.8), "connected"),
                stage(Stage::Tls, StageStatus::Ok, Some(61.5), "TLS 1.3"),
                stage(Stage::FirstByte, StageStatus::Ok, Some(48.9), "HTTP 200"),
            ],
            None,
            vec![DEST_ADDR],
            Some(DEST_ADDR),
        )
    };
    StageReport {
        host: host.into(),
        port: if tls { 443 } else { 80 },
        tls_requested: tls,
        stages,
        addresses,
        connected_addr: connected,
        tls: None,
        http_status: (!nx).then_some(200),
        failed_stage: failed,
        notes: vec!["synthetic demo data".into()],
        dns_attempts: if nx {
            vec![DnsQueryResult {
                server: resolver_addr,
                name: host.into(),
                qtype: RecordType::A,
                elapsed_ms: 31.4,
                outcome: DnsOutcome::NxDomain,
                answers: Vec::new(),
                truncated: false,
            }]
        } else {
            Vec::new()
        },
    }
}

fn demo_guided(now_ms: i64, cfg: &GuidedConfig) -> GuidedReport {
    let dest = cfg.destination.as_deref();
    let sc = scenario(dest);
    let secs = cfg.duration_secs.clamp(2.0, 300.0);
    let interval = cfg.probe_interval_ms.clamp(50, 5000);
    let n = ((secs * 1000.0) as u64 / interval).clamp(8, 1500);
    // Loss window: probes 40%..55% of the run.
    let win = if sc == Scenario::GatewayLoss { (n * 40 / 100)..(n * 55 / 100) } else { 0..0 };
    let scattered_gw: Vec<u64> = if sc == Scenario::GatewayLoss { vec![n / 5, n * 4 / 5] } else { Vec::new() };
    let scattered_dest: Vec<u64> = if sc == Scenario::Healthy { Vec::new() } else { vec![n / 3] };
    let gateway = probe_run(
        GATEWAY,
        ProbeMethodUsed::IcmpDgram,
        "unprivileged ICMP echo",
        series(11, n, interval, 1.1, 1.6, win.clone(), &scattered_gw),
    );
    let (destination, stages) = match (dest, sc) {
        (None, _) => (
            Reading::missing_with(Unavailable::NotPresent, "no destination selected; nothing was contacted"),
            Reading::missing_with(Unavailable::NotPresent, "no destination selected"),
        ),
        (Some(d), Scenario::NameNotFound) => (
            Reading::missing_with(Unavailable::NotPresent, "the destination name did not resolve"),
            Reading::Value(stage_report(
                &url_authority(d),
                d.starts_with("https"),
                true,
                SocketAddr::new(RESOLVER_A, 53),
            )),
        ),
        (Some(d), _) => (
            Reading::Value(probe_run(
                DEST_ADDR,
                ProbeMethodUsed::IcmpDgram,
                "unprivileged ICMP echo",
                series(23, n, interval, 17.0, 9.0, win.clone(), &scattered_dest),
            )),
            Reading::Value(stage_report(
                &url_authority(d),
                d.starts_with("https"),
                false,
                SocketAddr::new(RESOLVER_A, 53),
            )),
        ),
    };
    let resolvers = vec![
        resolver(RESOLVER_A, 31, if sc == Scenario::GatewayLoss { 8..12 } else { 0..0 }),
        resolver(RESOLVER_B, 37, 0..0),
    ];
    let started = Timestamp::new(now_ms - (secs as i64) * 1000, 0);
    let mut rep = GuidedReport {
        run: TestRunId("demo-guided-1".into()),
        started,
        ended: Timestamp::new(now_ms, 0),
        planned_secs: secs,
        cancelled: false,
        gateway: Reading::Value(gateway),
        gateway_iface: Some("enp5s0".into()),
        resolvers,
        dns_unavailable: None,
        dns_notes: vec!["synthetic demo data: nothing was sent".into()],
        stages,
        destination,
        route_changes: if sc == Scenario::GatewayLoss {
            vec![RouteChange {
                at_ms: (secs * 1000.0 * 0.4) as u64,
                kind: RouteChangeKind::DefaultGatewayChanged,
                detail: "default route re-selected on enp5s0 (synthetic)".into(),
            }]
        } else {
            Vec::new()
        },
        findings: Vec::new(),
    };
    rep.findings = conclude(&rep);
    rep
}

fn guided_result(now_ms: i64, cfg: &GuidedConfig, rep: &GuidedReport) -> TestResult {
    let mut spec = TestSpec::new(TestKind::NetGuided, "Guided network test (demo)");
    spec.params = serde_json::to_value(cfg).unwrap_or(serde_json::Value::Null);
    let faults = fault_findings(&rep.findings);
    let verdict = if faults.is_empty() {
        Verdict::CompletedNoErrors
    } else {
        Verdict::ProblemsDetected { count: faults.len() as u64 }
    };
    let mut res = TestResult::with_verdict(rep.run.clone(), spec, rep.started, Timestamp::new(now_ms, 0), verdict);
    res.findings = rep.findings.clone();
    res.notes.push("synthetic demo data: no packet was sent".into());
    res
}

fn direction(host: &str, mean_mbit: f64, cut: bool, up: bool) -> DirectionResult {
    let secs = 10.0;
    let points: Vec<ThroughputPoint> = (0..40)
        .map(|i| {
            let t = f64::from(i) * 250.0;
            let ramp = (t / 1500.0).min(1.0);
            let wobble = 1.0 + 0.06 * ((f64::from(i) * 1.7).sin());
            ThroughputPoint { t_ms: t as u64, bits_per_sec: mean_mbit * 1e6 * 1.08 * ramp * wobble }
        })
        .collect();
    let bytes = if cut { 9_437_184 } else { (mean_mbit * 1e6 / 8.0 * secs) as u64 };
    DirectionResult {
        host: host.into(),
        bytes,
        duration_ms: if cut { 4800.0 } else { secs * 1000.0 },
        mean_bits_per_sec: mean_mbit * 1e6,
        peak_bits_per_sec: mean_mbit * 1e6 * 1.14,
        points,
        stopped_by: if cut { StopReason::ConnectionClosedEarly } else { StopReason::TimeCap },
        stages: stage_report(host, true, false, SocketAddr::new(RESOLVER_A, 53)),
        unacknowledged_bytes: u64::from(up) * 131_072,
        loaded: vec![
            LoadedLatency {
                role: ProbeRole::Gateway,
                run: probe_run(
                    GATEWAY,
                    ProbeMethodUsed::IcmpDgram,
                    "unprivileged ICMP echo",
                    series(41, 50, 200, 6.0, 14.0, 0..0, &[]),
                ),
            },
            LoadedLatency {
                role: ProbeRole::Destination,
                run: probe_run(
                    DEST_ADDR,
                    ProbeMethodUsed::IcmpDgram,
                    "unprivileged ICMP echo",
                    series(43, 50, 200, 95.0, 70.0, 0..0, &[]),
                ),
            },
        ],
    }
}

fn demo_throughput(now_ms: i64, cfg: &ThroughputConfig) -> ThroughputReport {
    let dl = cfg.download_url.as_deref();
    let ul = cfg.upload_url.as_deref();
    let cut = dl.is_some_and(|u| u.contains("cut"));
    let download = dl.map_or_else(
        || Reading::missing_with(Unavailable::NotPresent, "no download URL configured; nothing was contacted"),
        |u| Reading::Value(direction(&url_authority(u), 94.3, cut, false)),
    );
    let upload = ul.map_or_else(
        || Reading::missing_with(Unavailable::NotPresent, "no upload URL configured; nothing was contacted"),
        |u| Reading::Value(direction(&url_authority(u), 18.6, false, true)),
    );
    let responsiveness = if dl.is_some() || ul.is_some() {
        Reading::Value(Responsiveness {
            basis: ProbeRole::Destination,
            worst_phase: if dl.is_some() { ThroughputPhase::Download } else { ThroughputPhase::Upload },
            idle_p50_ms: 18.0,
            loaded_p50_ms: 142.0,
            added_ms: 124.0,
            rpm: 60_000.0 / 142.0,
            loaded_loss_pct: 0.0,
            lost_all_phases: Vec::new(),
            grade: Grade::Poor,
        })
    } else {
        Reading::missing_with(Unavailable::NotSampled, "no transfer ran")
    };
    ThroughputReport {
        run: TestRunId("demo-throughput-1".into()),
        started: Timestamp::new(now_ms - 24_000, 0),
        ended: Timestamp::new(now_ms, 0),
        download,
        upload,
        idle: vec![
            IdleLatency {
                role: ProbeRole::Gateway,
                run: probe_run(
                    GATEWAY,
                    ProbeMethodUsed::IcmpDgram,
                    "unprivileged ICMP echo",
                    series(47, 10, 200, 1.0, 1.0, 0..0, &[]),
                ),
            },
            IdleLatency {
                role: ProbeRole::Destination,
                run: probe_run(
                    DEST_ADDR,
                    ProbeMethodUsed::IcmpDgram,
                    "unprivileged ICMP echo",
                    series(53, 10, 200, 16.0, 4.0, 0..0, &[]),
                ),
            },
        ],
        responsiveness,
        cancelled: false,
        notes: vec!["synthetic demo data: no packet was sent".into()],
    }
}

/// The destination the seeded demo result was "run" against.
pub(super) const SEED_DESTINATION: &str = "https://demo-destination.example/";
/// The download endpoint of the seeded throughput result.
pub(super) const SEED_DOWNLOAD: &str = "https://demo-speed.example/large-file";
/// The upload endpoint of the seeded throughput result.
pub(super) const SEED_UPLOAD: &str = "https://demo-speed.example/upload";

fn guided_outcome(now_ms: i64, cfg: &GuidedConfig) -> Result<GuidedOutcome, Missing> {
    let rep = demo_guided(now_ms, cfg);
    let res = guided_result(now_ms, cfg, &rep);
    GuidedOutcome::new(res, Some(rep))
}

fn throughput_outcome(now_ms: i64, cfg: &ThroughputConfig) -> Result<ThroughputOutcome, Missing> {
    let rep = demo_throughput(now_ms, cfg);
    let mut spec = TestSpec::new(TestKind::NetThroughput, "Network throughput test (demo)");
    spec.params = serde_json::to_value(cfg).unwrap_or(serde_json::Value::Null);
    let cut = rep.download.value().is_some_and(|d| d.stopped_by == StopReason::ConnectionClosedEarly);
    let verdict = if cfg.download_url.is_none() && cfg.upload_url.is_none() {
        Verdict::Unsupported { reason: "no endpoint configured. Nothing was contacted.".into() }
    } else if cut {
        Verdict::ProblemsDetected { count: 1 }
    } else {
        Verdict::CompletedNoErrors
    };
    let mut res = TestResult::with_verdict(rep.run.clone(), spec, rep.started, rep.ended, verdict);
    res.notes.push("synthetic demo data: no packet was sent".into());
    if cut {
        res.notes.push("download: expected complete body, but connection closed early after 9437184 bytes".into());
    }
    ThroughputOutcome::new(res, Some(rep))
}

/// The guided result the demo shows before anything was run (a clearly synthetic earlier run).
pub(super) fn seeded_guided(now_ms: i64) -> Option<GuidedOutcome> {
    let cfg = GuidedConfig { destination: Some(SEED_DESTINATION.into()), ..GuidedConfig::default() };
    guided_outcome(now_ms, &cfg).ok()
}

/// The throughput result the demo shows before anything was run.
pub(super) fn seeded_throughput(now_ms: i64) -> Option<ThroughputOutcome> {
    let cfg = ThroughputConfig {
        download_url: Some(SEED_DOWNLOAD.into()),
        upload_url: Some(SEED_UPLOAD.into()),
        ..ThroughputConfig::default()
    };
    throughput_outcome(now_ms, &cfg).ok()
}

impl NetProvider for DemoNet {
    fn label(&self) -> &'static str {
        "demo"
    }

    fn snapshot(&self) -> Result<NetworkSnapshot, Missing> {
        self.log("snapshot".into());
        if self.fail_snapshot {
            return Err(Missing::error("the network state could not be read (synthetic failure)"));
        }
        Ok(demo_snapshot(self.now_ms))
    }

    fn run_guided(
        &self,
        cfg: GuidedConfig,
        cancel: &CancelToken,
        sink: &dyn TestSink,
    ) -> Result<GuidedOutcome, Missing> {
        self.log(format!(
            "guided destination={} secs={}",
            cfg.destination.as_deref().unwrap_or("none"),
            cfg.duration_secs
        ));
        let run = TestRunId("demo-guided-1".into());
        if !self.wait(cancel, sink, &run, "probing gateway, DNS and destination (demo)") {
            self.log("guided cancelled".into());
            return Err(Missing::error("the guided test was stopped before it finished"));
        }
        guided_outcome(self.now_ms, &cfg)
    }

    fn run_throughput(
        &self,
        cfg: ThroughputConfig,
        cancel: &CancelToken,
        sink: &dyn TestSink,
    ) -> Result<ThroughputOutcome, Missing> {
        self.log(format!(
            "throughput download={} upload={}",
            cfg.download_url.as_deref().unwrap_or("none"),
            cfg.upload_url.as_deref().unwrap_or("none")
        ));
        let run = TestRunId("demo-throughput-1".into());
        if !self.wait(cancel, sink, &run, "transferring (demo)") {
            self.log("throughput cancelled".into());
            return Err(Missing::error("the throughput test was stopped before it finished"));
        }
        throughput_outcome(self.now_ms, &cfg)
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::Confidence;

    fn cfg(dest: Option<&str>) -> GuidedConfig {
        GuidedConfig { destination: dest.map(str::to_string), ..GuidedConfig::default() }
    }

    #[test]
    fn the_default_scenario_localises_loss_at_the_gateway() {
        let r = demo_guided(1_000_000, &cfg(Some("https://demo-destination.example/")));
        assert_eq!(r.findings[0].id, "net.guided.local_link", "{:#?}", r.findings);
        assert!(r.findings[0].confidence != Confidence::Uncertain);
        assert!(r.gateway.value().is_some_and(|g| !g.outages.is_empty()));
        let res = guided_result(1_000_000, &cfg(None), &r);
        assert!(matches!(res.verdict, Verdict::ProblemsDetected { .. }));
    }

    #[test]
    fn a_healthy_destination_is_no_errors_detected() {
        let r = demo_guided(1_000_000, &cfg(Some("https://healthy.example/")));
        assert_eq!(r.findings[0].id, "net.guided.no_fault_observed", "{:#?}", r.findings);
        assert_eq!(guided_result(1_000_000, &cfg(None), &r).verdict, Verdict::CompletedNoErrors);
    }

    #[test]
    fn an_invalid_name_fails_in_the_dns_stage_and_is_not_a_resolver_outage() {
        let r = demo_guided(1_000_000, &cfg(Some("http://nothing.invalid/")));
        assert_eq!(r.findings[0].id, "net.guided.destination_name_not_found", "{:#?}", r.findings);
        assert_eq!(r.stages.value().and_then(|s| s.failed_stage), Some(Stage::Dns));
    }

    #[test]
    fn without_a_destination_nothing_external_is_in_the_report() {
        let r = demo_guided(1_000_000, &cfg(None));
        assert!(r.destination.is_unavailable() && r.stages.is_unavailable());
    }

    #[test]
    fn the_demo_snapshot_covers_every_data_state_and_never_claims_a_zero_for_missing_data() {
        let s = demo_snapshot(1_000_000);
        let kinds: std::collections::HashSet<Unavailable> = {
            let mut k = std::collections::HashSet::new();
            let ifs = s.interfaces.value().cloned().unwrap_or_default();
            for i in &ifs {
                for r in [&i.speed_mbps, &i.counters.rx_errors, &i.counters.rx_bytes] {
                    if let Some(m) = r.missing_reason() {
                        k.insert(m.kind);
                    }
                }
                if let Some(m) = i.driver.missing_reason() {
                    k.insert(m.kind);
                }
            }
            for w in s.wifi.value().cloned().unwrap_or_default() {
                if let Some(m) = w.ssid.missing_reason() {
                    k.insert(m.kind);
                }
            }
            if let Some(Reading::Value(c)) = &s.connections {
                for c in c {
                    if let Some(m) = c.owner.missing_reason() {
                        k.insert(m.kind);
                    }
                }
            }
            for r in
                [s.routes.v6.missing_reason(), s.process_bandwidth.missing_reason(), s.gateway_mac.missing_reason()]
                    .into_iter()
                    .flatten()
            {
                k.insert(r.kind);
            }
            k
        };
        for want in [
            Unavailable::NotPresent,
            Unavailable::Unsupported,
            Unavailable::PermissionDenied,
            Unavailable::ServiceAbsent,
            Unavailable::Asleep,
            Unavailable::Error,
        ] {
            assert!(kinds.contains(&want), "{want:?} missing from the demo snapshot");
        }
    }

    #[test]
    fn a_cut_download_is_reported_as_closed_early() {
        let t = demo_throughput(
            1_000_000,
            &ThroughputConfig { download_url: Some("http://cut.example/big".into()), ..ThroughputConfig::default() },
        );
        assert_eq!(t.download.value().map(|d| d.stopped_by), Some(StopReason::ConnectionClosedEarly));
        assert!(t.upload.is_unavailable());
    }
}
