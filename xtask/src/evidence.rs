//! `cargo xtask evidence`, `shots`, `sample-report`: collect machine- and human-readable release evidence.

use crate::check::{self, Step};
use crate::util::{self, repo_target, root};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Default, Clone, Copy)]
struct Counts {
    passed: u64,
    failed: u64,
    ignored: u64,
}

fn evidence_dir() -> PathBuf {
    repo_target().join("evidence")
}

/// Maps a test-binary name (`view_board`, `hypsicare_core`, ...) to the workspace package that owns it.
fn target_owners() -> Result<BTreeMap<String, String>> {
    let json = util::capture(util::cargo().current_dir(root()).args([
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--offline",
    ]))?;
    let v: Value = serde_json::from_str(&json)?;
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for p in v["packages"].as_array().into_iter().flatten() {
        let pname = p["name"].as_str().unwrap_or_default();
        for t in p["targets"].as_array().into_iter().flatten() {
            let key = t["name"].as_str().unwrap_or_default().replace('-', "_");
            owners
                .entry(key)
                .and_modify(|o| {
                    if !o.split('+').any(|x| x == pname) {
                        o.push('+');
                        o.push_str(pname);
                    }
                })
                .or_insert_with(|| pname.to_string());
        }
    }
    Ok(owners)
}

/// Per-package test counts from the log of `cargo test --workspace`.
fn parse_tests(log: &Path, owners: &BTreeMap<String, String>) -> BTreeMap<String, Counts> {
    let text = fs::read(log).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let mut per: BTreeMap<String, Counts> = BTreeMap::new();
    let mut current = String::from("unattributed");
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Running ") {
            let path = rest.rsplit_once('(').map_or("", |(_, p)| p.trim_end_matches(')'));
            let file = path.rsplit('/').next().unwrap_or("");
            let stem = file.rsplit_once('-').map_or(file, |(a, _)| a);
            current = owners.get(stem).cloned().unwrap_or_else(|| format!("unattributed ({stem})"));
        } else if let Some(name) = l.strip_prefix("Doc-tests ") {
            current =
                owners.get(&name.replace('-', "_")).cloned().unwrap_or_else(|| format!("unattributed (doc {name})"));
        } else if let Some(r) = l.strip_prefix("test result: ") {
            let num = |label: &str| -> u64 {
                r.split(';')
                    .find_map(|part| {
                        let p = part.trim().trim_start_matches("ok. ").trim_start_matches("FAILED. ");
                        p.strip_suffix(label).and_then(|n| n.trim().parse().ok())
                    })
                    .unwrap_or(0)
            };
            let c = per.entry(current.clone()).or_default();
            c.passed += num("passed");
            c.failed += num("failed");
            c.ignored += num("ignored");
        }
    }
    per
}

fn os_pretty_name() -> String {
    let text = fs::read_to_string("/etc/os-release").unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map_or_else(|| "unknown".into(), |v| v.trim_matches('"').to_string())
}

fn cpu_model() -> String {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("model name").and_then(|r| r.split_once(':')).map(|(_, v)| v.trim().to_string()))
        .unwrap_or_else(|| "unknown".into())
}

fn mem_total_kib() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|r| r.trim().trim_end_matches("kB").trim().parse().ok())
}

fn versions() -> Value {
    let one = |c: &mut Command| util::try_capture(c).map_or(Value::Null, Value::String);
    json!({
        "rustc": one(Command::new("rustc").arg("-V")),
        "cargo": one(Command::new("cargo").arg("-V")),
        "kernel": one(Command::new("uname").arg("-r")),
        "distro": os_pretty_name(),
        "cpu": cpu_model(),
        "mem_total_kib": mem_total_kib(),
        "podman": one(Command::new("podman").arg("--version")),
        "cargo_deny": one(Command::new("cargo").args(["deny", "--version"])),
    })
}

/// Lists the Vulkan adapters through `hypsicare-gpu` (compiled into a separate xtask build).
fn adapters() -> Value {
    let mut cmd = util::cargo();
    cmd.current_dir(root()).args(["run", "-q", "-p", "xtask", "--features", "gpu", "--", "gpu-adapters"]);
    util::no_gui(&mut cmd);
    match util::capture(&mut cmd).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        Some(v) => v,
        None => {
            json!({"unavailable": "adapter enumeration through hypsicare-gpu failed (see cargo output); this is not an empty adapter list"})
        }
    }
}

pub(crate) fn gpu_adapters() -> Result<()> {
    #[cfg(feature = "gpu")]
    {
        let list = hypsicare_gpu::device::enumerate_adapters();
        println!("{}", serde_json::to_string_pretty(&list)?);
        Ok(())
    }
    #[cfg(not(feature = "gpu"))]
    {
        bail!("built without the `gpu` feature: run `cargo run -p xtask --features gpu -- gpu-adapters`")
    }
}

/// The view slugs, taken from the application's own error message so they cannot drift.
fn view_slugs(hypsicare: &Path) -> Result<Vec<String>> {
    let o = Command::new(hypsicare)
        .args(["--view", "no-such-view"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .context("run hypsicare")?;
    let err = String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout);
    let list = err.split("the views are:").nth(1).context("hypsicare did not list its views")?;
    Ok(list.lines().next().unwrap_or("").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}

fn png_size(path: &Path) -> Option<(u32, u32)> {
    let b = fs::read(path).ok()?;
    if b.len() < 24 || &b[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    Some((u32::from_be_bytes(b[16..20].try_into().ok()?), u32::from_be_bytes(b[20..24].try_into().ok()?)))
}

fn app_binary() -> Result<PathBuf> {
    let p = util::cargo_target_dir().join("release/hypsicare");
    if !p.is_file() {
        util::run(util::cargo().current_dir(root()).args([
            "build",
            "--release",
            "--locked",
            "-p",
            "hypsicare-app",
            "--bin",
            "hypsicare",
        ]))?;
    }
    Ok(p)
}

/// Renders every view with the demo data into `out`. Returns one JSON record per image.
fn shots(out: &Path, all_themes: bool) -> Result<Vec<Value>> {
    let bin = app_binary()?;
    fs::create_dir_all(out)?;
    let home = tempfile::tempdir_in(util::repo_target())?;
    let logdir = evidence_dir().join("logs");
    let mut recs = Vec::new();
    let themes: &[&str] = if all_themes { &["dark", "light", "black"] } else { &["dark"] };
    for view in view_slugs(&bin)? {
        for theme in themes {
            let png = out.join(format!("{view}-{theme}.png"));
            let _ = fs::remove_file(&png);
            let log = logdir.join(format!("shot-{view}-{theme}.log"));
            let _ = fs::remove_file(&log);
            let mut cmd = Command::new(&bin);
            cmd.args(["--demo", "--theme", theme, "--home"])
                .arg(home.path())
                .arg("--screenshot")
                .arg(&view)
                .arg(&png)
                .arg("1280x720")
                .env("LP_NUM_THREADS", "2");
            util::no_gui(&mut cmd);
            let o = util::run_logged(&mut cmd, &log, Some(Duration::from_secs(180)))?;
            let size = png_size(&png);
            let ok = o.ok() && size == Some((1280, 720));
            println!("shots: {view:<14} {theme:<5} {}", if ok { "ok" } else { "FAILED" });
            recs.push(json!({
                "view": view, "theme": theme, "ok": ok, "secs": o.secs,
                "png": png.to_string_lossy(), "size": size.map(|(w, h)| format!("{w}x{h}")),
                "sha256": if ok { util::sha256_file(&png).ok() } else { None },
                "log": log.to_string_lossy(), "exit": o.code,
                "error": if ok { Value::Null } else { Value::String(util::tail(&log, 3)) },
            }));
        }
    }
    Ok(recs)
}

pub(crate) fn shots_command(args: &[String]) -> Result<()> {
    let recs = shots(&evidence_dir().join("shots"), args.iter().any(|a| a == "--all-themes"))?;
    let bad = recs.iter().filter(|r| r["ok"] != json!(true)).count();
    if bad > 0 {
        bail!("{bad} screenshot(s) failed (a missing software Vulkan adapter is the usual reason; see the logs)");
    }
    println!("shots: {} images in {}", recs.len(), evidence_dir().join("shots").display());
    Ok(())
}

pub(crate) fn sample_report() -> Result<()> {
    let base = root().join("docs/samples");
    fs::create_dir_all(&base)?;
    for (sub, extra) in [("report-export", None), ("report-directory", Some("--directory"))] {
        let dest = base.join(sub);
        util::fresh_dir(&dest)?;
        let mut cmd = util::cargo();
        cmd.current_dir(root())
            .args(["run", "-q", "--locked", "-p", "hypsicare-report", "--example", "sample_report", "--"])
            .arg(&dest);
        if let Some(e) = extra {
            cmd.arg(e);
        }
        util::no_gui(&mut cmd);
        util::run(&mut cmd).with_context(|| format!("sample_report into {}", dest.display()))?;
        println!("sample-report: {}", dest.display());
    }
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    let dir = evidence_dir();
    let logdir = dir.join("logs");
    fs::create_dir_all(&logdir)?;
    let steps = check::run_checks(&logdir)?;

    // EVIDENCE: lines come from tests that print them; they need --nocapture, so the e2e crate runs again.
    let e2e_log = logdir.join("e2e-evidence.log");
    let _ = fs::remove_file(&e2e_log);
    let home = tempfile::tempdir_in(util::repo_target())?;
    let mut e2e = util::cargo();
    e2e.current_dir(root())
        .args(["test", "--locked", "-p", "hypsicare-e2e", "--", "--nocapture", "--test-threads=2"])
        .env("HYPSICARE_HOME", home.path());
    util::no_gui(&mut e2e);
    let e2e_out = util::run_logged(&mut e2e, &e2e_log, Some(Duration::from_secs(1800)))?;
    let evidence_lines: Vec<String> = fs::read_to_string(&e2e_log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("EVIDENCE:"))
        .map(|l| l.trim().to_string())
        .collect();

    let owners = target_owners()?;
    let per = parse_tests(&logdir.join("test.log"), &owners);
    let total = per.values().fold(Counts::default(), |a, c| Counts {
        passed: a.passed + c.passed,
        failed: a.failed + c.failed,
        ignored: a.ignored + c.ignored,
    });

    let shots = match shots(&dir.join("shots"), false) {
        Ok(s) => s,
        Err(e) => vec![json!({"ok": false, "error": format!("{e:#}")})],
    };
    let adapters = adapters();
    let install =
        fs::read_to_string(dir.join("install/results.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let commit = util::try_capture(Command::new("git").current_dir(root()).args(["rev-parse", "HEAD"]));
    let dirty = util::try_capture(Command::new("git").current_dir(root()).args(["status", "--porcelain"]))
        .map(|s| s.lines().count());

    let steps_json: Vec<Value> = steps.iter().map(step_json).collect();
    let per_json: BTreeMap<&String, Value> =
        per.iter().map(|(k, c)| (k, json!({"passed": c.passed, "failed": c.failed, "ignored": c.ignored}))).collect();
    let doc = json!({
        "generated": util::now_rfc3339(),
        "git": {"commit": commit, "uncommitted_paths": dirty},
        "version": util::workspace_version().ok(),
        "versions": versions(),
        "gpu_adapters": adapters,
        "steps": steps_json,
        "tests": {"per_package": per_json, "total": {"passed": total.passed, "failed": total.failed, "ignored": total.ignored}},
        "e2e_evidence": {"ok": e2e_out.ok(), "lines": evidence_lines, "log": e2e_log.to_string_lossy()},
        "screenshots": shots,
        "install": install,
    });
    fs::write(dir.join("evidence.json"), serde_json::to_string_pretty(&doc)? + "\n")?;
    fs::write(dir.join("SUMMARY.md"), summary(&doc, &steps, &per))?;
    println!("evidence: wrote {} and SUMMARY.md", dir.join("evidence.json").display());
    let failed = steps.iter().filter(|s| s.ok == Some(false)).count();
    if failed > 0 {
        bail!("{failed} check step(s) failed; the evidence files record them");
    }
    Ok(())
}

fn step_json(s: &Step) -> Value {
    json!({"name": s.name, "status": s.status(), "secs": s.secs, "log": s.log.to_string_lossy(), "note": s.note})
}

fn summary(doc: &Value, steps: &[Step], per: &BTreeMap<String, Counts>) -> String {
    let mut s = String::new();
    let g = |p: &str| doc.pointer(p).and_then(Value::as_str).unwrap_or("unknown").to_string();
    let _ = writeln!(s, "# Hypsicare release evidence\n");
    let _ = writeln!(
        s,
        "Generated {} from commit `{}` ({} uncommitted path(s)).\n",
        g("/generated"),
        g("/git/commit"),
        doc.pointer("/git/uncommitted_paths").map_or("?".into(), Value::to_string)
    );
    let _ = writeln!(s, "## Environment\n");
    for (label, p) in [
        ("rustc", "/versions/rustc"),
        ("cargo", "/versions/cargo"),
        ("kernel", "/versions/kernel"),
        ("distro", "/versions/distro"),
        ("cpu", "/versions/cpu"),
        ("podman", "/versions/podman"),
    ] {
        let _ = writeln!(s, "- {label}: {}", g(p));
    }
    let _ = writeln!(s, "\n### GPU adapters (Vulkan, through hypsicare-gpu)\n");
    match doc["gpu_adapters"].as_array() {
        Some(list) if !list.is_empty() => {
            for a in list {
                let _ = writeln!(
                    s,
                    "- {} ({}, {}, driver {} {})",
                    a["name"].as_str().unwrap_or("?"),
                    a["device_type"].as_str().unwrap_or("?"),
                    a["backend"].as_str().unwrap_or("?"),
                    a["driver"].as_str().unwrap_or("?"),
                    a["driver_info"].as_str().unwrap_or("")
                );
            }
        }
        Some(_) => {
            let _ = writeln!(s, "- none reported by the Vulkan loader");
        }
        None => {
            let _ = writeln!(s, "- {}", g("/gpu_adapters/unavailable"));
        }
    }
    let _ = writeln!(s, "\n## Checks\n\n| step | result | time | note |\n|---|---|---|---|");
    for st in steps {
        let _ = writeln!(s, "| {} | {} | {} | {} |", st.name, st.status(), util::fmt_secs(st.secs), st.note);
    }
    let _ = writeln!(s, "\n## Tests per package\n\n| package | passed | failed | ignored |\n|---|---|---|---|");
    for (k, c) in per {
        let _ = writeln!(s, "| {k} | {} | {} | {} |", c.passed, c.failed, c.ignored);
    }
    let _ = writeln!(
        s,
        "| **total** | {} | {} | {} |",
        doc["tests"]["total"]["passed"], doc["tests"]["total"]["failed"], doc["tests"]["total"]["ignored"]
    );
    let _ = writeln!(s, "\n## EVIDENCE lines from hypsicare-e2e\n");
    match doc["e2e_evidence"]["lines"].as_array() {
        Some(l) if !l.is_empty() => {
            for x in l {
                let _ = writeln!(s, "- `{}`", x.as_str().unwrap_or(""));
            }
        }
        _ => {
            let _ = writeln!(s, "None: the e2e crate printed no `EVIDENCE:` line in this run.");
        }
    }
    let shots = doc["screenshots"].as_array().cloned().unwrap_or_default();
    let ok = shots.iter().filter(|r| r["ok"] == json!(true)).count();
    let _ = writeln!(
        s,
        "\n## Screenshots\n\n{ok} of {} rendered (`hypsicare --demo --screenshot <view>`, software Vulkan, 1280x720) into target/evidence/shots.",
        shots.len()
    );
    for r in shots.iter().filter(|r| r["ok"] != json!(true)) {
        let _ = writeln!(
            s,
            "- {} {}: {}",
            r["view"].as_str().unwrap_or("?"),
            r["theme"].as_str().unwrap_or(""),
            r["error"].as_str().unwrap_or("failed")
        );
    }
    let _ = writeln!(s, "\n## Package install verification\n");
    if doc["install"].is_null() {
        let _ = writeln!(s, "No install results yet: run `cargo run -p xtask -- verify-install`.");
    } else {
        let _ = writeln!(s, "See target/evidence/install/results.md (embedded in evidence.json).");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_counts_are_attributed_to_the_owning_package() {
        let dir = tempfile::tempdir_in(crate::util::repo_target()).expect("tempdir");
        let log = dir.path().join("test.log");
        fs::write(
            &log,
            "     Running unittests src/lib.rs (target/debug/deps/hypsicare_core-0123456789abcdef)\n\
             running 3 tests\n\
             test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
             \x20    Running tests/view_board.rs (/x/target/debug/deps/view_board-fedcba9876543210)\n\
             test result: FAILED. 4 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.0s\n\
             \x20  Doc-tests hypsicare_core\n\
             test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n\
             \x20    Running tests/mystery.rs (/x/target/debug/deps/mystery-0000000000000000)\n\
             test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n",
        )
        .expect("write");
        let owners: BTreeMap<String, String> = [
            ("hypsicare_core".to_string(), "hypsicare-core".to_string()),
            ("view_board".to_string(), "hypsicare-app".to_string()),
        ]
        .into();
        let per = parse_tests(&log, &owners);
        let core = per["hypsicare-core"];
        assert_eq!((core.passed, core.failed, core.ignored), (4, 0, 1));
        let app = per["hypsicare-app"];
        assert_eq!((app.passed, app.failed), (4, 2));
        assert_eq!(per["unattributed (mystery)"].passed, 5, "unknown test binaries are reported, not dropped");
    }

    #[test]
    fn png_size_reads_the_header_and_rejects_garbage() {
        let dir = tempfile::tempdir_in(crate::util::repo_target()).expect("tempdir");
        let p = dir.path().join("a.png");
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend_from_slice(&1280u32.to_be_bytes());
        b.extend_from_slice(&720u32.to_be_bytes());
        fs::write(&p, &b).expect("write");
        assert_eq!(png_size(&p), Some((1280, 720)));
        fs::write(&p, b"not a png at all, just text").expect("write");
        assert_eq!(png_size(&p), None);
        assert_eq!(png_size(&dir.path().join("missing.png")), None);
    }
}
