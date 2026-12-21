//! `cargo xtask dist`: reproducible release build and the package formats that need no container.

use crate::snapshot;
use crate::util::{self, repo_target};
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The four binaries every package ships.
pub(crate) const BINARIES: [&str; 4] = ["hypsicare", "hypsicared", "hypsicare-mcp", "hypsicare-helper"];

/// Directory holding the snapshot that is built and packaged.
pub(crate) fn snapshot_dir() -> PathBuf {
    repo_target().join("dist/src")
}

/// Runs `packaging/build-release.sh` in `snap` with the given target directory. `extra_env` carries the
/// container-specific settings (`CARGO`, `CARGO_HOME`, `HYPSICARE_CARGO_ARGS`, ...).
pub(crate) fn build_binaries(snap: &Path, target_dir: &Path, epoch: &str, locked: bool, log: &Path) -> Result<()> {
    let mut cmd = Command::new("sh");
    cmd.arg(snap.join("packaging/build-release.sh"))
        .arg(snap)
        .env("CARGO_TARGET_DIR", target_dir)
        .env("SOURCE_DATE_EPOCH", epoch);
    if !locked {
        cmd.env("HYPSICARE_UNLOCKED", "1");
    }
    cmd.env("HYPSICARE_CARGO_ARGS", "--offline");
    util::no_gui(&mut cmd);
    let o = util::run_logged(&mut cmd, log, None)?;
    if !o.ok() {
        bail!("release build failed (see {}):\n{}", log.display(), util::tail(log, 25));
    }
    for b in BINARIES {
        let p = target_dir.join("dist").join(b);
        if !p.is_file() {
            bail!("build finished but {} is missing", p.display());
        }
    }
    Ok(())
}

/// Pipes the stdout of `a` into the stdin of `b`.
fn pipe(a: &mut Command, b: &mut Command) -> Result<()> {
    let mut first = a.stdout(Stdio::piped()).spawn().context("start first process")?;
    let second = b.stdin(first.stdout.take().context("pipe")?).status().context("start second process")?;
    if !first.wait()?.success() || !second.success() {
        bail!("pipeline failed");
    }
    Ok(())
}

fn walk(dir: &Path, base: &Path, out: &mut BTreeSet<String>) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            walk(&p, base, out)?;
        } else {
            out.insert(p.strip_prefix(base)?.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

/// Builds the generic tarball: `hypsicare-<version>-x86_64-linux.tar.zst` with payload/, MANIFEST,
/// install.sh and uninstall.sh. Returns its path and the manifest (relative file paths).
pub(crate) fn tarball(
    snap: &Path,
    bindir: &Path,
    out: &Path,
    version: &str,
    epoch: &str,
) -> Result<(PathBuf, BTreeSet<String>)> {
    let top = format!("hypsicare-{version}-x86_64-linux");
    let dist_dir = repo_target().join("dist");
    fs::create_dir_all(&dist_dir).with_context(|| format!("create {}", dist_dir.display()))?;
    let tmp = tempfile::tempdir_in(&dist_dir).context("temp dir")?;
    let dir = tmp.path().join(&top);
    fs::create_dir_all(&dir)?;
    util::run(
        Command::new("sh").arg(snap.join("packaging/install-files.sh")).arg(dir.join("payload")).arg(bindir).arg(snap),
    )?;
    let mut files = BTreeSet::new();
    walk(&dir.join("payload"), &dir.join("payload"), &mut files)?;
    fs::write(dir.join("MANIFEST"), files.iter().fold(String::new(), |a, f| a + f + "\n"))?;
    for s in ["install.sh", "uninstall.sh"] {
        fs::copy(snap.join("packaging").join(s), dir.join(s))?;
    }
    fs::copy(snap.join("LICENSE"), dir.join("LICENSE"))?;
    let file = out.join(format!("{top}.tar.zst"));
    pipe(
        Command::new("tar")
            .current_dir(tmp.path())
            .args(["--sort=name", "--owner=0", "--group=0", "--numeric-owner"])
            .arg(format!("--mtime=@{epoch}"))
            .arg("-cf")
            .arg("-")
            .arg(&top),
        Command::new("zstd").args(["-q", "-19", "-T2", "-f", "-o"]).arg(&file),
    )?;
    Ok((file, files))
}

/// The source tarball the RPM spec and the PKGBUILD build from: `hypsicare-<version>.tar.zst`.
pub(crate) fn source_tarball(snap: &Path, out: &Path, version: &str, epoch: &str) -> Result<PathBuf> {
    let file = out.join(format!("hypsicare-{version}.tar.zst"));
    pipe(
        Command::new("tar")
            .current_dir(snap)
            .args(["--sort=name", "--owner=0", "--group=0", "--numeric-owner"])
            .arg(format!("--mtime=@{epoch}"))
            .arg(format!("--transform=s,^\\.,hypsicare-{version},"))
            .args(["-cf", "-", "."]),
        Command::new("zstd").args(["-q", "-19", "-T2", "-f", "-o"]).arg(&file),
    )?;
    Ok(file)
}

fn offline(cmd: &mut Command, snap: &Path, target_dir: &Path, epoch: &str) {
    cmd.current_dir(snap)
        .env("CARGO_TARGET_DIR", target_dir)
        .env("CARGO_NET_OFFLINE", "true")
        .env("SOURCE_DATE_EPOCH", epoch);
}

/// Replaces the `libc6 (>= N.M)` term in the `depends` line of a Cargo manifest's `[package.metadata.deb]`.
pub(crate) fn set_libc6_floor(manifest: &str, floor: (u32, u32)) -> Result<String> {
    let mut done = false;
    let mut out = String::with_capacity(manifest.len());
    for line in manifest.lines() {
        let t = line.trim_start();
        if !done
            && t.starts_with("depends")
            && let Some(at) = line.find("libc6 (>=")
        {
            let end = line[at..].find(')').map(|e| at + e + 1).context("unterminated libc6 term in depends")?;
            out.push_str(&format!("{}libc6 (>= {}.{}){}\n", &line[..at], floor.0, floor.1, &line[end..]));
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        bail!("no `depends = \"libc6 (>= ...\"` line in the deb metadata");
    }
    Ok(out)
}

/// Replaces the one-line `description` of the `[package]` table (the deb synopsis comes from it).
pub(crate) fn set_package_description(manifest: &str, text: &str) -> Result<String> {
    let mut in_pkg = false;
    let mut done = false;
    let mut out = String::with_capacity(manifest.len());
    for line in manifest.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[package]";
        }
        if in_pkg && !done && t.starts_with("description") && t.contains('=') && !t.starts_with("description.") {
            out.push_str(&format!("description = \"{text}\"\n"));
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        bail!("no `description` in the [package] table");
    }
    Ok(out)
}

/// `.deb` from the metadata in the app crate (cargo-deb), no build step, around the binaries in
/// `target_dir/dist`. The `libc6` dependency is written from the glibc the binaries need, measured with
/// objdump (a package must never claim an older glibc than its binaries require), and the synopsis is the
/// suite's, not the GUI crate's. Fails when the floor cannot be measured. Returns the path and the floor.
pub(crate) fn binary_deb(snap: &Path, target_dir: &Path, out: &Path, epoch: &str) -> Result<(PathBuf, (u32, u32))> {
    let floor = glibc_floor(&target_dir.join("dist"))
        .context("cannot measure the glibc the binaries need (objdump missing?): refusing to write an unmeasured libc6 dependency")?;
    let manifest = snap.join("crates/hypsicare-app/Cargo.toml");
    let text = fs::read_to_string(&manifest)?;
    let text = set_libc6_floor(&text, floor)?;
    let text = set_package_description(&text, "Diagnostics and stability suite for Linux")?;
    fs::write(&manifest, text)?;
    let mut cmd = util::cargo();
    cmd.arg("deb")
        .args(["-p", "hypsicare-app", "--profile", "dist", "--no-build", "--no-strip", "--compress-type", "xz", "-o"])
        .arg(out);
    offline(&mut cmd, snap, target_dir, epoch);
    util::run(&mut cmd).context("cargo deb")?;
    Ok((newest(out, "deb")?, floor))
}

/// The raw text of a member file of the `control` archive of a `.deb` (for example `control`).
pub(crate) fn deb_control_file(deb: &Path, file: &str) -> Result<String> {
    let names = util::capture(Command::new("ar").arg("t").arg(deb))?;
    let member = names.lines().find(|n| n.starts_with("control.tar")).context("no control.tar member")?.to_string();
    let decomp = match member.rsplit('.').next() {
        Some("xz") => "xz",
        Some("zst") => "zstd",
        Some("gz") => "gzip",
        _ => bail!("unknown deb control compression {member}"),
    };
    let tmp = tempfile::tempdir_in(repo_target())?;
    let tar = tmp.path().join("control.tar");
    pipe(
        Command::new("ar").arg("p").arg(deb).arg(&member),
        Command::new(decomp).arg("-dc").stdout(fs::File::create(&tar)?),
    )?;
    util::capture(Command::new("tar").arg("-xOf").arg(&tar).arg(format!("./{file}")))
}

/// The `libc6 (>= N.M)` floor named in a `Depends:` value.
pub(crate) fn depends_libc6_floor(depends: &str) -> Option<(u32, u32)> {
    let at = depends.find("libc6 (>=")?;
    let rest = depends[at + "libc6 (>=".len()..].trim_start();
    let v: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut it = v.split('.');
    Some((it.next()?.parse().ok()?, it.next().unwrap_or("0").parse().ok()?))
}

/// The libc6 floor a built `.deb` declares in its control file.
pub(crate) fn deb_libc6_floor(deb: &Path) -> Result<(u32, u32)> {
    let control = deb_control_file(deb, "control")?;
    let line = control.lines().find(|l| l.starts_with("Depends:")).context("no Depends field in the deb")?;
    depends_libc6_floor(line).context("the deb's Depends field names no libc6 (>= N.M)")
}

fn newest(dir: &Path, ext: &str) -> Result<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == ext) {
            let t = fs::metadata(&p)?.modified()?;
            if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                best = Some((t, p));
            }
        }
    }
    best.map(|(_, p)| p).with_context(|| format!("no .{ext} produced in {}", dir.display()))
}

/// Files of a `.deb` (ar archive with a tar payload), without needing `dpkg-deb`.
pub(crate) fn list_deb(deb: &Path) -> Result<BTreeSet<String>> {
    let names = util::capture(Command::new("ar").arg("t").arg(deb))?;
    let data = names.lines().find(|n| n.starts_with("data.tar")).context("no data.tar member")?.to_string();
    let decomp = match data.rsplit('.').next() {
        Some("xz") => "xz",
        Some("zst") => "zstd",
        Some("gz") => "gzip",
        _ => bail!("unknown deb payload compression {data}"),
    };
    let tmp = tempfile::tempdir_in(repo_target())?;
    let tar = tmp.path().join("data.tar");
    pipe(
        Command::new("ar").arg("p").arg(deb).arg(&data),
        Command::new(decomp).arg("-dc").stdout(fs::File::create(&tar)?),
    )?;
    let o = util::capture(Command::new("tar").arg("-tf").arg(&tar))?;
    Ok(o.lines().filter(|l| !l.ends_with('/')).map(|l| l.trim_start_matches("./").to_string()).collect())
}

/// The newest glibc symbol version any of the binaries needs (via `objdump -T`), when objdump exists.
pub(crate) fn glibc_floor(bindir: &Path) -> Option<(u32, u32)> {
    let mut worst = None;
    for b in BINARIES {
        let out = util::try_capture(Command::new("objdump").arg("-T").arg(bindir.join(b)))?;
        for word in out.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.')) {
            if let Some(t) = crate::verify::glibc_tuple(word) {
                worst = worst.max(Some(t));
            }
        }
    }
    worst
}

/// Writes SHA256SUMS for the regular files directly inside `dir`.
pub(crate) fn sums(dir: &Path) -> Result<()> {
    let mut lines = Vec::new();
    let mut names: Vec<_> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for n in names {
        if n == "SHA256SUMS" {
            continue;
        }
        lines.push(format!("{}  {n}\n", util::sha256_file(&dir.join(&n))?));
    }
    fs::write(dir.join("SHA256SUMS"), lines.concat())?;
    Ok(())
}

/// Differences between a package's file list and the tarball manifest. Documentation files other than the
/// third-party notices are ignored (Debian names the licence `copyright`).
pub(crate) fn compare_lists(what: &str, manifest: &BTreeSet<String>, got: &BTreeSet<String>) -> Vec<String> {
    let keep = |f: &&String| !f.starts_with("usr/share/doc/") || f.ends_with("THIRD-PARTY-NOTICES.md");
    let mut diffs = Vec::new();
    for f in manifest.iter().filter(keep) {
        if !got.contains(f) {
            diffs.push(format!("{what}: missing {f}"));
        }
    }
    for f in got.iter().filter(keep) {
        if !manifest.contains(f) {
            diffs.push(format!("{what}: unexpected {f}"));
        }
    }
    diffs
}

/// `cargo xtask dist [--no-deb]`: the reproducible build on this machine. Its tarball and deb are
/// written to `target/dist/<version>/host-build/` because the binaries need this machine's glibc (they are not
/// portable and nothing in that directory is install-tested); the portable, install-tested packages come
/// from `verify-install` (`target/dist/<version>/<distro>/`). Next to them only the source tarball is
/// written, which every container build starts from.
pub(crate) fn run(args: &[String]) -> Result<()> {
    let version = util::package_version()?;
    let epoch = util::source_date_epoch()?;
    let head_v = util::workspace_version()?;
    snapshot::require_notices()?;
    util::require_free_space(&repo_target(), 6)?;
    let out = repo_target().join("dist").join(&version);
    // Only what `dist` itself writes is replaced: the per-distribution directories next to it belong to
    // `verify-install`.
    fs::create_dir_all(&out)?;
    for e in fs::read_dir(&out)? {
        let p = e?.path();
        if p.is_file() {
            fs::remove_file(&p)?;
        }
    }
    let host = out.join("host-build");
    util::fresh_dir(&host)?;
    let snap = snapshot_dir();
    println!("dist: version {version}, SOURCE_DATE_EPOCH {epoch}");
    snapshot::make(&snap, &version)?;
    let target_dir =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| repo_target().join("dist/build"), PathBuf::from);
    let log = repo_target().join("evidence/logs/dist-build.log");
    println!("dist: building (profile dist, thin LTO, 1 codegen unit); log {}", log.display());
    build_binaries(&snap, &target_dir, &epoch, version == head_v, &log)?;
    let bindir = target_dir.join("dist");
    let (tar, manifest) = tarball(&snap, &bindir, &host, &version, &epoch)?;
    println!("dist: {}", tar.display());
    let src = source_tarball(&snap, &out, &version, &epoch)?;
    println!("dist: {}", src.display());
    let floor = glibc_floor(&bindir);
    let mut problems = Vec::new();
    if !args.iter().any(|a| a == "--no-deb") {
        let (deb, deb_floor) = binary_deb(&snap, &target_dir, &host, &epoch)?;
        println!("dist: {} (Depends: libc6 (>= {}.{}), measured)", deb.display(), deb_floor.0, deb_floor.1);
        problems.extend(compare_lists("deb", &manifest, &list_deb(&deb)?));
    }
    let note = match floor {
        Some(f) => format!(
            "These files were built on this machine and need glibc {}.{} or newer. They are not install-tested and are not release artefacts. The portable, install-tested packages are built per distribution by `cargo run -p xtask -- verify-install` into ../<distro>/.\n",
            f.0, f.1
        ),
        None => "These files were built on this machine; the glibc they need could not be measured (objdump missing). They are not install-tested and are not release artefacts.\n".to_string(),
    };
    fs::write(host.join("NOT-FOR-RELEASE.txt"), &note)?;
    print!("dist: {note}");
    sums(&out)?;
    sums(&host)?;
    println!("dist: wrote {}/SHA256SUMS (source tarball) and {}/SHA256SUMS", out.display(), host.display());
    if !problems.is_empty() {
        for p in &problems {
            eprintln!("dist: file list mismatch: {p}");
        }
        bail!("{} file-list mismatches between the tarball and the deb", problems.len());
    }
    println!("dist: tarball and deb ship identical file lists");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn list_comparison_ignores_licence_naming_but_not_binaries() {
        let manifest = set(&[
            "usr/bin/hypsicare",
            "usr/share/doc/hypsicare/LICENSE",
            "usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md",
        ]);
        let deb = set(&[
            "usr/bin/hypsicare",
            "usr/share/doc/hypsicare/copyright",
            "usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md",
        ]);
        assert!(compare_lists("deb", &manifest, &deb).is_empty());
        let broken = set(&["usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md", "usr/bin/extra"]);
        let d = compare_lists("deb", &manifest, &broken);
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(d.iter().any(|x| x.contains("missing usr/bin/hypsicare")));
        assert!(d.iter().any(|x| x.contains("unexpected usr/bin/extra")));
    }

    const META: &str = "[package]\ndescription = \"GUI only\"\nname = \"x\"\n\n[package.metadata.deb]\nname = \"hypsicare\"\ndepends = \"libc6 (>= 2.39), libgcc-s1, libvulkan1\"\nsuggests = \"fwupd\"\n";

    #[test]
    fn libc6_floor_is_rewritten_in_depends_only() {
        let t = set_libc6_floor(META, (2, 43)).expect("rewrite");
        assert!(t.contains("depends = \"libc6 (>= 2.43), libgcc-s1, libvulkan1\""), "{t}");
        assert!(t.contains("suggests = \"fwupd\""));
        assert!(
            set_libc6_floor("[package.metadata.deb]\nname = \"x\"\n", (2, 43)).is_err(),
            "no depends line is an error"
        );
    }

    #[test]
    fn package_description_is_replaced_in_the_package_table() {
        let t = set_package_description(META, "Suite").expect("rewrite");
        assert!(t.starts_with("[package]\ndescription = \"Suite\"\n"), "{t}");
        assert!(set_package_description("[x]\ndescription = \"a\"\n", "b").is_err());
    }

    #[test]
    fn depends_floor_is_read_back() {
        assert_eq!(depends_libc6_floor("Depends: libc6 (>= 2.43), libgcc-s1"), Some((2, 43)));
        assert_eq!(depends_libc6_floor("Depends: libc6 (>= 2.9)"), Some((2, 9)));
        assert_eq!(depends_libc6_floor("Depends: libgcc-s1"), None);
    }
}
