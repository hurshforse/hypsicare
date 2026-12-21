//! External commands: the [`CommandRunner`] trait, [`RealCommandRunner`] and the
//! [`ScriptedCommandRunner`] fake.
//!
//! Contract rule 7: external tools are spawned with explicit argv arrays, never through a shell,
//! and their output is untrusted data. Absent tools yield `Unavailable::ServiceAbsent`.

use crate::availability::{Missing, Unavailable};
use crate::cancel::CancelToken;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default output cap per stream (4 MiB).
pub const DEFAULT_OUTPUT_CAP: usize = 4 * 1024 * 1024;
/// Default timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// What to run. `program` and every argument are passed as separate argv entries.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    /// Program name (looked up on `PATH`) or absolute path.
    pub program: String,
    /// Arguments, one argv entry each. Never re-parsed by a shell.
    pub args: Vec<String>,
    /// Kill the process (group) after this long.
    pub timeout: Duration,
    /// Keep at most this many stdout bytes (the rest is drained and discarded).
    pub max_stdout: usize,
    /// Keep at most this many stderr bytes.
    pub max_stderr: usize,
    /// Optional cancellation; polled every few milliseconds while the child runs.
    pub cancel: Option<CancelToken>,
}

impl CommandSpec {
    /// Builds a spec with default timeout and caps.
    #[must_use]
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            timeout: DEFAULT_TIMEOUT,
            max_stdout: DEFAULT_OUTPUT_CAP,
            max_stderr: DEFAULT_OUTPUT_CAP,
            cancel: None,
        }
    }

    /// Sets the timeout.
    #[must_use]
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Sets both output caps.
    #[must_use]
    pub fn output_cap(mut self, bytes: usize) -> Self {
        self.max_stdout = bytes;
        self.max_stderr = bytes;
        self
    }

    /// Attaches a cancel token.
    #[must_use]
    pub fn with_cancel(mut self, c: CancelToken) -> Self {
        self.cancel = Some(c);
        self
    }

    /// The full argv (program first), mainly for logging and the scripted runner's keys.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        std::iter::once(self.program.clone()).chain(self.args.iter().cloned()).collect()
    }
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// Exit code when it exited normally.
    pub code: Option<i32>,
    /// Terminating signal when it was killed by one.
    pub signal: Option<i32>,
}

impl ExitInfo {
    /// `true` for a normal exit with code 0.
    #[must_use]
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Captured result of a command that was started.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutput {
    /// Exit status. If the process was killed on timeout/cancel this reflects the kill.
    pub exit: ExitInfo,
    /// Captured stdout (at most `max_stdout` bytes). UNTRUSTED.
    pub stdout: Vec<u8>,
    /// Captured stderr (at most `max_stderr` bytes). UNTRUSTED.
    pub stderr: Vec<u8>,
    /// More stdout was produced than was kept.
    pub stdout_truncated: bool,
    /// More stderr was produced than was kept.
    pub stderr_truncated: bool,
    /// A reader did not reach end-of-file within the grace period (a process outside our process
    /// group, e.g. one that called `setsid`, still holds the pipe). stdout/stderr hold what was read
    /// so far and must not be treated as the complete output.
    pub output_incomplete: bool,
    /// The process was killed because the timeout elapsed.
    pub timed_out: bool,
    /// The process was killed because the cancel token fired.
    pub cancelled: bool,
    /// Wall time the command ran.
    pub duration: Duration,
}

impl CommandOutput {
    /// Stdout as lossy UTF-8.
    #[must_use]
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Stderr as lossy UTF-8.
    #[must_use]
    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// `true` if it exited 0, was neither timed out nor cancelled, and its output is complete.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit.success() && !self.timed_out && !self.cancelled && !self.output_incomplete
    }
}

/// Runs external commands. `Err` means the command could not be started at all; a started command
/// that fails, times out or is cancelled is `Ok` with the details in [`CommandOutput`].
pub trait CommandRunner: Send + Sync {
    /// Runs `spec` to completion (or timeout/cancel).
    ///
    /// # Errors
    /// `ServiceAbsent` when the binary does not exist, `PermissionDenied` when it cannot be
    /// executed, `Error` for other spawn failures.
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, Missing>;
}

/// Spawns real processes. Argv only, `LC_ALL=C`, stdin closed, own process group so a timeout
/// kills the whole tree.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealCommandRunner;

impl RealCommandRunner {
    /// A runner.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// Shared capture buffer for one pipe: whatever was read is kept even if the reader never sees EOF.
#[derive(Debug, Default)]
struct Capture {
    data: Vec<u8>,
    truncated: bool,
}

/// Reads a pipe to the end, keeping at most `cap` bytes (the rest is drained and discarded so the
/// child never blocks). Bytes are published to `shared` as they arrive, so a reader that is
/// abandoned (a daemonised grandchild keeps the pipe open) still leaves its partial output behind.
fn drain_capped(mut r: impl Read, cap: usize, shared: &Mutex<Capture>) {
    let mut buf = [0_u8; 16 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut c = shared.lock();
                let room = cap.saturating_sub(c.data.len());
                if n <= room {
                    c.data.extend_from_slice(&buf[..n]);
                } else {
                    c.data.extend_from_slice(&buf[..room]);
                    c.truncated = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn kill_group(child: &mut std::process::Child) {
    use rustix::process::{Pid, Signal, kill_process_group};
    let killed_group = i32::try_from(child.id())
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|pid| kill_process_group(pid, Signal::KILL).is_ok());
    if !killed_group {
        let _ = child.kill();
    }
}

/// How long to wait for the pipe readers after the process group has been killed.
const READER_GRACE: Duration = Duration::from_millis(1500);

impl CommandRunner for RealCommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, Missing> {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        if spec.program.is_empty() || spec.program.contains('\0') || spec.args.iter().any(|a| a.contains('\0')) {
            return Err(Missing::error("invalid command line (empty program or NUL byte)"));
        }
        let start = Instant::now();
        let mut child = Command::new(&spec.program)
            .args(&spec.args)
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Missing::service_absent(spec.program.clone()),
                std::io::ErrorKind::PermissionDenied => {
                    Missing::with_detail(Unavailable::PermissionDenied, spec.program.clone())
                }
                _ => Missing::error(format!("{}: {e}", spec.program)),
            })?;

        let out_buf = Arc::new(Mutex::new(Capture::default()));
        let err_buf = Arc::new(Mutex::new(Capture::default()));
        let (done_tx, done_rx) = crossbeam_channel::unbounded::<()>();
        let mut readers = 0;
        if let Some(p) = child.stdout.take() {
            let (tx, buf, cap) = (done_tx.clone(), Arc::clone(&out_buf), spec.max_stdout);
            std::thread::spawn(move || {
                drain_capped(p, cap, &buf);
                let _ = tx.send(());
            });
            readers += 1;
        }
        if let Some(p) = child.stderr.take() {
            let (tx, buf, cap) = (done_tx.clone(), Arc::clone(&err_buf), spec.max_stderr);
            std::thread::spawn(move || {
                drain_capped(p, cap, &buf);
                let _ = tx.send(());
            });
            readers += 1;
        }
        drop(done_tx);

        let (mut timed_out, mut cancelled) = (false, false);
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => {}
                Err(_) => {
                    // Cannot observe the child: do not leave it running or unreaped.
                    kill_group(&mut child);
                    break child.wait().ok();
                }
            }
            if spec.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                cancelled = true;
                kill_group(&mut child);
                break child.wait().ok();
            }
            if start.elapsed() >= spec.timeout {
                timed_out = true;
                kill_group(&mut child);
                break child.wait().ok();
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Whatever the reason the main process is gone, nothing it started may outlive the call
        // (a no-op when the group is already empty). Then give the readers a bounded time to hit EOF.
        {
            use rustix::process::{Pid, Signal, kill_process_group};
            if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
        let grace_end = Instant::now() + READER_GRACE;
        let mut finished = 0;
        while finished < readers {
            let left = grace_end.saturating_duration_since(Instant::now());
            if done_rx.recv_timeout(left).is_err() {
                break;
            }
            finished += 1;
        }
        // Readers that did not reach EOF (a process in another session still holds the pipe) leave
        // partial output in the shared buffers; flag it so callers never treat it as complete.
        let output_incomplete = finished < readers;
        let (stdout, stdout_truncated) = {
            let mut c = out_buf.lock();
            (std::mem::take(&mut c.data), c.truncated)
        };
        let (stderr, stderr_truncated) = {
            let mut c = err_buf.lock();
            (std::mem::take(&mut c.data), c.truncated)
        };

        let exit =
            status.map_or(ExitInfo { code: None, signal: None }, |s| ExitInfo { code: s.code(), signal: s.signal() });
        Ok(CommandOutput {
            exit,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            output_incomplete,
            timed_out,
            cancelled,
            duration: start.elapsed(),
        })
    }
}

/// Closure type for [`ScriptedResponse::Callback`]: computes the response for one call.
pub type ScriptedCallback = Arc<dyn Fn(&CommandSpec) -> Result<CommandOutput, Missing> + Send + Sync>;

/// Closure type for [`ScriptedCommandRunner::on_call`]: observes every call before it is answered.
pub type CallObserver = Arc<dyn Fn(&CommandSpec) + Send + Sync>;

/// A scripted response for [`ScriptedCommandRunner`].
#[derive(Clone)]
pub enum ScriptedResponse {
    /// The command "ran" and produced this output.
    Output(CommandOutput),
    /// The command could not be started.
    Missing(Missing),
    /// A closure computes the response on every call (so a test can, for example, cancel a
    /// [`crate::CancelToken`] mid-run or vary the output per call). Like any last response it repeats.
    Callback(ScriptedCallback),
}

impl fmt::Debug for ScriptedResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Output(o) => f.debug_tuple("Output").field(o).finish(),
            Self::Missing(m) => f.debug_tuple("Missing").field(m).finish(),
            Self::Callback(_) => f.write_str("Callback(..)"),
        }
    }
}

/// Test double for [`CommandRunner`]. Responses are matched on the exact argv (program + args)
/// and consumed in FIFO order; the last response for an argv repeats forever.
/// `absent(program)` makes every invocation of a program report `ServiceAbsent`.
/// Unscripted commands return an `Error` (never "absent"), so a forgotten script fails loudly.
#[derive(Default)]
pub struct ScriptedCommandRunner {
    scripts: Mutex<HashMap<Vec<String>, VecDeque<ScriptedResponse>>>,
    absent: Mutex<Vec<String>>,
    calls: Mutex<Vec<Vec<String>>>,
    observer: Mutex<Option<CallObserver>>,
}

impl fmt::Debug for ScriptedCommandRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptedCommandRunner")
            .field("scripts", &self.scripts)
            .field("absent", &self.absent)
            .field("calls", &self.calls)
            .field("observer", &self.observer.lock().is_some())
            .finish()
    }
}

impl ScriptedCommandRunner {
    /// An empty runner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn key(program: &str, args: &[&str]) -> Vec<String> {
        std::iter::once(program).chain(args.iter().copied()).map(str::to_string).collect()
    }

    /// Queues an arbitrary response.
    pub fn script(&self, program: &str, args: &[&str], response: ScriptedResponse) -> &Self {
        self.scripts.lock().entry(Self::key(program, args)).or_default().push_back(response);
        self
    }

    /// Queues a successful run (exit 0) with this stdout.
    pub fn ok(&self, program: &str, args: &[&str], stdout: &str) -> &Self {
        self.script(program, args, ScriptedResponse::Output(scripted_output(0, stdout, "")))
    }

    /// Queues a run that exits with `code`, with the given stdout and stderr.
    pub fn exit(&self, program: &str, args: &[&str], code: i32, stdout: &str, stderr: &str) -> &Self {
        self.script(program, args, ScriptedResponse::Output(scripted_output(code, stdout, stderr)))
    }

    /// Queues a run that timed out.
    pub fn timeout(&self, program: &str, args: &[&str]) -> &Self {
        let mut o = scripted_output(0, "", "");
        o.exit = ExitInfo { code: None, signal: Some(9) };
        o.timed_out = true;
        self.script(program, args, ScriptedResponse::Output(o))
    }

    /// Queues a closure that answers this argv on every call. Use it to vary output per call or to
    /// cancel a token mid-run. The closure runs without any runner lock held, so it may call back into
    /// the runner.
    pub fn callback(
        &self,
        program: &str,
        args: &[&str],
        f: impl Fn(&CommandSpec) -> Result<CommandOutput, Missing> + Send + Sync + 'static,
    ) -> &Self {
        self.script(program, args, ScriptedResponse::Callback(Arc::new(f)))
    }

    /// Installs a closure invoked on *every* call (any argv, scripted or not, including `absent`
    /// programs) before it is answered, replacing a previous one. Handy for "cancel after N commands".
    pub fn on_call(&self, f: impl Fn(&CommandSpec) + Send + Sync + 'static) -> &Self {
        *self.observer.lock() = Some(Arc::new(f));
        self
    }

    /// Makes the program report as not installed (`ServiceAbsent`) for every argument list.
    pub fn absent(&self, program: &str) -> &Self {
        self.absent.lock().push(program.to_string());
        self
    }

    /// Every argv that was run, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().clone()
    }
}

fn scripted_output(code: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput {
        exit: ExitInfo { code: Some(code), signal: None },
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
        stdout_truncated: false,
        stderr_truncated: false,
        output_incomplete: false,
        timed_out: false,
        cancelled: false,
        duration: Duration::ZERO,
    }
}

impl CommandRunner for ScriptedCommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, Missing> {
        let key = spec.argv();
        self.calls.lock().push(key.clone());
        let observer = self.observer.lock().clone();
        if let Some(observer) = observer {
            observer(spec);
        }
        if self.absent.lock().contains(&spec.program) {
            return Err(Missing::service_absent(spec.program.clone()));
        }
        let mut scripts = self.scripts.lock();
        let Some(queue) = scripts.get_mut(&key) else {
            return Err(Missing::error(format!("no scripted response for {key:?}")));
        };
        let resp = if queue.len() > 1 { queue.pop_front() } else { queue.front().cloned() };
        drop(scripts);
        match resp {
            Some(ScriptedResponse::Output(o)) => Ok(o),
            Some(ScriptedResponse::Missing(m)) => Err(m),
            Some(ScriptedResponse::Callback(f)) => f(spec),
            None => Err(Missing::error("empty script")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_runner_captures_output_and_exit() {
        let out = RealCommandRunner.run(&CommandSpec::new("sh", ["-c", "printf out; printf err >&2; exit 3"])).unwrap();
        // `sh` is used here purely as a test fixture program; production code never builds shell lines.
        assert_eq!(out.stdout_lossy(), "out");
        assert_eq!(out.stderr_lossy(), "err");
        assert_eq!(out.exit.code, Some(3));
        assert!(!out.success() && !out.timed_out);
    }

    #[test]
    fn args_are_not_shell_interpreted() {
        let out = RealCommandRunner.run(&CommandSpec::new("echo", ["$(id)", ";", "`id`", "*"])).unwrap();
        assert_eq!(out.stdout_lossy().trim(), "$(id) ; `id` *");
        assert!(out.success());
    }

    #[test]
    fn missing_binary_is_service_absent() {
        let e = RealCommandRunner
            .run(&CommandSpec::new("definitely-not-a-real-binary-xyz", Vec::<String>::new()))
            .unwrap_err();
        assert_eq!(e.kind, Unavailable::ServiceAbsent);
        assert!(e.detail.contains("definitely-not"));
    }

    #[test]
    fn non_executable_is_permission_denied() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("noexec");
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = RealCommandRunner.run(&CommandSpec::new(p.to_str().unwrap(), Vec::<String>::new())).unwrap_err();
        assert_eq!(e.kind, Unavailable::PermissionDenied);
    }

    #[test]
    fn timeout_kills_process_group() {
        let start = Instant::now();
        let out = RealCommandRunner
            .run(&CommandSpec::new("sh", ["-c", "sleep 30 & sleep 30"]).timeout(Duration::from_millis(150)))
            .unwrap();
        assert!(out.timed_out);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn timeout_really_kills_the_grandchild() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let out = RealCommandRunner
            .run(&CommandSpec::new("sh", ["-c", script.as_str()]).timeout(Duration::from_millis(400)))
            .unwrap();
        assert!(out.timed_out);
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let gone = (0..100).any(|_| {
            let alive =
                std::fs::read_to_string(format!("/proc/{pid}/stat")).map(|s| !s.contains(") Z ")).unwrap_or(false);
            if alive {
                std::thread::sleep(Duration::from_millis(20));
            }
            !alive
        });
        assert!(gone, "grandchild {pid} survived the timeout");
    }

    #[test]
    fn background_grandchild_does_not_empty_stdout() {
        // Repro 1: a backgrounded grandchild holds the pipe; the output must still arrive.
        let start = Instant::now();
        let out = RealCommandRunner.run(&CommandSpec::new("sh", ["-c", "echo important-output; sleep 4 &"])).unwrap();
        assert_eq!(out.stdout_lossy().trim(), "important-output");
        assert!(out.success() && !out.output_incomplete && !out.stdout_truncated);
        assert!(start.elapsed() < Duration::from_secs(3), "group is killed, readers see EOF promptly");
    }

    #[test]
    fn partial_output_survives_timeout_and_is_flagged_incomplete() {
        // Repro 2: setsid escapes the process group and keeps the pipe open. The timeout leaves the shell ample time
        // to start the escaping child even on a loaded machine (at 300 ms the group could be killed first, and
        // the output was then, correctly, complete: a flake of this test, not of the runner).
        let out = RealCommandRunner
            .run(
                &CommandSpec::new("sh", ["-c", "echo out; setsid sleep 6 & sleep 30"])
                    .timeout(Duration::from_millis(2000)),
            )
            .unwrap();
        assert!(out.timed_out);
        assert_eq!(out.stdout_lossy().trim(), "out");
        assert!(out.output_incomplete);
        assert!(!out.success());
    }

    #[test]
    fn normal_exit_kills_leftover_group_members() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let script = format!("sleep 30 >/dev/null 2>&1 & echo $! > {}", pidfile.display());
        let out = RealCommandRunner.run(&CommandSpec::new("sh", ["-c", script.as_str()])).unwrap();
        assert!(out.success());
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        // The leftover may be a zombie of init for a moment; poll until it is gone or a zombie.
        let gone = (0..100).any(|_| {
            let alive =
                std::fs::read_to_string(format!("/proc/{pid}/stat")).map(|s| !s.contains(") Z ")).unwrap_or(false);
            if alive {
                std::thread::sleep(Duration::from_millis(20));
            }
            !alive
        });
        assert!(gone, "background process {pid} survived the call");
    }

    #[test]
    fn cancel_kills_process() {
        let c = CancelToken::new();
        let c2 = c.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            c2.cancel();
        });
        let start = Instant::now();
        let out = RealCommandRunner.run(&CommandSpec::new("sleep", ["30"]).with_cancel(c)).unwrap();
        h.join().unwrap();
        assert!(out.cancelled && !out.success());
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn output_is_capped_and_child_does_not_block() {
        let out = RealCommandRunner
            .run(&CommandSpec::new("sh", ["-c", "head -c 2000000 /dev/zero"]).output_cap(1000))
            .unwrap();
        assert_eq!(out.stdout.len(), 1000);
        assert!(out.stdout_truncated && !out.stderr_truncated);
        assert!(out.exit.success());
    }

    #[test]
    fn invalid_spec_rejected() {
        assert!(RealCommandRunner.run(&CommandSpec::new("", Vec::<String>::new())).is_err());
        assert!(RealCommandRunner.run(&CommandSpec::new("echo", ["a\0b"])).is_err());
    }

    #[test]
    fn scripted_runner_fifo_and_repeat_last() {
        let r = ScriptedCommandRunner::new();
        r.ok("smartctl", &["--json", "-a", "/dev/sda"], "first").ok(
            "smartctl",
            &["--json", "-a", "/dev/sda"],
            "second",
        );
        let spec = CommandSpec::new("smartctl", ["--json", "-a", "/dev/sda"]);
        assert_eq!(r.run(&spec).unwrap().stdout_lossy(), "first");
        assert_eq!(r.run(&spec).unwrap().stdout_lossy(), "second");
        assert_eq!(r.run(&spec).unwrap().stdout_lossy(), "second");
        assert_eq!(r.calls().len(), 3);
    }

    #[test]
    fn scripted_runner_callbacks_and_observer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let r = ScriptedCommandRunner::new();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = Arc::clone(&n);
        r.callback("ping", &["-c1", "x"], move |_| {
            let i = n2.fetch_add(1, Ordering::SeqCst);
            Ok(scripted_output(0, &format!("call {i}"), ""))
        });
        let seen = Arc::new(AtomicUsize::new(0));
        let seen2 = Arc::clone(&seen);
        r.on_call(move |_| {
            seen2.fetch_add(1, Ordering::SeqCst);
        });
        let spec = CommandSpec::new("ping", ["-c1", "x"]);
        assert_eq!(r.run(&spec).unwrap().stdout_lossy(), "call 0");
        assert_eq!(r.run(&spec).unwrap().stdout_lossy(), "call 1");
        assert!(r.run(&CommandSpec::new("nope", Vec::<String>::new())).is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        // A callback can cancel a token mid-run.
        let token = crate::CancelToken::new();
        let t2 = token.clone();
        let c = ScriptedCommandRunner::new();
        c.callback("slow", &[], move |_| {
            t2.cancel();
            Ok(scripted_output(0, "", ""))
        });
        assert!(!token.is_cancelled());
        c.run(&CommandSpec::new("slow", Vec::<String>::new())).unwrap();
        assert!(token.is_cancelled());
        assert!(format!("{r:?}").contains("Callback"));
    }

    #[test]
    fn scripted_runner_absent_unscripted_exit_timeout() {
        let r = ScriptedCommandRunner::new();
        r.absent("nvme").exit("iw", &["dev"], 1, "", "oops").timeout("slow", &[]);
        assert_eq!(r.run(&CommandSpec::new("nvme", ["list"])).unwrap_err().kind, Unavailable::ServiceAbsent);
        let o = r.run(&CommandSpec::new("iw", ["dev"])).unwrap();
        assert_eq!((o.exit.code, o.stderr_lossy().as_str()), (Some(1), "oops"));
        assert!(r.run(&CommandSpec::new("slow", Vec::<String>::new())).unwrap().timed_out);
        assert_eq!(r.run(&CommandSpec::new("other", Vec::<String>::new())).unwrap_err().kind, Unavailable::Error);
    }
}
