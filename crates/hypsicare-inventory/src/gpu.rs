//! GPU inventory and the GPU driver block (kernel module, NVIDIA flavour, Vulkan/Mesa, package owner).

pub use crate::gpu_driver::{DriverEvent, DriverEventKind};
use crate::gpu_driver::{KernelLog, package_details};
use crate::pci::PciDevice;
use crate::util::{read_num, read_text, run_stdout, some_or_absent};
use hypsicare_core::{CancelToken, CommandRunner, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// Which NVIDIA kernel module flavour is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NvidiaFlavor {
    /// The proprietary (closed) kernel module.
    Proprietary,
    /// NVIDIA's open-source kernel module (`NVIDIA UNIX Open Kernel Module`).
    OpenKernelModule,
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// Vulkan driver identity of one physical device (from `vulkaninfo --summary`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VulkanDriver {
    /// Device name as the Vulkan driver reports it.
    pub device_name: Reading<String>,
    /// `driverName` (`NVIDIA`, `radv`, `Intel open-source Mesa driver`, ...).
    pub driver_name: Reading<String>,
    /// `driverInfo` (`580.76.05`, `Mesa 25.1.4`).
    pub driver_info: Reading<String>,
    /// Vulkan API version.
    pub api_version: Reading<String>,
    /// Conformance version.
    pub conformance_version: Reading<String>,
}

/// The driver block recorded for every GPU (ARCHITECTURE section 6, "GPU driver info").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuDriver {
    /// Bound kernel driver (`nvidia`, `amdgpu`, `i915`, `xe`, `nouveau`).
    pub kernel_driver: Reading<String>,
    /// Module version (`/sys/module/<m>/version`).
    pub module_version: Reading<String>,
    /// Module `srcversion` hash.
    pub module_srcversion: Reading<String>,
    /// `true` when the module ships with the kernel; `false` for DKMS/akmods/vendor modules.
    pub in_tree: Reading<bool>,
    /// Module taint letters (`OE` = out-of-tree + unsigned).
    pub module_taint: Reading<String>,
    /// NVIDIA proprietary vs open kernel module.
    pub nvidia_flavor: Reading<NvidiaFlavor>,
    /// NVIDIA driver version from `/proc/driver/nvidia/version`.
    pub nvidia_driver_version: Reading<String>,
    /// Driver version as NVML (`nvidia-smi`) reports it.
    pub nvml_driver_version: Reading<String>,
    /// Mesa version when a Mesa Vulkan driver serves this GPU.
    pub mesa_version: Reading<String>,
    /// Vulkan driver identity.
    pub vulkan: Reading<VulkanDriver>,
    /// OpenGL renderer string. Needs a display connection, which the inventory never makes.
    pub opengl_renderer: Reading<String>,
    /// Firmware files loaded by the driver (needs debugfs or the journal; not collected here).
    pub firmware_files: Reading<Vec<String>>,
    /// GPU-related words on the kernel command line.
    pub cmdline_params: Reading<Vec<String>>,
    /// Distribution package that owns the kernel module file or, for a module built on this machine (DKMS), the
    /// DKMS source it was built from (`update_note` says which).
    pub package: Reading<String>,
    /// Whether the locally cached repository metadata holds a newer version of the package that owns the
    /// driver (`update_note` says what the answer is based on). Never refreshes the metadata.
    pub update_available: Reading<bool>,
    /// Installed version of the owning package (`580.76.05-1.fc42` style, as the package manager prints it).
    #[serde(default = "not_in_snapshot")]
    pub package_version: Reading<String>,
    /// Newest version of the owning package in the cached metadata (the installed version when up to date).
    #[serde(default = "not_in_snapshot")]
    pub candidate_version: Reading<String>,
    /// Which tool and metadata the update answer comes from, and its caveats (stale cache, kernel package).
    #[serde(default = "not_in_snapshot")]
    pub update_note: Reading<String>,
    /// The newest driver module load line in the current boot's kernel log.
    #[serde(default = "not_in_snapshot")]
    pub last_module_load: Reading<DriverEvent>,
    /// The newest GPU reset, hang, NVIDIA `Xid` or fallen-off-the-bus line for this GPU, from this or the
    /// previous boot (`DriverEvent::previous_boot` says which).
    #[serde(default = "not_in_snapshot")]
    pub last_reset: Reading<DriverEvent>,
}

/// Serde default for driver fields that snapshots written by older versions do not hold.
fn not_in_snapshot<T>() -> Reading<T> {
    Reading::missing_with(Unavailable::NotSampled, "not recorded by the version that wrote this snapshot")
}

/// One GPU.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    /// PCI address; the stable identity of the GPU.
    pub pci_address: String,
    /// Vendor id (`10de`).
    pub vendor_id: Reading<String>,
    /// Device id (`2208`).
    pub device_id: Reading<String>,
    /// Vendor name from `pci.ids`.
    pub vendor_name: Reading<String>,
    /// Device name from `pci.ids`.
    pub device_name: Reading<String>,
    /// Board/subsystem name from `pci.ids`.
    pub subsystem_name: Reading<String>,
    /// Marketing model from the driver (`NVIDIA GeForce RTX 3080 Ti`).
    pub model: Reading<String>,
    /// Dedicated video memory in bytes.
    pub vram_total_bytes: Reading<u64>,
    /// Video BIOS version.
    pub vbios_version: Reading<String>,
    /// DRM card node (`card1`).
    pub drm_card: Reading<String>,
    /// Whether the firmware used this GPU as the boot display.
    pub boot_vga: Reading<bool>,
    /// Driver block.
    pub driver: GpuDriver,
}

/// Parsed `/proc/driver/nvidia/version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvidiaVersionInfo {
    /// Open or proprietary.
    pub flavor: NvidiaFlavor,
    /// Driver version, for example `615.78.08`.
    pub version: Option<String>,
}

fn looks_like_version(tok: &str) -> bool {
    tok.contains('.')
        && tok.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && tok.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

/// Parses `/proc/driver/nvidia/version`.
#[must_use]
pub fn parse_nvidia_version(text: &str) -> Option<NvidiaVersionInfo> {
    let line = text.lines().find(|l| l.contains("NVRM version"))?;
    let flavor = if line.contains("Open Kernel Module") {
        NvidiaFlavor::OpenKernelModule
    } else if line.contains("Kernel Module") {
        NvidiaFlavor::Proprietary
    } else {
        NvidiaFlavor::Unknown
    };
    let version = line.split_whitespace().find(|t| looks_like_version(t)).map(str::to_string);
    Some(NvidiaVersionInfo { flavor, version })
}

/// Fields of `/proc/driver/nvidia/gpus/<addr>/information` that the inventory records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvidiaGpuInfo {
    /// `Model`.
    pub model: Option<String>,
    /// `Video BIOS`.
    pub vbios: Option<String>,
}

/// Parses `/proc/driver/nvidia/gpus/<addr>/information`.
#[must_use]
pub fn parse_nvidia_gpu_info(text: &str) -> NvidiaGpuInfo {
    let mut info = NvidiaGpuInfo::default();
    for line in text.lines() {
        if let Some((k, v)) = crate::util::split_kv(line, ':') {
            if v.is_empty() {
                continue;
            }
            match k {
                "Model" => info.model = Some(crate::util::clip(v, 128)),
                "Video BIOS" => info.vbios = Some(crate::util::clip(v, 64)),
                _ => {}
            }
        }
    }
    info
}

/// One row of `nvidia-smi --query-gpu=pci.bus_id,name,memory.total,driver_version,vbios_version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmiRow {
    /// PCI address normalised to `dddd:bb:ss.f` lowercase.
    pub address: String,
    /// GPU name.
    pub name: String,
    /// Memory in bytes.
    pub memory_bytes: Option<u64>,
    /// Driver version.
    pub driver_version: String,
    /// VBIOS version.
    pub vbios_version: String,
}

/// Normalises an `nvidia-smi` bus id (`00000000:08:00.0`, `00010000:e0:00.0`) to `dddd:bb:ss.f`.
///
/// The domain is parsed as a number so a non-zero domain (VMD) is kept; no byte slicing is done on the
/// untrusted text.
#[must_use]
pub fn normalise_bus_id(bus: &str) -> Option<String> {
    let (dom, rest) = bus.split_once(':')?;
    let (b, devfn) = rest.split_once(':')?;
    let (d, f) = devfn.split_once('.')?;
    let hex = |t: &str, max_len: usize| -> Option<u32> {
        if t.is_empty() || t.len() > max_len || !t.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(t, 16).ok()
    };
    let (dom, b, d, f) = (hex(dom, 8)?, hex(b, 2)?, hex(d, 2)?, hex(f, 1)?);
    if f > 7 {
        return None;
    }
    let addr = format!("{dom:04x}:{b:02x}:{d:02x}.{f:x}");
    crate::pci::is_pci_address(&addr).then_some(addr)
}

/// Parses the CSV output of `nvidia-smi --query-gpu=pci.bus_id,name,memory.total,driver_version,vbios_version
/// --format=csv,noheader,nounits` (memory in MiB). Malformed rows are skipped.
#[must_use]
pub fn parse_nvidia_smi(text: &str) -> Vec<SmiRow> {
    text.lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split(',').map(str::trim).collect();
            if parts.len() < 5 {
                return None;
            }
            let bus = parts[0];
            let n = parts.len();
            let name = parts[1..n - 3].join(", ");
            let address = normalise_bus_id(bus)?;
            let memory_bytes = parts[n - 3].parse::<u64>().ok().and_then(|m| m.checked_mul(1024 * 1024));
            Some(SmiRow {
                address,
                name,
                memory_bytes,
                driver_version: parts[n - 2].to_string(),
                vbios_version: parts[n - 1].to_string(),
            })
        })
        .collect()
}

/// A device block from `vulkaninfo --summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VulkanSummaryDevice {
    /// Vendor id as lowercase hex (no prefix).
    pub vendor_id: Option<String>,
    /// Device id as lowercase hex.
    pub device_id: Option<String>,
    /// All `key = value` pairs of the block.
    pub fields: std::collections::BTreeMap<String, String>,
}

/// Parses `vulkaninfo --summary` into per-GPU blocks.
#[must_use]
pub fn parse_vulkaninfo_summary(text: &str) -> Vec<VulkanSummaryDevice> {
    let mut out: Vec<VulkanSummaryDevice> = Vec::new();
    let mut in_devices = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("GPU")
            && t.ends_with(':')
            && t[3..t.len() - 1].bytes().all(|b| b.is_ascii_digit())
            && t.len() > 4
        {
            in_devices = true;
            out.push(VulkanSummaryDevice::default());
            continue;
        }
        if !in_devices {
            continue;
        }
        let Some(dev) = out.last_mut() else { continue };
        if let Some((k, v)) = crate::util::split_kv(t, '=') {
            if k.is_empty() || k.contains(' ') {
                continue;
            }
            let v = crate::util::clip(v, 160);
            match k {
                "vendorID" => dev.vendor_id = v.strip_prefix("0x").map(str::to_ascii_lowercase),
                "deviceID" => dev.device_id = v.strip_prefix("0x").map(str::to_ascii_lowercase),
                _ => {}
            }
            dev.fields.insert(k.to_string(), v);
        }
    }
    out
}

const GPU_CMDLINE_PREFIXES: &[&str] = &[
    "nomodeset",
    "nouveau.",
    "nvidia.",
    "nvidia-drm.",
    "nvidia_drm.",
    "nvidia-modeset.",
    "nvidia_modeset.",
    "amdgpu.",
    "radeon.",
    "i915.",
    "xe.",
    "video=",
    "vga=",
    "modprobe.blacklist=",
    "initcall_blacklist=",
    "rd.driver.blacklist=",
    "module_blacklist=",
    "pcie_aspm",
    "pci=",
    "iommu",
    "amd_iommu",
    "intel_iommu",
];

/// Extracts GPU-relevant parameters from the kernel command line.
#[must_use]
pub fn gpu_cmdline_params(cmdline: &str) -> Vec<String> {
    cmdline
        .split_whitespace()
        .filter(|t| GPU_CMDLINE_PREFIXES.iter().any(|p| t.starts_with(p)))
        .map(|t| crate::util::clip(t, 128))
        .collect()
}

/// argv used to query Vulkan without any display: `env` clears the variables a Vulkan loader would use to
/// reach the session's compositor or X server (`CommandSpec` has no environment control yet).
pub const VULKANINFO_ARGV: [&str; 8] =
    ["-u", "DISPLAY", "-u", "WAYLAND_DISPLAY", "-u", "XDG_RUNTIME_DIR", "vulkaninfo", "--summary"];

fn run_vulkaninfo(runner: &dyn CommandRunner, cancel: &CancelToken) -> Reading<String> {
    let args = &VULKANINFO_ARGV[..];
    match crate::util::run_tool(runner, cancel, "env", args) {
        Err(m) => Reading::Unavailable(m),
        Ok(out) if out.success() => Reading::Value(out.stdout_lossy()),
        // `env` reports a missing program with exit status 127.
        Ok(out) if out.exit.code == Some(127) => {
            Reading::missing_with(Unavailable::ServiceAbsent, "vulkaninfo is not installed (vulkan-tools)")
        }
        Ok(out) => Reading::Unavailable(crate::util::classify_failure("vulkaninfo", &out)),
    }
}

fn module_info(root: &SysRoot, module: &str) -> (Reading<String>, Reading<String>, Reading<bool>, Reading<String>) {
    let base = format!("/sys/module/{module}");
    let version = read_text(root, &format!("{base}/version"));
    let src = read_text(root, &format!("{base}/srcversion"));
    let taint = root.read_trimmed(format!("{base}/taint"));
    let in_tree = match &taint {
        Reading::Value(t) => Reading::Value(!t.contains('O')),
        Reading::Unavailable(_) if root.is_dir(&base) => Reading::Value(true),
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };
    (version, src, in_tree, taint)
}

/// How a package was found for the driver module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerBasis {
    /// The package owns the module file.
    ModuleFile,
    /// The module file is owned by nothing (it was built on this machine); the package owns the DKMS source
    /// directory `/usr/src/<module>-<version>` the module was built from.
    DkmsSource,
}

/// The owner of a path, or the fact that nothing owns it.
enum Ownership {
    Owner(String),
    NotOwned,
}

/// Owner of `path` according to the package manager that is present.
fn owner_of_path(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    path: &str,
) -> Result<Ownership, hypsicare_core::Missing> {
    // Package databases record the canonical path (`/usr/lib/...`), while modinfo often prints `/lib/...`.
    let canonical =
        if path.starts_with("/lib/") || path.starts_with("/lib64/") { format!("/usr{path}") } else { path.to_string() };
    let (tool, args): (&str, Vec<&str>) = if root.exists("/var/lib/rpm") || root.exists("/usr/lib/sysimage/rpm") {
        ("rpm", vec!["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &canonical])
    } else if root.exists("/var/lib/dpkg/status") {
        ("dpkg", vec!["-S", path])
    } else if root.exists("/var/lib/pacman") {
        ("pacman", vec!["-Qqo", &canonical])
    } else {
        return Err(hypsicare_core::Missing::unsupported("no supported package manager database found"));
    };
    let out = crate::util::run_tool(runner, cancel, tool, &args)?;
    if out.success() {
        let t = out.stdout_lossy();
        let line = t.lines().next().unwrap_or("").trim();
        // dpkg prints "pkg: /path".
        let name = line.split(": ").next().unwrap_or(line);
        if name.is_empty() {
            Err(hypsicare_core::Missing::error(format!("{tool} returned no package name")))
        } else {
            Ok(Ownership::Owner(crate::util::clip(name, 160)))
        }
    } else {
        let err = format!("{} {}", out.stdout_lossy(), out.stderr_lossy()).to_ascii_lowercase();
        if err.contains("not owned") || err.contains("no path found") || err.contains("no package owns") {
            Ok(Ownership::NotOwned)
        } else {
            Err(crate::util::classify_failure(tool, &out))
        }
    }
}

/// Distribution package of the driver module, via the package manager that is present: the package that owns
/// the module file or, for a module built on this machine (DKMS, akmods), the package that owns its DKMS source
/// directory `/usr/src/<module>-<version>`.
fn package_owner(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    module: &str,
    module_version: Option<&str>,
) -> (Reading<String>, OwnerBasis) {
    let basis = OwnerBasis::ModuleFile;
    let file = match run_stdout(runner, cancel, "modinfo", &["-F", "filename", module]) {
        Reading::Value(t) => t.lines().next().unwrap_or("").trim().to_string(),
        Reading::Unavailable(m) => return (Reading::Unavailable(m), basis),
    };
    if file.is_empty() || file == "(builtin)" || !file.starts_with('/') {
        return (
            Reading::missing_with(Unavailable::NotPresent, "module is built into the kernel (no module file)"),
            basis,
        );
    }
    match owner_of_path(root, runner, cancel, &file) {
        Ok(Ownership::Owner(name)) => (Reading::Value(name), basis),
        Err(m) => (Reading::Unavailable(m), basis),
        Ok(Ownership::NotOwned) => {
            let not_owned = || {
                Reading::missing_with(
                    Unavailable::NotPresent,
                    "module file is not owned by any package (DKMS, akmods or manual install)",
                )
            };
            // The module name and version come from the kernel; only plain characters may form a path.
            let plain = |t: &str| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
            let Some(ver) = module_version.filter(|v| plain(v) && plain(module)) else {
                return (not_owned(), basis);
            };
            let src = format!("/usr/src/{module}-{ver}");
            if !root.is_dir(&src) {
                return (not_owned(), basis);
            }
            match owner_of_path(root, runner, cancel, &src) {
                Ok(Ownership::Owner(name)) => (Reading::Value(name), OwnerBasis::DkmsSource),
                Ok(Ownership::NotOwned) => (not_owned(), basis),
                Err(m) => (Reading::Unavailable(m), basis),
            }
        }
    }
}

/// Collects GPUs from the PCI device list.
///
/// External tools (`nvidia-smi`, `vulkaninfo`, `modinfo` and the package manager) are optional; each
/// absent tool turns its readings into `Unavailable(ServiceAbsent)`.
pub fn collect(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    pci: &Reading<Vec<PciDevice>>,
    cancel: &CancelToken,
) -> Result<Reading<Vec<Gpu>>, hypsicare_core::Cancelled> {
    collect_with(root, runner, pci, cancel, true)
}

/// As [`collect`], for callers that want only the kernel driver, its package and its events: `nvidia-smi` and
/// `vulkaninfo`, which load the whole user-space driver to answer, are not started, and what only they know is
/// `NotSampled`.
pub fn collect_drivers(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    pci: &Reading<Vec<PciDevice>>,
    cancel: &CancelToken,
) -> Result<Reading<Vec<Gpu>>, hypsicare_core::Cancelled> {
    collect_with(root, runner, pci, cancel, false)
}

fn collect_with(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    pci: &Reading<Vec<PciDevice>>,
    cancel: &CancelToken,
    ask_user_space: bool,
) -> Result<Reading<Vec<Gpu>>, hypsicare_core::Cancelled> {
    let devices = match pci {
        Reading::Value(d) => d,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m.clone())),
    };
    let gpus: Vec<&PciDevice> =
        devices.iter().filter(|d| d.class_code.value().is_some_and(|c| (c >> 16) == 0x03)).collect();
    if gpus.is_empty() {
        return Ok(Reading::missing_with(Unavailable::NotPresent, "no display-class PCI device"));
    }
    let cmdline = match root.read_trimmed("/proc/cmdline") {
        Reading::Value(c) => Reading::Value(gpu_cmdline_params(&c)),
        Reading::Unavailable(m) => Reading::Unavailable(m),
    };
    let nvidia_version = match root.read_to_string("/proc/driver/nvidia/version") {
        Reading::Value(t) => match parse_nvidia_version(&t) {
            Some(v) => Reading::Value(v),
            None => Reading::missing_with(Unavailable::Error, "unrecognised /proc/driver/nvidia/version"),
        },
        Reading::Unavailable(m) => Reading::Unavailable(m),
    };
    let any_nvidia = gpus.iter().any(|g| g.vendor_id.value().is_some_and(|v| v == "10de"));
    let smi = if any_nvidia && !ask_user_space {
        Reading::missing_with(Unavailable::NotSampled, "nvidia-smi was not asked")
    } else if any_nvidia {
        run_stdout(
            runner,
            cancel,
            "nvidia-smi",
            &["--query-gpu=pci.bus_id,name,memory.total,driver_version,vbios_version", "--format=csv,noheader,nounits"],
        )
        .map(|t| parse_nvidia_smi(&t))
    } else {
        Reading::missing_with(Unavailable::NotPresent, "no NVIDIA GPU")
    };
    cancel.check()?;
    let vulkan = if ask_user_space {
        run_vulkaninfo(runner, cancel).map(|t| parse_vulkaninfo_summary(&t))
    } else {
        Reading::missing_with(Unavailable::NotSampled, "vulkaninfo was not asked")
    };
    cancel.check()?;

    let all_addrs: Vec<String> = gpus.iter().map(|g| g.address.clone()).collect();
    let klog = KernelLog::new(runner, cancel);
    let mut out = Vec::new();
    for g in gpus {
        cancel.check()?;
        let addr = &g.address;
        let base = format!("/sys/bus/pci/devices/{addr}");
        let kernel_driver = g.driver.clone();
        let module_name = match root.read_link(format!("{base}/driver/module")) {
            Reading::Value(p) => p.file_name().and_then(|n| n.to_str()).map(str::to_string),
            Reading::Unavailable(_) => None,
        }
        .or_else(|| kernel_driver.value().cloned());
        let (module_version, module_srcversion, in_tree, module_taint) = match &module_name {
            Some(m) => module_info(root, m),
            None => {
                let m = hypsicare_core::Missing::not_present("no kernel driver bound");
                (
                    Reading::Unavailable(m.clone()),
                    Reading::Unavailable(m.clone()),
                    Reading::Unavailable(m.clone()),
                    Reading::Unavailable(m),
                )
            }
        };
        let is_nvidia_driver = kernel_driver.value().is_some_and(|d| d == "nvidia");
        let nvidia_info = if is_nvidia_driver {
            Some(read_text(root, &format!("/proc/driver/nvidia/gpus/{addr}/information")))
        } else {
            None
        };
        let parsed_info = match nvidia_info {
            Some(Reading::Value(t)) => Some(parse_nvidia_gpu_info(&t)),
            _ => None,
        };
        let smi_row = smi.value().and_then(|rows| rows.iter().find(|r| &r.address == addr));
        let smi_missing = || match &smi {
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
            Reading::Value(_) => Reading::missing_with(Unavailable::NotPresent, "nvidia-smi did not list this GPU"),
        };

        let vram_total_bytes = match read_num(root, &format!("{base}/mem_info_vram_total")) {
            Reading::Value(v) => Reading::Value(v),
            Reading::Unavailable(m) => match smi_row.and_then(|r| r.memory_bytes) {
                Some(v) => Reading::Value(v),
                None if is_nvidia_driver => match &smi {
                    Reading::Unavailable(sm) => Reading::Unavailable(sm.clone()),
                    Reading::Value(_) => {
                        Reading::missing_with(Unavailable::Unsupported, "nvidia-smi gave no memory size")
                    }
                },
                None => Reading::Unavailable(m),
            },
        };
        let vbios_version = match parsed_info
            .as_ref()
            .and_then(|i| i.vbios.clone())
            .or_else(|| smi_row.map(|r| r.vbios_version.clone()))
        {
            Some(v) if !v.is_empty() => Reading::Value(v),
            _ => read_text(root, &format!("{base}/vbios_version")),
        };
        let vulkan_driver = match &vulkan {
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
            Reading::Value(devs) => {
                let v = g.vendor_id.value();
                let d = g.device_id.value();
                match devs.iter().find(|dev| dev.vendor_id.as_ref() == v && dev.device_id.as_ref() == d) {
                    Some(dev) => {
                        let f = |k: &str| some_or_absent(dev.fields.get(k).cloned(), &format!("vulkaninfo has no {k}"));
                        Reading::Value(VulkanDriver {
                            device_name: f("deviceName"),
                            driver_name: f("driverName"),
                            driver_info: f("driverInfo"),
                            api_version: f("apiVersion"),
                            conformance_version: f("conformanceVersion"),
                        })
                    }
                    None => Reading::missing_with(
                        Unavailable::NotPresent,
                        "GPU not listed by vulkaninfo (no Vulkan driver)",
                    ),
                }
            }
        };
        let model = match parsed_info
            .as_ref()
            .and_then(|i| i.model.clone())
            .or_else(|| smi_row.map(|r| r.name.clone()))
            .or_else(|| vulkan_driver.value().and_then(|v| v.device_name.value().cloned()))
        {
            Some(m) => Reading::Value(m),
            None => Reading::missing_with(Unavailable::Unsupported, "driver does not expose a marketing model name"),
        };
        let mesa_version = match &vulkan_driver {
            Reading::Value(v) => match v.driver_info.value() {
                Some(i) if i.contains("Mesa") => Reading::Value(crate::util::clip(i, 64)),
                _ => Reading::missing_with(Unavailable::NotPresent, "GPU is not served by a Mesa Vulkan driver"),
            },
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
        };
        let nvidia_flavor = if is_nvidia_driver {
            nvidia_version.clone().map(|v| v.flavor)
        } else {
            Reading::missing_with(Unavailable::NotPresent, "not an NVIDIA proprietary/open kernel module")
        };
        let nvidia_driver_version = if is_nvidia_driver {
            match &nvidia_version {
                Reading::Value(v) => some_or_absent(v.version.clone(), "no version in /proc/driver/nvidia/version"),
                Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
            }
        } else {
            Reading::missing_with(Unavailable::NotPresent, "NVIDIA kernel module is not bound to this GPU")
        };
        let nvml_driver_version = if any_nvidia && g.vendor_id.value().is_some_and(|v| v == "10de") {
            match smi_row {
                Some(r) => Reading::Value(r.driver_version.clone()),
                None => smi_missing(),
            }
        } else {
            Reading::missing_with(Unavailable::NotPresent, "not an NVIDIA GPU")
        };
        let (package, owner_basis) = match &module_name {
            Some(m) => package_owner(root, runner, cancel, m, module_version.value().map(String::as_str)),
            None => (Reading::missing_with(Unavailable::NotPresent, "no kernel driver bound"), OwnerBasis::ModuleFile),
        };
        let pkg = package_details(root, runner, cancel, &package, owner_basis);
        let (last_module_load, last_reset) = klog.driver_events(module_name.as_deref(), addr, &all_addrs);
        out.push(Gpu {
            pci_address: addr.clone(),
            vendor_id: g.vendor_id.clone(),
            device_id: g.device_id.clone(),
            vendor_name: g.vendor_name.clone(),
            device_name: g.device_name.clone(),
            subsystem_name: g.subsystem_name.clone(),
            model,
            vram_total_bytes,
            vbios_version,
            drm_card: match root.list_dir(format!("{base}/drm")) {
                Reading::Value(n) => some_or_absent(
                    n.into_iter().find(|e| e.starts_with("card") && e[4..].bytes().all(|b| b.is_ascii_digit())),
                    "no DRM card node",
                ),
                Reading::Unavailable(m) => Reading::Unavailable(m),
            },
            boot_vga: read_text(root, &format!("{base}/boot_vga")).map(|t| t == "1"),
            driver: GpuDriver {
                kernel_driver,
                module_version,
                module_srcversion,
                in_tree,
                module_taint,
                nvidia_flavor,
                nvidia_driver_version,
                nvml_driver_version,
                mesa_version,
                vulkan: vulkan_driver,
                opengl_renderer: Reading::missing_with(
                    Unavailable::Unsupported,
                    "needs a GL context (display connection); the inventory never connects to a display",
                ),
                firmware_files: Reading::missing_with(
                    Unavailable::Unsupported,
                    "loaded firmware is visible only in debugfs or the kernel log (collected by the events layer)",
                ),
                cmdline_params: cmdline.clone(),
                package,
                update_available: pkg.update_available,
                package_version: pkg.installed,
                candidate_version: pkg.candidate,
                update_note: pkg.note,
                last_module_load,
                last_reset,
            },
        });
    }
    out.sort_by(|a, b| a.pci_address.cmp(&b.pci_address));
    Ok(Reading::Value(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_version_variants() {
        let open = parse_nvidia_version("NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.78.08  Release Build  (root@h)  Thu\nGCC version: gcc 16.2.1\n").unwrap();
        assert_eq!(open.flavor, NvidiaFlavor::OpenKernelModule);
        assert_eq!(open.version.as_deref(), Some("615.78.08"));
        let prop =
            parse_nvidia_version("NVRM version: NVIDIA UNIX x86_64 Kernel Module  550.54.14  Thu Feb 22\n").unwrap();
        assert_eq!(prop.flavor, NvidiaFlavor::Proprietary);
        assert_eq!(prop.version.as_deref(), Some("550.54.14"));
        assert!(parse_nvidia_version("garbage").is_none());
    }

    #[test]
    fn smi_rows() {
        let rows = parse_nvidia_smi(
            "00000000:08:00.0, NVIDIA GeForce RTX 3080 Ti, 12288, 615.78.08, 94.02.71.40.E0\nbroken\n00000000:09:00.0, A, B GPU, notanumber, 1.0, 2.0\n",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].address, "0000:08:00.0");
        assert_eq!(rows[0].memory_bytes, Some(12288 * 1024 * 1024));
        assert_eq!(rows[1].name, "A, B GPU");
        assert_eq!(rows[1].memory_bytes, None);
        assert!(parse_nvidia_smi("NVIDIA-SMI has failed because it couldn't communicate\n").is_empty());
    }

    #[test]
    fn smi_multibyte_bus_id_does_not_panic() {
        // Regression: byte-slicing the last 12 bytes panicked inside a multibyte character.
        assert!(parse_nvidia_smi("\u{e9}000:08:00.0, A, 1, 2, 3\n").is_empty());
        assert!(parse_nvidia_smi("\u{fffd}\u{fffd}\u{fffd}\u{fffd}00:08:00.0, A, 1, 2, 3\n").is_empty());
    }

    #[test]
    fn smi_keeps_non_zero_domain() {
        // Regression: VMD domain 0x10000 was truncated to 0000 and matched another GPU.
        let rows = parse_nvidia_smi("00010000:E0:00.0, A, 1, 2, 3\n00000000:08:00.0, B, 1, 2, 3\n");
        assert_eq!(rows[0].address, "10000:e0:00.0");
        assert_eq!(rows[1].address, "0000:08:00.0");
        assert_eq!(normalise_bus_id("0000:08:00.8"), None);
    }

    #[test]
    fn vulkan_summary() {
        let t = "Devices:\n========\nGPU0:\n\tapiVersion         = 1.4.303\n\tvendorID           = 0x10de\n\tdeviceID           = 0x2208\n\tdeviceName         = NVIDIA GeForce RTX 3080 Ti\n\tdriverName         = NVIDIA\n\tdriverInfo         = 580.76.05\n\tconformanceVersion = 1.4.1.3\nGPU1:\n\tvendorID = 0x1002\n";
        let d = parse_vulkaninfo_summary(t);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].vendor_id.as_deref(), Some("10de"));
        assert_eq!(d[0].fields.get("driverInfo").map(String::as_str), Some("580.76.05"));
        assert!(parse_vulkaninfo_summary("nothing\nhere = 1\n").is_empty());
    }

    #[test]
    fn cmdline() {
        let p =
            gpu_cmdline_params("BOOT_IMAGE=/vmlinuz root=UUID=x ro quiet nvidia-drm.modeset=1 amdgpu.dc=1 nomodeset");
        assert_eq!(p, vec!["nvidia-drm.modeset=1", "amdgpu.dc=1", "nomodeset"]);
    }
}
