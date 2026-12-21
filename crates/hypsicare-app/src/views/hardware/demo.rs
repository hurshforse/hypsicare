//! The synthetic machine of `--demo` and the tests: a believable inventory built from the inventory crate's
//! golden fixture and patched so that every data state and every kind of change shows up. Nothing in it
//! describes a real computer (host `demo-host`, device names say `synthetic`).

use hypsicare_core::{Reading, Timestamp};
use hypsicare_inventory::memory::DMI_UNLOCK_HINT;
use hypsicare_inventory::{Drive, Gpu, InventorySnapshot, NvidiaFlavor, PciDevice, Transport, UsbDevice};

/// The golden machine the demo is built from (a copy of `hypsicare-inventory/tests/golden/`).
const BASE_JSON: &str = include_str!("demo_inventory.json");

/// "Now" of the demo: 2026-12-20 03:00 UTC.
pub(crate) const DEMO_NOW_MS: i64 = 1_797_735_600_000;
/// The baseline snapshot is two days older.
pub(crate) const BASELINE_AGE_MS: i64 = 2 * 24 * 3_600_000;

fn base() -> InventorySnapshot {
    // A compile-time constant, parsed by a unit test.
    InventorySnapshot::from_json_str(BASE_JSON).expect("demo_inventory.json is part of the build and must parse")
}

fn root_only(path: &str) -> Reading<String> {
    Reading::missing_with(hypsicare_core::Unavailable::PermissionDenied, format!("{path} is readable by root only"))
}

fn with_gpus(s: &mut InventorySnapshot, f: impl FnOnce(&mut Vec<Gpu>)) {
    if let Reading::Value(v) = &mut s.sections.gpus {
        f(v);
    }
}

fn with_pci(s: &mut InventorySnapshot, f: impl FnOnce(&mut Vec<PciDevice>)) {
    if let Reading::Value(v) = &mut s.sections.pci_devices {
        f(v);
    }
}

fn with_drives(s: &mut InventorySnapshot, f: impl FnOnce(&mut Vec<Drive>)) {
    if let Reading::Value(v) = &mut s.sections.drives {
        f(v);
    }
}

fn with_usb(s: &mut InventorySnapshot, f: impl FnOnce(&mut Vec<UsbDevice>)) {
    if let Reading::Value(v) = &mut s.sections.usb {
        f(v);
    }
}

/// The machine as it is "now": DIMM details and board serials need permission, a second GPU with missing
/// pieces, a degraded PCIe link and an NVMe drive that is asleep. `n` is the 1-based number of the scan; each
/// scan gets its own timestamp so saved snapshots get distinct ids.
pub(crate) fn current(n: i64) -> InventorySnapshot {
    let mut s = base();
    let offset = (n - 1).max(0);
    s.taken_at = Timestamp::new(
        DEMO_NOW_MS + offset * 60_000,
        90_000_000_000 + u64::try_from(offset).unwrap_or(0) * 1_000_000_000,
    );
    s.host.hostname = Reading::Value("demo-host".into());
    s.sections.cpu.model_name = Reading::Value("Demo CPU 2-Core Processor (synthetic)".into());

    // Needs permission: the SMBIOS memory tables and the serial numbers.
    s.sections.memory.modules = Reading::missing_with(
        hypsicare_core::Unavailable::PermissionDenied,
        format!("dmidecode: no permission to read /dev/mem or /sys/firmware/dmi/tables ({DMI_UNLOCK_HINT})"),
    );
    s.sections.board.product_serial = root_only("/sys/class/dmi/id/product_serial");
    s.sections.board.board_serial = root_only("/sys/class/dmi/id/board_serial");
    s.sections.board.chassis_serial = root_only("/sys/class/dmi/id/chassis_serial");
    s.sections.board.product_uuid = root_only("/sys/class/dmi/id/product_uuid");

    // A second, integrated GPU: Mesa, no Vulkan tool, a value that has not been read yet, one asleep.
    with_gpus(&mut s, |gpus| {
        let Some(first) = gpus.first().cloned() else { return };
        let mut igpu = first;
        igpu.pci_address = "0000:0a:00.0".into();
        igpu.vendor_id = Reading::Value("ffff".into());
        igpu.device_id = Reading::Value("0001".into());
        igpu.vendor_name = Reading::Value("Demo Silicon Co.".into());
        igpu.device_name = Reading::Value("Demo Integrated Graphics (synthetic)".into());
        igpu.subsystem_name = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no subsystem ids");
        igpu.driver.cmdline_params = Reading::Value(Vec::new());
        igpu.driver.firmware_files = Reading::missing_with(
            hypsicare_core::Unavailable::Unsupported,
            "loaded firmware is visible only in debugfs or the kernel log",
        );
        igpu.model = Reading::Value("Demo iGPU (synthetic)".into());
        igpu.vram_total_bytes = Reading::not_sampled();
        igpu.vbios_version = Reading::missing_with(
            hypsicare_core::Unavailable::Asleep,
            "the device is runtime-suspended; it is not woken to read this",
        );
        igpu.drm_card = Reading::Value("card2".into());
        igpu.boot_vga = Reading::Value(false);
        let d = &mut igpu.driver;
        d.kernel_driver = Reading::Value("amdgpu".into());
        d.module_version =
            Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "in-tree modules carry no version");
        d.module_srcversion = Reading::Value("1A2B3C4D5E6F708192A3B4C".into());
        d.in_tree = Reading::Value(true);
        d.module_taint = Reading::Value(String::new());
        d.nvidia_flavor = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "not an NVIDIA GPU");
        d.nvidia_driver_version = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "not an NVIDIA GPU");
        d.nvml_driver_version = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "not an NVIDIA GPU");
        d.mesa_version = Reading::Value("26.1.2".into());
        d.vulkan = Reading::missing_with(hypsicare_core::Unavailable::ServiceAbsent, "vulkaninfo is not installed");
        d.opengl_renderer = Reading::missing_with(
            hypsicare_core::Unavailable::Unsupported,
            "needs a GL context (display connection); the inventory never connects to a display",
        );
        d.package = Reading::Value("mesa-dri-drivers 26.1.2-1".into());
        d.update_available = Reading::Value(true);
        gpus.push(igpu);
    });

    // PCI: the GPU runs at half width (a degraded link, flagged), plus the iGPU as a device.
    with_pci(&mut s, |devs| {
        for d in devs.iter_mut() {
            if d.address == "0000:08:00.0"
                && let Reading::Value(link) = &mut d.link
            {
                link.current_width = Reading::Value(8);
                link.degraded = Reading::Value(true);
                link.degraded_width = Reading::Value(true);
                link.note = Reading::Value(
                    "link width x8 is below the x16 the device and its slot support; reseat the card or check the slot"
                        .into(),
                );
            }
        }
        if let Some(gpu_dev) = devs.iter().find(|d| d.address == "0000:08:00.0").cloned() {
            let mut i = gpu_dev;
            i.address = "0000:0a:00.0".into();
            i.vendor_id = Reading::Value("ffff".into());
            i.device_id = Reading::Value("0001".into());
            i.subsystem_vendor_id = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no subsystem ids");
            i.subsystem_device_id = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no subsystem ids");
            i.subsystem_name = Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no subsystem ids");
            i.vendor_name = Reading::Value("Demo Silicon Co.".into());
            i.device_name = Reading::Value("Demo Integrated Graphics (synthetic)".into());
            i.driver = Reading::Value("amdgpu".into());
            i.link = Reading::missing_with(
                hypsicare_core::Unavailable::NotPresent,
                "on-die device exposes no PCIe link attributes",
            );
            devs.push(i);
        }
    });

    // Drives: an NVMe drive whose serial needs the device awake and whose firmware read failed.
    with_drives(&mut s, |drives| {
        drives.push(Drive {
            name: "nvme0n1".into(),
            model: Reading::Value("DEMO NVMe 2TB (synthetic)".into()),
            vendor: Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "NVMe has no vendor attribute"),
            serial: Reading::missing_with(hypsicare_core::Unavailable::Asleep, "the drive is in a low-power state"),
            firmware_rev: Reading::missing_with(
                hypsicare_core::Unavailable::Error,
                "reading /sys/block/nvme0n1/device/firmware_rev failed: Input/output error",
            ),
            wwid: Reading::Value("eui.0000000000000001".into()),
            size_bytes: Reading::Value(2_000_398_934_016),
            rotational: Reading::Value(false),
            transport: Reading::Value(Transport::Nvme),
            logical_block_size: Reading::Value(512),
            physical_block_size: Reading::Value(512),
            removable: Reading::Value(false),
        });
    });
    s
}

/// The snapshot saved two days earlier: older BIOS, microcode, kernel and GPU driver, a drive on older firmware,
/// readable DIMM details, no second GPU or NVMe drive, an extra USB stick and a healthy GPU link.
pub(crate) fn baseline() -> InventorySnapshot {
    let mut s = base();
    s.taken_at = Timestamp::new(DEMO_NOW_MS - BASELINE_AGE_MS, 12_000_000_000);
    s.host.hostname = Reading::Value("demo-host".into());
    s.sections.cpu.model_name = Reading::Value("Demo CPU 2-Core Processor (synthetic)".into());
    s.host.kernel_release = Reading::Value("7.3.5-200.nobara.fc44.x86_64".into());
    s.sections.kernel.release = s.host.kernel_release.clone();
    s.sections.bios.version = Reading::Value("F52".into());
    s.sections.bios.date = Reading::Value("03/14/2024".into());
    s.sections.cpu.microcode = Reading::Value("0x8701030".into());
    s.sections.board.product_serial = root_only("/sys/class/dmi/id/product_serial");
    s.sections.board.board_serial = root_only("/sys/class/dmi/id/board_serial");
    s.sections.board.chassis_serial = root_only("/sys/class/dmi/id/chassis_serial");
    s.sections.board.product_uuid = root_only("/sys/class/dmi/id/product_uuid");
    with_gpus(&mut s, |gpus| {
        for g in gpus.iter_mut() {
            g.driver.module_version = Reading::Value("615.70.01".into());
            g.driver.nvidia_driver_version = Reading::Value("615.70.01".into());
            g.driver.nvml_driver_version = Reading::Value("615.70.01".into());
            g.driver.nvidia_flavor = Reading::Value(NvidiaFlavor::Proprietary);
        }
    });
    if let Reading::Value(mods) = &mut s.sections.modules {
        for m in mods.iter_mut().filter(|m| m.name.starts_with("nvidia")) {
            m.version = Reading::Value("615.70.01".into());
        }
    }
    with_drives(&mut s, |drives| {
        for d in drives.iter_mut().filter(|d| d.name == "sda") {
            d.firmware_rev = Reading::Value("022".into());
        }
    });
    with_usb(&mut s, |usb| {
        usb.push(UsbDevice {
            bus_id: "3-5".into(),
            vendor_id: Reading::Value("ffff".into()),
            product_id: Reading::Value("0002".into()),
            manufacturer: Reading::Value("Demo Storage (synthetic)".into()),
            product: Reading::Value("Demo USB Stick".into()),
            serial: Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no serial attribute"),
            usb_version: Reading::Value("3.00".into()),
            speed_mbps: Reading::Value("5000".into()),
            device_class: Reading::Value("00".into()),
            max_power: Reading::Value("896mA".into()),
        });
    });
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_inventory::diff;

    #[test]
    fn the_embedded_machine_parses() {
        assert!(InventorySnapshot::from_json_str(BASE_JSON).is_ok());
    }

    #[test]
    fn the_demo_covers_the_data_states_and_a_degraded_link() {
        let s = current(1);
        assert!(
            s.sections
                .memory
                .modules
                .missing_reason()
                .is_some_and(|m| m.kind == hypsicare_core::Unavailable::PermissionDenied)
        );
        let gpus = s.sections.gpus.value().expect("gpus");
        assert_eq!(gpus.len(), 2);
        assert!(
            gpus[1]
                .vram_total_bytes
                .missing_reason()
                .is_some_and(|m| m.kind == hypsicare_core::Unavailable::NotSampled)
        );
        assert!(gpus[1].vbios_version.missing_reason().is_some_and(|m| m.kind == hypsicare_core::Unavailable::Asleep));
        assert!(
            gpus[1]
                .driver
                .vulkan
                .missing_reason()
                .is_some_and(|m| m.kind == hypsicare_core::Unavailable::ServiceAbsent)
        );
        let degraded = s
            .sections
            .pci_devices
            .value()
            .expect("pci")
            .iter()
            .filter_map(|d| d.link.value())
            .filter(|l| l.degraded.value() == Some(&true))
            .count();
        assert_eq!(degraded, 1);
    }

    #[test]
    fn scans_get_distinct_ids_and_the_baseline_is_older() {
        assert_ne!(current(1).id(), current(2).id());
        assert!(baseline().taken_at.wall_ms < current(1).taken_at.wall_ms);
    }

    #[test]
    fn the_baseline_differs_from_now_in_notable_ways() {
        let changes = diff::diff(&baseline(), &current(1));
        assert!(changes.len() >= 8, "{changes:#?}");
        assert!(changes.iter().any(|c| c.notable), "{changes:#?}");
    }
}
