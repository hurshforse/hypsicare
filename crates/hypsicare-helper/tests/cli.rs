//! The real binary, run unprivileged: privileged verbs must fail safely with a JSON error; `--version` and `capabilities` work.
#![allow(clippy::unwrap_used)]

use std::process::{Command, Stdio};

fn helper() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hypsicare-helper"));
    c.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").stdin(Stdio::null());
    c
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

fn run(args: &[&str]) -> (i32, serde_json::Value, String) {
    let out = helper().args(args).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "exactly one JSON document: {stdout:?}");
    (out.status.code().unwrap(), serde_json::from_str(&stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn version_works() {
    let (code, j, _) = run(&["--version"]);
    assert_eq!(code, 0);
    assert_eq!(j["ok"], true);
    assert_eq!(j["verb"], "--version");
    assert_eq!(j["data"]["name"], "hypsicare-helper");
    assert_eq!(j["data"]["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn capabilities_works_unprivileged() {
    let (code, j, _) = run(&["capabilities"]);
    assert_eq!(code, 0);
    assert_eq!(j["ok"], true);
    assert_eq!(j["data"]["root"], is_root());
    for v in ["smart-read", "smart-selftest", "nvme-log", "dmi-read"] {
        assert!(j["data"]["verbs"][v]["usable"].is_boolean(), "{v}");
    }
    assert_eq!(j["data"]["installation"], "all");
}

#[test]
fn privileged_verbs_fail_safely_without_root() {
    if is_root() {
        return;
    }
    for args in [&["smart-read", "sda"][..], &["smart-selftest", "sda", "short"], &["nvme-log", "nvme0"], &["dmi-read"]]
    {
        let (code, j, err) = run(args);
        assert_eq!(code, 4, "{args:?}");
        assert_eq!(j["ok"], false);
        assert_eq!(j["error"]["code"], "not_privileged");
        assert!(j["error"]["message"].as_str().unwrap().contains("must be run as root via pkexec"));
        assert!(j["tool"].is_null() && j["exit_status"].is_null());
        assert!(err.contains("must be run as root via pkexec"));
    }
}

#[test]
fn usage_errors_have_distinct_exit_codes() {
    let (code, j, _) = run(&[]);
    assert_eq!((code, j["error"]["code"].as_str()), (2, Some("usage")));
    for args in [&["--help"][..], &["rm", "-rf", "/"], &["smart-read"], &["smart-read", "sda", "extra"]] {
        assert_eq!(run(args).0, 2, "{args:?}");
    }
    let (code, j, _) = run(&["smart-read", "../../etc/passwd"]);
    assert_eq!((code, j["error"]["code"].as_str()), (3, Some("invalid_device_name")));
    // The removed `service` verb is an unknown verb now, not a validated request.
    for args in [&["service", "restart", "sshd.service"][..], &["service", "stop", "--now"], &["service"]] {
        let (code, j, _) = run(args);
        assert_eq!((code, j["error"]["code"].as_str()), (2, Some("usage")), "{args:?}");
    }
}

#[test]
fn hostile_input_never_panics_or_leaks_into_output() {
    let long = "x".repeat(10_000);
    for arg in ["sda\nreboot", "sda; id", "$(id)", "\u{202e}sda", &long, "", "nvme0n1p1", "../sda"] {
        let out = helper().args(["smart-read", arg]).output().unwrap();
        let code = out.status.code().unwrap();
        assert!(matches!(code, 2..=5), "{arg:?} -> {code}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(!stdout.contains("reboot") && !stdout.contains("$(id)"), "{stdout}");
        assert!(serde_json::from_str::<serde_json::Value>(&stdout).is_ok());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"));
    }
}

#[test]
fn stdin_is_never_read() {
    // A child that waits on stdin would hang; give it a pipe that never closes.
    let mut child = helper().arg("capabilities").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let _keep_stdin_open = child.stdin.take();
    let out = child.wait_with_output();
    assert!(out.unwrap().status.success());
}
