//! `cargo xtask verify-install`: build, install, launch, upgrade and remove the packages in podman containers.
//!
//! Containers are rootless and limited in memory only (no CPU limit). Builds run in a container of the target
//! distribution (glibc, package tools) with the host's Rust toolchain and cargo registry mounted read-only
//! (a throw-away overlay for the registry), so nothing is installed on the host. The install test runs in a
//! second, clean container of the same image.

use crate::dist;
use crate::snapshot;
use crate::util::{self, repo_target, root};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

struct Distro {
    id: &'static str,
    image: &'static str,
    family: &'static str,
    /// Uses the packages another distro's container built (same package format and a glibc at least as new).
    build_from: Option<&'static str>,
}

const DISTROS: [Distro; 5] = [
    Distro { id: "fedora", image: "registry.fedoraproject.org/fedora:latest", family: "rpm", build_from: None },
    Distro { id: "debian", image: "docker.io/library/debian:stable", family: "deb", build_from: None },
    Distro { id: "ubuntu", image: "docker.io/library/ubuntu:latest", family: "deb", build_from: Some("debian") },
    Distro { id: "arch", image: "docker.io/archlinux/archlinux:latest", family: "arch", build_from: None },
    Distro { id: "cachyos", image: "docker.io/cachyos/cachyos:latest", family: "arch", build_from: Some("arch") },
];

const BUILD_MEM: &str = "10g";
const TEST_MEM: &str = "4g";

struct Ctx {
    base: PathBuf,
    versions: (String, String),
    epoch: String,
    toolchain: PathBuf,
    registry: PathBuf,
    logdir: PathBuf,
}

#[derive(Clone)]
struct Check {
    name: String,
    status: String,
    detail: String,
}

fn bump(v: &str) -> Result<String> {
    if let Ok(x) = std::env::var("HYPSICARE_UPGRADE_VERSION")
        && !x.is_empty()
    {
        return Ok(x);
    }
    let mut parts: Vec<u64> = v.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    match parts.last_mut() {
        Some(l) => *l += 1,
        None => bail!("cannot bump version `{v}`"),
    }
    Ok(parts.iter().map(u64::to_string).collect::<Vec<_>>().join("."))
}

fn podman_ok(args: &[&str]) -> bool {
    Command::new("podman").args(args).output().is_ok_and(|o| o.status.success())
}

fn volume(host: &Path, ctr: &str, opt: &str) -> String {
    format!("{}:{ctr}:{opt}", host.display())
}

/// Fixes ownership of files a container created as a sub-uid (the Arch builder user), so the host user can
/// delete them later.
fn reclaim(dir: &Path) {
    let _ = Command::new("podman").args(["unshare", "chown", "-R", "0:0"]).arg(dir).output();
}

fn ensure_image(image: &str, log: &Path) -> Result<()> {
    if podman_ok(&["image", "exists", image]) {
        return Ok(());
    }
    let o = util::run_logged(Command::new("podman").args(["pull", image]), log, Some(Duration::from_secs(1200)))?;
    if !o.ok() {
        bail!("cannot pull {image}: {}", util::tail(log, 3));
    }
    Ok(())
}

fn builder_image(d: &Distro, ctx: &Ctx) -> Result<String> {
    let tag = format!("localhost/hypsicare-pkg-build-{}", d.id);
    if podman_ok(&["image", "exists", &tag]) {
        return Ok(tag);
    }
    let run = match d.family {
        "rpm" => {
            "dnf install -y gcc make pkgconf-pkg-config rpm-build zstd desktop-file-utils libappstream-glib binutils git file && dnf clean all"
        }
        "deb" => {
            "apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends gcc libc6-dev make pkg-config ca-certificates zstd binutils git file && rm -rf /var/lib/apt/lists/*"
        }
        _ => "pacman -Syu --noconfirm --needed base-devel git zstd binutils pkgconf file && pacman -Scc --noconfirm",
    };
    let dir = ctx.base.join(d.id).join("image");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("Containerfile"), format!("FROM {}\nRUN {run}\n", d.image))?;
    let log = ctx.logdir.join(format!("raw/{}.image.log", d.id));
    let _ = fs::remove_file(&log);
    let o = util::run_logged(
        Command::new("podman").args(["build", "-t", &tag, "-f"]).arg(dir.join("Containerfile")).arg(&dir),
        &log,
        Some(Duration::from_secs(1800)),
    )?;
    if !o.ok() {
        bail!("building the {} build image failed:\n{}", d.id, util::tail(&log, 15));
    }
    Ok(tag)
}

pub(crate) fn glibc_tuple(s: &str) -> Option<(u32, u32)> {
    let v = s.strip_prefix("GLIBC_")?;
    let mut it = v.split('.');
    Some((it.next()?.parse().ok()?, it.next().unwrap_or("0").parse().ok()?))
}

/// Builds the packages of `d` for both versions and records what was measured in `checks`. Fails when the
/// build fails.
fn build(d: &Distro, ctx: &Ctx, snaps: &BTreeMap<String, PathBuf>, checks: &mut Vec<Check>) -> Result<()> {
    let image = builder_image(d, ctx)?;
    let ddir = ctx.base.join(d.id);
    let (target, out) = (ddir.join("target"), ddir.join("out"));
    fs::create_dir_all(&target)?;
    fs::create_dir_all(&out)?;
    let log = ctx.logdir.join(format!("raw/{}.build.log", d.id));
    let _ = fs::remove_file(&log);
    let name = format!("hypsicare-build-{}", d.id);
    let jobs = std::thread::available_parallelism().map_or(8, |n| n.get());
    let _ = Command::new("podman").args(["rm", "-f", &name]).output();
    println!(
        "verify-install[{}]: building packages in {} (no cpu limit, {jobs} jobs, memory {BUILD_MEM}); log {}",
        d.id,
        image,
        log.display()
    );
    let mut cmd = Command::new("podman");
    cmd.args(["run", "--rm", "--name", &name, "--security-opt", "label=disable", "--memory", BUILD_MEM])
        .arg("-e")
        .arg(format!("JOBS={jobs}"))
        .arg("-e")
        .arg(format!("SOURCE_DATE_EPOCH={}", ctx.epoch))
        .arg("-v")
        .arg(volume(&ctx.base.join("srctar"), "/srctar", "ro"))
        .arg("-v")
        .arg(volume(&ctx.toolchain, "/toolchain", "ro"))
        .arg("-v")
        .arg(volume(&ctx.registry, "/cargo-reg", "O"))
        .arg("-v")
        .arg(volume(&target, "/target", "rw"))
        .arg("-v")
        .arg(volume(&out, "/out", "rw"))
        .arg("-v")
        .arg(volume(&root().join("packaging/verify"), "/verify", "ro"))
        .arg(&image)
        .args(["sh", "/verify/build-in-container.sh", d.family, &ctx.versions.0, &ctx.versions.1]);
    let o = util::run_logged(&mut cmd, &log, Some(Duration::from_secs(5400)))?;
    reclaim(&target);
    reclaim(&out);
    if !o.ok() {
        checks.push(Check {
            name: "build".into(),
            status: "FAIL".into(),
            detail: format!("container build exited {:?}: {}", o.code, util::tail(&log, 6).replace('\n', " | ")),
        });
        bail!("build failed for {}", d.id);
    }
    checks.push(Check {
        name: "build".into(),
        status: "PASS".into(),
        detail: format!("packages built in the {} container in {}", d.id, util::fmt_secs(o.secs)),
    });
    let text = fs::read_to_string(&log).unwrap_or_default();
    for l in text.lines().filter(|l| l.starts_with("BUILD|toolchain")) {
        checks.push(Check {
            name: "build-toolchain".into(),
            status: "INFO".into(),
            detail: l.trim_start_matches("BUILD|toolchain|").replace('|', ", "),
        });
    }
    // The glibc each binary needs, from the objdump run in the container.
    let mut worst: (u32, u32) = (0, 0);
    let mut seen = false;
    for l in text.lines().filter(|l| l.starts_with("BUILD|glibc-floor|")) {
        if let Some(g) = l.rsplit('|').next().and_then(glibc_tuple) {
            seen = true;
            worst = worst.max(g);
        }
    }
    if seen {
        checks.push(Check {
            name: "glibc-floor".into(),
            status: "INFO".into(),
            detail: format!("binaries need glibc {}.{} or newer", worst.0, worst.1),
        });
    } else {
        checks.push(Check {
            name: "glibc-floor".into(),
            status: "GAP".into(),
            detail: "the build container could not measure the glibc the binaries need".into(),
        });
    }
    // The generic tarball (every family) and the deb are assembled on the host around the binaries the
    // container built, so they are as portable as the native packages and are what the install test uses.
    let v0 = &ctx.versions.0;
    for v in [&ctx.versions.0, &ctx.versions.1] {
        let vout = out.join(v);
        let snap = &snaps[v.as_str()];
        if v == v0 {
            let (tar, _) = dist::tarball(snap, &vout.join("dist"), &vout, v, &ctx.epoch)
                .with_context(|| format!("assemble the {v} generic tarball from the container-built binaries"))?;
            checks.push(Check {
                name: "tarball-assembled".into(),
                status: "INFO".into(),
                detail: format!(
                    "{} (install.sh and uninstall.sh around the binaries built in the container)",
                    tar.file_name().unwrap_or_default().to_string_lossy()
                ),
            });
        }
        if d.family == "deb" {
            let (deb, declared) = dist::binary_deb(snap, &vout, &vout, &ctx.epoch)
                .with_context(|| format!("assemble the {v} deb from the container-built binaries"))?;
            // What the finished deb says in its control file must not understate what the binaries need.
            let in_deb = dist::deb_libc6_floor(&deb)?;
            let (st, why) = if !seen {
                ("GAP", "glibc need not measured in the container".to_string())
            } else if in_deb < worst || in_deb != declared {
                (
                    "FAIL",
                    format!(
                        "binaries need GLIBC_{}.{} but the deb declares libc6 (>= {}.{})",
                        worst.0, worst.1, in_deb.0, in_deb.1
                    ),
                )
            } else {
                (
                    "PASS",
                    format!(
                        "binaries need glibc {}.{}; the deb declares libc6 (>= {}.{})",
                        worst.0, worst.1, in_deb.0, in_deb.1
                    ),
                )
            };
            checks.push(Check { name: format!("deb-libc6-depends-{v}"), status: st.into(), detail: why });
            checks.push(Check {
                name: "deb-assembled".into(),
                status: "INFO".into(),
                detail: format!(
                    "{} (cargo-deb on the host around binaries built in the container)",
                    deb.file_name().unwrap_or_default().to_string_lossy()
                ),
            });
        }
    }
    Ok(())
}

/// A `test()` that returned an error must show up in the results: an image that could not be pulled is
/// already recorded as SKIPPED, anything else (podman could not start, log I/O failed) becomes a FAIL.
fn record_test_error(checks: &mut Vec<Check>, e: &anyhow::Error) {
    if !checks.iter().any(|c| c.name == "image" && c.status == "SKIPPED") {
        checks.push(Check {
            name: "test-run".into(),
            status: "FAIL".into(),
            detail: format!("the install test could not run: {e:#}"),
        });
    }
}

/// Copies the packages built in the container of `d` for the release version into
/// `target/dist/<version>/<distro>/` with a SHA256SUMS file: these are the portable ones.
fn publish(d: &Distro, ctx: &Ctx) -> Result<()> {
    let from = ctx.base.join(d.id).join("out").join(&ctx.versions.0);
    let to = repo_target().join("dist").join(&ctx.versions.0).join(d.id);
    util::fresh_dir(&to)?;
    for e in fs::read_dir(&from)? {
        let p = e?.path();
        if p.is_file() {
            fs::copy(&p, to.join(p.file_name().unwrap_or_default()))?;
        }
    }
    dist::sums(&to)
}

fn test(d: &Distro, ctx: &Ctx, pkgs_from: &str, checks: &mut Vec<Check>) -> Result<()> {
    if let Err(e) = ensure_image(d.image, &ctx.logdir.join(format!("raw/{}.pull.log", d.id))) {
        checks.push(Check { name: "image".into(), status: "SKIPPED".into(), detail: format!("{e:#}") });
        bail!("image unavailable");
    }
    let out = ctx.base.join(pkgs_from).join("out");
    let log = ctx.logdir.join(format!("raw/{}.test.log", d.id));
    let _ = fs::remove_file(&log);
    let name = format!("hypsicare-test-{}", d.id);
    let _ = Command::new("podman").args(["rm", "-f", &name]).output();
    println!(
        "verify-install[{}]: install/launch/upgrade/remove test in a clean {} container; log {}",
        d.id,
        d.image,
        log.display()
    );
    let mut cmd = Command::new("podman");
    cmd.args(["run", "--rm", "--name", &name, "--security-opt", "label=disable", "--memory", TEST_MEM])
        .arg("-v")
        .arg(volume(&out, "/pkgs", "ro"))
        .arg("-v")
        .arg(volume(&root().join("packaging/verify"), "/verify", "ro"))
        .arg(d.image)
        .args(["sh", "/verify/install-test.sh", d.family, &ctx.versions.0, &ctx.versions.1]);
    let o = util::run_logged(&mut cmd, &log, Some(Duration::from_secs(2400)))?;
    let text = fs::read_to_string(&log).unwrap_or_default();
    let mut ended = false;
    for l in text.lines().filter(|l| l.starts_with("RESULT|")) {
        let mut p = l.splitn(4, '|');
        let (_, name, status, detail) = (p.next(), p.next(), p.next(), p.next());
        if let (Some(n), Some(s)) = (name, status) {
            ended |= n == "end";
            checks.push(Check { name: n.into(), status: s.into(), detail: detail.unwrap_or("").into() });
        }
    }
    if !o.ok() || !ended {
        checks.push(Check {
            name: "test-run".into(),
            status: "FAIL".into(),
            detail: format!(
                "container exited {:?}{}; last output: {}",
                o.code,
                if o.timed_out { " (timed out)" } else { "" },
                util::tail(&log, 4).replace('\n', " | ")
            ),
        });
    }
    Ok(())
}

/// Status of one column of the table: FAIL beats SKIPPED beats GAP beats PASS; INFO lines do not count.
fn group(checks: &[Check], pred: impl Fn(&str) -> bool) -> &'static str {
    let sel: Vec<&Check> = checks.iter().filter(|c| pred(&c.name) && c.status != "INFO").collect();
    if sel.is_empty() {
        "no data"
    } else if sel.iter().any(|c| c.status == "FAIL") {
        "FAIL"
    } else if sel.iter().any(|c| c.status == "SKIPPED") {
        "SKIPPED"
    } else if sel.iter().any(|c| c.status == "GAP") {
        "PASS with gap"
    } else {
        "PASS"
    }
}

/// The verdict for one distribution. PASS needs the install test to have run to its end (`end` check):
/// a distribution whose test never ran (image unavailable, container could not start, script aborted)
/// is SKIPPED or FAIL, never PASS.
fn overall(checks: &[Check]) -> &'static str {
    let any = |s: &str| checks.iter().any(|c| c.status == s);
    if any("FAIL") {
        "FAIL"
    } else if any("SKIPPED") {
        "SKIPPED"
    } else if !checks.iter().any(|c| c.name == "end") {
        "FAIL"
    } else if any("GAP") {
        "PASS with gaps"
    } else {
        "PASS"
    }
}

fn summarize(d: &Distro, checks: Vec<Check>, build_note: &str) -> Value {
    let install = |n: &str| {
        matches!(
            n,
            "install"
                | "binaries-modes"
                | "helper-not-setuid"
                | "not-writable-by-others"
                | "polkit-paths"
                | "icons"
                | "ldd"
                | "licence-doc"
                | "notices-doc"
                | "unit-exec"
                | "unit-not-enabled"
                | "desktop-file-validate"
                | "appstream-validate"
                | "clean-image"
                | "man-page"
                | "glibc-vs-image"
                | "no-file-capabilities"
                | "image"
                | "test-run"
                | "abort"
        ) || n.starts_with("file:")
            || n.starts_with("tarball-")
    };
    let launch = |n: &str| {
        matches!(
            n,
            "gui-version"
                | "daemon-version"
                | "mcp-version"
                | "helper-version"
                | "daemon-once"
                | "mcp-roundtrip"
                | "helper-capabilities"
                | "helper-class-enforced"
                | "gui-screenshot"
        )
    };
    let build_group = match group(&checks, |n| n == "build" || n == "glibc-floor" || n.starts_with("deb-libc6")) {
        "no data" if build_note.contains("reused") => "reused",
        g => g,
    };
    let groups = json!({
        "build": build_group,
        "install": group(&checks, install),
        "launch": group(&checks, launch),
        "upgrade": group(&checks, |n| n.starts_with("upgrade-")),
        "removal": group(&checks, |n| n.starts_with("remove")),
    });
    let overall = overall(&checks);
    json!({
        "id": d.id, "image": d.image, "image_id": image_id(d.image), "family": d.family, "packages_built_in": build_note,
        "overall": overall, "groups": groups,
        "checks": checks.iter().map(|c| json!({"name": c.name, "status": c.status, "detail": c.detail})).collect::<Vec<_>>(),
    })
}

/// Short id of the local image that was tested (the base images are tags, not pinned: this records which
/// content a result refers to).
fn image_id(image: &str) -> String {
    util::try_capture(Command::new("podman").args(["image", "inspect", "--format", "{{.Id}}", image]))
        .map_or_else(|| "unknown".to_string(), |id| id.chars().take(12).collect())
}

fn markdown(results: &[Value], versions: &(String, String), prov: &snapshot::Provenance) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# Install verification\n\nGenerated {}. Upgrade path {} to {}. Sources: commit `{}`{}.\n",
        util::now_rfc3339(),
        versions.0,
        versions.1,
        prov.commit,
        if prov.dirty.is_empty() {
            " (packaging layer clean)".to_string()
        } else {
            format!(" (DIRTY: {})", prov.dirty.join(", "))
        }
    );
    let _ = writeln!(
        s,
        "| distro | image (digest) | packages built in | build | install | launch | upgrade | removal | overall |\n|---|---|---|---|---|---|---|---|---|"
    );
    for r in results {
        let image_cell = format!("{} ({})", r["image"].as_str().unwrap_or(""), r["image_id"].as_str().unwrap_or("?"));
        let g = |k: &str| r["groups"][k].as_str().unwrap_or("-").to_string();
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} | {} | {} | **{}** |",
            r["id"].as_str().unwrap_or(""),
            image_cell,
            r["packages_built_in"].as_str().unwrap_or(""),
            g("build"),
            g("install"),
            g("launch"),
            g("upgrade"),
            g("removal"),
            r["overall"].as_str().unwrap_or("")
        );
    }
    let _ = writeln!(s, "\n## Failures and gaps\n");
    let mut any = false;
    for r in results {
        for c in r["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| matches!(c["status"].as_str(), Some("FAIL" | "GAP" | "SKIPPED")))
        {
            any = true;
            let _ = writeln!(
                s,
                "- {} / {}: {} ({})",
                r["id"].as_str().unwrap_or(""),
                c["name"].as_str().unwrap_or(""),
                c["status"].as_str().unwrap_or(""),
                c["detail"].as_str().unwrap_or("")
            );
        }
    }
    if !any {
        let _ = writeln!(s, "None.");
    }
    let _ = writeln!(s, "\n## Every check\n");
    for r in results {
        let _ = writeln!(s, "### {}\n", r["id"].as_str().unwrap_or(""));
        for c in r["checks"].as_array().into_iter().flatten() {
            let _ = writeln!(
                s,
                "- {} {}: {}",
                c["status"].as_str().unwrap_or(""),
                c["name"].as_str().unwrap_or(""),
                c["detail"].as_str().unwrap_or("")
            );
        }
        s.push('\n');
    }
    s
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    if !util::have("podman") {
        bail!("podman is not installed");
    }
    let wanted: Vec<&Distro> = if args.is_empty() {
        DISTROS.iter().collect()
    } else {
        args.iter()
            .map(|a| {
                DISTROS
                    .iter()
                    .find(|d| d.id == a)
                    .with_context(|| format!("unknown distro `{a}` (fedora, debian, ubuntu, arch, cachyos)"))
            })
            .collect::<Result<_>>()?
    };
    util::require_free_space(&repo_target(), 12)?;
    let v0 = util::workspace_version()?;
    let v1 = bump(&v0)?;
    let epoch = util::source_date_epoch()?;
    let base = repo_target().join("containers");
    let logdir = repo_target().join("evidence/install");
    fs::create_dir_all(logdir.join("raw"))?;
    snapshot::require_notices()?;
    let prov = snapshot::require_clean()?;
    let toolchain =
        PathBuf::from(util::capture(Command::new("rustc").current_dir(root()).args(["--print", "sysroot"]))?);
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .context("no CARGO_HOME or HOME")?;
    let ctx = Ctx {
        base: base.clone(),
        versions: (v0.clone(), v1.clone()),
        epoch: epoch.clone(),
        toolchain,
        registry: home.join("registry"),
        logdir: logdir.clone(),
    };

    // Sources: committed tree + packaging layer, once per version.
    let mut snaps = BTreeMap::new();
    fs::create_dir_all(base.join("srctar"))?;
    for v in [&v0, &v1] {
        let dir = base.join(format!("src-{v}"));
        snapshot::make(&dir, v)?;
        dist::source_tarball(&dir, &base.join("srctar"), v, &epoch)?;
        snaps.insert(v.clone(), dir);
    }
    println!("verify-install: versions {v0} -> {v1}, toolchain {}", ctx.toolchain.display());

    let mut built: BTreeMap<&str, Result<(), String>> = BTreeMap::new();
    let mut all: Vec<Value> = Vec::new();
    for d in wanted {
        let mut checks = Vec::new();
        let source = d.build_from.unwrap_or(d.id);
        let src_distro = DISTROS.iter().find(|x| x.id == source).context("distro table")?;
        if !built.contains_key(source) {
            let mut bchecks = Vec::new();
            let r = build(src_distro, &ctx, &snaps, &mut bchecks).map_err(|e| format!("{e:#}"));
            if source == d.id {
                checks.extend(bchecks);
            } else {
                // The builder distro's own entry (if it is also requested) records its build; here we note the reuse.
                checks.extend(bchecks.into_iter().filter(|c| c.name == "glibc-floor" || c.name == "build").map(
                    |mut c| {
                        c.name = format!("{}-{}", source, c.name);
                        c
                    },
                ));
            }
            built.insert(source, r);
        } else if source != d.id {
            checks.push(Check {
                name: format!("{source}-build"),
                status: "INFO".into(),
                detail: format!("reusing the packages built in the {source} container"),
            });
        }
        match built.get(source) {
            Some(Ok(())) => {
                if source == d.id {
                    publish(d, &ctx)?;
                }
                if source != d.id {
                    checks.push(Check { name: "packages-from".into(), status: "INFO".into(), detail: format!("installs the packages built in the {source} container (same format, glibc not newer than this image's)") });
                }
                if let Err(e) = test(d, &ctx, source, &mut checks) {
                    record_test_error(&mut checks, &e);
                }
            }
            Some(Err(e)) => checks.push(Check { name: "build".into(), status: "FAIL".into(), detail: e.clone() }),
            None => {}
        }
        // Distro log = build + test logs.
        let mut full = format!("=== {} ({}) ===\n", d.id, d.image);
        for part in ["image", "pull", "build", "test"] {
            let p = logdir.join(format!("raw/{}.{part}.log", if part == "build" { source } else { d.id }));
            if let Ok(t) = fs::read_to_string(&p) {
                let _ = write!(full, "\n--- {part} ---\n{t}");
            }
        }
        fs::write(logdir.join(format!("{}.log", d.id)), full)?;
        let note = if source == d.id { format!("{} container", d.id) } else { format!("{source} container (reused)") };
        let summary = summarize(d, checks, &note);
        println!("verify-install[{}]: {}", d.id, summary["overall"].as_str().unwrap_or("?"));
        all.push(summary);
        // Results so far are always on disk, so an interrupted run leaves a usable table.
        write_results(&logdir, &all, &ctx.versions, &prov)?;
    }
    let count = |v: &str| all.iter().filter(|r| r["overall"] == v).count();
    let (failed, skipped) = (count("FAIL"), count("SKIPPED"));
    println!("verify-install: results in {}", logdir.display());
    if failed + skipped > 0 {
        bail!("{failed} distro(s) failed, {skipped} skipped (not every distribution was verified)");
    }
    Ok(())
}

fn write_results(dir: &Path, all: &[Value], versions: &(String, String), prov: &snapshot::Provenance) -> Result<()> {
    fs::write(
        dir.join("results.json"),
        serde_json::to_string_pretty(&json!({
            "generated": util::now_rfc3339(), "from": versions.0, "to": versions.1,
            "commit": prov.commit, "dirty_paths": prov.dirty, "distros": all,
        }))? + "\n",
    )?;
    fs::write(dir.join("results.md"), markdown(all, versions, prov))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_raises_the_last_component() {
        // HYPSICARE_UPGRADE_VERSION is not set in the test environment.
        if std::env::var_os("HYPSICARE_UPGRADE_VERSION").is_none() {
            assert_eq!(bump("0.1.0").expect("bump"), "0.1.1");
            assert_eq!(bump("1.9.9").expect("bump"), "1.9.10");
        }
    }

    #[test]
    fn glibc_symbol_versions_parse_and_order() {
        assert_eq!(glibc_tuple("GLIBC_2.34"), Some((2, 34)));
        assert_eq!(glibc_tuple("GLIBC_2"), Some((2, 0)));
        assert_eq!(glibc_tuple("GCC_3.0"), None);
        assert!(glibc_tuple("GLIBC_2.9") < glibc_tuple("GLIBC_2.34"), "numeric, not textual, order");
    }

    #[test]
    fn group_status_prefers_failure_over_gap_over_pass() {
        let c = |n: &str, s: &str| Check { name: n.into(), status: s.into(), detail: String::new() };
        let checks =
            vec![c("upgrade-a", "PASS"), c("upgrade-b", "GAP"), c("remove", "PASS"), c("upgrade-note", "INFO")];
        assert_eq!(group(&checks, |n| n.starts_with("upgrade-")), "PASS with gap");
        assert_eq!(group(&checks, |n| n == "remove"), "PASS");
        assert_eq!(group(&checks, |n| n == "nothing"), "no data");
        let checks = vec![c("upgrade-a", "FAIL"), c("upgrade-b", "GAP")];
        assert_eq!(group(&checks, |n| n.starts_with("upgrade-")), "FAIL");
    }

    fn chk(n: &str, s: &str) -> Check {
        Check { name: n.into(), status: s.into(), detail: String::new() }
    }

    #[test]
    fn a_distro_whose_test_never_ran_is_not_a_pass() {
        // Ubuntu or CachyOS after a shared builder: the image could not be pulled.
        let skipped = vec![chk("debian-build", "INFO"), chk("packages-from", "INFO"), chk("image", "SKIPPED")];
        assert_eq!(overall(&skipped), "SKIPPED");
        assert_eq!(group(&skipped, |n| n == "image"), "SKIPPED");
        // Run alone: the copied builder entries add up but there is still no `end`.
        let alone = vec![chk("debian-build", "PASS"), chk("debian-glibc-floor", "INFO"), chk("image", "SKIPPED")];
        assert_eq!(overall(&alone), "SKIPPED");
        // Nothing failed, nothing skipped, but the script never reached its end.
        assert_eq!(overall(&[chk("build", "PASS"), chk("install", "PASS")]), "FAIL");
        assert_eq!(overall(&[chk("build", "PASS")]), "FAIL");
        assert_eq!(overall(&[]), "FAIL");
        assert_eq!(overall(&[chk("end", "INFO"), chk("install", "PASS")]), "PASS");
        assert_eq!(overall(&[chk("end", "INFO"), chk("install", "GAP")]), "PASS with gaps");
        assert_eq!(overall(&[chk("end", "INFO"), chk("remove", "FAIL"), chk("image", "SKIPPED")]), "FAIL");
    }

    #[test]
    fn a_test_that_could_not_run_is_recorded() {
        let mut c = vec![chk("packages-from", "INFO")];
        record_test_error(&mut c, &anyhow::anyhow!("podman not found"));
        assert!(c.iter().any(|x| x.name == "test-run" && x.status == "FAIL"), "spawn failure becomes a FAIL");
        assert_eq!(overall(&c), "FAIL");
        // A skipped image already explains itself: no second entry.
        let mut c = vec![chk("image", "SKIPPED")];
        record_test_error(&mut c, &anyhow::anyhow!("image unavailable"));
        assert_eq!(c.len(), 1);
    }

    fn sh_lib(path_dir: &Path, script: &str) -> String {
        let lib = root().join("packaging/verify/lib.sh");
        let o = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(". {}; {script}", lib.display()))
            .env("PATH", format!("{}:/usr/bin:/bin", path_dir.display()))
            .env_remove("DISPLAY")
            .output()
            .expect("sh");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn stub(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).expect("write stub");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn screenshot_failure_is_a_gap_only_without_a_software_adapter() {
        fs::create_dir_all(repo_target()).expect("target");
        let dir = tempfile::tempdir_in(repo_target()).expect("tempdir");
        let d = dir.path();
        // vulkaninfo finds nothing (a stub first on PATH, so the host's own does not matter): environment gap.
        stub(d, "vulkaninfo", "exit 1");
        assert_eq!(sh_lib(d, "screenshot_verdict 1 0 'no suitable adapter'"), "GAP");
        // The same text with a working software adapter is a regression: FAIL.
        stub(d, "vulkaninfo", "echo 'deviceName = llvmpipe (LLVM 19)'");
        assert_eq!(sh_lib(d, "screenshot_verdict 1 0 'panic: request_adapter failed'"), "FAIL");
        assert_eq!(sh_lib(d, "screenshot_verdict 0 1 ''"), "PASS");
        // vulkaninfo that finds no driver (the CachyOS case): gap again.
        stub(d, "vulkaninfo", "echo 'Found no drivers!'; exit 1");
        assert_eq!(sh_lib(d, "screenshot_verdict 1 0 'no suitable adapter'"), "GAP");
        // A failure that is not about the adapter is never excused.
        assert_eq!(sh_lib(d, "screenshot_verdict 101 0 'panicked at overview.rs'"), "FAIL");
    }

    #[test]
    fn ldd_errors_and_special_bits_are_failures() {
        fs::create_dir_all(repo_target()).expect("target");
        let dir = tempfile::tempdir_in(repo_target()).expect("tempdir");
        let d = dir.path();
        stub(d, "ldd", "echo 'ldd: boom' >&2; exit 3");
        assert_eq!(sh_lib(d, "ldd_verdict /bin/sh"), "ldd-failed:3");
        stub(d, "ldd", "echo '\tlibfoo.so => not found'");
        assert_eq!(sh_lib(d, "ldd_verdict /bin/sh"), "not-found");
        stub(d, "ldd", "echo '\tlibc.so.6 => /lib/libc.so.6'");
        assert_eq!(sh_lib(d, "ldd_verdict /bin/sh"), "ok");
        // find that cannot read its argument must not read as "no setuid file".
        assert_eq!(sh_lib(d, "special_bits /definitely/not/here >/dev/null && echo clean || echo failed"), "failed");
        let f = d.join("bin");
        fs::write(&f, "x").expect("write");
        let _ = Command::new("chmod").arg("4755").arg(&f).status();
        assert!(sh_lib(d, &format!("special_bits {}", f.display())).ends_with("bin"));
    }

    #[test]
    fn glibc_floor_is_compared_with_the_image() {
        let d = std::env::temp_dir();
        assert_eq!(sh_lib(&d, "glibc_verdict 2.39 2.41"), "ok");
        assert_eq!(sh_lib(&d, "glibc_verdict 2.41 2.41"), "ok");
        assert_eq!(sh_lib(&d, "glibc_verdict 2.43 2.41"), "too-new");
        assert_eq!(sh_lib(&d, "glibc_verdict 2.9 2.34"), "ok", "numeric, not textual, order");
        assert_eq!(sh_lib(&d, "glibc_verdict '' 2.41"), "unknown");
    }
}
