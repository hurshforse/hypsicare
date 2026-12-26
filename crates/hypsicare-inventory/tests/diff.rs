//! Snapshot diff: identity-keyed paths, volatile fields ignored, notable classification.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{DMI_A, TS, copy_fixture, fixture, options_for, runner_a, snapshot, snapshot_of};
use hypsicare_core::{CancelToken, SysRoot};
use hypsicare_inventory::diff::notable;
use hypsicare_inventory::{Change, ChangeClass, ChangeKind, InventoryCollector, diff};
use std::path::Path;
use std::sync::Arc;

fn edit(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn find<'a>(changes: &'a [Change], path: &str) -> &'a Change {
    changes.iter().find(|c| c.path == path).unwrap_or_else(|| {
        panic!(
            "no change at {path}; have:\n{}",
            changes.iter().map(|c| format!("  {} {:?}", c.path, c.kind)).collect::<Vec<_>>().join("\n")
        )
    })
}

#[test]
fn identical_snapshots_have_no_changes() {
    for m in common::MACHINES {
        let a = snapshot(m);
        assert!(diff(&a, &a.clone()).is_empty(), "{m}");
    }
}

#[test]
fn notable_changes_are_classified_with_stable_paths() {
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture("amd-desktop-nvidia", tmp.path());
    let root = SysRoot::new(tmp.path());
    let before = snapshot_of(&root, "amd-desktop-nvidia");

    let r = tmp.path();
    edit(r, "sys/class/dmi/id/bios_version", "F54\n");
    edit(
        r,
        "proc/cpuinfo",
        &std::fs::read_to_string(r.join("proc/cpuinfo")).unwrap().replace("0x8701034", "0x8701035"),
    );
    edit(r, "proc/sys/kernel/osrelease", "7.4.0-100.nobara.fc44.x86_64\n");
    edit(r, "sys/module/nvidia/version", "615.80.01\n");
    edit(r, "proc/driver/nvidia/version", "NVRM version: NVIDIA UNIX x86_64 Kernel Module  615.80.01  Release Build\n");
    edit(r, "sys/bus/pci/devices/0000:08:00.0/current_link_width", "8\n");
    let drive_rev = "sys/devices/pci0000:00/0000:00:01.3/0000:01:00.1/ata1/host0/target0:0:0/0:0:0:0/rev";
    edit(r, drive_rev, "024 \n");
    // Volatile things that must NOT show up.
    edit(r, "sys/devices/pci0000:00/0000:00:01.3/0000:04:00.0/net/enp4s0/speed", "100\n");
    // A new USB device appears.
    edit(r, "sys/devices/pci0000:00/0000:00:01.3/0000:01:00.0/usb3/3-4/3-4.2/idVendor", "046d\n");
    edit(r, "sys/devices/pci0000:00/0000:00:01.3/0000:01:00.0/usb3/3-4/3-4.2/idProduct", "c52b\n");
    edit(r, "sys/devices/pci0000:00/0000:00:01.3/0000:01:00.0/usb3/3-4/3-4.2/product", "USB Receiver\n");
    std::os::unix::fs::symlink(
        "../../../devices/pci0000:00/0000:00:01.3/0000:01:00.0/usb3/3-4/3-4.2",
        r.join("sys/bus/usb/devices/3-4.2"),
    )
    .unwrap();
    // One DIMM disappears (supplied through a different dmidecode output).
    let dmi_one_dimm = DMI_A.split("Handle 0x0032").next().unwrap().to_string();
    let mut opts = options_for("amd-desktop-nvidia");
    opts.dmi = hypsicare_inventory::DmiSource::Text(dmi_one_dimm);
    let after = common::stable(|| {
        InventoryCollector::new(&root)
            .with_runner(Arc::new(runner_a()))
            .with_options(opts.clone())
            .snapshot_at(TS, &CancelToken::new())
            .unwrap()
    });

    let changes = diff(&before, &after);
    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();

    let bios = find(&changes, "bios.version");
    assert_eq!((bios.kind, bios.class, bios.notable), (ChangeKind::Changed, ChangeClass::Bios, true));
    assert_eq!((bios.old.as_deref(), bios.new.as_deref()), (Some("F53d"), Some("F54")));
    assert_eq!(find(&changes, "cpu.microcode").class, ChangeClass::Microcode);
    assert_eq!(find(&changes, "kernel.release").class, ChangeClass::Kernel);
    let drv = find(&changes, "gpus[0000:08:00.0].driver.module_version");
    assert_eq!((drv.class, drv.notable), (ChangeClass::GpuDriver, true));
    assert_eq!(drv.new.as_deref(), Some("615.80.01"));
    assert_eq!(find(&changes, "gpus[0000:08:00.0].driver.nvidia_flavor").class, ChangeClass::GpuDriver);
    let width = find(&changes, "pci_devices[0000:08:00.0].link.current_width");
    assert_eq!((width.class, width.notable), (ChangeClass::PciLink, true));
    assert_eq!((width.old.as_deref(), width.new.as_deref()), (Some("16"), Some("8")));
    let fw = find(&changes, "drives[CT1000MX500SSD1 1948E22A6FEC].firmware_rev");
    assert_eq!((fw.class, fw.notable), (ChangeClass::DriveFirmware, true));
    let dimm = find(&changes, "memory.modules[P0 CHANNEL B/DIMM 3]");
    assert_eq!((dimm.kind, dimm.class, dimm.notable), (ChangeKind::Removed, ChangeClass::MemoryModules, true));
    assert!(dimm.old.as_deref().unwrap().contains("part_number=CMK32GX4M2B3200C16"), "{:?}", dimm.old);
    let usb = find(&changes, "usb[3-4.2]");
    assert_eq!((usb.kind, usb.class, usb.notable), (ChangeKind::Added, ChangeClass::Other, false));

    // Whole entities are one change, not one per field; other items' paths did not shift.
    assert!(!paths.iter().any(|p| p.starts_with("memory.modules[P0 CHANNEL B/DIMM 3].")), "{paths:?}");
    assert!(!paths.iter().any(|p| p.starts_with("usb[3-4.2].")), "{paths:?}");
    assert!(!paths.iter().any(|p| p.starts_with("usb[3-4.1]") || p.starts_with("usb[3-4]")), "{paths:?}");
    // Volatile fields are ignored.
    assert!(!paths.iter().any(|p| p.contains("current_speed_mbps")), "{paths:?}");
    // The kernel taint, module list etc. did not change.
    assert!(!paths.iter().any(|p| p.starts_with("kernel.taint")));
    // Output is sorted and deterministic.
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted);
    assert_eq!(changes, diff(&before, &after));
    // `notable` filters.
    assert!(notable(&changes).all(|c| c.notable));
    assert!(notable(&changes).count() >= 8);
    // Reversing swaps added/removed.
    let back = diff(&after, &before);
    assert_eq!(find(&back, "memory.modules[P0 CHANNEL B/DIMM 3]").kind, ChangeKind::Added);
    assert_eq!(find(&back, "usb[3-4.2]").kind, ChangeKind::Removed);
}

#[test]
fn value_to_unavailable_is_a_change_but_detail_text_is_not() {
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture("amd-desktop-nvidia", tmp.path());
    let root = SysRoot::new(tmp.path());
    let before = snapshot_of(&root, "amd-desktop-nvidia");
    std::fs::remove_file(tmp.path().join("sys/class/dmi/id/board_name")).unwrap();
    let after = snapshot_of(&root, "amd-desktop-nvidia");
    let c = diff(&before, &after);
    let ch = find(&c, "board.board_name");
    assert_eq!(ch.kind, ChangeKind::Changed);
    assert_eq!(ch.old.as_deref(), Some("AB350M-DS3H-CF"));
    assert_eq!(ch.new.as_deref(), Some("<unavailable: NotPresent>"));
    assert_eq!(c.len(), 1, "{c:?}");

    // Same unavailability kind with different free text is not a change.
    let mut a = before.clone();
    let mut b = before.clone();
    a.sections.cpu.microcode =
        hypsicare_core::Reading::missing_with(hypsicare_core::Unavailable::PermissionDenied, "one wording");
    b.sections.cpu.microcode =
        hypsicare_core::Reading::missing_with(hypsicare_core::Unavailable::PermissionDenied, "another wording");
    assert!(diff(&a, &b).is_empty());
}

#[test]
fn renamed_device_and_device_removal() {
    let a = snapshot("intel-laptop-hybrid");
    // The drive enumerates under another kernel name after a reboot: only the name leaf changes.
    let mut b = a.clone();
    let mut drives = b.sections.drives.clone().into_value().unwrap();
    drives.iter_mut().find(|d| d.name == "sdb").unwrap().name = "sdc".into();
    drives.reverse();
    b.sections.drives = hypsicare_core::Reading::Value(drives);
    let c = diff(&a, &b);
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(c[0].path, "drives[Portable SSD S5T1NS0W123456A].name");

    // A PCI device vanishing is one notable Removed change.
    let mut b = a.clone();
    let mut pci = b.sections.pci_devices.clone().into_value().unwrap();
    pci.retain(|p| p.address != "0000:02:00.0");
    b.sections.pci_devices = hypsicare_core::Reading::Value(pci);
    let c = diff(&a, &b);
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!((c[0].kind, c[0].class, c[0].notable), (ChangeKind::Removed, ChangeClass::HardwareSet, true));
    assert_eq!(c[0].path, "pci_devices[0000:02:00.0]");
}

#[test]
fn live_pci_speed_is_context_not_notable() {
    let a = snapshot("intel-laptop-hybrid");
    let mut b = a.clone();
    let mut pci = b.sections.pci_devices.clone().into_value().unwrap();
    let wifi = pci.iter_mut().find(|p| p.address == "0000:02:00.0").unwrap();
    let mut link = wifi.link.clone().into_value().unwrap();
    link.current_speed_mts = hypsicare_core::Reading::Value(5000);
    link.degraded_speed = hypsicare_core::Reading::Value(false);
    link.degraded = hypsicare_core::Reading::Value(false);
    wifi.link = hypsicare_core::Reading::Value(link);
    b.sections.pci_devices = hypsicare_core::Reading::Value(pci);
    // Regression: live link speed and the flags derived from it are volatile, not a diff.
    assert!(diff(&a, &b).is_empty(), "{:?}", diff(&a, &b));
    // But a change of the maximum width is notable.
    let mut b = a.clone();
    let mut pci = b.sections.pci_devices.clone().into_value().unwrap();
    let nvme = pci.iter_mut().find(|p| p.address == "0000:01:00.0").unwrap();
    let mut link = nvme.link.clone().into_value().unwrap();
    link.max_width = hypsicare_core::Reading::Value(2);
    nvme.link = hypsicare_core::Reading::Value(link);
    b.sections.pci_devices = hypsicare_core::Reading::Value(pci);
    assert!(diff(&a, &b).iter().any(|x| x.path.ends_with("link.max_width") && x.notable));
}

#[test]
fn fixtures_exist_for_diff() {
    // Guards the relative layout assumed above.
    assert!(fixture("amd-desktop-nvidia").exists("/sys/class/dmi/id/bios_version"));
}

#[test]
fn losing_coverage_is_not_hardware_change() {
    use hypsicare_core::ScriptedCommandRunner;
    let root = fixture("amd-desktop-nvidia");
    let with_dmi = snapshot("amd-desktop-nvidia");
    // Same machine, but dmidecode was refused this time (helper not used) and nvidia-smi is missing.
    let r = ScriptedCommandRunner::new();
    r.exit("dmidecode", &["-t", "memory"], 1, "", "/dev/mem: Permission denied\n");
    r.absent("nvidia-smi");
    r.exit(
        "env",
        &hypsicare_inventory::gpu::VULKANINFO_ARGV,
        127,
        "",
        "env: 'vulkaninfo': No such file or directory\n",
    );
    r.ok("modinfo", &["-F", "filename", "nvidia"], &format!("{}\n", common::NVIDIA_PATH));
    r.exit(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{}", common::NVIDIA_PATH)],
        1,
        &format!("file /usr{} is not owned by any package\n", common::NVIDIA_PATH),
        "",
    );
    r.ok(
        "ethtool",
        &["-i", "enp4s0"],
        "driver: r8169\nversion: 7.3.8-201.nobara.fc44.x86_64\nfirmware-version: rtl8168g-2_0.0.1 02/06/13\n",
    );
    r.ok("ethtool", &["enp4s0"], "Settings for enp4s0:\n\tSupported link modes:   10baseT/Half 10baseT/Full\n\t                        100baseT/Half 100baseT/Full\n\t                        1000baseT/Full\n\tSupported pause frame use: Symmetric\n");
    let r = Arc::new(r);
    let without = common::stable(|| {
        InventoryCollector::new(&root)
            .with_runner(r.clone())
            .with_options(options_for("amd-desktop-nvidia"))
            .snapshot_at(TS, &CancelToken::new())
            .unwrap()
    });
    assert!(without.sections.memory.modules.is_unavailable());
    let c = diff(&with_dmi, &without);
    // No per-DIMM "removed" noise, nothing notable at all.
    assert!(!c.iter().any(|x| x.path.starts_with("memory.modules[")), "{c:?}");
    assert!(c.iter().all(|x| !x.notable), "{c:?}");
    let m = find(&c, "memory.modules");
    assert_eq!((m.kind, m.class, m.notable), (ChangeKind::Changed, ChangeClass::MemoryModules, false));
    assert_eq!(m.old.as_deref(), Some("2 entries"));
    assert_eq!(m.new.as_deref(), Some("<unavailable: PermissionDenied>"));
    let nvml = find(&c, "gpus[0000:08:00.0].driver.nvml_driver_version");
    assert!(!nvml.notable && nvml.old.as_deref() == Some("615.78.08"));
    // And the other way round.
    let back = diff(&without, &with_dmi);
    assert_eq!(find(&back, "memory.modules").old.as_deref(), Some("<unavailable: PermissionDenied>"));
    assert_eq!(find(&back, "memory.modules").new.as_deref(), Some("2 entries"));
    assert!(back.iter().all(|x| !x.notable), "{back:?}");
}

#[test]
fn fwupd_running_vs_not_is_one_quiet_change() {
    let a = snapshot("intel-laptop-hybrid");
    let mut b = a.clone();
    b.sections.firmware =
        hypsicare_core::Reading::missing_with(hypsicare_core::Unavailable::ServiceAbsent, "fwupd not running");
    let c = diff(&a, &b);
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!((c[0].path.as_str(), c[0].kind, c[0].notable), ("firmware", ChangeKind::Changed, false));
    assert_eq!(c[0].old.as_deref(), Some("3 entries"));
    // A genuinely absent list ("looked, found nothing") does count as devices going away.
    let mut b = a.clone();
    b.sections.firmware = hypsicare_core::Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "none");
    let c = diff(&a, &b);
    assert_eq!(c.len(), 3, "{c:?}");
    assert!(c.iter().all(|x| x.kind == ChangeKind::Removed));
}

#[test]
fn memtotal_jitter_is_not_a_module_change() {
    let a = snapshot("intel-laptop-hybrid");
    let mut b = a.clone();
    let total = b.sections.memory.total_bytes.value().copied().unwrap();
    b.sections.memory.total_bytes = hypsicare_core::Reading::Value(total + (4 << 20));
    let c = diff(&a, &b);
    assert_eq!(c.len(), 1, "{c:?}");
    assert!(!c[0].notable);
    b.sections.memory.total_bytes = hypsicare_core::Reading::Value(total + (8u64 << 30));
    assert!(diff(&a, &b).iter().any(|x| x.path == "memory.total_bytes" && x.notable));
}

#[test]
fn an_added_item_is_summarised_by_what_identifies_it() {
    let a = snapshot("amd-desktop-nvidia");
    let mut b = a.clone();
    let missing = || hypsicare_core::Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "none");
    let hypsicare_core::Reading::Value(usb) = &mut b.sections.usb else { panic!("usb") };
    let mut unknown = usb[0].clone();
    unknown.bus_id = "9-9".into();
    (unknown.product, unknown.manufacturer) = (missing(), missing());
    unknown.vendor_id = hypsicare_core::Reading::Value("1a86".into());
    unknown.product_id = hypsicare_core::Reading::Value("7523".into());
    usb.push(unknown);
    b.sections.kernel.taint_flags = b.sections.kernel.taint_flags.map(|mut f| {
        f.push(hypsicare_inventory::kernel::decode_taint(1 << 14).remove(0));
        f
    });
    let c = diff(&a, &b);
    assert_eq!(find(&c, "usb[9-9]").new.as_deref(), Some("vendor_id=1a86 product_id=7523"));
    assert_eq!(find(&c, "kernel.taint_flags[L]").new.as_deref(), Some("description=soft lockup occurred"));
}
