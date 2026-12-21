//! GPU driver information (`docs/ARCHITECTURE.md` section 6, "GPU driver info"), as far as `/proc`, `/sys` and
//! NVML tell it without privileges: bound kernel driver and module, module version and `srcversion`,
//! in-tree versus out-of-tree and taint flags, NVIDIA proprietary versus open kernel module, NVML driver /
//! VBIOS / GSP firmware versions, loaded firmware where the kernel exposes it, and GPU-related kernel
//! command-line parameters. Mesa / Vulkan / OpenGL / package information belongs to inventory and the wgpu
//! adapter and is not read here.

use super::nvml::Nvml;
use super::{GpuInfo, GpuVendor};
use hypsicare_core::{Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// Whether the NVIDIA kernel module is the open (`Dual MIT/GPL`) or the proprietary flavour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NvidiaModuleFlavour {
    /// Closed-source kernel module.
    Proprietary,
    /// Open GPU kernel modules.
    Open,
}

/// Facts about a kernel module under `/sys/module/<name>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleInfo {
    /// Module name.
    pub name: String,
    /// `version` attribute (many in-tree modules have none).
    pub version: Reading<String>,
    /// `srcversion`: hash of the module's sources, identifies the exact build.
    pub srcversion: Reading<String>,
    /// Taint letters this module caused (`P` proprietary, `O` out-of-tree, `E` unsigned, `F` forced).
    /// A module that taints nothing has no `taint` file and reads as an empty string.
    pub taint_flags: Reading<String>,
    /// `true` for an in-tree module, `false` when it is out-of-tree (DKMS, akmods, vendor installer).
    pub in_tree: Reading<bool>,
}

/// NVIDIA specific driver facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NvidiaDriverInfo {
    /// Open or proprietary kernel module, from `/proc/driver/nvidia/version`.
    pub flavour: Reading<NvidiaModuleFlavour>,
    /// The `NVRM version:` line of `/proc/driver/nvidia/version`.
    pub proc_version: Reading<String>,
    /// Kernel module version (`/sys/module/nvidia/version`).
    pub module_version: Reading<String>,
    /// Driver version reported by NVML.
    pub nvml_driver_version: Reading<String>,
    /// NVML library version.
    pub nvml_library_version: Reading<String>,
    /// GSP firmware version reported by NVML.
    pub gsp_firmware_version: Reading<String>,
}

/// One loaded firmware component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirmwareEntry {
    /// Component name (`SMC`, `GFX`, `SDMA0`, ...).
    pub name: String,
    /// Version as the driver prints it.
    pub version: String,
}

/// Driver information of one GPU.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuDriverInfo {
    /// GPU index as used in `gpu.<index>.*` metric ids.
    pub gpu_index: usize,
    /// PCI address, when the GPU is a PCI device.
    pub pci_address: Option<String>,
    /// Name of the kernel driver bound to the device.
    pub kernel_driver: Reading<String>,
    /// The driver's module.
    pub module: Reading<ModuleInfo>,
    /// NVIDIA-specific block (present for NVIDIA GPUs).
    pub nvidia: Option<NvidiaDriverInfo>,
    /// VBIOS version (amdgpu sysfs or NVML).
    pub vbios_version: Reading<String>,
    /// Firmware components the driver loaded.
    pub firmware: Reading<Vec<FirmwareEntry>>,
    /// Whole-kernel taint mask (`/proc/sys/kernel/tainted`).
    pub kernel_taint: Reading<u64>,
    /// Letters of the set kernel taint bits.
    pub kernel_taint_flags: Reading<String>,
    /// GPU-related tokens of `/proc/cmdline`.
    pub cmdline_params: Reading<Vec<String>>,
    /// Module parameters readable without privileges (`/sys/module/<driver>/parameters`).
    pub module_params: Reading<Vec<(String, String)>>,
}

const TAINT_LETTERS: &[u8] = b"PFSRMBUDAWCIOELKXTN";

/// Letters for the set bits of a kernel taint mask, in bit order.
#[must_use]
pub fn taint_letters(mask: u64) -> String {
    TAINT_LETTERS.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, c)| *c as char).collect()
}

const CMDLINE_PREFIXES: [&str; 17] = [
    "amdgpu.",
    "amdgpu_",
    "radeon.",
    "i915.",
    "xe.",
    "nouveau.",
    "nvidia.",
    "nvidia-drm.",
    "nvidia_drm.",
    "nomodeset",
    "video=",
    "modprobe.blacklist=",
    "rd.driver.",
    "initcall_blacklist=",
    "iommu",
    "amd_iommu",
    "intel_iommu",
];

/// Picks the GPU-relevant tokens out of a kernel command line.
#[must_use]
pub fn gpu_cmdline_params(cmdline: &str) -> Vec<String> {
    cmdline
        .split_ascii_whitespace()
        .filter(|t| CMDLINE_PREFIXES.iter().any(|p| t.starts_with(p)))
        .map(str::to_string)
        .collect()
}

/// Parses the `NVRM version:` line and flavour out of `/proc/driver/nvidia/version`.
pub(crate) fn parse_nvidia_proc_version(text: &str) -> Option<(String, NvidiaModuleFlavour)> {
    let line = text.lines().find(|l| l.starts_with("NVRM version:"))?.trim().to_string();
    let flavour =
        if line.contains("Open Kernel Module") { NvidiaModuleFlavour::Open } else { NvidiaModuleFlavour::Proprietary };
    Some((line, flavour))
}

/// Parses `amdgpu_firmware_info` lines such as `SMC feature version: 0, firmware version: 0x00544f00`.
pub(crate) fn parse_amd_firmware(text: &str) -> Vec<FirmwareEntry> {
    text.lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(" feature version:")?;
            let ver = rest.split_once("firmware version:")?.1.trim();
            Some(FirmwareEntry { name: name.trim().to_string(), version: ver.to_string() })
        })
        .collect()
}

/// Parses the `<name>_fw_version` files of amdgpu's unprivileged `fw_version/` sysfs directory
/// (`(file name, trimmed contents)` pairs) into entries named like debugfs does (`smc_fw_version` -> `SMC`).
pub(crate) fn parse_amd_fw_version_dir(files: &[(String, String)]) -> Vec<FirmwareEntry> {
    let mut v: Vec<FirmwareEntry> = files
        .iter()
        .filter_map(|(f, c)| {
            let name = f.strip_suffix("_fw_version")?;
            let version = c.trim();
            (!name.is_empty() && !version.is_empty() && version.len() <= 64)
                .then(|| FirmwareEntry { name: name.to_ascii_uppercase(), version: version.to_string() })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// Parses Intel `guc_info` / `huc_info` debugfs text: a `GuC firmware: <blob>` heading followed by an indented
/// `version: wanted A, found B` line gives `(GuC, B)`; without a `found` the loaded version is unknown and the
/// blob name is returned instead.
pub(crate) fn parse_intel_uc_info(text: &str) -> Vec<FirmwareEntry> {
    let mut out = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some((who, blob)) = t.split_once(" firmware:")
            && matches!(who, "GuC" | "HuC" | "GSC")
        {
            if let Some((n, b)) = current.take() {
                out.push(FirmwareEntry { name: n, version: b });
            }
            current = Some((who.to_string(), blob.trim().to_string()));
        } else if let Some(rest) = t.strip_prefix("version:")
            && let Some(found) = rest.split_once("found")
            && let Some((n, _)) = current.take()
        {
            let v = found.1.trim().trim_start_matches(':').trim();
            if !v.is_empty() {
                out.push(FirmwareEntry { name: n, version: v.to_string() });
            }
        }
    }
    if let Some((n, b)) = current {
        out.push(FirmwareEntry { name: n, version: b });
    }
    out
}

fn module_name(driver: &str) -> String {
    driver.replace('-', "_")
}

fn read_module(root: &SysRoot, name: &str) -> Reading<ModuleInfo> {
    let base = format!("/sys/module/{name}");
    if !root.is_dir(&base) {
        return Reading::Unavailable(Missing::not_present(format!("{base} (driver built in or not loaded)")));
    }
    let taint = match root.read_trimmed(format!("{base}/taint")) {
        Reading::Value(t) => Reading::Value(t),
        // untainting modules have no `taint` attribute at all
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => Reading::Value(String::new()),
        Reading::Unavailable(m) => Reading::Unavailable(m),
    };
    let in_tree = taint.as_ref().map(|t| !t.contains('O'));
    Reading::Value(ModuleInfo {
        name: name.to_string(),
        version: root.read_trimmed(format!("{base}/version")),
        srcversion: root.read_trimmed(format!("{base}/srcversion")),
        taint_flags: taint,
        in_tree,
    })
}

fn read_module_params(root: &SysRoot, name: &str) -> Reading<Vec<(String, String)>> {
    let dir = format!("/sys/module/{name}/parameters");
    root.list_dir(&dir).map(|names| {
        names
            .into_iter()
            .take(128)
            .filter_map(|n| {
                let v = root.read_trimmed(format!("{dir}/{n}")).into_value()?;
                Some((n, v))
            })
            .collect()
    })
}

/// Reads the driver facts of one GPU. `nvml` is the loaded library and the device's NVML index, if any.
pub(crate) fn read_driver_info(root: &SysRoot, gpu: &GpuInfo, nvml: Option<(&dyn Nvml, usize)>) -> GpuDriverInfo {
    let kernel_driver = gpu.driver.clone();
    let module = kernel_driver.as_ref().and_then(|d| read_module(root, &module_name(d)));
    let module_params = kernel_driver.as_ref().and_then(|d| read_module_params(root, &module_name(d)));
    let kernel_taint = root.read_u64("/proc/sys/kernel/tainted");
    let nvidia = (gpu.vendor == GpuVendor::Nvidia).then(|| {
        let proc_text = root.read_to_string("/proc/driver/nvidia/version");
        let parsed = proc_text.and_then(|t| {
            parse_nvidia_proc_version(&t).map_or_else(
                || Reading::Unavailable(Missing::error("no NVRM line in /proc/driver/nvidia/version")),
                Reading::Value,
            )
        });
        NvidiaDriverInfo {
            flavour: parsed.as_ref().map(|p| p.1),
            proc_version: parsed.map(|p| p.0),
            module_version: root.read_trimmed("/sys/module/nvidia/version"),
            nvml_driver_version: nvml.map_or_else(nvml_absent, |(n, _)| n.driver_version()),
            nvml_library_version: nvml.map_or_else(nvml_absent, |(n, _)| n.nvml_version()),
            gsp_firmware_version: nvml.map_or_else(nvml_absent, |(n, i)| n.gsp_firmware_version(i)),
        }
    });
    let card_dir = format!("/sys/class/drm/{}/device", gpu.card);
    let vbios_version = match (gpu.vendor, nvml) {
        (GpuVendor::Nvidia, Some((n, i))) => n.vbios_version(i),
        (GpuVendor::Nvidia, None) => nvml_absent(),
        (GpuVendor::Amd, _) => root.read_trimmed(format!("{card_dir}/vbios_version")),
        _ => Reading::Unavailable(Missing::unsupported("no unprivileged VBIOS version interface for this driver")),
    };
    let firmware = match gpu.vendor {
        GpuVendor::Amd => {
            // Unprivileged first: amdgpu's `fw_version/` sysfs directory (newer kernels); root-only debugfs next.
            let fw_dir = format!("{card_dir}/fw_version");
            let from_sysfs = root.list_dir(&fw_dir).and_then(|names| {
                let files: Vec<(String, String)> = names
                    .into_iter()
                    .filter_map(|n| root.read_trimmed(format!("{fw_dir}/{n}")).into_value().map(|c| (n, c)))
                    .collect();
                let e = parse_amd_fw_version_dir(&files);
                if e.is_empty() {
                    Reading::Unavailable(Missing::unsupported("fw_version/ holds no readable firmware files"))
                } else {
                    Reading::Value(e)
                }
            });
            if from_sysfs.is_value() {
                from_sysfs
            } else {
                let idx = gpu.card.trim_start_matches("card");
                let dbg = root
                    .read_to_string(format!("/sys/kernel/debug/dri/{idx}/amdgpu_firmware_info"))
                    .map(|t| parse_amd_firmware(&t));
                match dbg {
                    Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
                        Reading::Unavailable(Missing::unsupported(
                            "neither sysfs fw_version/ (kernel too old) nor debugfs amdgpu_firmware_info exists",
                        ))
                    }
                    other => other,
                }
            }
        }
        GpuVendor::Intel => {
            // i915 and xe list GuC/HuC only in debugfs (root); report the real reason when it cannot be read.
            let idx = gpu.card.trim_start_matches("card");
            let mut entries: Vec<FirmwareEntry> = Vec::new();
            let mut last = Missing::unsupported("no GuC/HuC info file in debugfs");
            for file in ["gt0/uc/guc_info", "gt0/uc/huc_info", "gt0/guc_info", "gt0/huc_info"] {
                match root.read_to_string(format!("/sys/kernel/debug/dri/{idx}/{file}")) {
                    Reading::Value(t) => entries.extend(parse_intel_uc_info(&t)),
                    Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {}
                    Reading::Unavailable(m) => last = m,
                }
            }
            if entries.is_empty() { Reading::Unavailable(last) } else { Reading::Value(entries) }
        }
        GpuVendor::Nvidia => match nvml {
            Some((n, i)) => n.gsp_firmware_version(i).map(|v| vec![FirmwareEntry { name: "GSP".into(), version: v }]),
            None => nvml_absent(),
        },
        _ => Reading::Unavailable(Missing::unsupported("firmware list is only in debugfs (root) for this driver")),
    };
    GpuDriverInfo {
        gpu_index: gpu.index,
        pci_address: gpu.pci_address.clone(),
        kernel_driver,
        module,
        nvidia,
        vbios_version,
        firmware,
        kernel_taint_flags: kernel_taint.as_ref().map(|m| taint_letters(*m)),
        kernel_taint,
        cmdline_params: root.read_trimmed("/proc/cmdline").map(|c| gpu_cmdline_params(&c)),
        module_params,
    }
}

fn nvml_absent<T>() -> Reading<T> {
    Reading::Unavailable(Missing::service_absent("NVML not loaded"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taint_letters_and_cmdline() {
        assert_eq!(taint_letters(0), "");
        assert_eq!(taint_letters(1), "P");
        assert_eq!(taint_letters((1 << 12) | (1 << 13) | 1), "POE");
        assert_eq!(
            gpu_cmdline_params(
                "BOOT_IMAGE=/vmlinuz root=/dev/sda quiet amdgpu.ppfeaturemask=0xffffffff nomodeset nvidia-drm.modeset=1 splash"
            ),
            ["amdgpu.ppfeaturemask=0xffffffff", "nomodeset", "nvidia-drm.modeset=1"]
        );
    }

    #[test]
    fn nvidia_flavours() {
        let open =
            "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.78.08  Release Build\nGCC version: x\n";
        let (line, f) = parse_nvidia_proc_version(open).expect("parse");
        assert_eq!(f, NvidiaModuleFlavour::Open);
        assert!(line.contains("615.78.08"));
        let prop = "NVRM version: NVIDIA UNIX x86_64 Kernel Module  550.54.14  Thu Feb 22\n";
        assert_eq!(parse_nvidia_proc_version(prop).map(|p| p.1), Some(NvidiaModuleFlavour::Proprietary));
        assert!(parse_nvidia_proc_version("nothing\n").is_none());
    }

    #[test]
    fn amd_sysfs_fw_version_files() {
        let files = vec![
            ("smc_fw_version".to_string(), "0x00544f00\n".to_string()),
            ("vce_fw_version".to_string(), "0x00000000".to_string()),
            ("empty_fw_version".to_string(), "  ".to_string()),
            ("unrelated".to_string(), "1".to_string()),
        ];
        let v = parse_amd_fw_version_dir(&files);
        assert_eq!(v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["SMC", "VCE"]);
        assert_eq!(v[0].version, "0x00544f00");
    }

    #[test]
    fn intel_uc_info() {
        let t = "GuC firmware: i915/adlp_guc_70.bin\n\tstatus: RUNNING\n\tversion: wanted 70.5.1, found 70.5.1\nHuC firmware: i915/tgl_huc.bin\n\tstatus: RUNNING\n";
        let v = parse_intel_uc_info(t);
        assert_eq!(v[0], FirmwareEntry { name: "GuC".into(), version: "70.5.1".into() });
        assert_eq!(v[1].name, "HuC");
        assert!(parse_intel_uc_info("\u{0}garbage version: found").is_empty());
    }

    #[test]
    fn amd_firmware_lines() {
        let t = "VCE feature version: 0, firmware version: 0x00000000\nSMC feature version: 0, program: 0, firmware version: 0x00544f00 (84.79.0)\nbad line\n";
        let v = parse_amd_firmware(t);
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!(v[0].name, "VCE");
        assert_eq!(v[1].version, "0x00544f00 (84.79.0)");
        assert!(parse_amd_firmware("\u{0}x feature version:").is_empty());
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn driver_parsers_never_panic(text in "\\PC{0,600}", mask in any::<u64>()) {
            let _ = parse_nvidia_proc_version(&text);
            let _ = parse_amd_firmware(&text);
            let _ = gpu_cmdline_params(&text);
            prop_assert!(taint_letters(mask).len() <= 19);
            let _ = crate::gpu::parse_dpm_current_hz(&text);
        }
    }
}
