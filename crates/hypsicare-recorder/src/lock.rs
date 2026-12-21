//! Single-instance guarantee: an exclusive `flock` on `recorder.lock`, held for the life of the process.
//!
//! The kernel drops the lock when the process dies for any reason (including `SIGKILL`), so a crashed
//! recorder never leaves a stale lock behind. The pid inside the file is informational only.

use crate::error::RecorderError;
use rustix::fs::{FlockOperation, flock};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// How many times `acquire` tries the lock before it reports another instance.
const ACQUIRE_ATTEMPTS: u32 = 10;
/// Pause between two attempts.
const ACQUIRE_RETRY_GAP: std::time::Duration = std::time::Duration::from_millis(20);

/// The held lock. Dropping it releases the lock.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

/// Whether some process holds the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// Nobody holds it (or the file does not exist).
    Free,
    /// A running recorder holds it.
    Held {
        /// The pid it wrote into the file, if readable.
        pid: Option<u32>,
    },
}

fn read_pid(file: &mut File) -> Option<u32> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.take(32).read_to_string(&mut text).ok()?;
    text.trim().parse().ok()
}

impl InstanceLock {
    /// Takes the lock at `path` (creating the file with mode 0600) and writes this process's pid into it.
    ///
    /// # Errors
    /// [`RecorderError::AlreadyRunning`] if another process holds it, [`RecorderError::Io`] otherwise.
    pub fn acquire(path: &Path) -> Result<Self, RecorderError> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|e| RecorderError::io(format!("cannot open lock file {}", path.display()), e))?;
        // `probe` holds a shared lock for a few microseconds; a starting daemon must not take that for a second
        // instance. A real holder keeps the lock for its whole life, so the bounded retry only delays the refusal.
        let mut attempt = 0;
        loop {
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(e) if e == rustix::io::Errno::WOULDBLOCK => {
                    attempt += 1;
                    if attempt >= ACQUIRE_ATTEMPTS {
                        return Err(RecorderError::AlreadyRunning {
                            lock: path.to_path_buf(),
                            pid: read_pid(&mut file),
                        });
                    }
                    std::thread::sleep(ACQUIRE_RETRY_GAP);
                }
                Err(e) => return Err(RecorderError::io(format!("cannot lock {}", path.display()), e.into())),
            }
        }
        file.set_len(0).map_err(|e| RecorderError::io("cannot truncate lock file", e))?;
        file.seek(SeekFrom::Start(0)).map_err(|e| RecorderError::io("cannot seek lock file", e))?;
        writeln!(file, "{}", std::process::id()).map_err(|e| RecorderError::io("cannot write pid to lock file", e))?;
        Ok(Self { _file: file, path: path.to_path_buf() })
    }

    /// Path of the lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Looks at the lock without keeping it.
    #[must_use]
    pub fn probe(path: &Path) -> LockState {
        let Ok(mut file) = OpenOptions::new().read(true).open(path) else { return LockState::Free };
        match flock(&file, FlockOperation::NonBlockingLockShared) {
            Ok(()) => LockState::Free, // released again when `file` is dropped
            Err(e) if e == rustix::io::Errno::WOULDBLOCK => LockState::Held { pid: read_pid(&mut file) },
            Err(_) => LockState::Free,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_is_refused_until_the_first_is_dropped() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("recorder.lock");
        assert_eq!(InstanceLock::probe(&p), LockState::Free);
        let a = InstanceLock::acquire(&p).unwrap();
        assert_eq!(InstanceLock::probe(&p), LockState::Held { pid: Some(std::process::id()) });
        match InstanceLock::acquire(&p) {
            Err(RecorderError::AlreadyRunning { pid, .. }) => assert_eq!(pid, Some(std::process::id())),
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        drop(a);
        assert_eq!(InstanceLock::probe(&p), LockState::Free);
        let _b = InstanceLock::acquire(&p).unwrap();
    }

    #[test]
    fn probing_never_makes_acquire_report_another_instance() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("recorder.lock");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let prober = {
            let (p, stop) = (p.clone(), std::sync::Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = InstanceLock::probe(&p);
                }
            })
        };
        let mut refused = 0;
        for _ in 0..3000 {
            match InstanceLock::acquire(&p) {
                Ok(l) => drop(l),
                Err(RecorderError::AlreadyRunning { .. }) => refused += 1,
                Err(e) => panic!("{e}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        prober.join().unwrap();
        assert_eq!(refused, 0, "a probe was mistaken for another daemon");
    }

    #[test]
    fn lock_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("recorder.lock");
        let _a = InstanceLock::acquire(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
