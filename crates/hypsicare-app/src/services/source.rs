//! The data-source boundary: everything the UI shows about the machine comes through [`DataSource`].
//!
//! [`LiveSource`] reads the real system with the `hypsicare-collect` sampler; the synthetic
//! [`super::demo::DemoSource`] (`--demo`) and test fakes implement the same traits, so the UI is exercised
//! without any real system access. All methods of [`DataSource`] may block and are only called from job
//! threads; [`SamplerLink`] methods are cheap and may be called from the UI thread (they only read
//! in-memory queues).

use hypsicare_collect::{
    Batch, Collector, CpuCollector, DiskCollector, GpuCollector, HwmonCollector, MemoryCollector, NetCollector,
    ProcessCollector, ProcessSnapshot, Sampler, SamplerConfig, SamplerHandle, process::SnapshotShare,
};
use hypsicare_core::{CancelToken, Event, Missing, Paths, Reading, SessionId, SysRoot, Timestamp};
use hypsicare_store::{SessionState, Store};
use hypsicare_sysmgmt::devices::PackageAnswers;
use parking_lot::Mutex;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

/// A process row for the Overview's "Top processes".
#[derive(Debug, Clone, PartialEq)]
pub struct TopProcess {
    /// Process id.
    pub pid: u32,
    /// Executable or command name (untrusted text).
    pub name: String,
    /// Owner.
    pub user: Reading<String>,
    /// CPU use in percent of one core.
    pub cpu_percent: Reading<f64>,
    /// Resident memory in bytes.
    pub rss_bytes: u64,
}

/// One detected or missing capability, for the first-run summary.
#[derive(Debug, Clone, PartialEq)]
pub struct Capability {
    /// What it is, for example `SMART health`.
    pub name: String,
    /// `Value(detail)` when available; otherwise the reason (for example `ServiceAbsent` with the tool name).
    pub state: Reading<String>,
}

/// The GPU driver line shown on the GPU card.
#[derive(Debug, Clone, PartialEq)]
pub struct DriverLine {
    /// GPU index (matches `gpu.<i>.*`).
    pub gpu_index: usize,
    /// GPU name.
    pub name: Reading<String>,
    /// For example `nvidia 615.78.08 (proprietary, NVML 13.615)`.
    pub driver: Reading<String>,
    /// PCI address (`0000:08:00.0`), to match the GPU with its inventory entry.
    pub pci_address: Option<String>,
}

/// Static facts learned when sampling starts.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceInfo {
    /// Driver lines of all GPUs.
    pub gpu_drivers: Vec<DriverLine>,
    /// How many collectors feed the sampler (0 = unknown). Until each has delivered a batch, a metric that
    /// has not appeared yet is "waiting", never "not present".
    pub collectors: usize,
}

/// Counters of the sampler, for the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SamplerStats {
    /// Batches discarded by the drop-oldest queue (the UI fell behind).
    pub dropped_batches: u64,
    /// Collector cycles that overran the interval.
    pub overruns: u64,
    /// Collector cycles that panicked.
    pub panics: u64,
    /// CPU time of the collector threads as a fraction of one logical CPU.
    pub collector_cpu_fraction: f64,
}

/// A started sampler.
pub trait SamplerLink: Send {
    /// Takes all batches produced since the last call.
    fn drain(&self) -> Vec<Batch>;
    /// Changes the sampling interval.
    fn set_interval(&self, d: Duration);
    /// The current interval.
    fn interval(&self) -> Duration;
    /// Counters.
    fn stats(&self) -> SamplerStats;
    /// The `n` busiest processes by CPU, or why there are none yet.
    fn top_processes(&self, n: usize) -> Reading<Vec<TopProcess>>;
    /// Static facts (GPU driver lines).
    fn info(&self) -> SourceInfo;
    /// Stops the sampler (bounded wait).
    fn stop(self: Box<Self>);
}

/// Where the notable events of an [`EventSource`] came from, for the caption under the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecentOrigin {
    /// Not asked yet.
    Unknown,
    /// The recording that is running now.
    Recording(SessionId),
    /// The journal of the current boot.
    Journal,
    /// Synthetic events (`--demo`).
    Demo,
}

impl RecentOrigin {
    /// One line for the caption under the list.
    #[must_use]
    pub fn caption(&self) -> Option<&'static str> {
        match self {
            Self::Unknown => None,
            Self::Recording(_) => Some("From the recording that is running now: warnings and worse."),
            Self::Journal => Some("From this boot's journal (no recording is running): warnings and worse."),
            Self::Demo => Some("Synthetic events."),
        }
    }
}

/// Recent notable events for the Overview list and the Processes side panel.
pub trait EventSource: Send + Sync {
    /// The newest `n` notable events (warnings and above), newest first, or why there are none. May block
    /// (the journal is read through `journalctl`): call from a job.
    fn recent(&self, n: usize, cancel: &CancelToken) -> Reading<Vec<Event>>;

    /// Where the last answer of [`EventSource::recent`] came from.
    fn origin(&self) -> RecentOrigin {
        RecentOrigin::Unknown
    }
}

/// The previous recording ended without a clean stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousRunNotice {
    /// The session.
    pub session: SessionId,
    /// Time of its last sample (unix ms).
    pub last_sample_ms: Option<i64>,
}

/// Everything the application learns about the machine and its recordings.
pub trait DataSource: Send + Sync {
    /// Short name, for the status bar and logs (`live`, `demo`).
    fn label(&self) -> &'static str;
    /// `true` for synthetic data; the UI says so.
    fn synthetic(&self) -> bool;
    /// Current time in unix milliseconds (injectable so tests and demo are deterministic).
    fn now_ms(&self) -> i64;
    /// Starts sampling. Blocking: call from a job.
    ///
    /// # Errors
    /// The sampler could not start.
    fn start_sampler(&self, interval: Duration, cancel: &CancelToken) -> Result<Box<dyn SamplerLink>, Missing>;
    /// Looks for optional tools. Blocking: call from a job.
    fn probe_tools(&self) -> Vec<Capability>;
    /// The newest session if it ended without a clean stop. Blocking: call from a job.
    fn previous_run(&self) -> Option<PreviousRunNotice>;
    /// The event source for the Overview.
    fn events(&self) -> Arc<dyn EventSource>;

    /// `metric` over `[from_ms, to_ms]` from the recording that is running, in `buckets` buckets (the
    /// graphs of ranges the in-memory histories do not reach back far enough for). May block: call from a
    /// job. The default knows no recording.
    ///
    /// # Errors
    /// The recording could not be read or never held the metric.
    fn long_window(
        &self,
        _metric: &str,
        _from_ms: i64,
        _to_ms: i64,
        _buckets: usize,
        _cancel: &CancelToken,
    ) -> Result<super::long_range::LongRead, Missing> {
        Ok(super::long_range::LongRead::NoRecording)
    }
    /// Package, update and last reset of every GPU's driver, keyed by PCI address. Blocking (the live source
    /// runs the inventory's GPU section): call from a job. The default says nothing is known.
    fn gpu_driver_facts(&self, _cancel: &CancelToken) -> Vec<(String, crate::driver::DriverFacts)> {
        Vec::new()
    }
}

/// An event source with nothing to read from (a source without events): it says so as a state.
#[derive(Debug, Default)]
pub struct NoEventSource;

impl EventSource for NoEventSource {
    fn recent(&self, _n: usize, _cancel: &CancelToken) -> Reading<Vec<Event>> {
        Reading::Unavailable(Missing::unsupported("this data source has no event log"))
    }
}

/// How long the GPU driver lookup waits after the start: the window and the first readings come first, and the
/// lines are on the card a moment later.
const DRIVER_FACTS_DELAY: Duration = Duration::from_millis(1500);

/// The command runner for everything that may ask the package manager for updates. One for the whole process: the
/// GPU driver lookup, the Devices scan and the Hardware view share one answer.
pub(crate) fn package_answers() -> Arc<PackageAnswers> {
    static ANSWERS: OnceLock<Arc<PackageAnswers>> = OnceLock::new();
    Arc::clone(
        ANSWERS.get_or_init(|| Arc::new(PackageAnswers::new(Arc::new(hypsicare_core::RealCommandRunner::new())))),
    )
}

/// The process table the running sampler reads, for whoever would otherwise read it a second time.
#[derive(Debug)]
pub(crate) struct ProcessTable {
    latest: SnapshotShare,
    interval_ms: AtomicU64,
    /// Whether a GPU was found when the sampler started.
    has_gpu: bool,
}

/// How much older than the sampling interval the table may be: a machine under load takes a while to read it.
const TABLE_LATE: Duration = Duration::from_secs(1);

impl ProcessTable {
    pub(crate) fn new(latest: SnapshotShare, interval: Duration, has_gpu: bool) -> Self {
        let table = Self { latest, interval_ms: AtomicU64::new(0), has_gpu };
        table.set_interval(interval);
        table
    }

    fn set_interval(&self, d: Duration) {
        self.interval_ms.store(u64::try_from(d.as_millis()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// The newest table, for a reader that wants a new one `every` so often. `None` when the sampler is slower than
    /// that, has not read one yet or has stopped doing so.
    pub(crate) fn latest(&self, every: Duration) -> Option<Arc<ProcessSnapshot>> {
        let interval = Duration::from_millis(self.interval_ms.load(Ordering::Relaxed));
        let table = self.latest.lock().clone().filter(|_| interval <= every)?;
        let age = Duration::from_nanos(Timestamp::now().boot_ns.saturating_sub(table.ts.boot_ns));
        (age <= interval + TABLE_LATE).then_some(table)
    }

    /// Whether this machine has a GPU whose processes are in the table.
    pub(crate) fn has_gpu(&self) -> bool {
        self.has_gpu || self.latest.lock().as_ref().is_some_and(|t| t.processes.iter().any(|p| !p.gpu.is_empty()))
    }
}

/// The table of the sampler that runs now; it goes with its [`LiveLink`].
static PROCESS_TABLE: Mutex<Weak<ProcessTable>> = Mutex::new(Weak::new());

/// The process table of the running sampler, if there is one.
pub(crate) fn process_table() -> Option<Arc<ProcessTable>> {
    PROCESS_TABLE.lock().upgrade()
}

/// The real system.
#[derive(Debug)]
pub struct LiveSource {
    paths: Paths,
}

impl LiveSource {
    /// A live source that looks for stored sessions under `paths`.
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self { paths }
    }
}

struct LiveLink {
    handle: SamplerHandle,
    procs: Arc<ProcessTable>,
    info: SourceInfo,
}

impl SamplerLink for LiveLink {
    fn drain(&self) -> Vec<Batch> {
        self.handle.live().drain()
    }

    fn set_interval(&self, d: Duration) {
        self.handle.set_interval(d);
        self.procs.set_interval(self.handle.interval());
    }

    fn interval(&self) -> Duration {
        self.handle.interval()
    }

    fn stats(&self) -> SamplerStats {
        let o = self.handle.overhead();
        SamplerStats {
            dropped_batches: o.live.dropped,
            overruns: o.collectors.iter().map(|c| c.overruns).sum(),
            panics: o.collectors.iter().map(|c| c.panics).sum(),
            collector_cpu_fraction: o.collector_cpu_fraction,
        }
    }

    fn top_processes(&self, n: usize) -> Reading<Vec<TopProcess>> {
        let snap = self.procs.latest.lock().clone();
        match snap {
            None => Reading::not_sampled(),
            Some(s) => Reading::Value(
                s.top_by_cpu(n)
                    .into_iter()
                    .map(|p| TopProcess {
                        pid: p.pid,
                        name: p.display_name(),
                        user: p.user.clone(),
                        cpu_percent: p.cpu_percent.clone(),
                        rss_bytes: p.rss_bytes,
                    })
                    .collect(),
            ),
        }
    }

    fn info(&self) -> SourceInfo {
        self.info.clone()
    }

    fn stop(self: Box<Self>) {
        let _ = self.handle.join();
    }
}

fn driver_lines(gpu: &GpuCollector) -> Vec<DriverLine> {
    let infos = gpu.gpus();
    gpu.driver_info()
        .into_iter()
        .map(|d| {
            let name = infos
                .iter()
                .find(|g| g.index == d.gpu_index)
                .map_or_else(|| Reading::missing(hypsicare_core::Unavailable::NotPresent), |g| g.name.clone());
            let driver = match (&d.kernel_driver, &d.module) {
                (Reading::Value(k), m) => {
                    let ver = d
                        .nvidia
                        .as_ref()
                        .and_then(|n| n.nvml_driver_version.value().or(n.module_version.value()).cloned())
                        .or_else(|| m.value().and_then(|m| m.version.value().cloned()));
                    Reading::Value(match ver {
                        Some(v) => format!("{k} {v}"),
                        None => k.clone(),
                    })
                }
                (Reading::Unavailable(m), _) => Reading::Unavailable(m.clone()),
            };
            let pci_address = infos.iter().find(|g| g.index == d.gpu_index).and_then(|g| g.pci_address.clone());
            DriverLine { gpu_index: d.gpu_index, name, driver, pci_address }
        })
        .collect()
}

impl DataSource for LiveSource {
    fn label(&self) -> &'static str {
        "live"
    }

    fn synthetic(&self) -> bool {
        false
    }

    fn now_ms(&self) -> i64 {
        hypsicare_core::Timestamp::now().wall_ms
    }

    fn start_sampler(&self, interval: Duration, cancel: &CancelToken) -> Result<Box<dyn SamplerLink>, Missing> {
        let root = SysRoot::real();
        let gpu = GpuCollector::new(&root);
        let gpu_drivers = driver_lines(&gpu);
        let mut procs = ProcessCollector::new(&root);
        procs.set_gpu_source(gpu.usage_share());
        let share = procs.share();
        let cfg = SamplerConfig { interval, live_capacity: 512, lag_capacity: None };
        let list: Vec<Box<dyn Collector>> = vec![
            Box::new(CpuCollector::new(&root)),
            Box::new(MemoryCollector::new(&root)),
            Box::new(HwmonCollector::new(&root)),
            Box::new(DiskCollector::new(&root)),
            Box::new(NetCollector::new(&root)),
            Box::new(gpu),
            Box::new(procs),
        ];
        let info = SourceInfo { gpu_drivers, collectors: list.len() };
        let mut sampler = Sampler::new(cfg);
        for c in list {
            sampler = sampler.with_boxed(c);
        }
        let handle = sampler.start(cancel).map_err(|e| Missing::error(format!("could not start the sampler: {e}")))?;
        let procs = Arc::new(ProcessTable::new(share, handle.interval(), !info.gpu_drivers.is_empty()));
        *PROCESS_TABLE.lock() = Arc::downgrade(&procs);
        Ok(Box::new(LiveLink { handle, procs, info }))
    }

    fn probe_tools(&self) -> Vec<Capability> {
        probe_capabilities(Path::new("/"), find_in_path)
    }

    fn previous_run(&self) -> Option<PreviousRunNotice> {
        let sessions = Store::new(&self.paths).list_sessions().ok()?;
        let newest = sessions.into_iter().max_by(|a, b| a.id.0.cmp(&b.id.0))?;
        (newest.state() == SessionState::Unterminated).then(|| PreviousRunNotice {
            session: newest.id.clone(),
            last_sample_ms: newest.last_sample.map(|t| t.wall_ms),
        })
    }

    fn events(&self) -> Arc<dyn EventSource> {
        Arc::new(super::live_events::LiveEvents::new(self.paths.clone()))
    }

    fn long_window(
        &self,
        metric: &str,
        from_ms: i64,
        to_ms: i64,
        buckets: usize,
        cancel: &CancelToken,
    ) -> Result<super::long_range::LongRead, Missing> {
        super::long_range::read_long(&self.paths, metric, from_ms, to_ms, buckets, cancel)
    }

    fn gpu_driver_facts(&self, cancel: &CancelToken) -> Vec<(String, crate::driver::DriverFacts)> {
        if cancel.sleep(DRIVER_FACTS_DELAY) {
            return Vec::new();
        }
        let root = SysRoot::real();
        let runner = package_answers();
        let Ok(pci) = hypsicare_inventory::pci::collect(&root, cancel) else { return Vec::new() };
        let Ok(Reading::Value(gpus)) = hypsicare_inventory::gpu::collect_drivers(&root, &*runner, &pci, cancel) else {
            return Vec::new();
        };
        gpus.iter().map(|g| (g.pci_address.clone(), crate::driver::DriverFacts::from_gpu(g))).collect()
    }
}

/// The hardware a capability needs before a tool for it means anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Needs {
    /// A tool that stands on its own (the journal reader, the service manager).
    Nothing,
    /// At least one physical disk.
    Disk,
    /// At least one NVMe controller.
    Nvme,
    /// At least one wireless adapter.
    WifiAdapter,
}

/// The first-run capability list: each line says what is actually true. A tool being installed is not the
/// capability: "Wi-Fi details" needs a wireless adapter *and* `iw`, "SMART health" needs a disk and `smartctl`.
/// `root` is the filesystem root the hardware is looked up under (`/sys`), `find` resolves a tool on `PATH`.
fn probe_capabilities(root: &Path, find: impl Fn(&str) -> Option<String>) -> Vec<Capability> {
    const ROWS: [(&str, &str, Needs); 5] = [
        ("SMART health", "smartctl", Needs::Disk),
        ("NVMe health", "nvme", Needs::Nvme),
        ("System journal", "journalctl", Needs::Nothing),
        ("Service control", "systemctl", Needs::Nothing),
        ("Wi-Fi details", "iw", Needs::WifiAdapter),
    ];
    ROWS.iter()
        .map(|(name, tool, needs)| {
            let (present, absent_detail, present_words) = match needs {
                Needs::Nothing => (true, "", ""),
                Needs::Disk => (has_physical_disk(root), "no physical disk found", "disk present, "),
                Needs::Nvme => (dir_has_entries(&root.join("sys/class/nvme")), "no NVMe drive", "NVMe drive present, "),
                Needs::WifiAdapter => (has_wifi_adapter(root), "no Wi-Fi adapter", "adapter present, "),
            };
            let state = if !present {
                Reading::Unavailable(Missing::not_present(absent_detail))
            } else {
                match find(tool) {
                    Some(_) => Reading::Value(format!("{present_words}{tool} installed")),
                    None => Reading::Unavailable(Missing::service_absent(*tool)),
                }
            };
            Capability { name: (*name).to_string(), state }
        })
        .collect()
}

fn dir_has_entries(p: &Path) -> bool {
    std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some())
}

/// A wireless interface (`wireless/` under a network device) or an 802.11 phy.
fn has_wifi_adapter(root: &Path) -> bool {
    if dir_has_entries(&root.join("sys/class/ieee80211")) {
        return true;
    }
    std::fs::read_dir(root.join("sys/class/net"))
        .is_ok_and(|d| d.flatten().any(|e| e.path().join("wireless").is_dir() || e.path().join("phy80211").exists()))
}

/// A block device backed by hardware: not a loop, RAM, zram or optical device, and with a `device` link.
fn has_physical_disk(root: &Path) -> bool {
    std::fs::read_dir(root.join("sys/block")).is_ok_and(|d| {
        d.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            !["loop", "ram", "zram", "sr", "dm-", "md", "nbd"].iter().any(|p| name.starts_with(p))
                && e.path().join("device").exists()
        })
    })
}

/// Looks `tool` up in `PATH` without running anything.
fn find_in_path(tool: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(tool))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        .map(|p| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_without_events_says_why_it_has_nothing() {
        let r = NoEventSource.recent(5, &CancelToken::new());
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(hypsicare_core::Unavailable::Unsupported));
    }

    fn caps(root: &Path, tools: &[&str]) -> Vec<(String, Reading<String>)> {
        let have: Vec<String> = tools.iter().map(|t| (*t).to_string()).collect();
        probe_capabilities(root, |t| have.iter().any(|h| h == t).then(|| format!("/usr/bin/{t}")))
            .into_iter()
            .map(|c| (c.name, c.state))
            .collect()
    }

    fn state<'a>(c: &'a [(String, Reading<String>)], name: &str) -> &'a Reading<String> {
        &c.iter().find(|(n, _)| n == name).expect("row").1
    }

    /// The first-run summary said "Wi-Fi details: detected" on a machine with no Wi-Fi adapter, because `iw` was
    /// installed.
    #[test]
    fn a_tool_without_its_hardware_is_not_a_capability() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = dir.path();
        std::fs::create_dir_all(r.join("sys/class/net/eno1/device")).unwrap();
        std::fs::create_dir_all(r.join("sys/class/net/lo")).unwrap();
        std::fs::create_dir_all(r.join("sys/block/loop0")).unwrap();
        std::fs::create_dir_all(r.join("sys/block/sda/device")).unwrap();
        let c = caps(r, &["iw", "smartctl", "nvme", "journalctl", "systemctl"]);
        let wifi = state(&c, "Wi-Fi details");
        let m = wifi.missing_reason().expect("no adapter");
        assert_eq!(m.kind, hypsicare_core::Unavailable::NotPresent);
        assert_eq!(m.detail, "no Wi-Fi adapter");
        let nvme = state(&c, "NVMe health").missing_reason().expect("no nvme");
        assert_eq!((nvme.kind, nvme.detail.as_str()), (hypsicare_core::Unavailable::NotPresent, "no NVMe drive"));
        assert_eq!(state(&c, "SMART health").clone().into_value().as_deref(), Some("disk present, smartctl installed"));
        assert_eq!(state(&c, "System journal").clone().into_value().as_deref(), Some("journalctl installed"));

        // An adapter without the tool is "iw not available"; with it, both facts are said.
        std::fs::create_dir_all(r.join("sys/class/net/wlp3s0/wireless")).unwrap();
        let c = caps(r, &[]);
        assert_eq!(
            state(&c, "Wi-Fi details").missing_reason().map(|m| m.kind),
            Some(hypsicare_core::Unavailable::ServiceAbsent)
        );
        let c = caps(r, &["iw"]);
        assert_eq!(state(&c, "Wi-Fi details").clone().into_value().as_deref(), Some("adapter present, iw installed"));
        // Loop devices are not disks.
        std::fs::remove_dir_all(r.join("sys/block/sda")).unwrap();
        std::fs::create_dir_all(r.join("sys/block/loop1/device")).unwrap();
        let c = caps(r, &["smartctl"]);
        assert_eq!(
            state(&c, "SMART health").missing_reason().map(|m| m.detail.clone()).as_deref(),
            Some("no physical disk found")
        );
    }

    #[test]
    fn path_lookup_finds_sh_and_not_nonsense() {
        assert!(find_in_path("sh").is_some());
        assert!(find_in_path("definitely-not-a-tool-xyz").is_none());
    }

    #[test]
    fn live_previous_run_on_an_empty_home_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = LiveSource::new(Paths::under(dir.path()));
        assert!(src.previous_run().is_none());
    }
}
