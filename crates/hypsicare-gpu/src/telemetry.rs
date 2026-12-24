//! GPU sensor sources for [`crate::bench::GpuTelemetry`]: utilisation, temperature, clocks, power and VRAM
//! use, read read-only from sysfs (AMD, Intel, nouveau) or from `nvidia-smi` (NVIDIA proprietary driver).
//!
//! Every metric is optional: a sensor the driver does not expose is **omitted**, never reported as 0.
//! The sources take their file system and command runner as parameters (`SysRoot`, `CommandRunner`) so
//! tests use fixture trees and scripted output.
//!
//! Metric names (all `gpu.` prefixed): `utilization_percent`, `mem_utilization_percent`, `vram_used_mib`,
//! `vram_total_mib`, `temp_c`, `power_w`, `core_clock_mhz`, `mem_clock_mhz`.
//!
//! Driver resets are not readable without privileges (kernel log); a reset that destroys the wgpu device is
//! reported through the fault indicators (`faults.device_lost`) that the benchmark emits with every progress
//! update.

use crate::bench::GpuTelemetry;
use crate::device::GpuAdapterInfo;
use hypsicare_core::{CommandRunner, CommandSpec, Reading, SysRoot};
use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One set of named readings.
pub type Readings = Vec<(String, f64)>;

const MIB: f64 = 1024.0 * 1024.0;

/// Reads a sysfs device directory (`/sys/bus/pci/devices/<bus id>`).
#[derive(Debug, Clone)]
pub struct SysfsGpuTelemetry {
    root: SysRoot,
    /// Logical path of the PCI device directory, for example `/sys/bus/pci/devices/0000:03:00.0`.
    device_dir: String,
}

impl SysfsGpuTelemetry {
    /// Reads the PCI device directory `device_dir` (a logical path below `root`).
    #[must_use]
    pub fn from_device_dir(root: SysRoot, device_dir: impl Into<String>) -> Self {
        Self { root, device_dir: device_dir.into() }
    }

    /// Finds the sysfs directory of `info` by PCI bus id, falling back to matching vendor and device id
    /// under `/sys/class/drm`. `None` when the adapter has no PCI device (software rasterisers).
    #[must_use]
    pub fn for_adapter(root: SysRoot, info: &GpuAdapterInfo) -> Option<Self> {
        if info.is_software || info.vendor_id == 0 {
            return None;
        }
        let bus = info.pci_bus_id.trim().to_ascii_lowercase();
        if !bus.is_empty() {
            let dir = format!("/sys/bus/pci/devices/{bus}");
            if root.is_dir(&dir) {
                return Some(Self { root, device_dir: dir });
            }
        }
        let cards = root.list_dir("/sys/class/drm").into_value()?;
        for c in cards.iter().filter(|c| c.starts_with("card") && c[4..].bytes().all(|b| b.is_ascii_digit())) {
            let dir = format!("/sys/class/drm/{c}/device");
            let hex = |name: &str| {
                root.read_trimmed(format!("{dir}/{name}"))
                    .into_value()
                    .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
            };
            if hex("vendor") == Some(info.vendor_id) && hex("device") == Some(info.device_id) {
                return Some(Self { root, device_dir: dir });
            }
        }
        None
    }

    fn num(&self, rel: &str) -> Option<f64> {
        match self.root.read_u64(format!("{}/{rel}", self.device_dir)) {
            Reading::Value(v) => Some(v as f64),
            Reading::Unavailable(_) => None,
        }
    }

    fn hwmon_dirs(&self) -> Vec<String> {
        let base = format!("{}/hwmon", self.device_dir);
        self.root
            .list_dir(&base)
            .into_value()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.starts_with("hwmon"))
            .map(|n| format!("{base}/{n}"))
            .collect()
    }
}

impl GpuTelemetry for SysfsGpuTelemetry {
    fn sample(&self) -> Vec<(String, f64)> {
        let mut out: Vec<(String, f64)> = Vec::new();
        let mut put = |name: &str, v: Option<f64>| {
            if let Some(v) = v.filter(|v| v.is_finite()) {
                out.push((format!("gpu.{name}"), v));
            }
        };
        // amdgpu: busy percentages and VRAM counters live directly in the device directory.
        put("utilization_percent", self.num("gpu_busy_percent"));
        put("mem_utilization_percent", self.num("mem_busy_percent"));
        put("vram_used_mib", self.num("mem_info_vram_used").map(|b| b / MIB));
        put("vram_total_mib", self.num("mem_info_vram_total").map(|b| b / MIB));
        for hw in self.hwmon_dirs() {
            let rel = |f: &str| hw.strip_prefix(&self.device_dir).map(|h| format!("{}/{f}", h.trim_start_matches('/')));
            let read = |f: &str| rel(f).and_then(|r| self.num(&r));
            put("temp_c", read("temp1_input").map(|m| m / 1000.0));
            put("power_w", read("power1_average").or_else(|| read("power1_input")).map(|u| u / 1e6));
            put("core_clock_mhz", read("freq1_input").map(|h| h / 1e6));
            put("mem_clock_mhz", read("freq2_input").map(|h| h / 1e6));
        }
        // Intel (i915/xe): actual GT frequency under drm/card*.
        let drm = format!("{}/drm", self.device_dir);
        for card in
            self.root.list_dir(&drm).into_value().unwrap_or_default().into_iter().filter(|c| c.starts_with("card"))
        {
            let f = self
                .num(&format!("drm/{card}/gt_act_freq_mhz"))
                .or_else(|| self.num(&format!("drm/{card}/gt_cur_freq_mhz")));
            put("core_clock_mhz", f);
        }
        // Keep the first reading of each metric (a device may expose several hwmon nodes).
        let mut seen = std::collections::HashSet::new();
        out.retain(|(n, _)| seen.insert(n.clone()));
        out
    }
}

/// Reads an NVIDIA GPU through `nvidia-smi --query-gpu`, at most once per second.
pub struct NvidiaSmiTelemetry {
    runner: Arc<dyn CommandRunner>,
    pci_bus_id: String,
    min_interval: Duration,
    cache: Mutex<Option<(Instant, Readings)>>,
}

impl std::fmt::Debug for NvidiaSmiTelemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvidiaSmiTelemetry").field("pci_bus_id", &self.pci_bus_id).finish_non_exhaustive()
    }
}

/// The query fields, in the order [`parse_nvidia_smi`] expects.
const NVIDIA_FIELDS: [(&str, &str, f64); 8] = [
    ("utilization.gpu", "utilization_percent", 1.0),
    ("utilization.memory", "mem_utilization_percent", 1.0),
    ("temperature.gpu", "temp_c", 1.0),
    ("clocks.sm", "core_clock_mhz", 1.0),
    ("clocks.mem", "mem_clock_mhz", 1.0),
    ("power.draw", "power_w", 1.0),
    ("memory.used", "vram_used_mib", 1.0),
    ("memory.total", "vram_total_mib", 1.0),
];

/// Pads a PCI bus id to the 8-digit-domain form `nvidia-smi -i` expects.
#[must_use]
pub fn nvidia_bus_id(pci: &str) -> String {
    let pci = pci.trim();
    match pci.split_once(':') {
        Some((dom, rest)) if pci.matches(':').count() == 2 && dom.len() < 8 => format!("{dom:0>8}:{rest}"),
        _ => pci.to_string(),
    }
}

/// Parses one CSV line (`--format=csv,noheader,nounits`) of the fields above. Fields that are not numbers
/// (`[N/A]`, `[Not Supported]`, garbage) are omitted.
#[must_use]
pub fn parse_nvidia_smi(line: &str) -> Vec<(String, f64)> {
    line.split(',')
        .zip(NVIDIA_FIELDS)
        .filter_map(|(raw, (_, name, scale))| {
            raw.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| (format!("gpu.{name}"), v * scale))
        })
        .collect()
}

impl NvidiaSmiTelemetry {
    /// Queries the GPU at `pci_bus_id` (empty = the first GPU).
    #[must_use]
    pub fn new(runner: Arc<dyn CommandRunner>, pci_bus_id: &str) -> Self {
        Self {
            runner,
            pci_bus_id: if pci_bus_id.trim().is_empty() { String::new() } else { nvidia_bus_id(pci_bus_id) },
            min_interval: Duration::from_secs(1),
            cache: Mutex::new(None),
        }
    }

    /// The argv this source runs (for tests and logging).
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        let fields: Vec<&str> = NVIDIA_FIELDS.iter().map(|f| f.0).collect();
        let mut a = vec![format!("--query-gpu={}", fields.join(",")), "--format=csv,noheader,nounits".to_string()];
        if !self.pci_bus_id.is_empty() {
            a.push(format!("--id={}", self.pci_bus_id));
        }
        a
    }
}

impl GpuTelemetry for NvidiaSmiTelemetry {
    fn sample(&self) -> Vec<(String, f64)> {
        let mut cache = self.cache.lock();
        if let Some((at, v)) = cache.as_ref()
            && at.elapsed() < self.min_interval
        {
            return v.clone();
        }
        let spec = CommandSpec::new("nvidia-smi", self.argv()).timeout(Duration::from_secs(3)).output_cap(16 * 1024);
        let values = match self.runner.run(&spec) {
            Ok(o) if o.success() => o.stdout_lossy().lines().next().map(parse_nvidia_smi).unwrap_or_default(),
            _ => Vec::new(),
        };
        *cache = Some((Instant::now(), values.clone()));
        values
    }
}

/// How often [`BackgroundTelemetry`] samples its source.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Age above which stored readings are no longer handed out.
const MAX_READING_AGE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Latest {
    /// When the sample that produced `readings` was started.
    taken: Option<Instant>,
    readings: Readings,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    wake: Condvar,
}

/// Samples a slow sensor source on its own thread, so that [`GpuTelemetry::sample`] never blocks the caller.
///
/// Readings older than five seconds are withheld: a stale temperature is never shown as current. Dropping the
/// value asks the thread to stop without waiting for a sample in progress.
pub struct BackgroundTelemetry {
    shared: Arc<Shared>,
    max_age: Duration,
}

impl std::fmt::Debug for BackgroundTelemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundTelemetry").finish_non_exhaustive()
    }
}

impl BackgroundTelemetry {
    /// Takes one sample of `source` now, then keeps sampling it every second on a new thread.
    #[must_use]
    pub fn new(source: Arc<dyn GpuTelemetry>) -> Self {
        Self::with_timing(source, SAMPLE_INTERVAL, MAX_READING_AGE)
    }

    fn with_timing(source: Arc<dyn GpuTelemetry>, interval: Duration, max_age: Duration) -> Self {
        let shared = Arc::new(Shared::default());
        store_sample(&shared, source.as_ref());
        let worker = Arc::clone(&shared);
        // Should the thread not start, the first reading ages out and the sensors read as unavailable.
        let spawned = std::thread::Builder::new().name("gpu-sensors".into()).spawn(move || {
            loop {
                {
                    // The wait is counted from the end of the last sample, so a source that throttles itself
                    // to the same interval is never asked early and answered from its cache.
                    let mut latest = worker.latest.lock();
                    let deadline = Instant::now() + interval;
                    while !latest.stop && !worker.wake.wait_until(&mut latest, deadline).timed_out() {}
                    if latest.stop {
                        return;
                    }
                }
                store_sample(&worker, source.as_ref());
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("cannot start the GPU sensor thread: {e}");
        }
        Self { shared, max_age }
    }
}

/// Samples without holding the lock, then stores the result (also an empty one, so that a sensor that
/// stopped answering does not keep showing its last value).
fn store_sample(shared: &Shared, source: &dyn GpuTelemetry) {
    let started = Instant::now();
    let readings = source.sample();
    let mut latest = shared.latest.lock();
    latest.taken = Some(started);
    latest.readings = readings;
}

impl GpuTelemetry for BackgroundTelemetry {
    fn sample(&self) -> Vec<(String, f64)> {
        let latest = self.shared.latest.lock();
        match latest.taken {
            Some(at) if at.elapsed() < self.max_age => latest.readings.clone(),
            _ => Vec::new(),
        }
    }
}

impl Drop for BackgroundTelemetry {
    fn drop(&mut self) {
        self.shared.latest.lock().stop = true;
        self.shared.wake.notify_all();
    }
}

/// Chooses a sensor source for `info`: `nvidia-smi` for the proprietary NVIDIA driver, sysfs for everything
/// else. `None` for software rasterisers and when no source matches. `nvidia-smi` takes tens of milliseconds,
/// so it is sampled on a background thread ([`BackgroundTelemetry`]).
#[must_use]
pub fn autodetect(
    info: &GpuAdapterInfo,
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
) -> Option<Arc<dyn GpuTelemetry>> {
    if info.is_software {
        return None;
    }
    if info.vendor_id == 0x10DE && info.driver.to_ascii_lowercase().contains("nvidia") {
        let smi = Arc::new(NvidiaSmiTelemetry::new(runner, &info.pci_bus_id));
        return Some(Arc::new(BackgroundTelemetry::new(smi)));
    }
    SysfsGpuTelemetry::for_adapter(root, info).map(|t| Arc::new(t) as Arc<dyn GpuTelemetry>)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;
    use std::fs;

    fn write(root: &std::path::Path, rel: &str, content: &str) {
        let p = root.join(rel.trim_start_matches('/'));
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(p, content).expect("write");
    }

    fn amd_tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().expect("tempdir");
        let d = "sys/bus/pci/devices/0000:03:00.0";
        write(t.path(), &format!("{d}/gpu_busy_percent"), "87\n");
        write(t.path(), &format!("{d}/mem_info_vram_used"), "2147483648\n");
        write(t.path(), &format!("{d}/mem_info_vram_total"), "8589934592\n");
        write(t.path(), &format!("{d}/hwmon/hwmon4/temp1_input"), "61000\n");
        write(t.path(), &format!("{d}/hwmon/hwmon4/power1_average"), "142000000\n");
        write(t.path(), &format!("{d}/hwmon/hwmon4/freq1_input"), "2100000000\n");
        t
    }

    fn info(bus: &str) -> GpuAdapterInfo {
        // Never create a Vulkan instance here: loading every installed driver while another test creates the shared
        // software context crashed the test process (SIGSEGV inside the Vulkan loader, about 1 run in 12). The fields
        // these tests care about are all set below.
        let mut i = blank_info();
        i.is_software = false;
        i.vendor_id = 0x1002;
        i.device_id = 0x73bf;
        i.pci_bus_id = bus.to_string();
        i.driver = "radv".into();
        i
    }

    fn blank_info() -> GpuAdapterInfo {
        GpuAdapterInfo {
            name: "x".into(),
            vendor_id: 0,
            vendor_name: "x".into(),
            device_id: 0,
            device_type: "x".into(),
            backend: "Vulkan".into(),
            driver: String::new(),
            driver_info: String::new(),
            pci_bus_id: String::new(),
            vulkan_api_version: Reading::missing(hypsicare_core::Unavailable::Unsupported),
            subgroup_min_size: 0,
            subgroup_max_size: 0,
            max_buffer_size: 0,
            max_storage_buffer_binding_size: 0,
            max_texture_dimension_2d: 0,
            is_software: false,
        }
    }

    #[test]
    fn amd_sysfs_metrics_are_read_and_missing_ones_omitted() {
        let t = amd_tree();
        let src = SysfsGpuTelemetry::for_adapter(SysRoot::new(t.path()), &info("0000:03:00.0")).expect("found");
        let m: std::collections::HashMap<_, _> = src.sample().into_iter().collect();
        assert_eq!(m["gpu.utilization_percent"], 87.0);
        assert_eq!(m["gpu.vram_used_mib"], 2048.0);
        assert_eq!(m["gpu.vram_total_mib"], 8192.0);
        assert_eq!(m["gpu.temp_c"], 61.0);
        assert_eq!(m["gpu.power_w"], 142.0);
        assert_eq!(m["gpu.core_clock_mhz"], 2100.0);
        // No mclk, no mem_busy_percent in the fixture: omitted, not 0.
        assert!(!m.contains_key("gpu.mem_clock_mhz"));
        assert!(!m.contains_key("gpu.mem_utilization_percent"));
    }

    #[test]
    fn adapter_is_found_by_vendor_and_device_id_without_a_bus_id() {
        let t = tempfile::tempdir().expect("tempdir");
        write(t.path(), "sys/class/drm/card1/device/vendor", "0x1002\n");
        write(t.path(), "sys/class/drm/card1/device/device", "0x73bf\n");
        write(t.path(), "sys/class/drm/card1/device/gpu_busy_percent", "5\n");
        let src = SysfsGpuTelemetry::for_adapter(SysRoot::new(t.path()), &info("")).expect("found");
        assert_eq!(src.sample(), vec![("gpu.utilization_percent".to_string(), 5.0)]);
        let mut other = info("");
        other.device_id = 1;
        assert!(SysfsGpuTelemetry::for_adapter(SysRoot::new(t.path()), &other).is_none());
    }

    #[test]
    fn missing_tree_yields_no_metrics() {
        let t = tempfile::tempdir().expect("tempdir");
        let src = SysfsGpuTelemetry::from_device_dir(SysRoot::new(t.path()), "/sys/bus/pci/devices/0000:09:00.0");
        assert!(src.sample().is_empty());
    }

    #[test]
    fn nvidia_smi_csv_parsing_omits_unsupported_fields() {
        let m = parse_nvidia_smi("97, 40, 71, 1980, 9501, 312.55, 5120, 12288");
        assert_eq!(m.len(), 8);
        assert_eq!(m[0], ("gpu.utilization_percent".to_string(), 97.0));
        assert_eq!(m[5], ("gpu.power_w".to_string(), 312.55));
        let m = parse_nvidia_smi("97, [N/A], 71, [Not Supported], 9501, garbage, -3, 12288");
        let names: Vec<_> = m.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(names, ["gpu.utilization_percent", "gpu.temp_c", "gpu.mem_clock_mhz", "gpu.vram_total_mib"]);
        assert!(parse_nvidia_smi("").is_empty());
        assert!(parse_nvidia_smi("1,2,3,4,5,6,7,8,9,10,11").len() == 8);
    }

    #[test]
    fn nvidia_smi_is_throttled_and_uses_a_padded_bus_id() {
        assert_eq!(nvidia_bus_id("0000:01:00.0"), "00000000:01:00.0");
        assert_eq!(nvidia_bus_id("00000000:01:00.0"), "00000000:01:00.0");
        let runner = Arc::new(ScriptedCommandRunner::new());
        let src = NvidiaSmiTelemetry::new(runner.clone(), "0000:01:00.0");
        let argv = src.argv();
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        runner.ok("nvidia-smi", &args, "50, 10, 60, 1500, 7000, 200.0, 1024, 8192\n");
        assert_eq!(src.sample().len(), 8);
        assert_eq!(src.sample().len(), 8);
        assert_eq!(runner.calls().len(), 1, "second sample must come from the cache");
    }

    #[test]
    fn absent_nvidia_smi_gives_no_metrics() {
        let runner = Arc::new(ScriptedCommandRunner::new());
        runner.absent("nvidia-smi");
        assert!(NvidiaSmiTelemetry::new(runner, "").sample().is_empty());
    }

    /// Takes 200 ms per sample, as a slow `nvidia-smi` would.
    struct SlowSensor {
        samples: std::sync::atomic::AtomicU64,
    }

    impl GpuTelemetry for SlowSensor {
        fn sample(&self) -> Vec<(String, f64)> {
            std::thread::sleep(Duration::from_millis(200));
            let n = self.samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            vec![("gpu.temp_c".to_string(), 50.0 + n as f64)]
        }
    }

    fn slow_sensor() -> Arc<SlowSensor> {
        Arc::new(SlowSensor { samples: Default::default() })
    }

    #[test]
    fn background_sampling_never_blocks_the_caller() {
        let sensor = slow_sensor();
        let src = BackgroundTelemetry::with_timing(sensor.clone(), Duration::from_millis(10), MAX_READING_AGE);
        // The first sample was taken before `with_timing` returned.
        assert!(!src.sample().is_empty());
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            let t = Instant::now();
            let readings = src.sample();
            assert!(t.elapsed() < Duration::from_millis(5), "{:?}", t.elapsed());
            assert!(!readings.is_empty());
            std::thread::sleep(Duration::from_millis(7));
        }
        assert!(src.sample()[0].1 > 50.0, "the thread must have stored newer readings");
    }

    #[test]
    fn readings_older_than_the_limit_come_back_empty() {
        let src = BackgroundTelemetry::with_timing(slow_sensor(), Duration::from_secs(60), Duration::from_millis(400));
        assert!(!src.sample().is_empty());
        std::thread::sleep(Duration::from_millis(300));
        assert!(src.sample().is_empty(), "age counts from the start of the sample");
    }

    #[test]
    fn dropping_background_telemetry_stops_its_thread_without_waiting() {
        let sensor = slow_sensor();
        let src = BackgroundTelemetry::with_timing(sensor.clone(), Duration::from_millis(10), MAX_READING_AGE);
        std::thread::sleep(Duration::from_millis(60));
        let t = Instant::now();
        drop(src);
        assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
        // The thread's handle on the source is released once it has seen the stop flag.
        let until = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&sensor) > 1 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(Arc::strong_count(&sensor), 1);
    }

    #[test]
    fn software_adapters_get_no_telemetry() {
        let mut i = blank_info();
        i.is_software = true;
        assert!(autodetect(&i, SysRoot::real(), Arc::new(ScriptedCommandRunner::new())).is_none());
    }
}
