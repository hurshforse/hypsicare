//! Small shared helpers: process running with logs and timeouts, hashing, paths, time.

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The repository root (the parent of `xtask/`).
pub(crate) fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// `target/` of the repository: where evidence and container build directories live regardless of
/// `CARGO_TARGET_DIR` (an engineer's private build directory).
pub(crate) fn repo_target() -> PathBuf {
    root().join("target")
}

/// The cargo target directory in effect.
pub(crate) fn cargo_target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(repo_target, PathBuf::from)
}

/// A `cargo` command.
pub(crate) fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

/// Removes the display variables so nothing started from here can open a window.
pub(crate) fn no_gui(cmd: &mut Command) -> &mut Command {
    cmd.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY")
}

/// `true` when `tool` is found on `PATH`.
pub(crate) fn have(tool: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
}

/// How a logged process ended.
pub(crate) struct Outcome {
    /// Exit code; `None` when killed by a signal or by the timeout.
    pub(crate) code: Option<i32>,
    /// Wall-clock seconds.
    pub(crate) secs: f64,
    /// The timeout fired and the process was killed.
    pub(crate) timed_out: bool,
}

impl Outcome {
    pub(crate) fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs `cmd` with stdout and stderr appended to `log`, killing it after `timeout`.
pub(crate) fn run_logged(cmd: &mut Command, log: &Path, timeout: Option<Duration>) -> Result<Outcome> {
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("open {}", log.display()))?;
    let err = out.try_clone()?;
    let started = Instant::now();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .with_context(|| format!("start {:?}", cmd.get_program()))?;
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if timeout.is_some_and(|t| started.elapsed() > t) {
            timed_out = true;
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    Ok(Outcome { code: status.code(), secs: started.elapsed().as_secs_f64(), timed_out })
}

/// Runs `cmd` to completion, streaming its output to this process, and fails on a non-zero exit.
pub(crate) fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("start {:?}", cmd.get_program()))?;
    if !status.success() {
        bail!("{:?} failed ({status})", cmd.get_program());
    }
    Ok(())
}

/// Runs `cmd` and returns its trimmed stdout; a non-zero exit is an error carrying stderr.
pub(crate) fn capture(cmd: &mut Command) -> Result<String> {
    let o = cmd.output().with_context(|| format!("start {:?}", cmd.get_program()))?;
    if !o.status.success() {
        bail!("{:?} failed ({}): {}", cmd.get_program(), o.status, String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Like [`capture`] but `None` when the tool is missing or fails.
pub(crate) fn try_capture(cmd: &mut Command) -> Option<String> {
    capture(cmd).ok().filter(|s| !s.is_empty())
}

/// The last `n` lines of a file, for showing why a step failed.
pub(crate) fn tail(path: &Path, n: usize) -> String {
    let text = fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Lowercase hex SHA-256 of a file.
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Current UTC time, RFC 3339.
pub(crate) fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".into())
}

/// `[workspace.package] version` of the repository.
pub(crate) fn workspace_version() -> Result<String> {
    let text = fs::read_to_string(root().join("Cargo.toml")).context("read Cargo.toml")?;
    let mut in_pkg = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[workspace.package]";
        } else if in_pkg && let Some(v) = t.strip_prefix("version").and_then(|r| r.trim().strip_prefix('=')) {
            return Ok(v.trim().trim_matches('"').to_string());
        }
    }
    Err(anyhow!("no [workspace.package] version in Cargo.toml"))
}

/// The package version: `HYPSICARE_PKG_VERSION` when set (upgrade tests), otherwise the workspace version.
pub(crate) fn package_version() -> Result<String> {
    match std::env::var("HYPSICARE_PKG_VERSION") {
        Ok(v) if !v.is_empty() => {
            if !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
                bail!("HYPSICARE_PKG_VERSION `{v}` may hold only letters, digits and dots");
            }
            Ok(v)
        }
        _ => workspace_version(),
    }
}

/// `SOURCE_DATE_EPOCH` from the environment, else the commit time of `HEAD`.
pub(crate) fn source_date_epoch() -> Result<String> {
    if let Ok(v) = std::env::var("SOURCE_DATE_EPOCH")
        && !v.is_empty()
    {
        return Ok(v);
    }
    capture(Command::new("git").current_dir(root()).args(["log", "-1", "--format=%ct"]))
        .context("git log for SOURCE_DATE_EPOCH")
}

/// Recursively removes and recreates `dir`.
pub(crate) fn fresh_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))
}

/// Seconds as `12.3 s` or `4.5 min`, for tables.
pub(crate) fn fmt_secs(s: f64) -> String {
    if s >= 90.0 { format!("{:.1} min", s / 60.0) } else { format!("{s:.1} s") }
}

/// Fails early when the filesystem holding `path` has less than `need_gib` GiB free: a full disk shows up
/// as linker "Bus error"s and truncated archives far from the cause.
pub(crate) fn require_free_space(path: &Path, need_gib: u64) -> Result<()> {
    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.ancestors().find(|p| p.exists()).map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    };
    let out = capture(Command::new("df").args(["-B1", "--output=avail"]).arg(&probe))?;
    let avail: u64 =
        out.lines().last().and_then(|l| l.trim().parse().ok()).context("could not read the free space from df")?;
    if avail < need_gib << 30 {
        bail!(
            "only {} GiB free on the filesystem of {}, need at least {need_gib} GiB (free space or remove old build directories under target/)",
            avail >> 30,
            probe.display()
        );
    }
    Ok(())
}
