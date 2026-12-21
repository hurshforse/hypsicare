//! `cargo xtask check`: the gate every change passes before release.

use crate::util::{self, root};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Result of one step of `check`.
pub(crate) struct Step {
    pub(crate) name: String,
    /// `Some(true)` passed, `Some(false)` failed, `None` skipped.
    pub(crate) ok: Option<bool>,
    pub(crate) secs: f64,
    pub(crate) log: PathBuf,
    pub(crate) note: String,
}

impl Step {
    pub(crate) fn status(&self) -> &'static str {
        match self.ok {
            Some(true) => "pass",
            Some(false) => "FAIL",
            None => "skipped",
        }
    }
}

/// Text of the systemd user unit as packaged.
pub(crate) fn unit_text() -> String {
    hypsicare_recorder::spawn::systemd_user_unit(Path::new("/usr/bin/hypsicared"))
}

fn unit_path() -> PathBuf {
    root().join("packaging/hypsicared.service")
}

pub(crate) fn unit_command(args: &[String]) -> Result<()> {
    if args.iter().any(|a| a == "--check") {
        match unit_drift() {
            None => println!("packaging/hypsicared.service matches the recorder's unit text"),
            Some(why) => bail!("{why}"),
        }
    } else {
        fs::write(unit_path(), unit_text())?;
        println!("wrote {}", unit_path().display());
    }
    Ok(())
}

fn unit_drift() -> Option<String> {
    match fs::read_to_string(unit_path()) {
        Ok(t) if t == unit_text() => None,
        Ok(_) => Some("packaging/hypsicared.service differs from hypsicare_recorder::spawn::systemd_user_unit: run `cargo run -p xtask -- unit`".into()),
        Err(e) => Some(format!("cannot read packaging/hypsicared.service: {e}")),
    }
}

pub(crate) fn deny() -> Result<()> {
    let status = util::cargo()
        .current_dir(root())
        .args(["deny", "--offline", "check", "licenses", "bans"])
        .status()
        .context("failed to run `cargo deny` (cargo install cargo-deny)")?;
    if !status.success() {
        bail!("cargo deny check licenses bans failed ({status})");
    }
    Ok(())
}

fn step(logdir: &Path, name: &str, cmd: &mut Command, timeout: Option<Duration>) -> Result<Step> {
    let log = logdir.join(format!("{name}.log"));
    let _ = fs::remove_file(&log);
    println!("check: {name} ...");
    cmd.current_dir(root()).env("CARGO_INCREMENTAL", "0");
    util::no_gui(cmd);
    let o = util::run_logged(cmd, &log, timeout)?;
    let ok = o.ok();
    if !ok {
        println!("check: {name} FAILED (log {}):\n{}", log.display(), util::tail(&log, 15));
    }
    Ok(Step {
        name: name.into(),
        ok: Some(ok),
        secs: o.secs,
        log,
        note: if o.timed_out { "timed out".into() } else { String::new() },
    })
}

/// Runs every check, writing logs under `logdir`. Never stops at the first failure.
pub(crate) fn run_checks(logdir: &Path) -> Result<Vec<Step>> {
    fs::create_dir_all(logdir)?;
    util::require_free_space(&util::cargo_target_dir(), 8)?;
    let mut steps = Vec::new();
    steps.push(step(logdir, "fmt", util::cargo().args(["fmt", "--all", "--check"]), None)?);
    steps.push(step(
        logdir,
        "clippy",
        util::cargo().args(["clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"]),
        None,
    )?);
    let home = tempfile::tempdir_in(util::repo_target()).context("HYPSICARE_HOME tempdir")?;
    let mut test = util::cargo();
    test.args(["test", "--workspace", "--locked", "--no-fail-fast"])
        .env("HYPSICARE_HOME", home.path())
        .env("RUST_TEST_THREADS", "2")
        .env("LP_NUM_THREADS", "2")
        .env("RUST_BACKTRACE", "1");
    steps.push(step(logdir, "test", &mut test, Some(Duration::from_secs(3600)))?);
    drop(home);
    if util::cargo().args(["deny", "--version"]).output().is_ok_and(|o| o.status.success()) {
        let mut deny =
            step(logdir, "deny", util::cargo().args(["deny", "--offline", "check", "licenses", "bans"]), None)?;
        // cargo-deny needs every crate of the lock file (all platforms) in the local registry cache. When the
        // cache lacks one, nothing was checked: that is reported as skipped with the reason, never as a pass.
        let log = fs::read_to_string(&deny.log).unwrap_or_default();
        if deny.ok == Some(false) && log.contains("failed to download") && log.contains("--offline was specified") {
            deny.ok = None;
            deny.note = "not run: a crate of Cargo.lock for another platform is missing from the offline registry cache (fetch it once with network access, then re-run)".into();
        }
        steps.push(deny);
    } else {
        steps.push(Step {
            name: "deny".into(),
            ok: None,
            secs: 0.0,
            log: logdir.join("deny.log"),
            note: "cargo-deny is not installed".into(),
        });
    }
    steps.push(packaging_files(logdir));
    steps.push(step(
        logdir,
        "release-build",
        util::cargo().args([
            "build",
            "--release",
            "--locked",
            "-p",
            "hypsicare-app",
            "-p",
            "hypsicare-recorder",
            "-p",
            "hypsicare-mcp",
            "-p",
            "hypsicare-helper",
        ]),
        None,
    )?);
    let rel = util::cargo_target_dir().join("release");
    let missing: Vec<&str> = crate::dist::BINARIES.into_iter().filter(|b| !rel.join(b).is_file()).collect();
    if let Some(last) = steps.last_mut()
        && !missing.is_empty()
    {
        last.ok = Some(false);
        last.note = format!("missing binaries: {missing:?}");
    }
    Ok(steps)
}

/// Static validation of the packaging files: unit drift, desktop file, metainfo, spec/PKGBUILD syntax.
fn packaging_files(logdir: &Path) -> Step {
    let log = logdir.join("packaging.log");
    let mut report = String::new();
    let mut ok = true;
    let mut add = |name: &str, res: Result<String, String>| match res {
        Ok(m) => report.push_str(&format!("ok   {name}: {m}\n")),
        Err(m) => {
            ok = false;
            report.push_str(&format!("FAIL {name}: {m}\n"));
        }
    };
    add("systemd unit", unit_drift().map_or(Ok("matches the recorder's unit text".to_string()), Err));
    let p = root().join("packaging");
    let run_tool = |tool: &str, args: &[&str], file: &Path| -> Result<String, String> {
        if !util::have(tool) {
            return Ok(format!("{tool} not installed, not checked"));
        }
        let o = Command::new(tool).args(args).arg(file).output().map_err(|e| e.to_string())?;
        if o.status.success() {
            Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
        } else {
            Err(format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
        }
    };
    add("desktop file", run_tool("desktop-file-validate", &[], &p.join("org.hypsicare.Hypsicare.desktop")));
    add(
        "metainfo",
        run_tool("appstreamcli", &["validate", "--no-net"], &p.join("org.hypsicare.Hypsicare.metainfo.xml")),
    );
    let v = util::workspace_version().unwrap_or_default();
    let mi = fs::read_to_string(p.join("org.hypsicare.Hypsicare.metainfo.xml")).unwrap_or_default();
    add(
        "metainfo release",
        if mi.contains(&format!("<release version=\"{v}\"")) {
            Ok(format!("lists {v}"))
        } else {
            Err(format!("metainfo has no release {v}"))
        },
    );
    add("install-files.sh syntax", run_tool("sh", &["-n"], &p.join("install-files.sh")));
    add("build-release.sh syntax", run_tool("sh", &["-n"], &p.join("build-release.sh")));
    let _ = fs::write(&log, &report);
    print!("{report}");
    Step { name: "packaging-files".into(), ok: Some(ok), secs: 0.0, log, note: String::new() }
}

pub(crate) fn run_command() -> Result<()> {
    let logdir = util::repo_target().join("evidence/logs");
    let steps = run_checks(&logdir)?;
    println!("\ncheck summary:");
    let mut failed = 0;
    for s in &steps {
        println!("  {:<16} {:<8} {}  {}", s.name, s.status(), util::fmt_secs(s.secs), s.note);
        if s.ok == Some(false) {
            failed += 1;
        }
    }
    if failed > 0 {
        bail!("{failed} check step(s) failed");
    }
    Ok(())
}
