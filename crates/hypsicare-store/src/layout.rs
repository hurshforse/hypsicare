//! Directory layout, advisory locking, pin markers and `meta.json`.
//!
//! ```text
//! sessions/<SessionId>/meta.json        hint about the session (never required)
//!                      writer.lock      advisory flock(2) lock, held by the single live writer
//!                      pinned           empty marker: retention must keep this session
//!                      seg-000001.hyc   segments
//!                      seg-000001.idx   rebuildable sidecar index of the segment
//! ```

use crate::error::{Result, StoreError};
use crate::io::open_read;
use hypsicare_core::{BootId, SessionId};
use rustix::fs::FlockOperation;
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const LOCK_FILE: &str = "writer.lock";
pub(crate) const PIN_FILE: &str = "pinned";
pub(crate) const META_FILE: &str = "meta.json";
const LOCK_RETRY: Duration = Duration::from_millis(200);

pub(crate) fn segment_name(seq: u32) -> String {
    format!("seg-{seq:06}.hyc")
}

pub(crate) fn sidecar_path(segment: &Path) -> PathBuf {
    segment.with_extension("idx")
}

/// Parses `seg-NNNNNN.hyc` (six or more digits).
pub(crate) fn parse_segment_name(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("seg-")?.strip_suffix(".hyc")?;
    if digits.len() < 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// One segment file found in a session directory.
#[derive(Debug, Clone)]
pub(crate) struct SegmentEntry {
    pub seq: u32,
    pub path: PathBuf,
}

/// Lists segment files in ascending sequence order. Symlinks and non-files are ignored.
pub(crate) fn list_segments(dir: &Path) -> io::Result<Vec<SegmentEntry>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(seq) = entry.file_name().to_str().and_then(parse_segment_name) else { continue };
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            out.push(SegmentEntry { seq, path: entry.path() });
        }
    }
    out.sort_by_key(|e| e.seq);
    Ok(out)
}

/// Total size in bytes of the regular files in a session directory.
pub(crate) fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.filter_map(std::result::Result::ok)
        .filter_map(|e| e.file_type().ok().filter(|t| t.is_file()).and_then(|_| e.metadata().ok()))
        .map(|m| m.len())
        .sum()
}

/// The exclusive writer lock. Released when dropped, and by the kernel if the process dies.
#[derive(Debug)]
pub(crate) struct WriterLock {
    _file: File,
}

impl WriterLock {
    /// Takes the lock, retrying briefly so that a reader's momentary liveness probe cannot make a
    /// legitimate writer fail.
    pub(crate) fn acquire(dir: &Path, id: &SessionId) -> Result<Self> {
        let path = dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| StoreError::io(&path, e))?;
        let deadline = Instant::now() + LOCK_RETRY;
        loop {
            match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(Errno::WOULDBLOCK) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Err(Errno::WOULDBLOCK) => return Err(StoreError::AlreadyLocked(id.as_str().to_string())),
                Err(e) => return Err(StoreError::io(&path, e.into())),
            }
        }
    }
}

/// Takes the lock without waiting; `None` if a live writer holds it. Used by retention before deleting.
pub(crate) fn try_lock(dir: &Path) -> Option<WriterLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(LOCK_FILE))
        .ok()?;
    rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive).ok()?;
    Some(WriterLock { _file: file })
}

/// `true` if some live writer currently holds the session lock. Never creates files.
pub(crate) fn is_locked(dir: &Path) -> bool {
    let Ok(file) = open_read(&dir.join(LOCK_FILE)) else { return false };
    match rustix::fs::flock(&file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => {
            let _ = rustix::fs::flock(&file, FlockOperation::Unlock);
            false
        }
        Err(e) => e == Errno::WOULDBLOCK,
    }
}

pub(crate) fn is_pinned(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(PIN_FILE)).is_ok_and(|m| m.is_file())
}

pub(crate) fn set_pinned(dir: &Path, pinned: bool) -> io::Result<()> {
    let path = dir.join(PIN_FILE);
    if pinned {
        OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).map(drop)
    } else {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// `meta.json`: a human/tooling hint. Readers never depend on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Schema version of this file.
    pub schema: u32,
    /// Session id.
    pub session: SessionId,
    /// Boot the session started in.
    pub boot_id: BootId,
    /// Start (unix ms).
    pub started_wall_ms: i64,
    /// Version of the recording application.
    pub app_version: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names() {
        assert_eq!(segment_name(7), "seg-000007.hyc");
        assert_eq!(parse_segment_name("seg-000007.hyc"), Some(7));
        assert_eq!(parse_segment_name("seg-1234567.hyc"), Some(1_234_567));
        assert_eq!(parse_segment_name("seg-7.hyc"), None);
        assert_eq!(parse_segment_name("seg-00000a.hyc"), None);
        assert_eq!(parse_segment_name("seg-000007.idx"), None);
        assert_eq!(parse_segment_name("../seg-000007.hyc"), None);
    }

    #[test]
    fn lock_excludes_second_writer_and_releases() {
        let d = tempfile::tempdir().unwrap();
        let id = SessionId::new(1_700_000_000_000, 1);
        assert!(!is_locked(d.path()));
        let a = WriterLock::acquire(d.path(), &id).unwrap();
        assert!(is_locked(d.path()));
        assert!(matches!(WriterLock::acquire(d.path(), &id), Err(StoreError::AlreadyLocked(_))));
        drop(a);
        assert!(!is_locked(d.path()));
        let _b = WriterLock::acquire(d.path(), &id).unwrap();
    }

    #[test]
    fn pin_marker_toggles() {
        let d = tempfile::tempdir().unwrap();
        assert!(!is_pinned(d.path()));
        set_pinned(d.path(), true).unwrap();
        assert!(is_pinned(d.path()));
        set_pinned(d.path(), false).unwrap();
        set_pinned(d.path(), false).unwrap();
        assert!(!is_pinned(d.path()));
    }
}
