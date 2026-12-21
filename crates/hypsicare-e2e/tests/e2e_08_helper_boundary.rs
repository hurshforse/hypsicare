//! CRITERION: "The privileged helper is a closed, minimal boundary: without root it refuses every privileged
//! verb with a clean JSON error, and hostile arguments are rejected before anything is executed."
//!
//! Evidence: the real `hypsicare-helper` binary, run unprivileged, exactly as installed (its permission class
//! comes from its own file name, so it is never copied or renamed except for the explicit class-split check,
//! which uses a hard link/copy in a temp dir). A fake tool directory with `smartctl`, `nvme`, `dmidecode` and
//! `systemctl` stand-ins that write a marker file is put first on `PATH`; none may ever run. The helper only
//! looks in fixed system directories, never `PATH`, and it stops at the root check long before it plans a
//! command, which this test confirms from the error codes. Run with
//! `cargo test -p hypsicare-e2e --test e2e_08_helper_boundary -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn euid_is_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .is_some_and(|v| v.split_whitespace().nth(1) == Some("0"))
}

/// A directory of fake privileged tools that record that they ran.
fn fake_tools(dir: &Path, marker: &Path) -> std::path::PathBuf {
    let bin = dir.join("faketools");
    std::fs::create_dir_all(&bin).unwrap();
    for t in ["smartctl", "nvme", "dmidecode", "systemctl", "sh", "touch"] {
        let p = bin.join(t);
        std::fs::write(&p, format!("#!/bin/sh\necho ran-$0 >> '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Copies an executable in a short-lived child (`cp`), never with a writable descriptor in this process.
/// `std::fs::copy` keeps the destination open for writing here; a sibling test thread that forks meanwhile
/// hands that descriptor to its child until it execs, and executing the copy then fails with ETXTBSY.
fn copy_exe(from: &Path, to: &Path) {
    let st = Command::new("cp").arg("--").arg(from).arg(to).status().expect("run cp");
    assert!(st.success(), "cp {from:?} {to:?} failed");
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_helper(exe: &Path, tools: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(exe);
    c.args(args)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
        .stdin(Stdio::null());
    c.output().expect("run helper")
}

fn single_json_line(out: &Output) -> Value {
    let s = String::from_utf8(out.stdout.clone()).expect("stdout is UTF-8");
    assert_eq!(s.lines().count(), 1, "stdout must be exactly one JSON line, got {s:?}");
    serde_json::from_str(&s).unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {s:?}"))
}

#[test]
fn privileged_verbs_without_root_are_refused_with_a_clean_json_error() {
    assert!(!euid_is_root(), "the evidence suite must run unprivileged");
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("MARKER");
    let tools = fake_tools(tmp.path(), &marker);
    let exe = bin("hypsicare-helper");

    // The one verb that must work without privilege.
    let caps = run_helper(&exe, &tools, &["capabilities"]);
    assert!(caps.status.success(), "capabilities: {}", String::from_utf8_lossy(&caps.stderr));
    let caps = single_json_line(&caps);
    assert_eq!(caps["ok"], true, "{caps}");
    assert_eq!(caps["data"]["root"], false, "capabilities must say the helper is not root: {caps}");

    let verbs: [&[&str]; 4] =
        [&["smart-read", "sda"], &["smart-selftest", "sda", "short"], &["nvme-log", "nvme0n1"], &["dmi-read"]];
    let mut codes = Vec::new();
    for v in verbs {
        let out = run_helper(&exe, &tools, v);
        assert!(!out.status.success(), "{v:?} must fail without root");
        let j = single_json_line(&out);
        assert_eq!(j["ok"], false, "{v:?}: {j}");
        let code = j["error"]["code"].as_str().unwrap_or_else(|| panic!("{v:?}: no error code in {j}"));
        let message = j["error"]["message"].as_str().unwrap_or("");
        assert!(!message.is_empty(), "{v:?}: empty error message");
        // refused for lack of privilege, not for anything that happened after planning a command
        assert_eq!(out.status.code(), Some(4), "{v:?}: expected the not-root exit status, got {:?} / {j}", out.status);
        assert!(
            message.to_lowercase().contains("root") || message.to_lowercase().contains("pkexec"),
            "{v:?}: message should say why: {message}"
        );
        codes.push(code.to_string());
    }
    assert!(
        !marker.exists(),
        "a privileged tool stand-in ran: {}",
        std::fs::read_to_string(&marker).unwrap_or_default()
    );
    evidence!(
        "helper-boundary/unprivileged",
        "{} privileged verbs refused without root (exit 4, one JSON line, codes {:?}); capabilities works; no tool executed",
        verbs.len(),
        codes
    );
}

#[test]
fn hostile_argv_is_rejected_and_nothing_is_executed() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("MARKER");
    let tools = fake_tools(tmp.path(), &marker);
    let exe = bin("hypsicare-helper");
    let long = "a".repeat(300);
    let injected = format!("$(touch {})", marker.display());
    let semi = format!("sda;touch {}", marker.display());
    let nl = format!("sda\ntouch {}", marker.display());
    let backtick = format!("`touch {}`.service", marker.display());
    let very_long_unit = format!("{}.service", "u".repeat(400));
    let table: Vec<(&str, Vec<&str>)> = vec![
        ("no arguments", vec![]),
        ("unknown verb", vec!["rm", "-rf", "/"]),
        ("verb with option smuggling", vec!["--help", "smart-read", "sda"]),
        ("shell in device", vec!["smart-read", &semi]),
        ("newline in device", vec!["smart-read", &nl]),
        ("command substitution in device", vec!["smart-read", &injected]),
        ("path traversal device", vec!["smart-read", "../../etc/passwd"]),
        ("absolute device path", vec!["smart-read", "/dev/sda"]),
        ("option as device", vec!["smart-read", "-a"]),
        ("loop device", vec!["smart-read", "loop0"]),
        ("device mapper", vec!["smart-read", "dm-0"]),
        ("md device", vec!["smart-read", "md0"]),
        ("overlong device", vec!["smart-read", &long]),
        ("empty device", vec!["smart-read", ""]),
        ("nvme with bogus name", vec!["nvme-log", "nvmeX"]),
        ("selftest bad kind", vec!["smart-selftest", "sda", "destroy"]),
        ("selftest option kind", vec!["smart-selftest", "sda", "--format"]),
        ("too many args", vec!["smart-read", "sda", "extra", "more"]),
        ("dmi-read with extra", vec!["dmi-read", "-t", "memory"]),
        // The root-level `service` verb was removed (release-gate finding 9): it is an unknown verb now,
        // whatever follows it, and never reaches the root check.
        ("removed service verb", vec!["service", "restart", "sshd.service"]),
        ("removed service verb, bad action", vec!["service", "mask", "a.service"]),
        ("removed service verb, shell unit", vec!["service", "start", "a.service;reboot"]),
        ("removed service verb, substitution unit", vec!["service", "start", &backtick]),
        ("removed service verb, overlong unit", vec!["service", "start", &very_long_unit]),
        ("version smuggling", vec!["--version", "smart-read", "sda"]),
        ("capabilities with extra", vec!["capabilities", "x"]),
    ];
    // Positive controls: well-formed requests pass validation and stop only at the root check (exit 4,
    // `not_privileged`), so exit 2/3 below really means "the validator said no".
    for ok in [
        vec!["smart-read", "sda"],
        vec!["nvme-log", "nvme0n1"],
        vec!["smart-selftest", "sda", "short"],
        vec!["dmi-read"],
    ] {
        let out = run_helper(&exe, &tools, &ok);
        assert_eq!(
            out.status.code(),
            Some(4),
            "control {ok:?} should reach the root check: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(single_json_line(&out)["error"]["code"], "not_privileged", "control {ok:?}");
    }
    let mut rejected = 0;
    for (what, args) in &table {
        let out = run_helper(&exe, &tools, args);
        assert!(!out.status.success(), "{what}: {args:?} must be rejected, exit {:?}", out.status);
        // The helper parses and validates arguments BEFORE it looks at privilege, so a hostile vector must die
        // as `usage` (2) or an invalid device/unit name (3). Exit 4 (not root) would mean the argument
        // validator let it through, and is a failure here.
        let code = out.status.code().unwrap_or(-1);
        assert!(code == 2 || code == 3, "{what}: {args:?} must fail argument validation (exit 2 or 3), got {code}");
        // stdout is a single JSON line or empty (usage), never free-form text from a tool
        let s = String::from_utf8_lossy(&out.stdout);
        if !s.trim().is_empty() {
            let j: Value =
                serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("{what}: stdout is not JSON ({e}): {s:?}"));
            assert_eq!(j["ok"], false, "{what}: {j}");
            let jc = j["error"]["code"].as_str().unwrap_or("");
            assert!(
                ["usage", "invalid_device_name", "invalid_unit_name"].contains(&jc),
                "{what}: error code {jc:?} in {j}"
            );
        }
        assert!(!marker.exists(), "{what}: a stand-in tool or an injected command ran");
        rejected += 1;
    }
    assert!(!marker.exists());
    evidence!(
        "helper-boundary/hostile-argv",
        "{rejected}/{} hostile argument vectors rejected before any execution (non-zero exit, no marker file written)",
        table.len()
    );
}

#[test]
fn an_installation_restricted_to_one_class_refuses_the_other_verbs_before_even_asking_for_root() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("MARKER");
    let tools = fake_tools(tmp.path(), &marker);
    let exe = bin("hypsicare-helper");
    // A copy under a per-class name, as packaging installs it (the class is the file name, not argv[0]).
    let only_dmi = tmp.path().join("hypsicare-helper-dmi-read");
    copy_exe(&exe, &only_dmi);
    let wrong = run_helper(&only_dmi, &tools, &["smart-read", "sda"]);
    assert_eq!(
        wrong.status.code(),
        Some(9),
        "verb outside the installed class: {:?}",
        String::from_utf8_lossy(&wrong.stdout)
    );
    let j = single_json_line(&wrong);
    assert_eq!(j["ok"], false);
    let right = run_helper(&only_dmi, &tools, &["dmi-read"]);
    assert_eq!(right.status.code(), Some(4), "the permitted class still needs root");
    // an unrecognised installed name allows nothing at all
    let odd = tmp.path().join("helper-renamed");
    copy_exe(&exe, &odd);
    let nothing = run_helper(&odd, &tools, &["dmi-read"]);
    assert_eq!(nothing.status.code(), Some(9), "an unknown install name must fail closed");
    assert!(!marker.exists());
    evidence!(
        "helper-boundary/class-split",
        "per-class install names enforced (other verbs: exit 9, unknown name: exit 9, own class: needs root)"
    );
}
