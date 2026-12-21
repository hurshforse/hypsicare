//! Source snapshots: packages are built from committed sources (`git archive HEAD`) with this tooling's own
//! uncommitted layer (`packaging/`, the package-metadata tables of the app crate, the notices file) laid on top.

use crate::util::{self, root};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// First line of the packaging-metadata block at the end of `crates/hypsicare-app/Cargo.toml`.
const META_MARKER: &str = "# --- packaging metadata";

/// Paths whose uncommitted state would make a package differ from `git archive HEAD`: the packaging layer and
/// the package-metadata tables.
const LAYER_PATHS: [&str; 2] = ["packaging", "crates/hypsicare-app/Cargo.toml"];

/// Where the sources of a package come from: the commit, and the packaging-layer paths that differ from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Provenance {
    /// `git rev-parse HEAD`.
    pub(crate) commit: String,
    /// Modified, staged, deleted or untracked paths under the packaging layer (empty when clean).
    pub(crate) dirty: Vec<String>,
}

/// Paths named by `git status --porcelain` output (the two status columns, a space, the path; renames name
/// the new path last).
pub(crate) fn porcelain_paths(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let p = &l[3..];
            p.rsplit(" -> ").next().unwrap_or(p).trim_matches('"').to_string()
        })
        .collect()
}

/// The commit and the dirty packaging-layer paths of the repository.
pub(crate) fn provenance() -> Result<Provenance> {
    let r = root();
    let commit = util::capture(Command::new("git").current_dir(&r).args(["rev-parse", "HEAD"]))?.trim().to_string();
    // Not `util::capture`: it trims, which would eat the leading status column of the first line.
    let o = Command::new("git")
        .current_dir(&r)
        .args(["status", "--porcelain", "--untracked-files=all", "--"])
        .args(LAYER_PATHS)
        .output()
        .context("git status")?;
    if !o.status.success() {
        bail!("git status failed: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(Provenance { commit, dirty: porcelain_paths(&String::from_utf8_lossy(&o.stdout)) })
}

/// Refuses to package a dirty packaging layer: packages must come from committed sources. Setting
/// `HYPSICARE_ALLOW_DIRTY=1` overrides this for local experiments (the dirty paths are then recorded in the
/// evidence files).
pub(crate) fn require_clean() -> Result<Provenance> {
    let p = provenance()?;
    if !p.dirty.is_empty() {
        if std::env::var_os("HYPSICARE_ALLOW_DIRTY").is_some_and(|v| v == "1") {
            eprintln!(
                "snapshot: WARNING packaging layer is dirty ({}); HYPSICARE_ALLOW_DIRTY=1 given",
                p.dirty.join(", ")
            );
        } else {
            bail!(
                "uncommitted changes in the packaging layer ({}): commit them first (packages are built from committed sources; HYPSICARE_ALLOW_DIRTY=1 overrides for experiments)",
                p.dirty.join(", ")
            );
        }
    }
    Ok(p)
}

/// The notices file must already exist (it is a tracked file; `notices` regenerates it on purpose).
pub(crate) fn require_notices() -> Result<()> {
    let notices = crate::notices::output_path();
    if !notices.is_file() {
        bail!("{} is missing: run `cargo run -p xtask -- notices` and commit it", notices.display());
    }
    Ok(())
}

/// Recursively copies `from` to `to` (permissions kept).
pub(crate) fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type()?.is_dir() {
            copy_dir(&src, &dst)?;
        } else {
            fs::copy(&src, &dst).with_context(|| format!("copy {}", src.display()))?;
        }
    }
    Ok(())
}

/// Exports `HEAD` into `dir` and lays the packaging layer on top. `version` replaces the workspace version
/// in the snapshot only (the working tree is never edited), which is how the upgrade test gets 0.1.1.
pub(crate) fn make(dir: &Path, version: &str) -> Result<()> {
    require_clean()?;
    util::fresh_dir(dir)?;
    let r = root();
    let mut git = Command::new("git")
        .current_dir(&r)
        .args(["archive", "--format=tar", "HEAD"])
        .stdout(Stdio::piped())
        .spawn()
        .context("git archive")?;
    let tar = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(dir)
        .stdin(git.stdout.take().context("git stdout")?)
        .status()
        .context("tar -x")?;
    if !git.wait()?.success() || !tar.success() {
        bail!("exporting HEAD with git archive failed");
    }
    copy_dir(&r.join("packaging"), &dir.join("packaging"))?;
    require_notices()?;
    fs::copy(crate::notices::output_path(), dir.join("THIRD-PARTY-NOTICES.md"))?;

    // Package metadata: HEAD's manifest of the app crate plus the metadata block of the working tree.
    let manifest = dir.join("crates/hypsicare-app/Cargo.toml");
    let head = fs::read_to_string(&manifest)?;
    if !head.contains(META_MARKER) {
        let work = fs::read_to_string(r.join("crates/hypsicare-app/Cargo.toml"))?;
        let Some(at) = work.find(META_MARKER) else {
            bail!("crates/hypsicare-app/Cargo.toml has no `{META_MARKER}` block")
        };
        fs::write(&manifest, format!("{}\n{}", head.trim_end(), &work[at..]))?;
    }

    let head_version = head_workspace_version(dir)?;
    if head_version != version {
        rewrite_version(dir, &head_version, version)?;
    }
    settle_lock(dir)
}

/// The packaging build uses `--locked`. A commit that changed a manifest without committing the matching
/// Cargo.lock would make that fail, so the snapshot's lock is brought in line first (workspace entries only,
/// no version of any registry crate changes) and the change is reported.
fn settle_lock(dir: &Path) -> Result<()> {
    let check = |cmd: &mut Command| {
        cmd.current_dir(dir)
            .args(["--offline", "--locked", "--format-version", "1", "--filter-platform", "x86_64-unknown-linux-gnu"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    if check(util::cargo().arg("metadata")) {
        return Ok(());
    }
    let before = fs::read_to_string(dir.join("Cargo.lock"))?;
    util::run(util::cargo().current_dir(dir).args(["update", "--workspace", "--offline"]))
        .context("cargo update --workspace --offline in the snapshot")?;
    let after = fs::read_to_string(dir.join("Cargo.lock"))?;
    let old: std::collections::HashSet<&str> = before.lines().collect();
    let changed = after.lines().filter(|l| !old.contains(l)).count();
    eprintln!(
        "snapshot: the committed Cargo.lock does not match the committed manifests; the snapshot's copy was updated for the workspace crates only ({changed} new lines)"
    );
    Ok(())
}

fn head_workspace_version(dir: &Path) -> Result<String> {
    let text = fs::read_to_string(dir.join("Cargo.toml"))?;
    let mut in_pkg = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[workspace.package]";
        } else if in_pkg && let Some(v) = t.strip_prefix("version").and_then(|r| r.trim().strip_prefix('=')) {
            return Ok(v.trim().trim_matches('"').to_string());
        }
    }
    bail!("no workspace version in the snapshot")
}

/// Rewrites the version in the snapshot's manifests: `[workspace.package]`, the path-crate entries of
/// Cargo.lock, and the metainfo release.
fn rewrite_version(dir: &Path, old: &str, new: &str) -> Result<()> {
    let cargo = dir.join("Cargo.toml");
    let text = fs::read_to_string(&cargo)?;
    let mut in_pkg = false;
    let mut out = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[workspace.package]";
        }
        if in_pkg && t.starts_with("version") && t.contains(&format!("\"{old}\"")) {
            out.push_str(&format!("version = \"{new}\"\n"));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    fs::write(&cargo, out)?;

    let lock = dir.join("Cargo.lock");
    let text = fs::read_to_string(&lock)?;
    let mut out = String::new();
    for block in text.split_inclusive("[[package]]") {
        // Blocks without a `source` line are path crates of this workspace.
        let local = !block.contains("\nsource = ");
        if local && block.contains(&format!("\nversion = \"{old}\"\n")) {
            out.push_str(&block.replacen(&format!("\nversion = \"{old}\"\n"), &format!("\nversion = \"{new}\"\n"), 1));
        } else {
            out.push_str(block);
        }
    }
    fs::write(&lock, out)?;

    let mi = dir.join("packaging/org.hypsicare.Hypsicare.metainfo.xml");
    let text = fs::read_to_string(&mi)?;
    fs::write(&mi, text.replace(&format!("<release version=\"{old}\""), &format!("<release version=\"{new}\"")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_output_yields_paths_including_untracked_and_renamed() {
        let text = " M packaging/hypsicare.spec\n?? packaging/new.sh\nR  packaging/a -> packaging/b\nA  crates/hypsicare-app/Cargo.toml\n";
        assert_eq!(
            porcelain_paths(text),
            ["packaging/hypsicare.spec", "packaging/new.sh", "packaging/b", "crates/hypsicare-app/Cargo.toml"]
        );
        assert!(porcelain_paths("").is_empty());
    }

    #[test]
    fn a_dirty_layer_is_detected_in_a_real_repository() {
        let dir = tempfile::tempdir_in(util::repo_target()).expect("tempdir");
        let git = |args: &[&str]| {
            let o = Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .expect("git");
            assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        git(&["init", "-q"]);
        fs::create_dir_all(dir.path().join("packaging")).expect("mkdir");
        fs::write(dir.path().join("packaging/a"), "1").expect("write");
        git(&["add", "."]);
        git(&["commit", "-qm", "x"]);
        let status = || porcelain_paths(&git(&["status", "--porcelain", "--untracked-files=all", "--", "packaging"]));
        assert!(status().is_empty());
        fs::write(dir.path().join("packaging/b"), "2").expect("write");
        assert_eq!(status(), ["packaging/b"], "an untracked file counts");
        fs::write(dir.path().join("packaging/a"), "changed").expect("write");
        assert_eq!(status().len(), 2);
    }

    #[test]
    fn version_rewrite_touches_only_workspace_crates() {
        let dir = tempfile::tempdir_in(util::repo_target()).expect("tempdir");
        let d = dir.path();
        fs::create_dir_all(d.join("packaging")).expect("mkdir");
        fs::write(d.join("Cargo.toml"), "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace.dependencies]\nserde = { version = \"0.1.0\" }\n").expect("write");
        fs::write(
            d.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"hypsicare-core\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"other\"\nversion = \"0.1.0\"\nsource = \"registry+x\"\n",
        )
        .expect("write");
        fs::write(d.join("packaging/org.hypsicare.Hypsicare.metainfo.xml"), "<release version=\"0.1.0\" date=\"x\"/>")
            .expect("write");
        assert_eq!(head_workspace_version(d).expect("version"), "0.1.0");
        rewrite_version(d, "0.1.0", "0.1.1").expect("rewrite");
        let manifest = fs::read_to_string(d.join("Cargo.toml")).expect("read");
        assert!(manifest.contains("[workspace.package]\nversion = \"0.1.1\""));
        assert!(manifest.contains("serde = { version = \"0.1.0\" }"), "dependency requirements are left alone");
        let lock = fs::read_to_string(d.join("Cargo.lock")).expect("read");
        assert!(lock.contains("name = \"hypsicare-core\"\nversion = \"0.1.1\""));
        assert!(lock.contains("name = \"other\"\nversion = \"0.1.0\""), "registry crates keep their version");
        assert!(
            fs::read_to_string(d.join("packaging/org.hypsicare.Hypsicare.metainfo.xml"))
                .expect("read")
                .contains("release version=\"0.1.1\"")
        );
    }
}
