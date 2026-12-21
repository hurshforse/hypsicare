//! Child execution: an [`Executor`] trait (so tests use a scripted fake) and the real [`ProcessExecutor`].
//!
//! The real executor spawns the plan's absolute program with an explicit argv, `env_clear()` plus the plan's
//! fixed environment, stdin on `/dev/null`, `/` as the working directory and its own process group; it
//! enforces the timeout and an output cap while the child runs, and kills the child when either is exceeded.

use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::HelperError;
use crate::plan::CommandPlan;

/// What a child produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOutput {
    /// Exit code, `None` if killed by a signal.
    pub exit_status: Option<i32>,
    /// Terminating signal, if any.
    pub signal: Option<i32>,
    /// Captured stdout (at most `max_output` bytes).
    pub stdout: Vec<u8>,
    /// Captured stderr (at most `max_output` bytes).
    pub stderr: Vec<u8>,
}

/// Runs a [`CommandPlan`].
pub trait Executor {
    /// Runs the plan to completion.
    ///
    /// # Errors
    /// [`HelperError::Spawn`], [`HelperError::Timeout`], [`HelperError::OutputTooLarge`] or [`HelperError::Internal`].
    fn run(&self, plan: &CommandPlan) -> Result<ChildOutput, HelperError>;
}

/// Spawns real processes.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessExecutor;

/// How long the pipes may stay open after the tool's process group was killed.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// Sends SIGKILL to the child's whole process group (it was started as its own group leader), then to the child itself.
/// Does not reap; callers `wait()`.
fn kill_group(child: &mut std::process::Child) {
    if let Some(pid) = i32::try_from(child.id()).ok().and_then(rustix::process::Pid::from_raw) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

/// Reads `r` into a buffer of at most `cap` bytes; on exceeding it, flags `over` and keeps draining so the child never blocks.
fn drain<R: Read + Send + 'static>(mut r: R, cap: usize, over: Arc<AtomicBool>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match r.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() + n > cap {
                        over.store(true, Ordering::SeqCst);
                        buf.extend_from_slice(&chunk[..cap.saturating_sub(buf.len())]);
                        // Keep reading (and discarding) until the pipe closes; the supervisor kills the child.
                        while matches!(r.read(&mut chunk), Ok(n) if n > 0) {}
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
        }
        // The receiver may be gone after a timeout; that is fine.
        let _ = tx.send(buf);
    });
    rx
}

impl Executor for ProcessExecutor {
    fn run(&self, plan: &CommandPlan) -> Result<ChildOutput, HelperError> {
        let mut cmd = Command::new(&plan.program);
        cmd.args(&plan.argv)
            .env_clear()
            .envs(plan.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn().map_err(|e| HelperError::Spawn(e.kind().to_string()))?;
        let over = Arc::new(AtomicBool::new(false));
        let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
            kill_group(&mut child);
            let _ = child.wait();
            return Err(HelperError::Internal("child pipes missing".to_string()));
        };
        let out_rx = drain(out, plan.max_output, Arc::clone(&over));
        let err_rx = drain(err, plan.max_output, Arc::clone(&over));

        let deadline = Instant::now() + plan.timeout;
        // Wait for termination WITHOUT reaping (`WNOWAIT`): while the zombie is still unreaped its pid, and so the
        // process group id, cannot be recycled, which makes the group kill below safe.
        let Some(pid) = i32::try_from(child.id()).ok().and_then(rustix::process::Pid::from_raw) else {
            kill_group(&mut child);
            let _ = child.wait();
            return Err(HelperError::Internal("child pid out of range".to_string()));
        };
        loop {
            match rustix::process::waitid(
                rustix::process::WaitId::Pid(pid),
                rustix::process::WaitIdOptions::EXITED
                    | rustix::process::WaitIdOptions::NOHANG
                    | rustix::process::WaitIdOptions::NOWAIT,
            ) {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => {
                    kill_group(&mut child);
                    let _ = child.wait();
                    return Err(HelperError::Internal(format!("wait failed: {}", std::io::Error::from(e).kind())));
                }
            }
            if over.load(Ordering::SeqCst) {
                kill_group(&mut child);
                let _ = child.wait();
                return Err(HelperError::OutputTooLarge);
            }
            if Instant::now() >= deadline {
                kill_group(&mut child);
                let _ = child.wait();
                return Err(HelperError::Timeout);
            }
            thread::sleep(Duration::from_millis(10));
        }
        // The tool is finished: nothing it left behind in its process group may outlive the helper (this runs as
        // root). Data the tool already wrote stays readable in the pipes.
        kill_group(&mut child);
        let status = match child.wait() {
            Ok(s) => s,
            Err(e) => return Err(HelperError::Internal(format!("wait failed: {}", e.kind()))),
        };
        // The pipes close as soon as the group is dead. A process that escaped the group (setsid) may still hold
        // them; that is an internal error, not a timeout of the tool, which did finish. One shared deadline.
        let pipe_deadline = Instant::now() + PIPE_GRACE;
        let grab = |rx: &mpsc::Receiver<Vec<u8>>| {
            rx.recv_timeout(pipe_deadline.saturating_duration_since(Instant::now())).ok()
        };
        let (Some(stdout), Some(stderr)) = (grab(&out_rx), grab(&err_rx)) else {
            return Err(HelperError::Internal(
                "a process outside the tool's group kept its output pipe open".to_string(),
            ));
        };
        if over.load(Ordering::SeqCst) {
            return Err(HelperError::OutputTooLarge);
        }
        Ok(ChildOutput { exit_status: status.code(), signal: status.signal(), stdout, stderr })
    }
}
