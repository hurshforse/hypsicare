//! Synthetic data for `--demo`, tests and screenshots. No real system access of any kind.
//!
//! The demo machine is clearly synthetic (every metric's `source` says `demo (synthetic)`), deterministic
//! (values are a function of the sample index, never of wall-clock jitter) and exercises every data state:
//! a value, a metric that needs permission, one the kernel does not expose, one that does not exist, a
//! sleeping device, a failed read, a stretch with a missing sensor and a stretch with no samples at all
//! (a gap).

use super::source::{
    Capability, DataSource, DriverLine, EventSource, PreviousRunNotice, SamplerLink, SamplerStats, SourceInfo,
    TopProcess,
};
use hypsicare_collect::Batch;
use hypsicare_core::{
    CancelToken, Confidence, Event, EventOrigin, EventSource as CoreEventSource, MetricDesc, MetricId, Missing,
    Reading, Sample, SessionId, Severity, Timestamp, Unavailable, Unit,
};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

/// A clock the demo source reads. [`ManualClock`] makes tests deterministic.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// A settable clock in unix milliseconds.
#[derive(Debug, Clone)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    /// A clock stopped at `ms`.
    #[must_use]
    pub fn new(ms: i64) -> Self {
        Self(Arc::new(AtomicI64::new(ms)))
    }

    /// Moves the clock forward.
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }

    /// The current time.
    #[must_use]
    pub fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }

    /// As a [`Clock`] closure.
    #[must_use]
    pub fn as_clock(&self) -> Clock {
        let c = Arc::clone(&self.0);
        Arc::new(move || c.load(Ordering::SeqCst))
    }
}

/// How many samples of history a started demo sampler pre-fills.
pub const BACKLOG_SAMPLES: i64 = 600;

/// The synthetic source.
pub struct DemoSource {
    clock: Clock,
    previous_run: bool,
}

impl std::fmt::Debug for DemoSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemoSource").finish_non_exhaustive()
    }
}

impl DemoSource {
    /// A demo source reading the system clock (only the *time* is real; every value is synthetic).
    #[must_use]
    pub fn new() -> Self {
        Self { clock: Arc::new(|| Timestamp::now().wall_ms), previous_run: true }
    }

    /// A demo source on `clock`.
    #[must_use]
    pub fn with_clock(clock: Clock) -> Self {
        Self { clock, previous_run: true }
    }

    /// Whether the demo reports an unterminated previous recording (default: yes, to show the banner).
    #[must_use]
    pub fn with_previous_run(mut self, yes: bool) -> Self {
        self.previous_run = yes;
        self
    }
}

impl Default for DemoSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Number of logical CPUs of the synthetic machine.
pub const DEMO_CORES: usize = 8;

/// Deterministic noise in `[-1, 1)` from two integers.
fn noise(a: i64, b: u64) -> f64 {
    let mut x = (a as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ b.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    ((x >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

fn wave(i: i64, period: f64, amp: f64) -> f64 {
    amp * (i as f64 / period).sin()
}

struct Spec {
    id: String,
    unit: Unit,
    label: String,
}

fn specs() -> Vec<Spec> {
    let mut v = Vec::new();
    let mut add =
        |id: &str, unit: Unit, label: &str| v.push(Spec { id: id.to_string(), unit, label: label.to_string() });
    add("cpu.total.util", Unit::Percent, "CPU utilisation (all cores)");
    add("cpu.package.0.temp", Unit::Celsius, "CPU package temperature");
    add("cpu.rapl.package_0.power", Unit::Watts, "CPU package power");
    add("thermal.throttle.core.count", Unit::Count, "Core thermal throttle events");
    add("psi.cpu.some.avg10", Unit::Percent, "CPU pressure (some, 10 s)");
    add("mem.total", Unit::Bytes, "Memory total");
    add("mem.used", Unit::Bytes, "Memory used");
    add("mem.cached", Unit::Bytes, "Memory cached");
    add("swap.used", Unit::Bytes, "Swap used");
    add("psi.memory.some.avg10", Unit::Percent, "Memory pressure (some, 10 s)");
    add("gpu.0.util", Unit::Percent, "GPU utilisation");
    add("gpu.0.temp", Unit::Celsius, "GPU temperature");
    add("gpu.0.clock.core", Unit::Hertz, "GPU core clock");
    add("gpu.0.power", Unit::Watts, "GPU power");
    add("gpu.0.fan_rpm", Unit::Rpm, "GPU fan speed");
    add("gpu.0.vram.used", Unit::Bytes, "VRAM used");
    add("gpu.0.vram.total", Unit::Bytes, "VRAM total");
    add("gpu.0.clock.mem", Unit::Hertz, "GPU memory clock");
    add("disk.nvme0n1.read_bps", Unit::BytesPerSec, "nvme0n1 read");
    add("disk.nvme0n1.write_bps", Unit::BytesPerSec, "nvme0n1 write");
    add("disk.nvme0n1.util", Unit::Percent, "nvme0n1 busy");
    add("disk.sda.read_bps", Unit::BytesPerSec, "sda read");
    add("disk.sda.write_bps", Unit::BytesPerSec, "sda write");
    add("disk.sda.util", Unit::Percent, "sda busy");
    add("net.enp5s0.rx_bps", Unit::BytesPerSec, "enp5s0 received");
    add("net.enp5s0.tx_bps", Unit::BytesPerSec, "enp5s0 transmitted");
    add("net.enp5s0.carrier", Unit::None, "enp5s0 link");
    add("net.wlan0.rx_bps", Unit::BytesPerSec, "wlan0 received");
    add("net.wlan0.tx_bps", Unit::BytesPerSec, "wlan0 transmitted");
    add("net.wlan0.carrier", Unit::None, "wlan0 link");
    for c in 0..DEMO_CORES {
        add(&format!("cpu.core.{c}.util"), Unit::Percent, &format!("CPU {c} utilisation"));
        add(&format!("cpu.core.{c}.freq"), Unit::Hertz, &format!("CPU {c} frequency"));
    }
    v
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// PCI address of the demo GPU (its inventory entry has the same one).
pub const DEMO_GPU_PCI: &str = "0000:08:00.0";

/// The synthetic reading of metric `id` for sample index `i` (the number of intervals since the start of
/// the synthetic day) given that `n_total` samples exist in the backlog.
fn reading(id: &str, i: i64, rel: i64) -> Reading<f64> {
    let h = id.bytes().fold(7u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(b)));
    let nz = |amp: f64| noise(i, h) * amp;
    let pct = |base: f64, amp: f64, period: f64, n: f64| {
        Reading::Value((base + wave(i, period, amp) + nz(n)).clamp(0.5, 99.5))
    };
    // `rel` counts samples from the end of the backlog (negative = in the past).
    let in_error_window = (-120..-100).contains(&rel);
    match id {
        "cpu.total.util" => pct(38.0, 24.0, 23.0, 6.0),
        "cpu.package.0.temp" => Reading::Value(52.0 + wave(i, 31.0, 9.0) + nz(1.5)),
        "cpu.rapl.package_0.power" => {
            Reading::Unavailable(Missing::permission_denied("powercap energy counters are readable only by root"))
        }
        "thermal.throttle.core.count" => {
            Reading::Unavailable(Missing::unsupported("this CPU has no thermal_throttle counters"))
        }
        "psi.cpu.some.avg10" => Reading::Value((2.0 + wave(i, 40.0, 1.5) + nz(0.4)).max(0.0)),
        "mem.total" => Reading::Value(32.0 * GIB),
        "mem.used" => Reading::Value((11.5 + wave(i, 90.0, 1.2) + nz(0.05)) * GIB),
        "mem.cached" => Reading::Value((9.0 + wave(i, 150.0, 0.5)) * GIB),
        "swap.used" => Reading::Value((0.4 + 0.1 * (1.0 + wave(i, 200.0, 1.0))) * GIB),
        "psi.memory.some.avg10" => Reading::Value((0.3 + 0.2 * (1.0 + wave(i, 60.0, 1.0))).max(0.0)),
        "gpu.0.util" => pct(46.0, 30.0, 19.0, 8.0),
        "gpu.0.temp" if in_error_window => {
            Reading::Unavailable(Missing::error("NVML returned an error for the temperature query (demo)"))
        }
        "gpu.0.temp" => Reading::Value(58.0 + wave(i, 29.0, 10.0) + nz(1.0)),
        "gpu.0.clock.core" => Reading::Value((1_650.0 + wave(i, 19.0, 300.0) + nz(20.0)) * 1e6),
        "gpu.0.power" => Reading::Value((140.0 + wave(i, 19.0, 70.0) + nz(5.0)).max(10.0)),
        "gpu.0.fan_rpm" => Reading::Unavailable(Missing::not_present("this GPU has no fan sensor")),
        "gpu.0.vram.used" => Reading::Value((6.1 + wave(i, 120.0, 1.0) + nz(0.02)) * GIB),
        "gpu.0.vram.total" => Reading::Value(12.0 * GIB),
        "gpu.0.clock.mem" => Reading::Unavailable(Missing::asleep("the GPU memory controller is runtime-suspended")),
        "disk.nvme0n1.read_bps" => Reading::Value((180.0 + wave(i, 13.0, 160.0) + nz(30.0)).max(0.0) * 1e6),
        "disk.nvme0n1.write_bps" => Reading::Value((60.0 + wave(i, 17.0, 50.0) + nz(10.0)).max(0.0) * 1e6),
        "disk.nvme0n1.util" => pct(22.0, 18.0, 13.0, 5.0),
        "disk.sda.read_bps" | "disk.sda.write_bps" | "disk.sda.util" => {
            Reading::Unavailable(Missing::asleep("the drive is in standby; not woken to read statistics"))
        }
        "net.enp5s0.rx_bps" => Reading::Value((24.0 + wave(i, 11.0, 20.0) + nz(4.0)).max(0.1) * 1e6),
        "net.enp5s0.tx_bps" => Reading::Value((3.0 + wave(i, 7.0, 2.5) + nz(0.5)).max(0.05) * 1e6),
        "net.enp5s0.carrier" => Reading::Value(1.0),
        "net.wlan0.rx_bps" | "net.wlan0.tx_bps" => Reading::Unavailable(Missing::not_sampled()),
        "net.wlan0.carrier" => Reading::Value(0.0),
        _ => {
            if let Some(rest) = id.strip_prefix("cpu.core.") {
                let core: i64 = rest.split('.').next().and_then(|c| c.parse().ok()).unwrap_or(0);
                if rest.ends_with(".util") {
                    return Reading::Value(
                        (30.0 + wave(i + core * 5, 17.0 + core as f64, 28.0) + nz(8.0)).clamp(0.5, 99.5),
                    );
                }
                return Reading::Value((2_400.0 + wave(i + core * 3, 23.0, 900.0) + nz(60.0)) * 1e6);
            }
            Reading::Unavailable(Missing::unsupported("not part of the demo machine"))
        }
    }
}

/// Builds the batch of sample index `idx` (time `ts_ms`); `rel` is the index relative to "now" at start.
fn make_batch(idx: i64, ts_ms: i64, rel: i64, first: bool, specs: &[Spec]) -> Batch {
    let ts = Timestamp::new(ts_ms, u64::try_from(ts_ms.max(0)).unwrap_or(0) * 1_000_000);
    Batch {
        collector: "demo",
        seq: u64::try_from(idx.max(0)).unwrap_or(0),
        ts,
        samples: specs.iter().map(|s| Sample::new(ts, s.id.as_str(), reading(&s.id, idx, rel))).collect(),
        new_metrics: if first {
            specs
                .iter()
                .map(|s| MetricDesc {
                    id: MetricId::new(s.id.clone()),
                    unit: s.unit,
                    label: s.label.clone(),
                    source: "demo (synthetic)".to_string(),
                    mapping_confidence: Confidence::Verified,
                })
                .collect()
        } else {
            Vec::new()
        },
    }
}

struct DemoLink {
    clock: Clock,
    specs: Vec<Spec>,
    state: Mutex<LinkState>,
}

struct LinkState {
    interval_ms: i64,
    /// Time of the last emitted sample.
    last_ms: i64,
    /// Sample index of the last emitted sample.
    last_idx: i64,
    started_ms: i64,
    first: bool,
    backlog: Vec<Batch>,
}

impl DemoLink {
    fn new(clock: Clock, interval: Duration) -> Self {
        let interval_ms = i64::try_from(interval.as_millis()).unwrap_or(1000).max(250);
        let now = clock();
        let specs = specs();
        let n = BACKLOG_SAMPLES.min(600_000 / interval_ms).max(30);
        let mut backlog = Vec::new();
        for k in (0..n).rev() {
            let rel = -k;
            // a stretch with no samples at all: the recorder was not running
            if (-250..-235).contains(&((rel * interval_ms) / 1000)) {
                continue;
            }
            let ts = now - k * interval_ms;
            backlog.push(make_batch(rel_to_index(rel, now, interval_ms), ts, rel, backlog.is_empty(), &specs));
        }
        let state = LinkState {
            interval_ms,
            last_ms: now,
            last_idx: rel_to_index(0, now, interval_ms),
            started_ms: now,
            first: false,
            backlog,
        };
        Self { clock, specs, state: Mutex::new(state) }
    }
}

fn rel_to_index(rel: i64, now: i64, interval_ms: i64) -> i64 {
    // anchored to the start time so the shape does not depend on the absolute clock value
    let _ = now;
    10_000 + rel * 1000 / interval_ms.max(1)
}

impl SamplerLink for DemoLink {
    fn drain(&self) -> Vec<Batch> {
        let mut st = self.state.lock();
        let mut out = std::mem::take(&mut st.backlog);
        let now = (self.clock)();
        while st.last_ms + st.interval_ms <= now && out.len() < 2000 {
            st.last_ms += st.interval_ms;
            st.last_idx += 1;
            let rel = (st.last_ms - st.started_ms) / st.interval_ms;
            let first = st.first;
            out.push(make_batch(st.last_idx, st.last_ms, rel, first, &self.specs));
        }
        out
    }

    fn set_interval(&self, d: Duration) {
        let mut st = self.state.lock();
        st.interval_ms = i64::try_from(d.as_millis()).unwrap_or(1000).max(250);
    }

    fn interval(&self) -> Duration {
        Duration::from_millis(u64::try_from(self.state.lock().interval_ms).unwrap_or(1000))
    }

    fn stats(&self) -> SamplerStats {
        SamplerStats { dropped_batches: 0, overruns: 0, panics: 0, collector_cpu_fraction: 0.003 }
    }

    fn top_processes(&self, n: usize) -> Reading<Vec<TopProcess>> {
        let st = self.state.lock();
        let i = st.last_idx;
        let procs = [
            ("demo-compiler", 4242u32, 62.0, 2.1),
            ("demo-browser", 3100, 18.5, 3.4),
            ("demo-render-worker", 5150, 14.2, 1.7),
            ("demo-database", 990, 6.1, 4.8),
            ("demo-indexer", 2211, 3.3, 0.6),
            ("demo-shell", 1500, 0.4, 0.1),
        ];
        let mut rows: Vec<TopProcess> = procs
            .iter()
            .enumerate()
            .map(|(k, (name, pid, cpu, gib))| TopProcess {
                pid: *pid,
                name: (*name).to_string(),
                user: if k == 3 {
                    Reading::Unavailable(Missing::permission_denied("owner of this process cannot be resolved"))
                } else {
                    Reading::Value("demo".to_string())
                },
                cpu_percent: Reading::Value((cpu + noise(i, u64::from(*pid)) * 1.5).max(0.1)),
                rss_bytes: (gib * GIB) as u64,
            })
            .collect();
        rows.sort_by(|a, b| {
            let (x, y) =
                (a.cpu_percent.value().copied().unwrap_or(-1.0), b.cpu_percent.value().copied().unwrap_or(-1.0));
            y.total_cmp(&x)
        });
        rows.truncate(n);
        Reading::Value(rows)
    }

    fn info(&self) -> SourceInfo {
        SourceInfo {
            collectors: 1,
            gpu_drivers: vec![DriverLine {
                gpu_index: 0,
                name: Reading::Value("Demo GPU 12G".to_string()),
                driver: Reading::Value("demo-driver 1.2.3 (synthetic)".to_string()),
                pci_address: Some(DEMO_GPU_PCI.to_string()),
            }],
        }
    }

    fn stop(self: Box<Self>) {}
}

struct DemoEvents {
    base_ms: i64,
}

impl EventSource for DemoEvents {
    fn origin(&self) -> crate::services::source::RecentOrigin {
        crate::services::source::RecentOrigin::Demo
    }

    fn recent(&self, n: usize, _cancel: &CancelToken) -> Reading<Vec<Event>> {
        let mk = |ago_s: i64, sev: Severity, src: CoreEventSource, msg: &str, unit: Option<&str>, loc: &str| {
            let mut e = Event::new(
                Timestamp::new(self.base_ms - ago_s * 1000, 0),
                sev,
                src,
                msg,
                EventOrigin::new("demo", loc),
            );
            e.unit = unit.map(str::to_string);
            e
        };
        let mut v = vec![
            mk(
                95,
                Severity::Warning,
                CoreEventSource::Kernel,
                "[demo] PCIe link retrain on 0000:08:00.0 (synthetic event)",
                None,
                "demo:1",
            ),
            mk(
                610,
                Severity::Error,
                CoreEventSource::Service,
                "[demo] demo-indexer.service entered failed state (synthetic event)",
                Some("demo-indexer.service"),
                "demo:2",
            ),
            mk(
                1_900,
                Severity::Warning,
                CoreEventSource::Hardware,
                "[demo] corrected memory error reported by EDAC (synthetic event)",
                None,
                "demo:3",
            ),
            mk(
                3_400,
                Severity::Notice,
                CoreEventSource::Network,
                "[demo] link enp5s0 renegotiated to 2.5 Gbit/s (synthetic event)",
                None,
                "demo:4",
            ),
            mk(
                7_200,
                Severity::Warning,
                CoreEventSource::Journal,
                "[demo] demo-browser: GPU process crashed, restarting (synthetic event)",
                None,
                "demo:5",
            ),
            mk(
                9_800,
                Severity::Warning,
                CoreEventSource::Kernel,
                "[demo] nvme0: I/O timeout, resetting controller (synthetic event)",
                None,
                "demo:6",
            ),
        ];
        v.truncate(n);
        Reading::Value(v)
    }
}

impl DataSource for DemoSource {
    fn label(&self) -> &'static str {
        "demo"
    }

    fn synthetic(&self) -> bool {
        true
    }

    fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    fn start_sampler(&self, interval: Duration, _cancel: &CancelToken) -> Result<Box<dyn SamplerLink>, Missing> {
        Ok(Box::new(DemoLink::new(Arc::clone(&self.clock), interval)))
    }

    fn probe_tools(&self) -> Vec<Capability> {
        vec![
            Capability {
                name: "SMART health".into(),
                state: Reading::Unavailable(Missing::service_absent("smartctl")),
            },
            Capability { name: "NVMe health".into(), state: Reading::Value("nvme (synthetic)".into()) },
            Capability { name: "System journal".into(), state: Reading::Value("journalctl (synthetic)".into()) },
            Capability { name: "Service control".into(), state: Reading::Value("systemctl (synthetic)".into()) },
            Capability { name: "Wi-Fi details".into(), state: Reading::Unavailable(Missing::service_absent("iw")) },
        ]
    }

    fn previous_run(&self) -> Option<PreviousRunNotice> {
        let now = (self.clock)();
        self.previous_run.then(|| PreviousRunNotice {
            session: SessionId::new(now - 3 * 3_600_000, 0xD3_70),
            last_sample_ms: Some(now - 3 * 3_600_000 + 4_447_000),
        })
    }

    fn events(&self) -> Arc<dyn EventSource> {
        Arc::new(DemoEvents { base_ms: (self.clock)() })
    }

    fn gpu_driver_facts(&self, _cancel: &CancelToken) -> Vec<(String, crate::driver::DriverFacts)> {
        vec![(
            DEMO_GPU_PCI.to_string(),
            crate::driver::DriverFacts {
                package: Reading::Value("demo-driver-kmod 1.2.3 (synthetic)".to_string()),
                update_available: Reading::Value(true),
                last_reset: Reading::Value(crate::driver::reset_line(&hypsicare_inventory::gpu::DriverEvent {
                    kind: hypsicare_inventory::gpu::DriverEventKind::Reset,
                    what: "NVIDIA Xid error (synthetic)".into(),
                    wall_ms: (self.clock)() - 3 * 86_400_000,
                    message: String::new(),
                    origin_kind: "journal".into(),
                    origin_locator: String::new(),
                    previous_boot: true,
                })),
            },
        )]
    }
}

/// The synthetic readings are only ever "unavailable" for the reasons the demo documents.
#[must_use]
pub fn demo_unavailable_kinds() -> Vec<Unavailable> {
    let mut v: Vec<Unavailable> =
        specs().iter().filter_map(|s| reading(&s.id, 10_000, 0).missing_reason().map(|m| m.kind)).collect();
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(clock: &ManualClock, interval_ms: u64) -> Box<dyn SamplerLink> {
        DemoSource::with_clock(clock.as_clock())
            .start_sampler(Duration::from_millis(interval_ms), &CancelToken::new())
            .expect("demo sampler")
    }

    #[test]
    fn the_backlog_is_deterministic_and_complete() {
        let clock = ManualClock::new(1_700_000_000_000);
        let a = link(&clock, 1000).drain();
        let b = link(&clock, 1000).drain();
        assert_eq!(a.len(), b.len());
        assert_eq!(a[0].samples, b[0].samples);
        assert!(a.len() as i64 >= BACKLOG_SAMPLES - 20, "{} batches", a.len());
        assert!(!a[0].new_metrics.is_empty(), "the first batch announces the metrics");
        assert!(a[0].new_metrics.iter().all(|m| m.source.contains("synthetic")));
    }

    #[test]
    fn the_demo_covers_every_data_state() {
        let kinds = demo_unavailable_kinds();
        for k in [
            Unavailable::PermissionDenied,
            Unavailable::Unsupported,
            Unavailable::NotPresent,
            Unavailable::Asleep,
            Unavailable::NotSampled,
        ] {
            assert!(kinds.contains(&k), "{k:?} missing from the demo");
        }
        assert!(reading("gpu.0.temp", 1, -110).missing_reason().is_some_and(|m| m.kind == Unavailable::Error));
    }

    #[test]
    fn there_is_a_gap_with_no_samples_in_the_backlog() {
        let clock = ManualClock::new(1_700_000_000_000);
        let b = link(&clock, 1000).drain();
        let max_dt = b.windows(2).map(|w| w[1].ts.wall_ms - w[0].ts.wall_ms).max().expect("two batches");
        assert!(max_dt >= 10_000, "expected a gap, largest step {max_dt} ms");
    }

    #[test]
    fn live_tail_follows_the_manual_clock() {
        let clock = ManualClock::new(1_700_000_000_000);
        let l = link(&clock, 1000);
        let _ = l.drain();
        assert!(l.drain().is_empty());
        clock.advance(3500);
        let b = l.drain();
        assert_eq!(b.len(), 3);
        assert_eq!(b[2].ts.wall_ms - b[0].ts.wall_ms, 2000);
        l.set_interval(Duration::from_secs(2));
        assert_eq!(l.interval(), Duration::from_secs(2));
    }

    #[test]
    fn top_processes_are_sorted_and_include_a_missing_owner() {
        let clock = ManualClock::new(1_700_000_000_000);
        let l = link(&clock, 1000);
        let p = l.top_processes(5).into_value().expect("processes");
        assert_eq!(p.len(), 5);
        let cpus: Vec<f64> = p.iter().filter_map(|r| r.cpu_percent.value().copied()).collect();
        assert!(cpus.windows(2).all(|w| w[0] >= w[1]));
        assert!(p.iter().any(|r| r.user.is_unavailable()));
    }
}
