//! `cargo xtask repro`: builds the release binaries twice from the same source export in two different
//! directories and compares SHA-256.

use crate::dist::{self, BINARIES};
use crate::snapshot;
use crate::util::{self, repo_target};
use anyhow::Result;
use serde_json::json;
use std::fmt::Write as _;
use std::fs;

/// Both builds run on one machine, as one user, with one cargo home: this says what that proves.
fn host_note() -> &'static str {
    "Both builds ran on the same host, user and CARGO_HOME, so this shows the build does not depend on the checkout path, not that another machine produces the same bytes."
}

pub(crate) fn run() -> Result<()> {
    let version = util::workspace_version()?;
    let epoch = util::source_date_epoch()?;
    crate::snapshot::require_notices()?;
    let prov = snapshot::require_clean()?;
    util::require_free_space(&repo_target(), 10)?;
    let base = repo_target().join("repro");
    // Different depth and different name length on purpose: a path that leaks into a binary shows up.
    let dirs = [base.join("first/src"), base.join("second-location-with-a-longer-name/checkout/src")];
    let mut hashes = Vec::new();
    for (i, dir) in dirs.iter().enumerate() {
        snapshot::make(dir, &version)?;
        let target = dir.join("target");
        let log = repo_target().join(format!("evidence/logs/repro-{}.log", i + 1));
        let _ = fs::remove_file(&log);
        println!("repro: build {} of 2 in {}", i + 1, dir.display());
        dist::build_binaries(dir, &target, &epoch, true, &log)?;
        let mut h = Vec::new();
        for b in BINARIES {
            h.push((b, util::sha256_file(&target.join("dist").join(b))?));
        }
        hashes.push(h);
    }
    let mut rows = Vec::new();
    let mut identical = true;
    let mut md = String::from(
        "# Reproducibility check\n\nTwo builds of the same `git archive HEAD` export in different directories, same SOURCE_DATE_EPOCH, via packaging/build-release.sh.\n\n| binary | build 1 | build 2 | same |\n|---|---|---|---|\n",
    );
    for (i, b) in BINARIES.iter().enumerate() {
        let (a, c) = (&hashes[0][i].1, &hashes[1][i].1);
        let same = a == c;
        identical &= same;
        let _ = writeln!(md, "| {b} | `{a}` | `{c}` | {} |", if same { "yes" } else { "NO" });
        let mut differing = None;
        if !same {
            // Count differing bytes with cmp so the report can say how big the difference is.
            let o = std::process::Command::new("cmp")
                .arg("-l")
                .arg(dirs[0].join("target/dist").join(b))
                .arg(dirs[1].join("target/dist").join(b))
                .output()?;
            differing = Some(String::from_utf8_lossy(&o.stdout).lines().count());
        }
        rows.push(json!({"binary": b, "build1": a, "build2": c, "identical": same, "differing_bytes": differing}));
    }
    let _ = writeln!(
        md,
        "\nCommit `{}`{}. {}\n",
        prov.commit,
        if prov.dirty.is_empty() {
            String::new()
        } else {
            format!(" (DIRTY packaging layer: {})", prov.dirty.join(", "))
        },
        host_note()
    );
    let _ = writeln!(md, "Result: {}.", if identical { "bit-identical" } else { "NOT identical" });
    let dir = repo_target().join("evidence");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("repro.json"),
        serde_json::to_string_pretty(
            &json!({"generated": util::now_rfc3339(), "version": version, "source_date_epoch": epoch, "commit": prov.commit, "dirty_paths": prov.dirty, "host": host_note(), "directories": dirs.iter().map(|d| d.to_string_lossy()).collect::<Vec<_>>(), "identical": identical, "binaries": rows}),
        )? + "\n",
    )?;
    fs::write(dir.join("repro.md"), &md)?;
    print!("{md}");
    // Two full release trees are several GB; the evidence files above are what is kept.
    fs::remove_dir_all(&base)?;
    Ok(())
}
