//! Section-level assertions against the three fixture machines and edge cases of the collectors.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{DMI_A, copy_fixture, fixture, options_for, runner_a, snapshot, snapshot_of};
use hypsicare_core::{CancelToken, Reading, ScriptedCommandRunner, SysRoot, Unavailable};
use hypsicare_inventory::{
    DisplayServer, DmiSource, FirmwareMode, InitSystem, InventoryCollector, NvidiaFlavor, Transport,
};
use std::sync::Arc;

fn kind<T>(r: &Reading<T>) -> Option<Unavailable> {
    r.missing_reason().map(|m| m.kind)
}

#[test]
fn amd_desktop_nvidia() {
    let s = snapshot("amd-desktop-nvidia").sections;
    // CPU
    assert_eq!(s.cpu.vendor.value().map(String::as_str), Some("AuthenticAMD"));
    assert_eq!(s.cpu.family, Reading::Value(23));
    assert_eq!(s.cpu.microcode.value().map(String::as_str), Some("0x8701034"));
    assert_eq!(
        (s.cpu.sockets.value(), s.cpu.physical_cores.value(), s.cpu.threads.value()),
        (Some(&1), Some(&2), Some(&4))
    );
    assert_eq!(s.cpu.smt_active, Reading::Value(true));
    assert_eq!(kind(&s.cpu.hybrid), Some(Unavailable::NotPresent));
    let topo = s.cpu.topology.value().unwrap();
    assert_eq!(topo[2].smt_siblings.value(), Some(&vec![0, 2]));
    assert_eq!(topo[0].numa_node, Reading::Value(0));
    let caches = s.cpu.caches.value().unwrap();
    let names: Vec<&str> = caches.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["L1d#0", "L1d#1", "L1i#0", "L1i#1", "L2#0", "L2#1", "L3"]);
    assert_eq!(caches.last().unwrap().size_bytes, Reading::Value(16 * 1024 * 1024));
    assert_eq!(caches.last().unwrap().shared_cpus.value().map(String::as_str), Some("0-3"));
    assert!(s.cpu.flags_of_interest.value().unwrap().iter().any(|f| f == "avx2"));
    assert_eq!(s.cpu.freq_max_khz, Reading::Value(4_763_656));
    assert_eq!(kind(&s.cpu.freq_base_khz), Some(Unavailable::Unsupported));

    // Memory: dmidecode via the scripted runner; empty slots are counted but not listed.
    assert_eq!(s.memory.total_bytes, Reading::Value(32_832_980 * 1024));
    assert_eq!(s.memory.slots_total, Reading::Value(4));
    let mods = s.memory.modules.value().unwrap();
    assert_eq!(mods.len(), 2);
    assert_eq!(mods[0].slot, "P0 CHANNEL A/DIMM 1");
    assert_eq!(mods[0].part_number.value().map(String::as_str), Some("CMK32GX4M2B3200C16"));
    assert_eq!(mods[0].configured_voltage_mv, Reading::Value(1350));
    assert_eq!(kind(&s.memory.edac), Some(Unavailable::NotPresent));

    // Board / BIOS: placeholders become NotPresent, secure boot comes from the efivar.
    assert_eq!(s.board.board_name.value().map(String::as_str), Some("AB350M-DS3H-CF"));
    assert_eq!(kind(&s.board.product_family), Some(Unavailable::NotPresent));
    assert_eq!(kind(&s.board.product_serial), Some(Unavailable::NotPresent));
    assert_eq!(s.board.chassis_type.value().map(String::as_str), Some("Desktop"));
    assert_eq!(s.bios.version.value().map(String::as_str), Some("F53d"));
    assert_eq!(s.bios.firmware_mode, Reading::Value(FirmwareMode::Uefi));
    assert_eq!(s.bios.secure_boot, Reading::Value(false));
    assert_eq!(kind(&s.firmware), Some(Unavailable::ServiceAbsent), "fwupd is not running in this fixture");

    // GPU and driver block.
    let gpus = s.gpus.value().unwrap();
    assert_eq!(gpus.len(), 1);
    let g = &gpus[0];
    assert_eq!(g.pci_address, "0000:08:00.0");
    assert_eq!(g.device_name.value().map(String::as_str), Some("GA102 [GeForce RTX 3080 Ti]"));
    assert_eq!(g.subsystem_name.value().map(String::as_str), Some("GeForce RTX 3080 Ti Gaming OC"));
    assert_eq!(g.model.value().map(String::as_str), Some("NVIDIA GeForce RTX 3080 Ti"));
    assert_eq!(g.vram_total_bytes, Reading::Value(12288 * 1024 * 1024));
    assert_eq!(g.vbios_version.value().map(String::as_str), Some("94.02.71.40.e0"));
    assert_eq!(g.drm_card.value().map(String::as_str), Some("card1"));
    assert_eq!(g.boot_vga, Reading::Value(true));
    let d = &g.driver;
    assert_eq!(d.kernel_driver.value().map(String::as_str), Some("nvidia"));
    assert_eq!(d.module_version.value().map(String::as_str), Some("615.78.08"));
    assert_eq!(d.module_srcversion.value().map(String::as_str), Some("0F3458C24F0ED330FF96532"));
    assert_eq!(d.in_tree, Reading::Value(false));
    assert_eq!(d.module_taint.value().map(String::as_str), Some("OE"));
    assert_eq!(d.nvidia_flavor, Reading::Value(NvidiaFlavor::OpenKernelModule));
    assert_eq!(d.nvidia_driver_version.value().map(String::as_str), Some("615.78.08"));
    assert_eq!(d.nvml_driver_version.value().map(String::as_str), Some("615.78.08"));
    assert_eq!(d.vulkan.value().unwrap().conformance_version.value().map(String::as_str), Some("1.4.3.3"));
    assert_eq!(kind(&d.mesa_version), Some(Unavailable::NotPresent));
    assert_eq!(kind(&d.package), Some(Unavailable::NotPresent), "{:?}", d.package);
    assert_eq!(
        d.cmdline_params.value().unwrap(),
        &vec!["nvidia-drm.modeset=1".to_string(), "amd_iommu=on".to_string()]
    );
    assert_eq!(kind(&d.opengl_renderer), Some(Unavailable::Unsupported));

    // PCI link: the GPU runs at 8 GT/s although it can do 16: the slot's root port is the limit, so
    // this is NOT degraded.
    let pci = s.pci_devices.value().unwrap();
    let gpu_dev = pci.iter().find(|p| p.address == "0000:08:00.0").unwrap();
    let l = gpu_dev.link.value().unwrap();
    assert_eq!(l.current_speed_mts, Reading::Value(8000));
    assert_eq!(l.max_speed_mts, Reading::Value(16_000));
    assert_eq!(l.upstream_port.value().map(String::as_str), Some("0000:00:03.1"));
    assert_eq!(l.upstream_max_speed_mts, Reading::Value(8000));
    assert_eq!(l.degraded, Reading::Value(false));
    assert_eq!(gpu_dev.class_name.value().map(String::as_str), Some("VGA compatible controller"));
    let bridge = pci.iter().find(|p| p.address == "0000:00:03.1").unwrap();
    assert_eq!(kind(&bridge.link.value().unwrap().degraded), Some(Unavailable::Unsupported));
    assert_eq!(kind(&pci[0].link), Some(Unavailable::NotPresent));
    assert_eq!(
        pci.iter().find(|p| p.address == "0000:04:00.0").unwrap().driver.value().map(String::as_str),
        Some("r8169")
    );

    // Drives (loop0 ignored), network (docker0/lo skipped), USB (interface dirs ignored).
    let drives = s.drives.value().unwrap();
    assert_eq!(drives.len(), 1);
    assert_eq!(drives[0].model.value().map(String::as_str), Some("CT1000MX500SSD1"));
    assert_eq!(drives[0].serial.value().map(String::as_str), Some("1948E22A6FEC"));
    assert_eq!(drives[0].firmware_rev.value().map(String::as_str), Some("023"));
    assert_eq!(drives[0].size_bytes, Reading::Value(1_953_525_168 * 512));
    assert_eq!(drives[0].rotational, Reading::Value(false));
    assert_eq!(drives[0].transport, Reading::Value(Transport::Sata));
    assert_eq!(drives[0].physical_block_size, Reading::Value(4096));
    let nics = s.network.value().unwrap();
    assert_eq!(nics.len(), 1);
    assert_eq!(nics[0].name, "enp4s0");
    assert_eq!(nics[0].supported_speeds_mbps, Reading::Value(vec![10, 100, 1000]));
    assert_eq!(nics[0].firmware_version.value().map(String::as_str), Some("rtl8168g-2_0.0.1 02/06/13"));
    assert_eq!(nics[0].bus_address.value().map(String::as_str), Some("0000:04:00.0"));
    let usb = s.usb.value().unwrap();
    assert_eq!(usb.iter().map(|u| u.bus_id.as_str()).collect::<Vec<_>>(), ["3-4", "3-4.1", "usb3"]);
    assert_eq!(kind(&usb[0].serial), Some(Unavailable::NotPresent));

    // Kernel / OS.
    assert_eq!(s.kernel.taint_mask, Reading::Value(12288));
    let letters: Vec<&str> = s.kernel.taint_flags.value().unwrap().iter().map(|t| t.letter.as_str()).collect();
    assert_eq!(letters, ["O", "E"]);
    assert_eq!(s.os.distro.id.value().map(String::as_str), Some("nobara"));
    assert_eq!(s.os.display.server, Reading::Value(DisplayServer::Wayland));
    assert_eq!(s.os.init, Reading::Value(InitSystem::Systemd));
    let mods = s.modules.value().unwrap();
    let nv = mods.iter().find(|m| m.name == "nvidia").unwrap();
    assert_eq!(nv.in_tree, Reading::Value(false));
    assert_eq!(nv.srcversion.value().map(String::as_str), Some("0F3458C24F0ED330FF96532"));
    assert_eq!(mods.iter().find(|m| m.name == "r8169").unwrap().in_tree, Reading::Value(true));
    assert_eq!(kind(&mods.iter().find(|m| m.name == "r8169").unwrap().version), Some(Unavailable::NotPresent));
}

#[test]
fn intel_laptop_hybrid() {
    let s = snapshot("intel-laptop-hybrid").sections;
    let h = s.cpu.hybrid.value().unwrap();
    assert_eq!(h.performance_cpus, vec![0, 1, 2, 3]);
    assert_eq!(h.efficiency_cpus, vec![4, 5]);
    assert_eq!((s.cpu.physical_cores.value(), s.cpu.threads.value()), (Some(&4), Some(&6)));
    assert_eq!(s.cpu.freq_max_khz, Reading::Value(5_000_000));
    assert_eq!(s.cpu.freq_min_khz, Reading::Value(400_000));
    assert_eq!(s.cpu.freq_base_khz, Reading::Value(1_200_000));
    // 4 P cores' private caches + the E cores' shared L2 + one L3.
    let caches = s.cpu.caches.value().unwrap();
    assert!(caches.iter().any(|c| c.name == "L2#2" && c.size_bytes == Reading::Value(2048 * 1024)));
    // DIMMs supplied as text (helper path), soldered LPDDR5.
    let mods = s.memory.modules.value().unwrap();
    assert_eq!(mods.len(), 2);
    assert_eq!(mods[0].mem_type.value().map(String::as_str), Some("LPDDR5"));
    assert_eq!(mods[0].speed_mts, Reading::Value(6400));
    assert_eq!(mods[0].configured_speed_mts, Reading::Value(5200));
    // firmware: fwupd is running in the fixture, scripted JSON.
    let fw = s.firmware.value().unwrap();
    assert_eq!(fw.len(), 3);
    assert_eq!(fw[0].version.value().map(String::as_str), Some("0x00011300"));
    assert_eq!(fw[2].updatable, Reading::Value(false));
    assert_eq!(s.bios.secure_boot, Reading::Value(true));
    assert_eq!(s.bios.setup_mode, Reading::Value(false));
    assert_eq!(s.board.chassis_type.value().map(String::as_str), Some("Notebook"));
    // GPU: iGPU with Mesa, package owner through dpkg, in-tree module without taint.
    let g = &s.gpus.value().unwrap()[0];
    assert_eq!(g.driver.in_tree, Reading::Value(true));
    assert_eq!(g.driver.mesa_version.value().map(String::as_str), Some("Mesa 25.0.1-1ubuntu1"));
    assert_eq!(g.driver.package.value().map(String::as_str), Some("linux-modules-6.14.0-generic"));
    assert_eq!(kind(&g.driver.nvidia_flavor), Some(Unavailable::NotPresent));
    assert_eq!(g.model.value().map(String::as_str), Some("Intel(R) Graphics (RPL-P)"));
    // PCI links: NVMe at x2/Gen3 behind a x4/Gen4 port is degraded in both; Wi-Fi at 2.5 of 5.0 GT/s is
    // degraded in speed only and carries the idle-downshift remark.
    let pci = s.pci_devices.value().unwrap();
    let nvme = pci.iter().find(|p| p.address == "0000:01:00.0").unwrap().link.value().unwrap();
    assert_eq!(nvme.degraded, Reading::Value(true));
    assert_eq!((nvme.degraded_speed.value(), nvme.degraded_width.value()), (Some(&true), Some(&true)));
    assert!(nvme.note.value().unwrap().contains("lanes are not trained"));
    let wifi = pci.iter().find(|p| p.address == "0000:02:00.0").unwrap().link.value().unwrap();
    assert_eq!((wifi.degraded_speed.value(), wifi.degraded_width.value()), (Some(&true), Some(&false)));
    assert!(wifi.note.value().unwrap().contains("downshift"));
    // Drives: NVMe firmware comes from firmware_rev, USB drive from rev; transports from the device path.
    let d = s.drives.value().unwrap();
    let nv = d.iter().find(|d| d.name == "nvme0n1").unwrap();
    assert_eq!(nv.transport, Reading::Value(Transport::Nvme));
    assert_eq!(nv.firmware_rev.value().map(String::as_str), Some("6L2QGXD7"));
    assert_eq!(nv.wwid.value().map(String::as_str), Some("eui.002538b411223344"));
    let usb_drive = d.iter().find(|d| d.name == "sdb").unwrap();
    assert_eq!(usb_drive.transport, Reading::Value(Transport::Usb));
    assert_eq!(usb_drive.firmware_rev.value().map(String::as_str), Some("0"));
    // Wi-Fi without ethtool installed: ServiceAbsent, not an empty success.
    let wl = &s.network.value().unwrap()[0];
    assert_eq!(kind(&wl.driver_version), Some(Unavailable::ServiceAbsent));
    assert_eq!(wl.kind.value(), Some(&hypsicare_inventory::NetKind::Wireless));
    // usb.ids resolves names the descriptor does not carry.
    let enc = s.usb.value().unwrap().iter().find(|u| u.bus_id == "1-2").unwrap();
    assert_eq!(enc.product.value().map(String::as_str), Some("Portable SSD enclosure"));
    assert_eq!(s.kernel.lockdown.value().map(String::as_str), Some("integrity"));
    assert_eq!(s.kernel.taint_flags.value().unwrap().len(), 0);
    assert_eq!(s.os.display.server, Reading::Value(DisplayServer::X11));
}

#[test]
fn qemu_vm_minimal() {
    let s = snapshot("qemu-vm-minimal").sections;
    assert_eq!(s.cpu.flags_of_interest.value().unwrap(), &vec!["hypervisor".to_string()]);
    assert_eq!(s.cpu.sockets, Reading::Value(1));
    assert_eq!(s.cpu.physical_cores, Reading::Value(2));
    assert_eq!(s.cpu.smt_active, Reading::Value(false));
    assert!(s.cpu.caches.is_unavailable());
    assert!(s.cpu.freq_max_khz.is_unavailable());
    assert_eq!(kind(&s.memory.modules), Some(Unavailable::ServiceAbsent));
    assert_eq!(s.bios.firmware_mode, Reading::Value(FirmwareMode::LegacyBios));
    assert_eq!(kind(&s.bios.secure_boot), Some(Unavailable::NotPresent));
    assert_eq!(s.os.init, Reading::Value(InitSystem::OpenRc));
    assert_eq!(kind(&s.os.display.server), Some(Unavailable::NotPresent));
    assert_eq!(kind(&s.usb), Some(Unavailable::NotPresent));
    // No pci.ids: ids stay, names are NotPresent (never invented).
    let pci = s.pci_devices.value().unwrap();
    assert_eq!(pci[1].vendor_id.value().map(String::as_str), Some("1234"));
    assert_eq!(kind(&pci[1].vendor_name), Some(Unavailable::NotPresent));
    let d = &s.drives.value().unwrap()[0];
    assert_eq!(d.transport, Reading::Value(Transport::Virtio));
    assert_eq!(d.rotational, Reading::Value(true));
    assert_eq!(d.serial.value().map(String::as_str), Some("vdisk0001"));
    assert_eq!(kind(&d.model), Some(Unavailable::NotPresent));
    // ethtool exited non-zero: an error, not an empty success.
    let n = &s.network.value().unwrap()[0];
    assert_eq!(kind(&n.driver_version), Some(Unavailable::Error));
    assert_eq!(kind(&n.supported_speeds_mbps), Some(Unavailable::Unsupported));
    // Built-in/virtual GPU driver: no package, no Vulkan.
    let g = &s.gpus.value().unwrap()[0];
    assert_eq!(kind(&g.driver.vulkan), Some(Unavailable::ServiceAbsent));
    assert_eq!(kind(&g.driver.package), Some(Unavailable::NotPresent));
    assert_eq!(s.kernel.taint_flags.value().unwrap()[0].letter, "O");
    assert_eq!(kind(&s.kernel.lockdown), Some(Unavailable::Unsupported));
}

#[test]
fn dmidecode_failure_modes() {
    let root = fixture("qemu-vm-minimal");
    let run = |runner: ScriptedCommandRunner, dmi: DmiSource| {
        let opts = options_for("qemu-vm-minimal");
        let mut o = opts;
        o.dmi = dmi;
        let c = InventoryCollector::new(&root).with_runner(Arc::new(runner)).with_options(o);
        c.sections(&CancelToken::new()).unwrap().memory
    };
    // Non-root: dmidecode refuses -> PermissionDenied with the unlock hint.
    let r = ScriptedCommandRunner::new();
    r.exit(
        "dmidecode",
        &["-t", "memory"],
        1,
        "",
        "/sys/firmware/dmi/tables/smbios_entry_point: Permission denied\n/dev/mem: Permission denied\n",
    );
    let m = run(r, DmiSource::default());
    let reason = m.modules.missing_reason().unwrap();
    assert_eq!(reason.kind, Unavailable::PermissionDenied);
    assert!(
        reason.detail.contains("hypsicare-helper") && reason.detail.contains("dmidecode_output"),
        "{}",
        reason.detail
    );
    // Succeeds but has no memory devices (VM without SMBIOS memory data).
    let r = ScriptedCommandRunner::new();
    r.ok("dmidecode", &["-t", "memory"], "# dmidecode 3.6\nNo SMBIOS nor DMI entry point found, sorry.\n");
    assert_eq!(kind(&run(r, DmiSource::default()).modules), Some(Unavailable::Unsupported));
    // Timeout.
    let r = ScriptedCommandRunner::new();
    r.timeout("dmidecode", &["-t", "memory"]);
    assert_eq!(kind(&run(r, DmiSource::default()).modules), Some(Unavailable::Error));
    // Pure garbage from the helper.
    let r = ScriptedCommandRunner::new();
    assert_eq!(
        kind(&run(r, DmiSource::Text("\u{0}\u{1}garbage\tSize: 16 GB\n".into())).modules),
        Some(Unavailable::Unsupported)
    );
    // Disabled.
    assert_eq!(kind(&run(ScriptedCommandRunner::new(), DmiSource::Disabled).modules), Some(Unavailable::NotSampled));
    // A custom command (for example a helper wrapper) is honoured.
    let r = ScriptedCommandRunner::new();
    r.ok("hypsicare-wrapper", &["dmi-read"], DMI_A);
    let m = run(r, DmiSource::Command { program: "hypsicare-wrapper".into(), args: vec!["dmi-read".into()] });
    assert_eq!(m.modules.value().unwrap().len(), 2);
}

#[test]
fn fwupd_is_never_started() {
    // fwupd not running: the command must not even be attempted (it would D-Bus activate the daemon).
    let root = fixture("amd-desktop-nvidia");
    let runner = Arc::new(runner_a());
    let c = InventoryCollector::new(&root).with_runner(runner.clone()).with_options(options_for("amd-desktop-nvidia"));
    let s = c.sections(&CancelToken::new()).unwrap();
    assert_eq!(kind(&s.firmware), Some(Unavailable::ServiceAbsent));
    assert!(runner.calls().iter().all(|argv| argv[0] != "fwupdmgr"), "{:?}", runner.calls());
    // Running but malformed JSON / daemon failure modes.
    let root = fixture("intel-laptop-hybrid");
    for (out, want) in
        [("<html>", Unavailable::Error), ("{\"Devices\": \"nope\"}", Unavailable::Error), ("", Unavailable::Error)]
    {
        let r = ScriptedCommandRunner::new();
        r.ok("fwupdmgr", &hypsicare_inventory::firmware::FWUPDMGR_ARGS, out);
        let f = hypsicare_inventory::firmware::collect(&root, &r, true, &CancelToken::new()).unwrap();
        assert_eq!(kind(&f), Some(want), "{out:?}");
    }
    let r = ScriptedCommandRunner::new();
    r.exit("fwupdmgr", &hypsicare_inventory::firmware::FWUPDMGR_ARGS, 2, "", "Failed to connect to daemon\n");
    let f = hypsicare_inventory::firmware::collect(&root, &r, true, &CancelToken::new()).unwrap();
    assert_eq!(kind(&f), Some(Unavailable::ServiceAbsent));
    let r = ScriptedCommandRunner::new();
    r.absent("fwupdmgr");
    let f = hypsicare_inventory::firmware::collect(&root, &r, true, &CancelToken::new()).unwrap();
    assert_eq!(kind(&f), Some(Unavailable::ServiceAbsent));
    let f = hypsicare_inventory::firmware::collect(&root, &r, false, &CancelToken::new()).unwrap();
    assert_eq!(kind(&f), Some(Unavailable::NotSampled));
}

#[test]
fn malformed_tool_output_never_becomes_zero() {
    let root = fixture("amd-desktop-nvidia");
    let r = ScriptedCommandRunner::new();
    r.ok("dmidecode", &["-t", "memory"], "Handle 0x1, DMI type 17, 40 bytes\nMemory Device\n\tSize: banana\n");
    r.ok(
        "nvidia-smi",
        &["--query-gpu=pci.bus_id,name,memory.total,driver_version,vbios_version", "--format=csv,noheader,nounits"],
        "NVIDIA-SMI has failed because it couldn't communicate with the NVIDIA driver.\n",
    );
    r.ok("env", &hypsicare_inventory::gpu::VULKANINFO_ARGV, "\u{0}\u{ffff} garbage = =\nGPU0:\nvendorID = nonsense\n");
    r.exit("modinfo", &["-F", "filename", "nvidia"], 1, "", "modinfo: ERROR: Module nvidia not found.\n");
    r.ok("ethtool", &["-i", "enp4s0"], "\u{1}\u{2}");
    r.ok("ethtool", &["enp4s0"], "Supported link modes: banana\n");
    let c = InventoryCollector::new(&root).with_runner(Arc::new(r)).with_options(options_for("amd-desktop-nvidia"));
    let s = c.sections(&CancelToken::new()).unwrap();
    let g = &s.gpus.value().unwrap()[0];
    // VRAM falls through to "unavailable": the smi row was unparsable and sysfs has no VRAM file.
    assert!(g.vram_total_bytes.is_unavailable());
    assert!(g.driver.nvml_driver_version.is_unavailable());
    assert!(g.driver.vulkan.is_unavailable());
    assert!(g.driver.package.is_unavailable());
    // The procfs path still works without the tools.
    assert_eq!(g.driver.nvidia_driver_version.value().map(String::as_str), Some("615.78.08"));
    assert!(s.memory.modules.value().unwrap()[0].size_bytes.is_unavailable());
    let n = &s.network.value().unwrap()[0];
    assert!(n.driver_version.is_unavailable() && n.supported_speeds_mbps.is_unavailable());
}

#[test]
fn cancellation_is_honoured() {
    let cancel = CancelToken::new();
    cancel.cancel();
    let c = InventoryCollector::new(&fixture("amd-desktop-nvidia")).with_runner(Arc::new(runner_a()));
    assert!(c.snapshot(&cancel).is_err());
}

#[test]
fn unreadable_sysfs_is_permission_denied_not_missing() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture("amd-desktop-nvidia", tmp.path());
    let serial = tmp.path().join("sys/class/dmi/id/board_serial");
    std::fs::write(&serial, "SERIAL123\n").unwrap();
    std::fs::set_permissions(&serial, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&serial).is_ok() {
        eprintln!("running as root: file mode cannot deny access, skipping");
        return;
    }
    let snap = snapshot_of(&SysRoot::new(tmp.path()), "amd-desktop-nvidia");
    assert_eq!(kind(&snap.sections.board.board_serial), Some(Unavailable::PermissionDenied));
}

#[test]
fn edac_and_spd_from_synthetic_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let w = |p: &str, c: &str| {
        let path = tmp.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    };
    w("sys/devices/system/edac/mc/mc0/mc_name", "Skylake Socket#0\n");
    w("sys/devices/system/edac/mc/mc0/size_mb", "32768\n");
    w("sys/devices/system/edac/mc/mc0/ce_count", "3\n");
    w("sys/devices/system/edac/mc/mc0/ue_count", "0\n");
    w("sys/devices/system/edac/mc/mc0/dimm0/dimm_label", "CPU_SrcID#0_Ha#0_Chan#0_DIMM#0\n");
    w("sys/devices/system/edac/mc/mc0/dimm0/size", "16384\n");
    w("sys/devices/system/edac/mc/mc0/dimm0/dimm_edac_mode", "SECDED\n");
    w("sys/devices/system/edac/mc/mc0/dimm0/dimm_ce_count", "3\n");
    w("sys/devices/system/edac/mc/mcX/mc_name", "ignored\n");
    let mut spd = vec![0_u8; 256];
    spd[2] = 0x0c;
    spd[18] = 0x08;
    spd[24] = 0x6e;
    spd[20] = 0b0000_0100;
    let p = tmp.path().join("sys/bus/i2c/drivers/ee1004/0-0050");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("eeprom"), &spd).unwrap();
    let root = SysRoot::new(tmp.path());
    let mem = common::stable(|| {
        hypsicare_inventory::memory::collect(
            &root,
            &ScriptedCommandRunner::new(),
            &DmiSource::Disabled,
            &CancelToken::new(),
        )
        .unwrap()
    });
    let edac = mem.edac.value().unwrap();
    assert_eq!(edac.len(), 1);
    assert_eq!(edac[0].size_mb, Reading::Value(32768));
    let dimm = &edac[0].dimms.value().unwrap()[0];
    assert_eq!(dimm.label.value().map(String::as_str), Some("CPU_SrcID#0_Ha#0_Chan#0_DIMM#0"));
    assert_eq!(dimm.edac_mode.value().map(String::as_str), Some("SECDED"));
    let spd = &mem.spd.value().unwrap()[0];
    assert_eq!(spd.mem_type.value().map(String::as_str), Some("DDR4"));
    assert_eq!(spd.timings.value().unwrap().cas_latencies, vec![9]);
    assert_eq!(spd.timings.value().unwrap().taa_min_ps, 13_750);
}

#[test]
fn hostile_sysfs_names_and_values_are_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let w = |p: &str, c: &str| {
        let path = tmp.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    };
    // A device directory with a path-traversal-looking name must not be followed.
    w("sys/bus/pci/devices/0000:00:00.0/vendor", "0xzzzz\n");
    w("sys/bus/pci/devices/0000:00:00.0/class", "0x\n");
    w("sys/bus/pci/devices/0000:00:00.0/current_link_speed", "Unknown speed\n");
    w("sys/bus/pci/devices/0000:00:00.0/current_link_width", "99999999999999999999\n");
    w("proc/modules", "good_mod 12 0 - Live 0x0\n../../evil 1 0 - Live 0\n");
    w("proc/cpuinfo", "processor : 0\nflags : \u{0}\u{0}\n");
    w("sys/devices/system/cpu/cpu0/topology/thread_siblings_list", "0-99999999999\n");
    w("sys/devices/system/cpu/cpu0/topology/physical_package_id", "-5\n");
    w("sys/block/sda/size", "99999999999999999999999\n");
    w("sys/block/sda/queue/logical_block_size", "0\n");
    let root = SysRoot::new(tmp.path());
    let s = InventoryCollector::new(&root)
        .with_runner(Arc::new(ScriptedCommandRunner::new()))
        .sections(&CancelToken::new())
        .unwrap();
    assert_eq!(s.modules.value().unwrap().iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["good_mod"]);
    let pci = s.pci_devices.value().unwrap();
    assert!(pci[0].vendor_id.is_unavailable() && pci[0].class_code.is_unavailable());
    let l = pci[0].link.value().unwrap();
    assert!(l.degraded.is_unavailable());
    assert!(s.cpu.topology.value().unwrap()[0].smt_siblings.is_unavailable());
    assert!(s.cpu.topology.value().unwrap()[0].package.is_unavailable());
    let d = &s.drives.value().unwrap()[0];
    assert!(d.size_bytes.is_unavailable() && d.logical_block_size.is_unavailable());
}

#[test]
fn hybrid_detection_from_cpu_capacity() {
    let tmp = tempfile::tempdir().unwrap();
    for (cpu, cap) in [(0, 1024), (1, 1024), (2, 512), (3, 512)] {
        let d = tmp.path().join(format!("sys/devices/system/cpu/cpu{cpu}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("cpu_capacity"), format!("{cap}\n")).unwrap();
    }
    let root = SysRoot::new(tmp.path());
    let cpu = common::stable(|| hypsicare_inventory::cpu::collect(&root, &CancelToken::new()).unwrap());
    let h = cpu.hybrid.value().unwrap();
    assert_eq!((h.performance_cpus.clone(), h.efficiency_cpus.clone()), (vec![0, 1], vec![2, 3]));
    // Uniform capacities: not hybrid.
    std::fs::write(tmp.path().join("sys/devices/system/cpu/cpu2/cpu_capacity"), "1024\n").unwrap();
    std::fs::write(tmp.path().join("sys/devices/system/cpu/cpu3/cpu_capacity"), "1024\n").unwrap();
    let cpu = common::stable(|| hypsicare_inventory::cpu::collect(&root, &CancelToken::new()).unwrap());
    assert_eq!(kind(&cpu.hybrid), Some(Unavailable::NotPresent));
}
