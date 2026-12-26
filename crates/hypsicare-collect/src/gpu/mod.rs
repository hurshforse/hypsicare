//! GPU collector (multi-GPU aware) and GPU driver information.
//!
//! GPUs are enumerated from `/sys/class/drm/card*` (PCI GPUs in PCI-address order get indexes `0, 1, ...`);
//! NVIDIA GPUs are additionally matched, by PCI bus id, to the devices NVML reports. Metric ids are
//! `gpu.<index>.<name>`:
//!
//! | suffix | unit | NVIDIA (NVML) | AMD (amdgpu sysfs) | Intel (i915 / xe) |
//! |---|---|---|---|---|
//! | `util` | % | utilisation | `gpu_busy_percent` | `Unsupported` (needs the perf PMU) |
//! | `mem_util` | % | memory controller | `mem_busy_percent` | - |
//! | `rc6_residency` | % | - | - | time in RC6 idle (a proxy, not engine utilisation) |
//! | `vram.used` / `vram.total` | B | memory info | `mem_info_vram_*` | - |
//! | `gtt.used` / `gtt.total` | B | - | `mem_info_gtt_*` | - |
//! | `temp` / `temp_junction` / `temp_mem` | degC | die | hwmon `edge` / `junction` / `mem` | hwmon `pkg` / `vram` |
//! | `power` / `power_limit` | W | board power / enforced limit | hwmon `power1_*` | hwmon power or `energy1_input` deltas |
//! | `fan_rpm` / `fan_pct` | RPM / % | percent only | hwmon `fan1_input` / `pwm1` | hwmon `fan1_input` |
//! | `clock.core` / `clock.mem` (`clock.sm` NVIDIA, `clock.core_max` Intel) | Hz | clock info | hwmon `freq*_input` or `pp_dpm_*` | `*_act_freq_mhz` |
//! | `throttle.*` / `violation.*` | flags / ms | clock-event reasons, violation counters | `Unsupported` (gpu_metrics is binary) | `throttle.active` |
//! | `voltage` | V | - | hwmon `in0_input` | - |
//!
//! A GPU whose `power/runtime_status` says `suspended` is not polled at all (its metrics are `Asleep` with a
//! detail saying so), so monitoring never wakes a hybrid laptop's dGPU.
//!
//! A metric whose file the driver does not provide is `Unsupported`; once a metric has produced a value, its file
//! vanishing is `NotPresent` (sensor loss), and a removed GPU makes all of its metrics `NotPresent`. NVIDIA GPUs
//! without a loadable NVML report every metric as `ServiceAbsent`.
//!
//! Per-process usage (NVML process lists, DRM fdinfo) is published through [`GpuCollector::usage_share`] so the
//! process collector can join it ([`crate::ProcessSnapshot::join_gpu`]).

mod driver;
mod fdinfo;
pub mod nvml;

pub use driver::{
    FirmwareEntry, GpuDriverInfo, ModuleInfo, NvidiaDriverInfo, NvidiaModuleFlavour, gpu_cmdline_params, taint_letters,
};

use crate::collector::Collector;
use crate::delta::DeltaTracker;
use crate::hwmon::{ChipIdentity, HwmonChip, HwmonKind, IdentityGuard, scan_hwmon};
use crate::util::{Out, desc, scale_int, to_f64};
use fdinfo::FdinfoScanner;
use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Unavailable, Unit};
use nvml::{Nvml, NvmlClock, NvmlLib, NvmlMemory, NvmlPolicy, NvmlUtilization, throttle};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const DRM_DIR: &str = "/sys/class/drm";

/// GPU vendor, from the PCI vendor id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuVendor {
    /// NVIDIA (`0x10de`).
    Nvidia,
    /// AMD / ATI (`0x1002`).
    Amd,
    /// Intel (`0x8086`).
    Intel,
    /// Any other vendor id (virtual GPUs, ARM SoCs, ...).
    Other(u16),
}

impl GpuVendor {
    fn from_pci(id: u16) -> Self {
        match id {
            0x10de => Self::Nvidia,
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            other => Self::Other(other),
        }
    }
}

/// Static identity of one GPU.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuInfo {
    /// Index used in metric ids (`gpu.<index>.*`).
    pub index: usize,
    /// DRM card name (`card1`), or `nvml<N>` for an NVML-only device.
    pub card: String,
    /// Vendor.
    pub vendor: GpuVendor,
    /// PCI address (`0000:08:00.0`), if PCI.
    pub pci_address: Option<String>,
    /// `vendor:device` PCI id (`10de:2684`).
    pub pci_id: Reading<String>,
    /// Bound kernel driver (`amdgpu`, `i915`, `xe`, `nvidia`, `nouveau`, ...).
    pub driver: Reading<String>,
    /// Marketing name when the driver reports one (NVML, amdgpu `product_name`).
    pub name: Reading<String>,
    /// Index in the NVML enumeration, if matched.
    pub nvml_index: Option<usize>,
}

/// One process's use of one GPU.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessGpuUsage {
    /// Process id.
    pub pid: u32,
    /// GPU index (`gpu.<index>.*`).
    pub gpu_index: usize,
    /// Device memory held, in bytes.
    pub vram_bytes: Reading<u64>,
    /// Busiest engine's utilisation over the last interval (fdinfo only; NVML is `Unsupported`).
    pub gpu_percent: Reading<f64>,
    /// `"nvml"` or `"fdinfo"`.
    pub source: String,
}

/// Latest per-process GPU usage, written by the GPU collector and read by the process collector.
pub type GpuUsageShare = Arc<Mutex<Vec<ProcessGpuUsage>>>;

#[derive(Debug, Clone, Copy)]
enum NvmlQ {
    Util,
    MemUtil,
    VramUsed,
    VramTotal,
    Temp,
    Power,
    PowerLimit,
    Fan,
    Clock(NvmlClock),
    ThrottleReasons,
    ThrottleMask(u64),
    Violation(NvmlPolicy),
}

enum Src {
    /// Integer file times a scale.
    Sys {
        path: String,
        scale: f64,
    },
    /// Percent file, validated to 0..=100.
    Percent {
        path: String,
    },
    /// `pp_dpm_*`: the line marked `*`, MHz to Hz.
    Dpm {
        path: String,
    },
    /// hwmon `pwmN` (0..=255) to percent.
    Pwm {
        path: String,
    },
    /// Cumulative micro-joules to watts.
    Energy {
        path: String,
        tracker: DeltaTracker<1>,
    },
    /// Cumulative milliseconds of RC6 residency to percent of time.
    Residency {
        path: String,
        tracker: DeltaTracker<1>,
    },
    Nvml(NvmlQ),
    Static(Missing),
}

struct Probe {
    id: MetricId,
    unit: Unit,
    label: String,
    source: String,
    confidence: Confidence,
    src: Src,
    /// Has produced a value at least once (turns "file absent" from `Unsupported` into `NotPresent`).
    seen: bool,
    /// The hwmon chip this probe reads from, verified before every read.
    hw: Option<HwBind>,
}

/// An hwmon chip a probe is bound to: the directory it currently lives in and who it must be.
#[derive(Debug, Clone)]
struct HwBind {
    dir: String,
    identity: ChipIdentity,
}

impl Src {
    fn path_mut(&mut self) -> Option<&mut String> {
        match self {
            Src::Sys { path, .. }
            | Src::Percent { path }
            | Src::Dpm { path }
            | Src::Pwm { path }
            | Src::Energy { path, .. }
            | Src::Residency { path, .. } => Some(path),
            Src::Nvml(_) | Src::Static(_) => None,
        }
    }

    /// Forgets rate history (the device or sensor went away).
    fn clear_history(&mut self) {
        match self {
            Src::Energy { tracker, .. } | Src::Residency { tracker, .. } => tracker.clear(),
            _ => {}
        }
    }
}

impl Probe {
    /// Points the probe at a chip that moved from `old` to `new` (`/sys/class/hwmon/<dir>`).
    fn rebind_hwmon(&mut self, new: &str) {
        let Some(hw) = self.hw.as_mut() else { return };
        let (old_prefix, new_prefix) = (format!("/sys/class/hwmon/{}/", hw.dir), format!("/sys/class/hwmon/{new}/"));
        if let Some(path) = self.src.path_mut()
            && let Some(rest) = path.strip_prefix(&old_prefix)
        {
            *path = format!("{new_prefix}{rest}");
        }
        if let Some(rest) = self.source.strip_prefix(&old_prefix) {
            self.source = format!("{new_prefix}{rest}");
        }
        hw.dir = new.to_string();
    }
}

struct Dev {
    info: GpuInfo,
    card_dir: String,
    probes: Vec<Probe>,
    /// Only the NVML library, no sysfs card.
    nvml_only: bool,
    /// The NVIDIA proprietary/open driver is bound (metrics come from NVML).
    uses_nvml: bool,
}

/// One DRM card as found in sysfs.
struct RawCard {
    card: String,
    pci: Option<String>,
    vendor: GpuVendor,
    pci_id: Reading<String>,
    driver: Reading<String>,
}

/// Where NVML comes from.
type NvmlHandle = Result<Box<dyn Nvml>, Missing>;

/// How NVML can be (re)loaded after construction.
#[derive(Debug, Clone)]
enum NvmlSource {
    /// The default library names (real root).
    Default,
    /// These library names only.
    Paths(Vec<String>),
    /// Supplied by the caller or deliberately absent (fixture tree): never reloaded.
    Fixed,
}

/// A rescan of GPUs, NVML and hwmon bindings happens every this many samples.
const MAINTENANCE_EVERY: u32 = 30;

/// Collects metrics from every GPU.
pub struct GpuCollector {
    root: SysRoot,
    nvml: NvmlHandle,
    nvml_source: NvmlSource,
    devices: Vec<Dev>,
    share: GpuUsageShare,
    /// Somebody asked for `share`; without a reader the per-process usage is not collected.
    share_wanted: AtomicBool,
    fdinfo: FdinfoScanner,
    fdinfo_enabled: bool,
    guard: IdentityGuard,
    since_maintenance: u32,
    maintenance_soon: bool,
    was_mismatch: bool,
    nvml_lost: bool,
}

impl std::fmt::Debug for GpuCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuCollector")
            .field("gpus", &self.devices.len())
            .field("nvml", &self.nvml.as_ref().map(|_| "loaded").map_err(|m| m.to_string()))
            .finish_non_exhaustive()
    }
}

fn num(v: Reading<u32>) -> Reading<f64> {
    v.map(f64::from)
}

fn mk(id: MetricId, unit: Unit, label: impl Into<String>, source: impl Into<String>, src: Src) -> Probe {
    Probe {
        id,
        unit,
        label: label.into(),
        source: source.into(),
        confidence: Confidence::Verified,
        src,
        seen: false,
        hw: None,
    }
}

fn unsupported_probe(id: MetricId, unit: Unit, label: &str, why: &str) -> Probe {
    mk(id, unit, label, "n/a", Src::Static(Missing::unsupported(why)))
}

impl GpuCollector {
    /// Enumerates GPUs. NVML is `dlopen`ed only when `root` is the real filesystem root, because a fixture tree
    /// describes a different machine than the one NVML would talk to; otherwise NVIDIA GPUs report
    /// `ServiceAbsent`. Use [`with_nvml_paths`](Self::with_nvml_paths) or [`with_nvml`](Self::with_nvml) to
    /// override.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        if root.is_real() {
            Self::build(root, NvmlLib::load_default().map(|l| Box::new(l) as Box<dyn Nvml>), NvmlSource::Default)
        } else {
            Self::build(
                root,
                Err(Missing::service_absent("NVML is only loaded on the real root (fixture tree in use)")),
                NvmlSource::Fixed,
            )
        }
    }

    /// Like [`new`](Self::new) but tries exactly these library names/paths for NVML, on any root.
    #[must_use]
    pub fn with_nvml_paths(root: &SysRoot, paths: &[&str]) -> Self {
        Self::build(
            root,
            NvmlLib::load(paths).map(|l| Box::new(l) as Box<dyn Nvml>),
            NvmlSource::Paths(paths.iter().map(|p| (*p).to_string()).collect()),
        )
    }

    /// Uses an already constructed NVML implementation (for tests and embedders).
    #[must_use]
    pub fn with_nvml(root: &SysRoot, nvml: Box<dyn Nvml>) -> Self {
        Self::build(root, Ok(nvml), NvmlSource::Fixed)
    }

    /// Enables or disables the DRM fdinfo per-process scan (default: enabled).
    pub fn set_fdinfo(&mut self, enabled: bool) {
        self.fdinfo_enabled = enabled;
    }

    fn build(root: &SysRoot, nvml: NvmlHandle, nvml_source: NvmlSource) -> Self {
        let mut c = Self {
            root: root.clone(),
            nvml,
            nvml_source,
            devices: Vec::new(),
            share: Arc::new(Mutex::new(Vec::new())),
            share_wanted: AtomicBool::new(false),
            fdinfo: FdinfoScanner::default(),
            fdinfo_enabled: true,
            guard: IdentityGuard::default(),
            since_maintenance: 0,
            maintenance_soon: false,
            was_mismatch: false,
            nvml_lost: false,
        };
        c.discover();
        c
    }

    /// Why NVML is not available, or `None` when it is loaded.
    #[must_use]
    pub fn nvml_status(&self) -> Option<&Missing> {
        self.nvml.as_ref().err()
    }

    /// The slot to hand to [`crate::ProcessCollector::set_gpu_source`]. Asking which processes use a GPU is most of
    /// what a sample costs, so it is done only once this has been called; the slot is empty until the next sample.
    #[must_use]
    pub fn usage_share(&self) -> GpuUsageShare {
        self.share_wanted.store(true, Ordering::Relaxed);
        Arc::clone(&self.share)
    }

    /// Identity of every GPU found.
    #[must_use]
    pub fn gpus(&self) -> Vec<GpuInfo> {
        self.devices.iter().map(|d| d.info.clone()).collect()
    }

    /// Driver information of every GPU (see [`GpuDriverInfo`]), read now.
    #[must_use]
    pub fn driver_info(&self) -> Vec<GpuDriverInfo> {
        self.devices
            .iter()
            .map(|d| {
                let n = match (&self.nvml, d.info.nvml_index) {
                    (Ok(n), Some(i)) => Some((n.as_ref(), i)),
                    _ => None,
                };
                driver::read_driver_info(&self.root, &d.info, n)
            })
            .collect()
    }

    /// Enumerates the DRM cards.
    fn enumerate_cards(&self) -> Vec<RawCard> {
        let mut raws: Vec<RawCard> = Vec::new();
        for name in self.root.list_dir(DRM_DIR).into_value().unwrap_or_default() {
            let is_card =
                name.strip_prefix("card").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !is_card {
                continue;
            }
            let dev = format!("{DRM_DIR}/{name}/device");
            let vendor_id = self
                .root
                .read_trimmed(format!("{dev}/vendor"))
                .into_value()
                .and_then(|v| u16::from_str_radix(v.trim_start_matches("0x"), 16).ok());
            let Some(vendor_id) = vendor_id else { continue };
            let device_id =
                self.root.read_trimmed(format!("{dev}/device")).map(|d| d.trim_start_matches("0x").to_lowercase());
            let base = |link: Reading<std::path::PathBuf>| {
                link.and_then(|p| {
                    p.file_name().map_or_else(
                        || Reading::Unavailable(Missing::error("empty link target")),
                        |n| Reading::Value(n.to_string_lossy().into_owned()),
                    )
                })
            };
            let pci = base(self.root.read_link(&dev)).into_value().filter(|p| p.contains(':'));
            raws.push(RawCard {
                pci,
                vendor: GpuVendor::from_pci(vendor_id),
                pci_id: device_id.map(|d| format!("{vendor_id:04x}:{d}")),
                driver: base(self.root.read_link(format!("{dev}/driver"))),
                card: name,
            });
        }
        raws.sort_by(|a, b| (a.pci.is_none(), &a.pci, &a.card).cmp(&(b.pci.is_none(), &b.pci, &b.card)));
        raws
    }

    fn nvml_index_of(&self, pci: Option<&String>) -> Option<usize> {
        match (&self.nvml, pci) {
            (Ok(n), Some(p)) => (0..n.device_count()).find(|&i| n.pci_bus_id(i).value() == Some(p)),
            _ => None,
        }
    }

    /// Builds the device for a card at `index`.
    fn build_dev(&self, index: usize, r: RawCard, chips: &[HwmonChip]) -> Dev {
        let card_dir = format!("{DRM_DIR}/{}/device", r.card);
        let driver_name = r.driver.value().cloned().unwrap_or_default();
        let uses_nvml = r.vendor == GpuVendor::Nvidia && driver_name == "nvidia";
        let nvml_index = if uses_nvml { self.nvml_index_of(r.pci.as_ref()) } else { None };
        let name = match (&self.nvml, nvml_index) {
            (Ok(n), Some(i)) => n.name(i),
            _ => self.root.read_trimmed(format!("{card_dir}/product_name")),
        };
        let info = GpuInfo {
            index,
            card: r.card.clone(),
            vendor: r.vendor,
            pci_address: r.pci.clone(),
            pci_id: r.pci_id,
            driver: r.driver,
            name,
            nvml_index,
        };
        let chip = r.pci.as_ref().and_then(|p| chips.iter().find(|c| c.device.as_deref() == Some(p)));
        let probes = self.probes_for(&info, &card_dir, chip, uses_nvml);
        Dev { info, card_dir, probes, nvml_only: false, uses_nvml }
    }

    /// First enumeration (at construction).
    fn discover(&mut self) {
        self.reconcile();
    }

    /// Brings the device list in line with the machine now, keeping every existing index:
    ///
    /// * new DRM cards (module loaded late, eGPU, VFIO release) are appended;
    /// * a card whose driver or card name changed (driver rebind, hot re-plug) is rebuilt in place;
    /// * NVML devices are bound as soon as NVML is usable;
    /// * hwmon chips that moved to another `hwmonN` are re-pointed (exact name and device match only).
    ///
    /// Cards that vanished stay in the list and report `NotPresent`.
    fn reconcile(&mut self) {
        let chips = scan_hwmon(&self.root);
        let raws = self.enumerate_cards();
        for r in raws {
            let existing = self.devices.iter().position(|d| {
                !d.nvml_only
                    && match (&d.info.pci_address, &r.pci) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => d.info.card == r.card,
                        _ => false,
                    }
            });
            match existing {
                None => {
                    let index = self.devices.len();
                    let dev = self.build_dev(index, r, &chips);
                    self.devices.push(dev);
                    self.fdinfo.devices_changed();
                }
                Some(i) => {
                    let old = &self.devices[i].info;
                    let uses_nvml = r.vendor == GpuVendor::Nvidia && r.driver.value().is_some_and(|d| d == "nvidia");
                    let wanted_nvml = if uses_nvml { self.nvml_index_of(r.pci.as_ref()) } else { None };
                    if old.card != r.card
                        || old.driver != r.driver
                        || self.devices[i].uses_nvml != uses_nvml
                        || old.nvml_index != wanted_nvml
                    {
                        let index = old.index;
                        self.devices[i] = self.build_dev(index, r, &chips);
                        self.fdinfo.devices_changed();
                    } else {
                        for p in &mut self.devices[i].probes {
                            let Some(hw) = &p.hw else { continue };
                            if let Some(c) = chips.iter().find(|c| c.identity() == hw.identity && c.dir != hw.dir) {
                                p.rebind_hwmon(&c.dir);
                            }
                        }
                    }
                }
            }
        }
        // NVML devices without a sysfs card (should not happen on a real machine, but never drop a GPU).
        if let Ok(n) = &self.nvml {
            let mut extra = Vec::new();
            for i in 0..n.device_count() {
                if self.devices.iter().any(|d| d.info.nvml_index == Some(i)) {
                    continue;
                }
                extra.push(i);
            }
            for i in extra {
                let Ok(n) = &self.nvml else { break };
                let info = GpuInfo {
                    index: self.devices.len(),
                    card: format!("nvml{i}"),
                    vendor: GpuVendor::Nvidia,
                    pci_address: n.pci_bus_id(i).into_value(),
                    pci_id: Reading::Unavailable(Missing::unsupported("not read through sysfs")),
                    driver: Reading::Value("nvidia".into()),
                    name: n.name(i),
                    nvml_index: Some(i),
                };
                let probes = self.probes_for(&info, "", None, true);
                self.devices.push(Dev { info, card_dir: String::new(), probes, nvml_only: true, uses_nvml: true });
            }
        }
    }

    /// Periodic work: reload NVML when it was absent or lost a GPU, then reconcile devices.
    fn maintain(&mut self) {
        self.since_maintenance = 0;
        self.maintenance_soon = false;
        let absent = self.nvml.as_ref().err().is_some_and(|m| m.kind == Unavailable::ServiceAbsent);
        if (absent || self.nvml_lost) && self.has_nvidia() {
            let fresh: Option<NvmlHandle> = match &self.nvml_source {
                NvmlSource::Default => Some(NvmlLib::load_default().map(|l| Box::new(l) as Box<dyn Nvml>)),
                NvmlSource::Paths(p) => {
                    let names: Vec<&str> = p.iter().map(String::as_str).collect();
                    Some(NvmlLib::load(&names).map(|l| Box::new(l) as Box<dyn Nvml>))
                }
                NvmlSource::Fixed => None,
            };
            if let Some(h) = fresh {
                // Drop the old library (nvmlShutdown) only when the new one initialised.
                if h.is_ok() || absent {
                    self.nvml = h;
                    self.nvml_lost = false;
                }
            }
        }
        self.reconcile();
    }

    fn has_nvidia(&self) -> bool {
        self.devices.iter().any(|d| d.info.vendor == GpuVendor::Nvidia)
            || self.enumerate_cards().iter().any(|r| r.vendor == GpuVendor::Nvidia)
    }

    fn probes_for(&self, info: &GpuInfo, dir: &str, chip: Option<&HwmonChip>, uses_nvml: bool) -> Vec<Probe> {
        let id = |s: &str| MetricId(format!("gpu.{}.{s}", info.index));
        let n = info.index;
        let mut p = Vec::new();
        if uses_nvml {
            let q = |s: &str, unit, label: &str, q| mk(id(s), unit, format!("GPU {n} {label}"), "nvml", Src::Nvml(q));
            p.push(q("util", Unit::Percent, "utilisation", NvmlQ::Util));
            p.push(q("mem_util", Unit::Percent, "memory controller utilisation", NvmlQ::MemUtil));
            p.push(q("vram.used", Unit::Bytes, "VRAM used", NvmlQ::VramUsed));
            p.push(q("vram.total", Unit::Bytes, "VRAM total", NvmlQ::VramTotal));
            p.push(q("temp", Unit::Celsius, "temperature", NvmlQ::Temp));
            p.push(q("power", Unit::Watts, "power draw", NvmlQ::Power));
            p.push(q("power_limit", Unit::Watts, "power limit", NvmlQ::PowerLimit));
            p.push(q("fan_pct", Unit::Percent, "fan speed", NvmlQ::Fan));
            p.push(q("clock.core", Unit::Hertz, "graphics clock", NvmlQ::Clock(NvmlClock::Graphics)));
            p.push(q("clock.sm", Unit::Hertz, "SM clock", NvmlQ::Clock(NvmlClock::Sm)));
            p.push(q("clock.mem", Unit::Hertz, "memory clock", NvmlQ::Clock(NvmlClock::Memory)));
            p.push(q("throttle.reasons", Unit::None, "clock event reason mask", NvmlQ::ThrottleReasons));
            p.push(q(
                "throttle.power",
                Unit::None,
                "throttled by power",
                NvmlQ::ThrottleMask(throttle::SW_POWER_CAP | throttle::HW_POWER_BRAKE),
            ));
            p.push(q(
                "throttle.thermal",
                Unit::None,
                "throttled by temperature",
                NvmlQ::ThrottleMask(throttle::SW_THERMAL | throttle::HW_THERMAL),
            ));
            p.push(q(
                "throttle.hw_slowdown",
                Unit::None,
                "hardware slowdown",
                NvmlQ::ThrottleMask(throttle::HW_SLOWDOWN),
            ));
            p.push(q(
                "violation.power_ms",
                Unit::Millis,
                "time held back by power (cumulative)",
                NvmlQ::Violation(NvmlPolicy::Power),
            ));
            p.push(q(
                "violation.thermal_ms",
                Unit::Millis,
                "time held back by temperature (cumulative)",
                NvmlQ::Violation(NvmlPolicy::Thermal),
            ));
            return p;
        }
        let sys = |s: &str, unit, label: &str, rel: &str, scale| {
            mk(
                id(s),
                unit,
                format!("GPU {n} {label}"),
                format!("{dir}/{rel}"),
                Src::Sys { path: format!("{dir}/{rel}"), scale },
            )
        };
        match info.vendor {
            GpuVendor::Amd => {
                p.push(mk(
                    id("util"),
                    Unit::Percent,
                    format!("GPU {n} utilisation"),
                    format!("{dir}/gpu_busy_percent"),
                    Src::Percent { path: format!("{dir}/gpu_busy_percent") },
                ));
                p.push(mk(
                    id("mem_util"),
                    Unit::Percent,
                    format!("GPU {n} memory utilisation"),
                    format!("{dir}/mem_busy_percent"),
                    Src::Percent { path: format!("{dir}/mem_busy_percent") },
                ));
                p.push(sys("vram.used", Unit::Bytes, "VRAM used", "mem_info_vram_used", 1.0));
                p.push(sys("vram.total", Unit::Bytes, "VRAM total", "mem_info_vram_total", 1.0));
                p.push(sys("gtt.used", Unit::Bytes, "GTT used", "mem_info_gtt_used", 1.0));
                p.push(sys("gtt.total", Unit::Bytes, "GTT total", "mem_info_gtt_total", 1.0));
                p.push(unsupported_probe(
                    id("throttle.reasons"),
                    Unit::None,
                    &format!("GPU {n} throttle reasons"),
                    "amdgpu exposes throttling only in the binary gpu_metrics file",
                ));
            }
            GpuVendor::Intel => {
                p.push(unsupported_probe(
                    id("util"),
                    Unit::Percent,
                    &format!("GPU {n} utilisation"),
                    "engine busy time needs the perf PMU (i915/xe), not sysfs; see rc6_residency",
                ));
                let card = format!("{DRM_DIR}/{}", info.card);
                let first = |cands: &[&str]| cands.iter().map(|c| format!("{card}/{c}")).find(|c| self.root.exists(c));
                match first(&[
                    "gt/gt0/rc6_residency_ms",
                    "power/rc6_residency_ms",
                    "device/tile0/gt0/gtidle/idle_residency_ms",
                ]) {
                    Some(path) => p.push(mk(
                        id("rc6_residency"),
                        Unit::Percent,
                        format!("GPU {n} time in RC6 idle"),
                        path.clone(),
                        Src::Residency { path, tracker: DeltaTracker::new() },
                    )),
                    None => p.push(unsupported_probe(
                        id("rc6_residency"),
                        Unit::Percent,
                        &format!("GPU {n} time in RC6 idle"),
                        "no RC6 residency file",
                    )),
                }
                for (suffix, label, cands) in [
                    (
                        "clock.core",
                        "actual clock",
                        &[
                            "gt/gt0/rps_act_freq_mhz",
                            "gt_act_freq_mhz",
                            "gt_cur_freq_mhz",
                            "device/tile0/gt0/freq0/act_freq",
                        ][..],
                    ),
                    (
                        "clock.core_max",
                        "maximum clock",
                        &["gt/gt0/rps_max_freq_mhz", "gt_max_freq_mhz", "device/tile0/gt0/freq0/max_freq"][..],
                    ),
                ] {
                    match first(cands) {
                        Some(path) => p.push(mk(
                            id(suffix),
                            Unit::Hertz,
                            format!("GPU {n} {label}"),
                            path.clone(),
                            Src::Sys { path, scale: 1e6 },
                        )),
                        None => p.push(unsupported_probe(
                            id(suffix),
                            Unit::Hertz,
                            &format!("GPU {n} {label}"),
                            "no frequency file",
                        )),
                    }
                }
                match first(&[
                    "gt/gt0/throttle_reason_status",
                    "gt_throttle_reason_status",
                    "device/tile0/gt0/freq0/throttle/status",
                ]) {
                    Some(path) => p.push(mk(
                        id("throttle.active"),
                        Unit::None,
                        format!("GPU {n} throttled"),
                        path.clone(),
                        Src::Sys { path, scale: 1.0 },
                    )),
                    None => p.push(unsupported_probe(
                        id("throttle.active"),
                        Unit::None,
                        &format!("GPU {n} throttled"),
                        "no throttle status file",
                    )),
                }
            }
            GpuVendor::Nvidia | GpuVendor::Other(_) => {}
        }
        let first_hw = p.len();
        self.hwmon_probes(info, dir, chip, &mut p);
        if let Some(chip) = chip {
            let prefix = format!("/sys/class/hwmon/{}/", chip.dir);
            for probe in &mut p[first_hw..] {
                if probe.source.starts_with(&prefix) {
                    probe.hw = Some(HwBind { dir: chip.dir.clone(), identity: chip.identity() });
                }
            }
        }
        p
    }

    fn hwmon_probes(&self, info: &GpuInfo, dir: &str, chip: Option<&HwmonChip>, p: &mut Vec<Probe>) {
        let n = info.index;
        let id = |s: &str| MetricId(format!("gpu.{n}.{s}"));
        let none = |why: &str| Missing::unsupported(why.to_string());
        let mut have: Vec<&str> = Vec::new();
        if let Some(chip) = chip {
            let lbl = |i: &crate::hwmon::HwmonInput| i.label.as_deref().unwrap_or("").to_ascii_lowercase();
            for i in &chip.inputs {
                let l = lbl(i);
                let path = chip.path(&i.file);
                let conf = if i.label.is_some() { Confidence::Verified } else { Confidence::Uncertain };
                let probe = |suffix: &str, unit, label: &str, src| {
                    let mut pr = mk(id(suffix), unit, format!("GPU {n} {label}"), path.clone(), src);
                    pr.confidence = conf;
                    pr
                };
                let sys = |kind: HwmonKind| Src::Sys { path: path.clone(), scale: kind.scale() };
                match i.kind {
                    HwmonKind::Temp => {
                        let (name, label): (&'static str, &str) = if l.contains("junction") || l.contains("hotspot") {
                            ("temp_junction", "junction temperature")
                        } else if l.contains("mem") || l.contains("vram") {
                            ("temp_mem", "memory temperature")
                        } else if l.is_empty()
                            || l.contains("edge")
                            || l.contains("pkg")
                            || l.contains("package")
                            || l.contains("gpu")
                        {
                            ("temp", "temperature")
                        } else {
                            continue;
                        };
                        if !have.contains(&name) {
                            add(p, &mut have, probe(name, Unit::Celsius, label, sys(HwmonKind::Temp)), name);
                        }
                    }
                    HwmonKind::Power if !have.contains(&"power") => {
                        add(p, &mut have, probe("power", Unit::Watts, "power draw", sys(HwmonKind::Power)), "power");
                    }
                    HwmonKind::Fan if !have.contains(&"fan_rpm") => {
                        add(p, &mut have, probe("fan_rpm", Unit::Rpm, "fan speed", sys(HwmonKind::Fan)), "fan_rpm");
                    }
                    HwmonKind::Voltage if i.index == 0 && !have.contains(&"voltage") => {
                        add(
                            p,
                            &mut have,
                            probe("voltage", Unit::Volts, "core voltage", sys(HwmonKind::Voltage)),
                            "voltage",
                        );
                    }
                    HwmonKind::Frequency => {
                        let name: &'static str =
                            if l.contains("mclk") || l.contains("mem") { "clock.mem" } else { "clock.core" };
                        if !have.contains(&name) {
                            add(
                                p,
                                &mut have,
                                probe(
                                    name,
                                    Unit::Hertz,
                                    if name == "clock.mem" { "memory clock" } else { "core clock" },
                                    sys(HwmonKind::Frequency),
                                ),
                                name,
                            );
                        }
                    }
                    _ => {}
                }
            }
            if !have.contains(&"power") && self.root.exists(chip.path("energy1_input")) {
                let path = chip.path("energy1_input");
                add(
                    p,
                    &mut have,
                    mk(
                        id("power"),
                        Unit::Watts,
                        format!("GPU {n} power draw (from energy counter)"),
                        path.clone(),
                        Src::Energy { path, tracker: DeltaTracker::new() },
                    ),
                    "power",
                );
            }
            for cap in ["power1_cap", "power1_max"] {
                if self.root.exists(chip.path(cap)) {
                    let path = chip.path(cap);
                    add(
                        p,
                        &mut have,
                        mk(
                            id("power_limit"),
                            Unit::Watts,
                            format!("GPU {n} power limit"),
                            path.clone(),
                            Src::Sys { path, scale: 1e-6 },
                        ),
                        "power_limit",
                    );
                    break;
                }
            }
            if self.root.exists(chip.path("pwm1")) {
                let path = chip.path("pwm1");
                add(
                    p,
                    &mut have,
                    mk(id("fan_pct"), Unit::Percent, format!("GPU {n} fan duty"), path.clone(), Src::Pwm { path }),
                    "fan_pct",
                );
            }
        }
        // Everything an AMD GPU can have but hwmon did not show: DPM clocks, else explicit Unsupported.
        if info.vendor == GpuVendor::Amd {
            for (name, file, label) in
                [("clock.core", "pp_dpm_sclk", "core clock"), ("clock.mem", "pp_dpm_mclk", "memory clock")]
            {
                if !have.contains(&name) {
                    let path = format!("{dir}/{file}");
                    add(
                        p,
                        &mut have,
                        mk(id(name), Unit::Hertz, format!("GPU {n} {label}"), path.clone(), Src::Dpm { path }),
                        name,
                    );
                }
            }
        }
        for (name, unit, label) in [
            ("temp", Unit::Celsius, "temperature"),
            ("power", Unit::Watts, "power draw"),
            ("power_limit", Unit::Watts, "power limit"),
            ("fan_rpm", Unit::Rpm, "fan speed"),
        ] {
            let relevant = !(info.vendor == GpuVendor::Intel && name == "fan_rpm" && chip.is_none());
            if !have.contains(&name) && relevant {
                let why = if chip.is_some() {
                    "driver's hwmon exposes no such sensor"
                } else {
                    "no hwmon device for this GPU"
                };
                p.push(mk(id(name), unit, format!("GPU {n} {label}"), "hwmon", Src::Static(none(why))));
            }
        }
    }
}

fn add(p: &mut Vec<Probe>, have: &mut Vec<&'static str>, probe: Probe, name: &'static str) {
    have.push(name);
    p.push(probe);
}

/// Parses the MHz of the `*`-marked line of a `pp_dpm_*` file.
pub(crate) fn parse_dpm_current_hz(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.trim_end().ends_with('*'))?;
    let mhz = line.split_once(':')?.1.trim().trim_end_matches('*').trim().to_ascii_lowercase();
    let v: f64 = mhz.strip_suffix("mhz")?.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v * 1e6)
}

/// Answers of one device that several metrics are made from, asked for once per sample.
#[derive(Default)]
struct NvmlOnce {
    utilization: Option<Reading<NvmlUtilization>>,
    memory: Option<Reading<NvmlMemory>>,
    throttle: Option<Reading<u64>>,
}

fn nvml_read(n: &dyn Nvml, idx: usize, q: NvmlQ, once: &mut NvmlOnce) -> Reading<f64> {
    let NvmlOnce { utilization, memory, throttle } = once;
    let mut utilization = || utilization.get_or_insert_with(|| n.utilization(idx)).clone();
    let mut memory = || memory.get_or_insert_with(|| n.memory(idx)).clone();
    let mut throttle = || throttle.get_or_insert_with(|| n.throttle_reasons(idx)).clone();
    match q {
        NvmlQ::Util => utilization().and_then(|u| Reading::finite(f64::from(u.gpu))),
        NvmlQ::MemUtil => utilization().and_then(|u| Reading::finite(f64::from(u.memory))),
        NvmlQ::VramUsed => memory().and_then(|m| Reading::finite(m.used as f64)),
        NvmlQ::VramTotal => memory().and_then(|m| Reading::finite(m.total as f64)),
        NvmlQ::Temp => num(n.temperature_c(idx)),
        NvmlQ::Power => n.power_mw(idx).and_then(|v| Reading::finite(f64::from(v) / 1000.0)),
        NvmlQ::PowerLimit => n.power_limit_mw(idx).and_then(|v| Reading::finite(f64::from(v) / 1000.0)),
        NvmlQ::Fan => num(n.fan_percent(idx)),
        NvmlQ::Clock(c) => n.clock_mhz(idx, c).and_then(|v| Reading::finite(f64::from(v) * 1e6)),
        NvmlQ::ThrottleReasons => to_f64(throttle()),
        NvmlQ::ThrottleMask(m) => throttle().map(|r| if r & m != 0 { 1.0 } else { 0.0 }),
        NvmlQ::Violation(p) => n.violation_ns(idx, p).and_then(|ns| Reading::finite(ns as f64 / 1e6)),
    }
}

fn read_probe(
    root: &SysRoot,
    nvml: &NvmlHandle,
    nvml_index: Option<usize>,
    once: &mut NvmlOnce,
    p: &mut Probe,
) -> Reading<f64> {
    let absent = |m: Missing, seen: bool| {
        // before the first value a missing file means the driver has no such interface; afterwards it is sensor loss
        if m.kind == Unavailable::NotPresent && !seen {
            Reading::Unavailable(Missing::unsupported(format!("{} (not exposed by this driver)", m.detail)))
        } else {
            Reading::Unavailable(m)
        }
    };
    let seen = p.seen;
    let r: Reading<f64> = match &mut p.src {
        Src::Static(m) => Reading::Unavailable(m.clone()),
        Src::Nvml(q) => match (nvml, nvml_index) {
            (Err(m), _) => Reading::Unavailable(m.clone()),
            (Ok(_), None) => Reading::Unavailable(Missing::not_present("GPU not enumerated by NVML")),
            (Ok(n), Some(i)) => nvml_read(n.as_ref(), i, *q, once),
        },
        Src::Sys { path, scale } => match root.read_i64(&*path) {
            Reading::Value(v) => scale_int(v, *scale),
            Reading::Unavailable(m) => absent(m, seen),
        },
        Src::Percent { path } => match root.read_u64(&*path) {
            Reading::Value(v) if v <= 100 => Reading::Value(v as f64),
            Reading::Value(v) => Reading::Unavailable(Missing::error(format!("{path}: {v} is not a percentage"))),
            Reading::Unavailable(m) => absent(m, seen),
        },
        Src::Dpm { path } => match root.read_to_string(&*path) {
            Reading::Value(t) => parse_dpm_current_hz(&t).map_or_else(
                || Reading::Unavailable(Missing::unsupported(format!("{path}: no active level marked"))),
                Reading::Value,
            ),
            Reading::Unavailable(m) => absent(m, seen),
        },
        Src::Pwm { path } => match root.read_u64(&*path) {
            Reading::Value(v) if v <= 255 => Reading::Value(v as f64 * 100.0 / 255.0),
            Reading::Value(v) => Reading::Unavailable(Missing::error(format!("{path}: {v} outside 0..255"))),
            Reading::Unavailable(m) => absent(m, seen),
        },
        Src::Energy { path, tracker } => {
            // stamped right before the counter read, not at the start of the batch
            let read_ts = crate::util::now();
            let c = match root.read_u64(&*path) {
                Reading::Unavailable(m) => Reading::Unavailable(if m.kind == Unavailable::NotPresent && !seen {
                    Missing::unsupported(m.detail)
                } else {
                    m
                }),
                v => v,
            };
            match tracker.update_reading(read_ts, c.map(|v| [v])) {
                Reading::Value(d) => Reading::finite(d.rate(0) * 1e-6),
                Reading::Unavailable(m) => Reading::Unavailable(m),
            }
        }
        Src::Residency { path, tracker } => {
            let read_ts = crate::util::now();
            let counters = root.read_u64(&*path).map(|v| [v]);
            match tracker.update_reading(read_ts, counters) {
                Reading::Value(d) => Reading::finite((d.delta[0] as f64 / (d.secs * 1000.0) * 100.0).min(100.0)),
                Reading::Unavailable(m) => absent(m, seen),
            }
        }
    };
    if r.is_value() {
        p.seen = true;
    }
    r
}

impl Collector for GpuCollector {
    fn name(&self) -> &'static str {
        "gpu"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        self.devices
            .iter()
            .flat_map(|d| d.probes.iter().map(|p| desc(&p.id, p.unit, &p.label, &p.source, p.confidence)))
            .collect()
    }

    fn sample(&mut self) -> Vec<Sample> {
        self.since_maintenance += 1;
        if self.since_maintenance >= MAINTENANCE_EVERY || self.maintenance_soon {
            self.maintain();
        }
        self.guard.begin_sample();
        let lost_before = self.nvml_lost;
        let mut out = Out::new();
        let Self { root, nvml, devices, guard, nvml_lost, .. } = self;
        for d in devices.iter_mut() {
            let present = if d.nvml_only { nvml.is_ok() } else { root.exists(&d.card_dir) };
            // A runtime-suspended GPU (hybrid laptop dGPU) must not be woken by monitoring: reading its sysfs
            // or asking NVML would power it up, or fail with EPERM/EIO depending on the kernel.
            let asleep = present
                && !d.nvml_only
                && root
                    .read_trimmed(format!("{}/power/runtime_status", d.card_dir))
                    .value()
                    .is_some_and(|s| s == "suspended" || s == "suspending");
            let mut once = NvmlOnce::default();
            for p in &mut d.probes {
                let bound = match &p.hw {
                    Some(hw) if present && !asleep => guard.check(root, &hw.dir, &hw.identity),
                    _ => Ok(()),
                };
                let r = if asleep {
                    p.src.clear_history();
                    Reading::Unavailable(Missing::with_detail(
                        Unavailable::Asleep,
                        format!("{} is runtime-suspended; not polled so that monitoring does not wake it", d.info.card),
                    ))
                } else if !present {
                    p.src.clear_history();
                    Reading::Unavailable(Missing::not_present(format!("{} removed", d.info.card)))
                } else if let Err(m) = bound {
                    // hwmonN now belongs to another chip (or is gone): never read it under this name
                    p.src.clear_history();
                    Reading::Unavailable(m)
                } else {
                    read_probe(root, nvml, d.info.nvml_index, &mut once, p)
                };
                if let Reading::Unavailable(m) = &r
                    && m.detail.contains(nvml::GPU_LOST)
                {
                    *nvml_lost = true;
                }
                out.put(&p.id, r);
            }
        }
        let mismatch = guard.saw_mismatch();
        self.maintenance_soon = (mismatch && !self.was_mismatch) || (self.nvml_lost && !lost_before);
        self.was_mismatch = mismatch;
        if self.share_wanted.load(Ordering::Relaxed) {
            self.publish_usage();
        }
        out.samples
    }
}

impl GpuCollector {
    fn publish_usage(&mut self) {
        let mut merged: HashMap<(u32, usize), ProcessGpuUsage> = HashMap::new();
        let mut put = |u: ProcessGpuUsage| {
            let key = (u.pid, u.gpu_index);
            match merged.get(&key) {
                Some(old) if old.vram_bytes.value() >= u.vram_bytes.value() => {}
                _ => {
                    merged.insert(key, u);
                }
            }
        };
        if let Ok(n) = &self.nvml {
            for d in self.devices.iter().filter(|d| d.uses_nvml) {
                let Some(i) = d.info.nvml_index else { continue };
                if let Reading::Value(list) = n.processes(i) {
                    for p in list {
                        put(ProcessGpuUsage {
                            pid: p.pid,
                            gpu_index: d.info.index,
                            vram_bytes: p.vram_bytes.map_or_else(
                                || Reading::Unavailable(Missing::unsupported("driver reports no per-process memory")),
                                Reading::Value,
                            ),
                            gpu_percent: Reading::Unavailable(Missing::unsupported(
                                "NVML per-process utilisation is not sampled",
                            )),
                            source: "nvml".into(),
                        });
                    }
                }
            }
        }
        let by_pci: HashMap<String, usize> = self
            .devices
            .iter()
            .filter_map(|d| d.info.pci_address.as_ref().map(|a| (a.to_lowercase(), d.info.index)))
            .collect();
        // a client's `fdinfo` names its GPU by PCI address, so without one nothing could be attributed
        if self.fdinfo_enabled && !by_pci.is_empty() {
            self.fdinfo.expect_silence(self.devices.iter().all(|d| d.uses_nvml));
            for u in self.fdinfo.scan(&self.root, false) {
                let Some(&gpu_index) = u.pdev.as_ref().and_then(|p| by_pci.get(p)) else { continue };
                put(ProcessGpuUsage {
                    pid: u.pid,
                    gpu_index,
                    vram_bytes: u.vram_bytes.map_or_else(
                        || Reading::Unavailable(Missing::unsupported("fdinfo has no device-memory line")),
                        Reading::Value,
                    ),
                    gpu_percent: u.gpu_percent,
                    source: "fdinfo".into(),
                });
            }
        }
        let mut v: Vec<ProcessGpuUsage> = merged.into_values().collect();
        v.sort_by_key(|u| (u.pid, u.gpu_index));
        *self.share.lock() = v;
    }
}

#[cfg(test)]
mod tests;
