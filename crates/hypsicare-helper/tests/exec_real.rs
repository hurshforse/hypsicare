//! The real executor against harmless system tools: environment clearing, stdin, timeout, output cap, group kill, umask.
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hypsicare_helper::error::HelperError;
use hypsicare_helper::exec::{Executor, ProcessExecutor};
use hypsicare_helper::plan::{CommandPlan, FIXED_ENV, OutputKind, Tool};

/// Finds a coreutils-style tool. A missing one is a test-environment failure, never a silent pass.
fn tool(name: &str) -> PathBuf {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .map(|d| PathBuf::from(d).join(name))
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("test environment lacks `{name}`; these tests need coreutils and bash"))
}

fn plan(program: &str, argv: &[&str], timeout_ms: u64, max_output: usize) -> CommandPlan {
    CommandPlan {
        tool: Tool::Dmidecode,
        program: tool(program),
        argv: argv.iter().map(|s| (*s).to_string()).collect(),
        env: FIXED_ENV.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect(),
        timeout: Duration::from_millis(timeout_ms),
        max_output,
        output: OutputKind::Text,
    }
}

/// Is a process whose command line contains `needle` alive (and not a zombie)?
fn process_alive(needle: &str) -> bool {
    std::fs::read_dir("/proc").unwrap().filter_map(Result::ok).any(|e| {
        let p = e.path();
        let Ok(cmd) = std::fs::read(p.join("cmdline")) else { return false };
        if !String::from_utf8_lossy(&cmd).contains(needle) {
            return false;
        }
        std::fs::read_to_string(p.join("stat")).is_ok_and(|s| !s.contains(") Z "))
    })
}

#[test]
fn child_sees_exactly_the_fixed_environment() {
    // Our own environment (HOME, CARGO_*, ...) is inherited by this test process and none of it may reach the child.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some(), "test is only meaningful with an inherited environment");
    let out = ProcessExecutor.run(&plan("env", &[], 5000, 64 * 1024)).unwrap();
    assert_eq!(out.exit_status, Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["LC_ALL=C", "PATH=/usr/sbin:/usr/bin:/sbin:/bin"]);
}

#[test]
fn stdin_is_empty_and_cwd_is_root() {
    let out = ProcessExecutor.run(&plan("cat", &[], 5000, 1024)).unwrap();
    assert!(out.stdout.is_empty(), "cat must see EOF immediately");
    assert_eq!(ProcessExecutor.run(&plan("pwd", &[], 5000, 1024)).unwrap().stdout, b"/\n");
}

#[test]
fn argv_is_not_interpreted() {
    let out = ProcessExecutor.run(&plan("echo", &["$(id)", ";", "`id`", "a b", "*"], 5000, 1024)).unwrap();
    assert_eq!(out.stdout, b"$(id) ; `id` a b *\n");
}

#[test]
fn timeout_kills_the_child() {
    let t = Instant::now();
    assert_eq!(ProcessExecutor.run(&plan("sleep", &["5"], 300, 1024)).unwrap_err(), HelperError::Timeout);
    assert!(t.elapsed() < Duration::from_secs(3));
}

#[test]
fn output_cap_kills_the_child() {
    let t = Instant::now();
    assert_eq!(ProcessExecutor.run(&plan("yes", &[], 5000, 4096)).unwrap_err(), HelperError::OutputTooLarge);
    assert!(t.elapsed() < Duration::from_secs(3));
}

#[test]
fn spawn_failure_and_exit_codes_are_reported() {
    let mut p = plan("env", &[], 1000, 1024);
    p.program = PathBuf::from("/nonexistent/tool");
    assert!(matches!(ProcessExecutor.run(&p).unwrap_err(), HelperError::Spawn(_)));
    assert_eq!(ProcessExecutor.run(&plan("false", &[], 1000, 1024)).unwrap().exit_status, Some(1));
}

#[test]
fn a_finished_tool_leaves_nothing_running_in_its_group() {
    // The tool exits 0 at once but leaves a background grandchild holding its stdout/stderr pipes.
    let t = Instant::now();
    let out = ProcessExecutor
        .run(&plan("bash", &["-c", "sleep 31.417 & echo hi"], 10_000, 1024))
        .expect("a finished tool is a success, not a timeout");
    assert!(t.elapsed() < Duration::from_secs(1), "took {:?}", t.elapsed());
    assert_eq!((out.exit_status, out.stdout.as_slice()), (Some(0), &b"hi\n"[..]));
    assert!(!process_alive("31.417"), "the grandchild must have been killed with the group");
}

#[test]
fn a_process_that_escaped_the_group_is_an_internal_error_not_a_timeout() {
    // The shell waits until the escaped process has really left the group (it touches a marker after `setsid`
    // ran) before it exits; otherwise, on a loaded machine, the group kill can catch it before it escaped.
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("escaped");
    let script = format!(
        "setsid bash -c 'touch {m}; exec sleep 4.2' & while [ ! -e {m} ]; do sleep 0.01; done; echo hi",
        m = marker.display()
    );
    let t = Instant::now();
    let err = ProcessExecutor
        .run(&plan("bash", &["-c", &script], 10_000, 1024))
        .expect_err("the escaped sleep keeps the pipes open");
    assert!(matches!(&err, HelperError::Internal(m) if m.contains("pipe open")), "{err:?}");
    assert_ne!(err, HelperError::Timeout);
    assert!(t.elapsed() < Duration::from_millis(3500), "one shared 2 s deadline, took {:?}", t.elapsed());
}

#[test]
fn children_inherit_the_conventional_root_umask_from_hardening() {
    use hypsicare_helper::harden::{CHILD_UMASK, harden_process};
    // Start from the restrictive umask the helper used to leave behind, then apply the real hardening.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let _ = harden_process();
    assert_eq!(CHILD_UMASK, 0o022);
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("wants.d");
    let out = ProcessExecutor.run(&plan("mkdir", &[sub.to_str().unwrap()], 5000, 1024)).unwrap();
    assert_eq!(out.exit_status, Some(0));
    assert_eq!(std::fs::metadata(&sub).unwrap().permissions().mode() & 0o777, 0o755);
}
