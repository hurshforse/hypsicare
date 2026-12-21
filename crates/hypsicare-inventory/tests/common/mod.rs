//! Shared helpers for the integration tests: fixture roots and scripted tool output per machine.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

use hypsicare_core::{CancelToken, ScriptedCommandRunner, SysRoot, Timestamp};
use hypsicare_inventory::{InventoryCollector, InventoryOptions, InventorySnapshot};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Fixed timestamp used by every deterministic snapshot.
pub(crate) const TS: Timestamp = Timestamp::new(1_766_000_000_000, 42_000_000_000);

/// Machines with a fixture tree.
pub(crate) const MACHINES: [&str; 3] = ["amd-desktop-nvidia", "intel-laptop-hybrid", "qemu-vm-minimal"];

pub(crate) fn fixture_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

pub(crate) fn fixture(name: &str) -> SysRoot {
    SysRoot::new(fixture_dir(name))
}

pub(crate) const DMI_A: &str = "# dmidecode 3.6\nGetting SMBIOS data from sysfs.\nSMBIOS 3.3.0 present.\n\n\
Handle 0x0027, DMI type 16, 23 bytes\nPhysical Memory Array\n\tLocation: System Board Or Motherboard\n\tError Correction Type: None\n\tMaximum Capacity: 64 GB\n\n\
Handle 0x0030, DMI type 17, 40 bytes\nMemory Device\n\tTotal Width: 64 bits\n\tData Width: 64 bits\n\tSize: 16 GB\n\tForm Factor: DIMM\n\tLocator: DIMM 1\n\tBank Locator: P0 CHANNEL A\n\tType: DDR4\n\tSpeed: 3200 MT/s\n\tManufacturer: Corsair\n\tSerial Number: 0A1B2C3D\n\tPart Number: CMK32GX4M2B3200C16\n\tRank: 2\n\tConfigured Memory Speed: 3200 MT/s\n\tMinimum Voltage: 1.2 V\n\tMaximum Voltage: 1.35 V\n\tConfigured Voltage: 1.35 V\n\n\
Handle 0x0031, DMI type 17, 40 bytes\nMemory Device\n\tSize: No Module Installed\n\tLocator: DIMM 2\n\tBank Locator: P0 CHANNEL A\n\n\
Handle 0x0032, DMI type 17, 40 bytes\nMemory Device\n\tTotal Width: 64 bits\n\tData Width: 64 bits\n\tSize: 16 GB\n\tForm Factor: DIMM\n\tLocator: DIMM 3\n\tBank Locator: P0 CHANNEL B\n\tType: DDR4\n\tSpeed: 3200 MT/s\n\tManufacturer: Corsair\n\tSerial Number: 0A1B2C3E\n\tPart Number: CMK32GX4M2B3200C16\n\tRank: 2\n\tConfigured Memory Speed: 3200 MT/s\n\tConfigured Voltage: 1.35 V\n\n\
Handle 0x0033, DMI type 17, 40 bytes\nMemory Device\n\tSize: No Module Installed\n\tLocator: DIMM 4\n\tBank Locator: P0 CHANNEL B\n";

pub(crate) const DMI_B: &str = "Handle 0x0010, DMI type 17, 40 bytes\nMemory Device\n\tSize: 8 GB\n\tForm Factor: Row Of Chips\n\tLocator: Controller0-ChannelA\n\tBank Locator: BANK 0\n\tType: LPDDR5\n\tSpeed: 6400 MT/s\n\tManufacturer: Samsung\n\tPart Number: K3KL8L80DM-MGCT\n\tConfigured Memory Speed: 5200 MT/s\n\n\
Handle 0x0011, DMI type 17, 40 bytes\nMemory Device\n\tSize: 8 GB\n\tForm Factor: Row Of Chips\n\tLocator: Controller1-ChannelA\n\tBank Locator: BANK 0\n\tType: LPDDR5\n\tSpeed: 6400 MT/s\n\tManufacturer: Samsung\n\tPart Number: K3KL8L80DM-MGCT\n\tConfigured Memory Speed: 5200 MT/s\n";

pub(crate) const VULKANINFO: [&str; 8] = hypsicare_inventory::gpu::VULKANINFO_ARGV;

pub(crate) const NVIDIA_PATH: &str = "/lib/modules/7.3.8-201.nobara.fc44.x86_64/extra/nvidia.ko.zst";

pub(crate) fn runner_a() -> ScriptedCommandRunner {
    let r = ScriptedCommandRunner::new();
    r.ok("dmidecode", &["-t", "memory"], DMI_A);
    r.ok(
        "nvidia-smi",
        &["--query-gpu=pci.bus_id,name,memory.total,driver_version,vbios_version", "--format=csv,noheader,nounits"],
        "00000000:08:00.0, NVIDIA GeForce RTX 3080 Ti, 12288, 615.78.08, 94.02.71.40.E0\n",
    );
    r.ok(
        "env",
        &VULKANINFO,
        "Vulkan Instance Version: 1.4.351\n\nDevices:\n========\nGPU0:\n\tapiVersion         = 1.4.351\n\tdriverVersion      = 615.78.8.0\n\tvendorID           = 0x10de\n\tdeviceID           = 0x2208\n\tdeviceType         = PHYSICAL_DEVICE_TYPE_DISCRETE_GPU\n\tdeviceName         = NVIDIA GeForce RTX 3080 Ti\n\tdriverID           = DRIVER_ID_NVIDIA_PROPRIETARY\n\tdriverName         = NVIDIA\n\tdriverInfo         = 615.78.08\n\tconformanceVersion = 1.4.3.3\n",
    );
    r.ok("modinfo", &["-F", "filename", "nvidia"], &format!("{NVIDIA_PATH}\n"));
    r.exit(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{NVIDIA_PATH}")],
        1,
        &format!("file /usr{NVIDIA_PATH} is not owned by any package\n"),
        "",
    );
    r.absent("journalctl");
    r.ok("ethtool", &["-i", "enp4s0"], "driver: r8169\nversion: 7.3.8-201.nobara.fc44.x86_64\nfirmware-version: rtl8168g-2_0.0.1 02/06/13\nexpansion-rom-version: \nbus-info: 0000:04:00.0\n");
    r.ok("ethtool", &["enp4s0"], "Settings for enp4s0:\n\tSupported ports: [ TP MII ]\n\tSupported link modes:   10baseT/Half 10baseT/Full\n\t                        100baseT/Half 100baseT/Full\n\t                        1000baseT/Full\n\tSupported pause frame use: Symmetric Receive-only\n\tSpeed: 1000Mb/s\n");
    r
}

pub(crate) const FWUPD_B: &str = r#"{"Devices":[{"Name":"System Firmware","DeviceId":"aaaa111122223333444455556666777788889999","Guid":["3a1b2c3d-0000-4000-8000-000000000001"],"Plugin":"uefi_capsule","Flags":["internal","updatable","require-ac"],"Vendor":"LENOVO","Version":"0x00011300","VersionFormat":"number"},{"Name":"NVMe SAMSUNG MZVL21T0HCLR","DeviceId":"bbbb111122223333444455556666777788889999","Guid":["3a1b2c3d-0000-4000-8000-000000000002"],"Plugin":"nvme","Flags":["internal","updatable"],"Vendor":"Samsung","Version":"6L2QGXD7"},{"Name":"UEFI dbx","DeviceId":"cccc111122223333444455556666777788889999","Plugin":"uefi_dbx","Flags":["internal"],"Version":"371"}]}"#;

pub(crate) fn runner_b() -> ScriptedCommandRunner {
    let r = ScriptedCommandRunner::new();
    r.ok("fwupdmgr", &hypsicare_inventory::firmware::FWUPDMGR_ARGS, FWUPD_B);
    r.ok(
        "env",
        &VULKANINFO,
        "Devices:\n========\nGPU0:\n\tapiVersion         = 1.4.311\n\tvendorID           = 0x8086\n\tdeviceID           = 0xa7a1\n\tdeviceName         = Intel(R) Graphics (RPL-P)\n\tdriverName         = Intel open-source Mesa driver\n\tdriverInfo         = Mesa 25.0.1-1ubuntu1\n\tconformanceVersion = 1.4.0.0\n",
    );
    let path = "/lib/modules/6.14.0-generic/kernel/drivers/gpu/drm/i915/i915.ko.zst";
    r.ok("modinfo", &["-F", "filename", "i915"], &format!("{path}\n"));
    r.ok("dpkg", &["-S", path], &format!("linux-modules-6.14.0-generic: {path}\n"));
    r.absent("ethtool");
    r.absent("journalctl");
    r.absent("dpkg-query");
    r.absent("apt-cache");
    r
}

pub(crate) fn runner_c() -> ScriptedCommandRunner {
    let r = ScriptedCommandRunner::new();
    r.absent("dmidecode");
    r.exit("env", &VULKANINFO, 127, "", "env: 'vulkaninfo': No such file or directory\n");
    r.ok("modinfo", &["-F", "filename", "bochs"], "(builtin)\n");
    r.absent("journalctl");
    r.exit("ethtool", &["-i", "eth0"], 71, "", "Cannot get driver information: Operation not supported\n");
    r.ok("ethtool", &["eth0"], "Settings for eth0:\n\tLink detected: yes\n");
    r
}

pub(crate) fn env_for(name: &str) -> Box<dyn Fn(&str) -> Option<String> + Send + Sync> {
    match name {
        "amd-desktop-nvidia" => Box::new(|k: &str| match k {
            "XDG_SESSION_TYPE" => Some("wayland".into()),
            "XDG_CURRENT_DESKTOP" => Some("GNOME".into()),
            "WAYLAND_DISPLAY" => Some("wayland-0".into()),
            _ => None,
        }),
        "intel-laptop-hybrid" => Box::new(|k: &str| match k {
            "XDG_SESSION_TYPE" => Some("x11".into()),
            "DISPLAY" => Some(":0".into()),
            _ => None,
        }),
        _ => Box::new(|_: &str| None),
    }
}

pub(crate) fn runner_for(name: &str) -> ScriptedCommandRunner {
    match name {
        "amd-desktop-nvidia" => runner_a(),
        "intel-laptop-hybrid" => runner_b(),
        _ => runner_c(),
    }
}

pub(crate) fn options_for(name: &str) -> InventoryOptions {
    let o = InventoryOptions::default().with_env(env_for(name));
    if name == "intel-laptop-hybrid" { o.dmidecode_output(DMI_B) } else { o }
}

pub(crate) fn collector_over(root: &SysRoot, name: &str) -> InventoryCollector {
    InventoryCollector::new(root).with_runner(Arc::new(runner_for(name))).with_options(options_for(name))
}

/// Runs a deterministic collection until two consecutive runs agree.
///
/// On a fixture root `SysRoot` opens files with `openat2(RESOLVE_IN_ROOT)`, which the kernel may fail
/// with `EAGAIN` whenever *any* rename happens anywhere on the machine during the lookup (busy CI hosts,
/// parallel builds). The collector rightly reports that read as `Unavailable::Error`, so a single run
/// can differ from the next one. The fixture content is fixed, hence agreement of two runs proves that
/// no read was lost. (Requested of `hypsicare-core`: retry `EAGAIN` inside `SysRoot::open_fd`.)
pub(crate) fn stable<T: PartialEq>(mut collect: impl FnMut() -> T) -> T {
    let mut prev = collect();
    for _ in 0..50 {
        let next = collect();
        if next == prev {
            return next;
        }
        prev = next;
    }
    panic!("collection over a fixed tree never stabilised");
}

pub(crate) fn snapshot_of(root: &SysRoot, name: &str) -> InventorySnapshot {
    let mut s = stable(|| collector_over(root, name).snapshot_at(TS, &CancelToken::new()).expect("not cancelled"));
    s.host.arch = "x86_64".to_string();
    s
}

pub(crate) fn snapshot(name: &str) -> InventorySnapshot {
    snapshot_of(&fixture(name), name)
}

/// Recursively copies a fixture tree (preserving symlinks) so a test can edit it.
pub(crate) fn copy_fixture(name: &str, dest: &Path) {
    fn walk(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let (s, d) = (e.path(), dst.join(e.file_name()));
            let ft = e.file_type().unwrap();
            if ft.is_symlink() {
                std::os::unix::fs::symlink(std::fs::read_link(&s).unwrap(), &d).unwrap();
            } else if ft.is_dir() {
                walk(&s, &d);
            } else {
                std::fs::copy(&s, &d).unwrap();
            }
        }
    }
    walk(&fixture_dir(name), dest);
}
