//! Regression tests for the independent review: PCIe switch topologies, non-hotpluggable CPUs, VPD-only
//! drive serials, and mid-collection cancellation. Trees are built in a tempdir so each case is minimal.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{copy_fixture, runner_a};
use hypsicare_core::{
    CancelToken, CommandOutput, CommandRunner, CommandSpec, Missing, Reading, ScriptedCommandRunner, SysRoot,
};
use hypsicare_inventory::{InventoryCollector, cpu, drives, pci};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

fn put(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// Adds one PCI function under `devices_rel` (path below `sys/devices`) and links it into the bus dir.
fn pci_dev(root: &Path, devices_rel: &str, class: &str, cur: (&str, u32), max: (&str, u32)) {
    let addr = devices_rel.rsplit('/').next().unwrap();
    let d = format!("sys/devices/{devices_rel}");
    put(root, &format!("{d}/vendor"), "0x1002\n");
    put(root, &format!("{d}/device"), "0x73bf\n");
    put(root, &format!("{d}/class"), format!("{class}\n"));
    put(root, &format!("{d}/current_link_speed"), format!("{} GT/s PCIe\n", cur.0));
    put(root, &format!("{d}/current_link_width"), format!("{}\n", cur.1));
    put(root, &format!("{d}/max_link_speed"), format!("{} GT/s PCIe\n", max.0));
    put(root, &format!("{d}/max_link_width"), format!("{}\n", max.1));
    let bus = root.join("sys/bus/pci/devices");
    std::fs::create_dir_all(&bus).unwrap();
    symlink(format!("../../../devices/{devices_rel}"), bus.join(addr)).unwrap();
}

fn switch_tree(upstream_cur: (&str, u32)) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let rp = "pci0000:00/0000:00:01.1";
    let up = format!("{rp}/0000:01:00.0");
    let down = format!("{up}/0000:02:00.0");
    let gpu = format!("{down}/0000:03:00.0");
    // Root port: its link is the one to the switch upstream port.
    pci_dev(r, rp, "0x060400", upstream_cur, ("16.0", 16));
    // Switch upstream port: its link is the physical slot link (the one under test).
    pci_dev(r, &up, "0x060400", upstream_cur, ("16.0", 16));
    // Downstream port and the GPU behind it train the full virtual link.
    pci_dev(r, &down, "0x060400", ("16.0", 16), ("16.0", 16));
    pci_dev(r, &gpu, "0x030000", ("16.0", 16), ("16.0", 16));
    tmp
}

#[test]
fn switch_upstream_port_link_is_judged_and_propagated() {
    // Regression: every 0x0604 device was skipped, so a GPU behind a switch in a gen3 x8 slot
    // (gen4 x16 capable) was reported degraded=false.
    let tmp = switch_tree(("8.0", 8));
    let devs = pci::collect(&SysRoot::new(tmp.path()), &CancelToken::new()).unwrap().into_value().unwrap();
    let link = |a: &str| devs.iter().find(|d| d.address == a).unwrap().link.clone().into_value().unwrap();

    // Root port and downstream port face down: judged on the device behind them.
    assert!(link("0000:00:01.1").degraded.is_unavailable());
    assert!(link("0000:02:00.0").degraded.is_unavailable());
    // The upstream port faces up: its link is the slot link and is degraded.
    let up = link("0000:01:00.0");
    assert_eq!(up.degraded_speed, Reading::Value(true));
    assert_eq!(up.degraded_width, Reading::Value(true));
    assert_eq!(up.degraded, Reading::Value(true));
    // The GPU's own link is fine, but it is behind a degraded uplink and says so.
    let gpu = link("0000:03:00.0");
    assert_eq!(gpu.degraded_speed, Reading::Value(false));
    assert_eq!(gpu.degraded, Reading::Value(true));
    assert!(gpu.note.value().unwrap().contains("0000:01:00.0"), "{:?}", gpu.note);
}

#[test]
fn healthy_switch_is_not_flagged() {
    let tmp = switch_tree(("16.0", 16));
    let devs = pci::collect(&SysRoot::new(tmp.path()), &CancelToken::new()).unwrap().into_value().unwrap();
    for a in ["0000:01:00.0", "0000:03:00.0"] {
        let l = devs.iter().find(|d| d.address == a).unwrap().link.clone().into_value().unwrap();
        assert_eq!(l.degraded, Reading::Value(false), "{a}");
    }
}

fn cpu_tree(with_online: bool) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    put(r, "proc/cpuinfo", "processor\t: 0\nBogoMIPS\t: 50.00\nFeatures\t: fp asimd aes\nCPU implementer\t: 0x41\n");
    put(r, "sys/devices/system/cpu/online", "0-3\n");
    for i in 0..4 {
        let b = format!("sys/devices/system/cpu/cpu{i}");
        put(r, &format!("{b}/topology/physical_package_id"), "0\n");
        put(r, &format!("{b}/topology/core_id"), format!("{i}\n"));
        put(r, &format!("{b}/topology/thread_siblings_list"), format!("{i}\n"));
        if with_online && i > 0 {
            put(r, &format!("{b}/online"), "1\n");
        }
    }
    tmp
}

#[test]
fn cpus_without_online_files_are_online() {
    // Regression: only cpu0 was assumed online; threads/cores collapsed to 1 on a non-hotpluggable
    // (arm64-style) machine without per-CPU `online` files.
    let tmp = cpu_tree(false);
    let c = cpu::collect(&SysRoot::new(tmp.path()), &CancelToken::new()).unwrap();
    assert_eq!(c.threads, Reading::Value(4));
    assert_eq!(c.physical_cores, Reading::Value(4));
    assert_eq!(c.sockets, Reading::Value(1));
    assert_eq!(c.smt_active, Reading::Value(false));
    // Same answer when the files exist.
    let tmp = cpu_tree(true);
    let c = cpu::collect(&SysRoot::new(tmp.path()), &CancelToken::new()).unwrap();
    assert_eq!(c.threads, Reading::Value(4));
}

#[test]
fn vpd_only_serial_has_no_header_bytes() {
    // Regression: the raw 4-byte VPD header (NUL, 0x80, length) ended up in the serial.
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    put(r, "sys/block/sda/size", "1000\n");
    put(r, "sys/block/sda/queue/rotational", "0\n");
    put(r, "sys/block/sda/queue/logical_block_size", "512\n");
    put(r, "sys/block/sda/queue/physical_block_size", "512\n");
    put(r, "sys/block/sda/removable", "0\n");
    put(r, "sys/block/sda/device/model", "TESTDISK\n");
    put(r, "sys/block/sda/device/vpd_pg80", b"\x00\x80\x00\x0c1948E22A6FEC");
    let d = drives::collect(&SysRoot::new(tmp.path()), &CancelToken::new()).unwrap().into_value().unwrap();
    assert_eq!(d[0].serial.value().map(String::as_str), Some("1948E22A6FEC"));
}

/// Cancels `token` when the n-th command is started, then delegates to the scripted runner.
struct CancelOnCall {
    inner: ScriptedCommandRunner,
    token: CancelToken,
    after: usize,
    seen: std::sync::atomic::AtomicUsize,
    programs: std::sync::Mutex<Vec<String>>,
}

impl CommandRunner for CancelOnCall {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, Missing> {
        self.programs.lock().unwrap().push(spec.program.clone());
        if self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 >= self.after {
            self.token.cancel();
        }
        self.inner.run(spec)
    }
}

#[test]
fn cancellation_mid_collection_stops_later_sections() {
    // Regression for the pre-cancelled-only test: cancel while the run is already under way (inside the
    // GPU section) and check the remaining sections never start their tools.
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture("amd-desktop-nvidia", tmp.path());
    let token = CancelToken::new();
    let runner = Arc::new(CancelOnCall {
        inner: runner_a(),
        token: token.clone(),
        after: 2,
        seen: 0.into(),
        programs: Vec::new().into(),
    });
    let c = InventoryCollector::new(&SysRoot::new(tmp.path())).with_runner(runner.clone());
    assert!(c.snapshot(&token).is_err());
    let programs = runner.programs.lock().unwrap().clone();
    assert!(programs.len() >= 2, "{programs:?}");
    assert!(!programs.iter().any(|p| p == "ethtool"), "network section ran after cancellation: {programs:?}");
}
