//! The GPU driver block's package, update and kernel-log fields on Fedora, Debian and Arch roots, with every
//! external tool scripted (no package manager and no journal is ever touched).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{NVIDIA_PATH, TS, copy_fixture, options_for};
use hypsicare_core::{CancelToken, Reading, ScriptedCommandRunner, SysRoot, Unavailable};
use hypsicare_inventory::gpu::DriverEventKind;
use hypsicare_inventory::{GpuDriver, InventoryCollector, InventorySnapshot, diff};
use hypsicare_sysmgmt::devices::{PackageAnswers, UpdateStatus, check_package_update};
use hypsicare_sysmgmt::events::{BootSelector, EventQuery, journal_args};
use std::sync::Arc;

const MACHINE: &str = "amd-desktop-nvidia";
const GPU: &str = "0000:08:00.0";

fn journal_argv(boot: BootSelector) -> Vec<String> {
    let q = EventQuery { boot, kernel_only: true, limit: 20_000, ..EventQuery::default() };
    journal_args(&q, false).unwrap()
}

fn kernel_line(realtime_us: u64, cursor: &str, msg: &str) -> String {
    serde_json::json!({
        "__REALTIME_TIMESTAMP": realtime_us.to_string(),
        "__MONOTONIC_TIMESTAMP": "1000000",
        "__CURSOR": cursor,
        "_TRANSPORT": "kernel",
        "PRIORITY": "3",
        "SYSLOG_IDENTIFIER": "kernel",
        "MESSAGE": msg,
    })
    .to_string()
}

fn script_journal(r: &ScriptedCommandRunner, boot: BootSelector, lines: &[String]) {
    let argv = journal_argv(boot);
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    r.ok("journalctl", &args, &format!("{}\n", lines.join("\n")));
}

fn current_boot_lines() -> Vec<String> {
    vec![
        kernel_line(
            1_766_000_001_000_000,
            "s=a;i=1",
            "NVRM: loading NVIDIA UNIX Open Kernel Module for x86_64  615.78.08",
        ),
        kernel_line(
            1_766_000_100_000_000,
            "s=a;i=2",
            "NVRM: Xid (PCI:0000:08:00): 79, pid=1234, GPU has fallen off the bus.",
        ),
        kernel_line(
            1_766_000_200_000_000,
            "s=a;i=3",
            "NVRM: Xid (PCI:0000:08:00): 13, pid=77, Graphics Exception: ESR 0x404600=0x80000002",
        ),
        kernel_line(1_766_000_300_000_000, "s=a;i=4", "usb 1-1: new high-speed USB device number 2 using xhci_hcd"),
    ]
}

fn base_runner() -> ScriptedCommandRunner {
    let r = ScriptedCommandRunner::new();
    r.ok("modinfo", &["-F", "filename", "nvidia"], &format!("{NVIDIA_PATH}\n"));
    r
}

fn collect(root: &SysRoot, r: ScriptedCommandRunner) -> (GpuDriver, Vec<Vec<String>>) {
    let r = Arc::new(r);
    let c = InventoryCollector::new(root).with_runner(r.clone()).with_options(options_for(MACHINE));
    let s = c.snapshot_at(TS, &CancelToken::new()).expect("not cancelled");
    let gpus = s.sections.gpus.value().expect("gpus").clone();
    (gpus.into_iter().find(|g| g.pci_address == GPU).expect("the GPU").driver, r.calls())
}

fn root_for(manager: &str, tmp: &std::path::Path) -> SysRoot {
    copy_fixture(MACHINE, tmp);
    for p in ["var/lib/rpm", "usr/lib/sysimage/rpm"] {
        let _ = std::fs::remove_dir_all(tmp.join(p));
    }
    match manager {
        "dpkg" => {
            std::fs::create_dir_all(tmp.join("var/lib/dpkg")).unwrap();
            std::fs::write(tmp.join("var/lib/dpkg/status"), "").unwrap();
        }
        "pacman" => std::fs::create_dir_all(tmp.join("var/lib/pacman")).unwrap(),
        _ => std::fs::create_dir_all(tmp.join("var/lib/rpm")).unwrap(),
    }
    SysRoot::new(tmp)
}

fn text(r: &Reading<String>) -> &str {
    r.value().map_or("<unavailable>", String::as_str)
}

fn fedora_runner(update: Option<&str>) -> ScriptedCommandRunner {
    let r = base_runner();
    let nevra = "akmod-nvidia-3:615.78.08-1.fc44.x86_64";
    r.ok(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{NVIDIA_PATH}")],
        &format!("{nevra}\n"),
    );
    r.ok("rpm", &["-q", "--queryformat", "%{NAME}\\n", "--", nevra], "akmod-nvidia\n");
    r.ok("rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", "akmod-nvidia"], "615.78.08-1.fc44\n");
    let dnf = ["--quiet", "--cacheonly", "check-update"];
    match update {
        Some(v) => r.exit("dnf", &dnf, 100, &format!("\nakmod-nvidia.x86_64   {v}   rpmfusion-nonfree-updates\n"), ""),
        None => r.exit("dnf", &dnf, 0, "", ""),
    };
    r
}

/// A driver message is kept whole in the snapshot (a cut at collection left a prefix of an address or a name that
/// straddled it, which no redactor could recognise); it is cut for display only after redaction.
#[test]
fn a_driver_event_message_is_kept_whole_so_that_every_identifier_in_it_is_redactable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = fedora_runner(None);
    let mut lines = current_boot_lines();
    // an address that straddles character 240 of an NVIDIA Xid line
    let head = "NVRM: Xid (PCI:0000:08:00): 79, pid=4242, name=";
    let long = format!("{head}{} 203.0.113.77 tail", "p".repeat(240 - head.len() - 5));
    lines.push(kernel_line(1_766_000_400_000_000, "s=a;i=5", &long));
    script_journal(&r, BootSelector::Current, &lines);
    let (d, _) = collect(&root, r);
    let reset = d.last_reset.value().expect("a reset");
    assert!(reset.message.contains("203.0.113.77 tail"), "the message was cut: {}", reset.message);
}

#[test]
fn fedora_reports_installed_candidate_update_and_the_newest_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = fedora_runner(Some("3:620.10.01-1.fc44"));
    script_journal(&r, BootSelector::Current, &current_boot_lines());
    let (d, calls) = collect(&root, r);
    assert_eq!(text(&d.package_version), "615.78.08-1.fc44");
    assert_eq!(text(&d.candidate_version), "3:620.10.01-1.fc44");
    assert_eq!(d.update_available, Reading::Value(true));
    assert!(text(&d.update_note).contains("cacheonly"), "{:?}", d.update_note);
    let reset = d.last_reset.value().expect("a reset");
    assert_eq!(reset.kind, DriverEventKind::Reset);
    assert_eq!(reset.what, "NVIDIA Xid error");
    assert_eq!(reset.wall_ms, 1_766_000_200_000, "the newest Xid of this GPU wins");
    assert_eq!(reset.origin_locator, "s=a;i=3");
    assert!(!reset.previous_boot);
    let load = d.last_module_load.value().expect("a module load");
    assert_eq!((load.kind, load.wall_ms), (DriverEventKind::ModuleLoad, 1_766_000_001_000));
    // The previous boot is only read when the current one holds no reset, and nothing ever refreshes metadata.
    assert_eq!(calls.iter().filter(|c| c[0] == "journalctl").count(), 1, "{calls:?}");
    assert!(
        calls.iter().all(|c| !matches!(c.get(1).map(String::as_str), Some("makecache" | "refresh" | "update" | "-Sy")))
    );
}

/// The GPU card asks for the driver's package and events only: the same answers without starting the tools that
/// load the whole user-space driver.
#[test]
fn asking_for_the_driver_alone_gives_the_same_facts_and_starts_no_user_space_driver() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let run = |alone: bool| {
        let r = fedora_runner(Some("3:620.10.01-1.fc44"));
        script_journal(&r, BootSelector::Current, &current_boot_lines());
        let cancel = CancelToken::new();
        let pci = hypsicare_inventory::pci::collect(&root, &cancel).expect("not cancelled");
        let ask = if alone { hypsicare_inventory::gpu::collect_drivers } else { hypsicare_inventory::gpu::collect };
        let gpus = ask(&root, &r, &pci, &cancel).expect("not cancelled").into_value().expect("gpus");
        (gpus.into_iter().find(|g| g.pci_address == GPU).expect("the GPU").driver, r.calls())
    };
    let ((alone, asked), (full, asked_full)) = (run(true), run(false));
    let user_space = |calls: &[Vec<String>]| {
        calls.iter().filter(|c| c.iter().any(|a| a == "nvidia-smi" || a == "vulkaninfo")).count()
    };
    assert_eq!((user_space(&asked), user_space(&asked_full)), (0, 2), "{asked:?}\n{asked_full:?}");
    assert_eq!(alone.vulkan.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
    assert_eq!(alone.nvml_driver_version.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
    assert!(alone.package.value().is_some() && alone.last_reset.value().is_some());
    let facts = |d: &GpuDriver| {
        let mut d = d.clone();
        d.vulkan = Reading::missing(Unavailable::NotSampled);
        d.mesa_version = Reading::missing(Unavailable::NotSampled);
        d.nvml_driver_version = Reading::missing(Unavailable::NotSampled);
        d
    };
    assert_eq!(facts(&alone), facts(&full));
}

/// The GPU card and the Devices scan run their questions through one `PackageAnswers`: the package manager lists the
/// updates once for both.
#[test]
fn the_driver_lookup_and_the_devices_scan_share_one_list_of_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = fedora_runner(Some("3:620.10.01-1.fc44"));
    script_journal(&r, BootSelector::Current, &current_boot_lines());
    let file = "/lib/modules/7.0.0/extra/other.ko.zst";
    r.ok("rpm", &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", file], "kmod-other\t1-1\n");
    let r = Arc::new(r);
    let answers = PackageAnswers::new(r.clone());
    let cancel = CancelToken::new();
    let pci = hypsicare_inventory::pci::collect(&root, &cancel).expect("not cancelled");
    let gpus = hypsicare_inventory::gpu::collect_drivers(&root, &answers, &pci, &cancel).expect("not cancelled");
    let gpu = gpus.into_value().expect("gpus").into_iter().find(|g| g.pci_address == GPU).expect("the GPU");
    assert_eq!(gpu.driver.update_available, Reading::Value(true));
    let other = check_package_update(&answers, "other", file);
    assert_eq!(other.update, Reading::Value(UpdateStatus::UpToDate));
    assert_eq!(r.calls().iter().filter(|c| c[0] == "dnf").count(), 1, "{:?}", r.calls());
}

#[test]
fn fedora_up_to_date_is_false_not_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = fedora_runner(None);
    script_journal(&r, BootSelector::Current, &[]);
    script_journal(&r, BootSelector::Previous(1), &[]);
    let (d, _) = collect(&root, r);
    assert_eq!(d.update_available, Reading::Value(false));
    assert_eq!(text(&d.candidate_version), "615.78.08-1.fc44");
    assert_eq!(d.last_reset.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    assert_eq!(d.last_module_load.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
}

#[test]
fn a_reset_in_the_previous_boot_is_found_and_marked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = fedora_runner(None);
    script_journal(&r, BootSelector::Current, &current_boot_lines()[..1]);
    script_journal(
        &r,
        BootSelector::Previous(1),
        &[kernel_line(
            1_765_000_000_000_000,
            "s=p;i=9",
            "NVRM: Xid (PCI:0000:08:00): 62, pid='<unknown>', name=<unknown>, 2027b(3e3e) 00000000",
        )],
    );
    let (d, _) = collect(&root, r);
    let reset = d.last_reset.value().expect("a reset from the boot before");
    assert!(reset.previous_boot);
    assert_eq!(reset.wall_ms, 1_765_000_000_000);
}

#[test]
fn a_stale_cache_and_a_missing_journal_are_reasons_not_values() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = base_runner();
    let nevra = "akmod-nvidia-3:615.78.08-1.fc44.x86_64";
    r.ok(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{NVIDIA_PATH}")],
        &format!("{nevra}\n"),
    );
    r.ok("rpm", &["-q", "--queryformat", "%{NAME}\\n", "--", nevra], "akmod-nvidia\n");
    r.ok("rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", "akmod-nvidia"], "615.78.08-1.fc44\n");
    r.exit("dnf", &["--quiet", "--cacheonly", "check-update"], 1, "", "Cache-only enabled but no cache for 'fedora'\n");
    r.absent("journalctl");
    let (d, _) = collect(&root, r);
    assert_eq!(text(&d.package_version), "615.78.08-1.fc44", "the installed version is still known");
    assert!(d.update_available.is_unavailable(), "{:?}", d.update_available);
    assert!(d.candidate_version.is_unavailable());
    assert_eq!(d.last_reset.missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
    assert_eq!(d.last_module_load.missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
}

#[test]
fn debian_uses_dpkg_and_apt_cache_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("dpkg", tmp.path());
    let r = base_runner();
    r.ok("dpkg", &["-S", NVIDIA_PATH], &format!("nvidia-kernel-open-dkms: {NVIDIA_PATH}\n"));
    r.ok("dpkg-query", &["-W", "-f=${Version}\\n", "--", "nvidia-kernel-open-dkms"], "570.133.07-1\n");
    r.ok(
        "apt-cache",
        &["policy", "--", "nvidia-kernel-open-dkms"],
        "nvidia-kernel-open-dkms:\n  Installed: 570.133.07-1\n  Candidate: 570.144-1\n  Version table:\n",
    );
    r.exit("dpkg", &["--compare-versions", "570.144-1", "gt", "570.133.07-1"], 0, "", "");
    script_journal(&r, BootSelector::Current, &current_boot_lines());
    let (d, calls) = collect(&root, r);
    assert_eq!(text(&d.package_version), "570.133.07-1");
    assert_eq!(text(&d.candidate_version), "570.144-1");
    assert_eq!(d.update_available, Reading::Value(true));
    assert!(text(&d.update_note).contains("apt-cache policy"), "{:?}", d.update_note);
    assert!(d.last_reset.value().is_some());
    assert!(calls.iter().all(|c| c[0] != "apt" && c[0] != "apt-get"), "{calls:?}");
}

#[test]
fn arch_uses_pacman_against_the_local_sync_database() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("pacman", tmp.path());
    let r = base_runner();
    r.ok("pacman", &["-Qqo", &format!("/usr{NVIDIA_PATH}")], "nvidia-open-dkms\n");
    r.ok("pacman", &["-Q", "--", "nvidia-open-dkms"], "nvidia-open-dkms 570.133.07-1\n");
    r.exit("pacman", &["-Qu"], 0, "nvidia-open-dkms 570.144-1 -> 575.51.02-1\n", "");
    script_journal(&r, BootSelector::Current, &current_boot_lines());
    let (d, calls) = collect(&root, r);
    assert_eq!(text(&d.package_version), "570.133.07-1");
    assert_eq!(text(&d.candidate_version), "575.51.02-1");
    assert_eq!(d.update_available, Reading::Value(true));
    assert!(
        calls.iter().all(|c| !(c[0] == "pacman" && c.iter().any(|a| a.starts_with("-Sy") || a == "-Syu"))),
        "{calls:?}"
    );
}

#[test]
fn the_snapshot_diff_reports_a_driver_package_change_and_a_new_reset_but_not_cache_noise() {
    let snap = |installed: &str, candidate: Option<&str>, reset_ms: u64| -> InventorySnapshot {
        let tmp = tempfile::tempdir().unwrap();
        let root = root_for("rpm", tmp.path());
        let r = base_runner();
        let nevra = "akmod-nvidia-3:615.78.08-1.fc44.x86_64";
        r.ok(
            "rpm",
            &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{NVIDIA_PATH}")],
            &format!("{nevra}\n"),
        );
        r.ok("rpm", &["-q", "--queryformat", "%{NAME}\\n", "--", nevra], "akmod-nvidia\n");
        r.ok(
            "rpm",
            &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", "akmod-nvidia"],
            &format!("{installed}\n"),
        );
        let dnf = ["--quiet", "--cacheonly", "check-update"];
        match candidate {
            Some(c) => {
                r.exit("dnf", &dnf, 100, &format!("\nakmod-nvidia.x86_64   {c}   rpmfusion-nonfree-updates\n"), "")
            }
            None => r.exit("dnf", &dnf, 0, "", ""),
        };
        script_journal(
            &r,
            BootSelector::Current,
            &[kernel_line(
                reset_ms * 1000,
                &format!("s=a;i={reset_ms}"),
                "NVRM: Xid (PCI:0000:08:00): 79, pid=1, GPU has fallen off the bus.",
            )],
        );
        let c = InventoryCollector::new(&root).with_runner(Arc::new(r)).with_options(options_for(MACHINE));
        let mut s = c.snapshot_at(TS, &CancelToken::new()).unwrap();
        s.host.arch = "x86_64".into();
        s
    };
    let a = snap("615.78.08-1.fc44", None, 1_766_000_100_000);
    let same = snap("615.78.08-1.fc44", Some("3:620.10.01-1.fc44"), 1_766_000_100_000);
    let d = diff(&a, &same);
    assert!(
        d.iter().all(|c| !c.path.contains("candidate_version") && !c.path.contains("update_note")),
        "repository cache state alone is not a hardware or driver change: {:?}",
        d
    );
    let b = snap("620.10.01-1.fc44", None, 1_766_000_900_000);
    let d = diff(&a, &b);
    let paths: Vec<&str> = d.iter().filter(|c| c.notable).map(|c| c.path.as_str()).collect();
    assert!(paths.iter().any(|p| p.ends_with("driver.package_version")), "{paths:?}");
    assert!(paths.iter().any(|p| p.contains("driver.last_reset.wall_ms")), "a new reset is notable: {paths:?}");
}

#[test]
fn a_module_built_on_this_machine_names_the_package_that_owns_its_dkms_source() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    std::fs::create_dir_all(tmp.path().join("usr/src/nvidia-615.78.08")).unwrap();
    let r = base_runner();
    r.exit(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{NVIDIA_PATH}")],
        1,
        &format!("file /usr{NVIDIA_PATH} is not owned by any package\n"),
        "",
    );
    let nevra = "dkms-nvidia-615.78.08-1.fc44.noarch";
    r.ok(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", "/usr/src/nvidia-615.78.08"],
        &format!("{nevra}\n"),
    );
    r.ok("rpm", &["-q", "--queryformat", "%{NAME}\\n", "--", nevra], "dkms-nvidia\n");
    r.ok("rpm", &["-q", "--queryformat", "%{VERSION}-%{RELEASE}\\n", "--", "dkms-nvidia"], "615.78.08-1.fc44\n");
    r.exit("dnf", &["--quiet", "--cacheonly", "check-update"], 0, "", "");
    r.absent("journalctl");
    let (d, _) = collect(&root, r);
    assert_eq!(text(&d.package), nevra);
    assert_eq!(text(&d.package_version), "615.78.08-1.fc44");
    assert_eq!(d.update_available, Reading::Value(false));
    assert!(text(&d.update_note).contains("DKMS source"), "{:?}", d.update_note);
}

#[test]
fn an_unowned_module_without_a_dkms_source_stays_unowned_with_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let root = root_for("rpm", tmp.path());
    let r = base_runner();
    r.exit(
        "rpm",
        &["-qf", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", &format!("/usr{NVIDIA_PATH}")],
        1,
        &format!("file /usr{NVIDIA_PATH} is not owned by any package\n"),
        "",
    );
    r.absent("journalctl");
    let (d, calls) = collect(&root, r);
    assert_eq!(d.package.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    assert!(d.package_version.is_unavailable());
    assert!(calls.iter().all(|c| !(c[0] == "rpm" && c.iter().any(|a| a.starts_with("/usr/src")))), "{calls:?}");
}
