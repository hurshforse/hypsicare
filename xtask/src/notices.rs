//! `cargo xtask notices`: THIRD-PARTY-NOTICES.md from the dependency graph of the shipped binaries.

use crate::util::{self, root};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The binaries whose dependency closure is shipped.
const SHIPPED: [&str; 4] = ["hypsicare-app", "hypsicare-recorder", "hypsicare-mcp", "hypsicare-helper"];

/// Where the generated file is kept in the repository (and copied to the root of package snapshots).
pub(crate) fn output_path() -> PathBuf {
    root().join("packaging").join("THIRD-PARTY-NOTICES.md")
}

pub(crate) fn run() -> Result<()> {
    let out = output_path();
    let about = about_binary();
    if let Some(about) = about {
        let log = util::repo_target().join("evidence/logs/notices-cargo-about.log");
        let tmp_out = out.with_extension("md.tmp");
        let mut cmd = Command::new(about);
        cmd.current_dir(root())
            .args([
                "generate",
                "--offline",
                "--locked",
                "--workspace",
                "-c",
                "packaging/about.toml",
                "packaging/about.hbs",
                "-o",
            ])
            .arg(&tmp_out);
        let o = util::run_logged(&mut cmd, &log, None)?;
        if o.ok() && fs::metadata(&tmp_out).is_ok_and(|m| m.len() > 1000) {
            fs::rename(&tmp_out, &out)?;
            println!("notices: wrote {} with cargo-about", out.display());
            return Ok(());
        }
        let _ = fs::remove_file(&tmp_out);
        println!("notices: cargo-about could not run offline here (see {}); using cargo metadata", log.display());
    } else {
        println!("notices: cargo-about not installed; using cargo metadata");
    }
    let text = from_metadata()?;
    fs::write(&out, text).with_context(|| format!("write {}", out.display()))?;
    println!("notices: wrote {} from cargo metadata", out.display());
    Ok(())
}

/// `cargo-about` on `PATH` or in `~/.cargo/bin`.
fn about_binary() -> Option<PathBuf> {
    if util::have("cargo-about") {
        return Some(PathBuf::from("cargo-about"));
    }
    let home = std::env::var_os("HOME")?;
    let p = Path::new(&home).join(".cargo/bin/cargo-about");
    p.is_file().then_some(p)
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// Licence-like files in a crate directory and in its `fonts`/`licenses` subdirectories (the egui font
/// crate keeps the OFL and Ubuntu font licences next to the font files). A file that is not UTF-8 is skipped.
fn licence_files(dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    collect_licences(dir, "", false, &mut found);
    for sub in ["fonts", "licenses", "licences", "LICENSES", "license", "licence"] {
        collect_licences(&dir.join(sub), &format!("{sub}/"), true, &mut found);
    }
    found.sort();
    found
}

fn collect_licences(dir: &Path, prefix: &str, loose: bool, found: &mut Vec<(String, String)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let up = name.to_ascii_uppercase();
        let by_prefix =
            ["LICENSE", "LICENCE", "COPYING", "UNLICENSE", "NOTICE", "COPYRIGHT"].iter().any(|p| up.starts_with(p));
        // In a font directory a licence text is a .txt named after a licence (OFL.txt, UFL.txt, *-license.txt).
        let by_name =
            loose && up.ends_with(".TXT") && (up.contains("LICENSE") || up.contains("OFL") || up.contains("UFL"));
        if (by_prefix || by_name)
            && e.path().is_file()
            && let Ok(t) = fs::read_to_string(e.path())
        {
            found.push((format!("{prefix}{name}"), t));
        }
    }
}

fn from_metadata() -> Result<String> {
    let mut cmd = util::cargo();
    cmd.current_dir(root()).args([
        "metadata",
        "--offline",
        "--locked",
        "--format-version",
        "1",
        "--filter-platform",
        "x86_64-unknown-linux-gnu",
    ]);
    let json = util::capture(&mut cmd).context("cargo metadata")?;
    let v: Value = serde_json::from_str(&json)?;
    let pkgs: HashMap<&str, &Value> =
        v["packages"].as_array().into_iter().flatten().filter_map(|p| p["id"].as_str().map(|id| (id, p))).collect();
    let nodes: HashMap<&str, &Value> = v["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["id"].as_str().map(|id| (id, n)))
        .collect();
    let mut queue: VecDeque<&str> =
        pkgs.iter().filter(|(_, p)| SHIPPED.contains(&str_of(p, "name"))).map(|(id, _)| *id).collect();
    if queue.len() != SHIPPED.len() {
        bail!("did not find all of {SHIPPED:?} in the workspace");
    }
    let mut seen: BTreeSet<&str> = queue.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        let Some(node) = nodes.get(id) else { continue };
        for d in node["deps"].as_array().into_iter().flatten() {
            let normal = d["dep_kinds"].as_array().is_some_and(|k| k.iter().any(|x| x["kind"].is_null()));
            if let (true, Some(pid)) = (normal, d["pkg"].as_str())
                && seen.insert(pid)
            {
                queue.push_back(pid);
            }
        }
    }
    struct Krate {
        name: String,
        version: String,
        licence: String,
        repo: String,
        files: Vec<(String, String)>,
    }
    let mut crates: BTreeMap<(String, String), Krate> = BTreeMap::new();
    for id in &seen {
        let p = pkgs[id];
        if p["source"].is_null() {
            continue; // our own crates
        }
        let dir = Path::new(str_of(p, "manifest_path")).parent().map(Path::to_path_buf).unwrap_or_default();
        let (name, version) = (str_of(p, "name").to_string(), str_of(p, "version").to_string());
        crates.insert(
            (name.clone(), version.clone()),
            Krate {
                name,
                version,
                licence: if str_of(p, "license").is_empty() {
                    format!("see {}", str_of(p, "license_file"))
                } else {
                    str_of(p, "license").to_string()
                },
                repo: str_of(p, "repository").to_string(),
                files: licence_files(&dir),
            },
        );
    }
    let mut s = String::new();
    s.push_str("# Third-party notices\n\n");
    s.push_str(
        "Hypsicare is licensed under GPL-3.0-or-later (see LICENSE). Its binaries (`hypsicare`, `hypsicared`, `hypsicare-mcp`,\n\
         `hypsicare-helper`) also contain the Rust crates listed below, each under the licence shown. This file is\n\
         generated by `cargo xtask notices` from the resolved dependency graph (normal dependencies of the four\n\
         binaries on x86_64 Linux; build-only and development-only crates are not listed); do not edit it by hand.\n\n",
    );
    let mut by_licence: BTreeMap<&str, usize> = BTreeMap::new();
    for k in crates.values() {
        *by_licence.entry(k.licence.as_str()).or_default() += 1;
    }
    s.push_str("## Licence summary\n\n");
    for (l, n) in &by_licence {
        let _ = writeln!(s, "- {l}: {n} crate(s)");
    }
    s.push_str("\n## Crates\n\n");
    // Licence texts are deduplicated by content: the same MIT text appears for hundreds of crates.
    let mut texts: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for k in crates.values() {
        let _ = write!(s, "- {} {} ({})", k.name, k.version, k.licence);
        if !k.repo.is_empty() {
            let _ = write!(s, ", {}", k.repo);
        }
        if k.files.is_empty() {
            s.push_str(". The crate archive carries no licence file; the licence named above applies.");
        }
        s.push('\n');
        for (fname, text) in &k.files {
            let key = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let e = texts.entry(key).or_insert_with(|| (text.clone(), Vec::new()));
            e.1.push(format!("{} {} ({fname})", k.name, k.version));
        }
    }
    s.push_str(
        "\n## Licence texts\n\nEach distinct text is printed once, followed by the crates whose archive carries it.\n",
    );
    for (i, (text, users)) in texts.values().enumerate() {
        let _ = write!(s, "\n### Text {}\n\n", i + 1);
        s.push_str("Used by: ");
        s.push_str(&users.join("; "));
        s.push_str("\n\n```text\n");
        s.push_str(text.trim_end());
        s.push_str("\n```\n");
    }
    Ok(s)
}
