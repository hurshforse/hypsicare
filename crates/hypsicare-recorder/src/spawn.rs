//! Starting `hypsicared` as a detached background process, and the systemd user unit.

use crate::client::{DaemonProbe, probe_with_timeout};
use crate::error::RecorderError;
use hypsicare_core::Paths;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Name of the daemon binary.
pub const DAEMON_BINARY: &str = "hypsicared";

/// Name of the log file in the state directory that a detached daemon writes to.
pub const LOG_FILE: &str = "hypsicared.log";

/// How to start the daemon.
#[derive(Debug, Clone)]
pub struct SpawnOptions {
    /// Path of the `hypsicared` binary; `None` looks next to the current executable, then on `PATH`.
    pub exe: Option<PathBuf>,
    /// Extra arguments for `hypsicared run` (for example `--interval 500ms`).
    pub extra_args: Vec<String>,
    /// Extra environment variables for the child (for example `HYPSICARE_HOME` in tests).
    pub env: Vec<(String, String)>,
    /// How long to wait for the daemon to answer on its socket.
    pub ready_timeout: Duration,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self { exe: None, extra_args: Vec::new(), env: Vec::new(), ready_timeout: Duration::from_secs(10) }
    }
}

/// What [`spawn_detached`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnOutcome {
    /// A daemon was already running; nothing was started.
    AlreadyRunning,
    /// A new daemon answers on its socket.
    Started {
        /// Its process id.
        pid: u32,
        /// The log file its output goes to.
        log: PathBuf,
    },
}

fn locate_exe(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent()
    {
        let sibling = dir.join(DAEMON_BINARY);
        if sibling.is_file() {
            return sibling;
        }
        // `cargo test` runs from `target/<profile>/deps`; the binary sits one level up.
        if let Some(up) = dir.parent() {
            let cand = up.join(DAEMON_BINARY);
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from(DAEMON_BINARY)
}

/// Starts `hypsicared` as a background process that survives the caller: standard input from `/dev/null`,
/// output appended to `<state>/hypsicared.log`, its own session (`setsid`, done by the child as its first
/// act, so no `unsafe` is needed here), and the single-instance lock decides if a second one may exist.
///
/// Returns [`SpawnOutcome::AlreadyRunning`] without starting anything if a daemon already answers.
///
/// # Errors
/// [`RecorderError::Spawn`] if the binary cannot be started or the daemon does not answer in time (the
/// message names the log file).
pub fn spawn_detached(paths: &Paths, opts: &SpawnOptions) -> Result<SpawnOutcome, RecorderError> {
    if matches!(probe_with_timeout(paths, Duration::from_secs(1)), DaemonProbe::Running(_)) {
        return Ok(SpawnOutcome::AlreadyRunning);
    }
    paths.ensure_dirs()?;
    let log_path = paths.state_dir().join(LOG_FILE);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|e| RecorderError::io(format!("cannot open the log file {}", log_path.display()), e))?;
    let log2 = log.try_clone().map_err(|e| RecorderError::io("cannot duplicate the log file handle", e))?;
    let exe = locate_exe(opts.exe.as_deref());
    let mut cmd = Command::new(&exe);
    cmd.arg("run").arg("--daemonized").args(&opts.extra_args);
    for (k, v) in &opts.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::from(log)).stderr(Stdio::from(log2));
    let mut child = cmd.spawn().map_err(|e| RecorderError::Spawn(format!("{}: {e}", exe.display())))?;
    let pid = child.id();
    let deadline = Instant::now() + opts.ready_timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A second instance that lost the race for the lock exits with a message: that is fine if
                // the winner answers.
                if matches!(probe_with_timeout(paths, Duration::from_secs(1)), DaemonProbe::Running(_)) {
                    return Ok(SpawnOutcome::AlreadyRunning);
                }
                return Err(RecorderError::Spawn(format!(
                    "{} exited with {status} right after starting; see {}",
                    exe.display(),
                    log_path.display()
                )));
            }
            Ok(None) => {}
            Err(e) => return Err(RecorderError::Spawn(format!("cannot wait for {}: {e}", exe.display()))),
        }
        if matches!(probe_with_timeout(paths, Duration::from_millis(500)), DaemonProbe::Running(_)) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(RecorderError::Spawn(format!(
                "{} (pid {pid}) did not answer on its control socket within {:?}; see {}",
                exe.display(),
                opts.ready_timeout,
                log_path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // Reap the child when it eventually exits so a long-lived caller does not accumulate a zombie.
    let _ = std::thread::Builder::new().name("hyp-reap".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(SpawnOutcome::Started { pid, log: log_path })
}

/// Quotes `arg` for an `ExecStart=` line: systemd expands `%` and `$` specifiers and splits on spaces.
fn exec_quote(arg: &str) -> String {
    let needs =
        arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | '%' | ';'));
    let mut s = String::new();
    for c in arg.chars() {
        match c {
            '%' => s.push_str("%%"),
            '$' => s.push_str("$$"),
            '\\' => s.push_str("\\\\"),
            '"' => s.push_str("\\\""),
            _ => s.push(c),
        }
    }
    if needs { format!("\"{s}\"") } else { s }
}

/// Text of the systemd **user** unit that runs the recorder (`hypsicared.service`), for packaging.
///
/// `exe` is the installed path of the `hypsicared` binary. The daemon does not need systemd; the unit is
/// a convenience for people who want it started with their session.
#[must_use]
pub fn systemd_user_unit(exe: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Hypsicare background recorder\n\
         Documentation=man:hypsicared(1)\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exe} run\n\
         # systemd's SIGTERM ends the session (as Signal, or Shutdown while the system goes down). Exit 2 is a\n\
         # usage error, 3 means another recorder already runs, 4 a stop with problems: none of them is retried.\n\
         Restart=on-failure\n\
         RestartPreventExitStatus=2 3 4\n\
         RestartSec=5\n\
         TimeoutStopSec=20\n\
         KillMode=mixed\n\
         Nice=10\n\
         IOSchedulingClass=idle\n\
         NoNewPrivileges=yes\n\
         LockPersonality=yes\n\
         RestrictRealtime=yes\n\
         RestrictSUIDSGID=yes\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe = exec_quote(&exe.to_string_lossy())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_has_the_required_sections_and_quotes_paths() {
        let u = systemd_user_unit(Path::new("/usr/bin/hypsicared"));
        assert!(u.contains("[Unit]") && u.contains("[Service]") && u.contains("[Install]"));
        assert!(u.contains("ExecStart=/usr/bin/hypsicared run\n"));
        assert!(u.contains("WantedBy=default.target"));
        // The stop reason comes from systemd's SIGTERM, not from a client request (which is always a clean stop).
        assert!(!u.contains("ExecStop"), "{u}");
        assert!(u.contains("RestartPreventExitStatus=2 3 4"), "{u}");
        let q = systemd_user_unit(Path::new("/opt/my apps/100%/hypsicared"));
        assert!(q.contains("ExecStart=\"/opt/my apps/100%%/hypsicared\" run\n"), "{q}");
        assert_eq!(exec_quote("a$b"), "\"a$$b\"");
    }
}
