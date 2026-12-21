//! Best-effort process hardening applied first thing in `main`. Every step is safe code (rustix) and a failure
//! is reported on stderr but never aborts: none of these steps is needed for correctness of the argument checks.

use std::fs::File;

use rustix::fs::Mode;
use rustix::process::{Resource, Rlimit};

/// The umask of the helper and, by inheritance, of every tool it runs. The helper itself never creates files, so
/// this only matters for the children (smartctl, nvme, dmidecode), which create nothing; the conventional root umask,
/// not a restrictive one, keeps anything they might write world-readable.
pub const CHILD_UMASK: u32 = 0o022;

/// Applies: stdin replaced by `/dev/null` (the helper never reads input), [`CHILD_UMASK`], core dumps disabled
/// (`RLIMIT_CORE = 0`), `PR_SET_NO_NEW_PRIVS` and, when running as root, an empty supplementary group list.
/// Returns the warnings for steps that failed.
///
/// The helper stays uid 0 (it needs root to open raw devices and talk to systemd). Dropping the supplementary
/// groups is done with the per-thread `setgroups` syscall, which is process-wide here because this runs first in
/// `main`, before any other thread exists; threads and children created afterwards inherit it. It is skipped
/// for non-root callers (it would fail with `EPERM` and there is nothing privileged to drop).
#[must_use]
pub fn harden_process() -> Vec<String> {
    let mut warnings = Vec::new();
    match File::open("/dev/null") {
        Ok(null) => {
            if let Err(e) = rustix::stdio::dup2_stdin(&null) {
                warnings.push(format!("could not close stdin: {e}"));
            }
        }
        Err(e) => warnings.push(format!("could not open /dev/null: {e}")),
    }
    rustix::process::umask(Mode::from_raw_mode(CHILD_UMASK));
    if rustix::process::geteuid().is_root()
        && let Err(e) = rustix::thread::set_thread_groups(&[])
    {
        warnings.push(format!("could not drop supplementary groups: {e}"));
    }
    if let Err(e) = rustix::process::setrlimit(Resource::Core, Rlimit { current: Some(0), maximum: Some(0) }) {
        warnings.push(format!("could not disable core dumps: {e}"));
    }
    if let Err(e) = rustix::thread::set_no_new_privs(true) {
        warnings.push(format!("could not set no_new_privs: {e}"));
    }
    warnings
}
