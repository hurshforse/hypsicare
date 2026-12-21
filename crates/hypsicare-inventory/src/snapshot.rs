//! Saving, loading and listing snapshots under the `snapshots/` directory of [`Paths`].

use crate::{InventorySnapshot, SCHEMA_VERSION};
use hypsicare_core::{Paths, SessionId, Timestamp};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Largest snapshot file that will be loaded (a normal one is well under 1 MiB).
pub const MAX_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;

/// Failure to encode, decode, store or find a snapshot.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// Filesystem problem.
    #[error("snapshot I/O at {path}: {source}")]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The OS error.
        source: std::io::Error,
    },
    /// JSON encode/decode problem.
    #[error("snapshot JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Wrong or too-new schema, or a file that is not a snapshot.
    #[error("snapshot schema: {0}")]
    Schema(String),
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> SnapshotError + '_ {
    move |source| SnapshotError::Io { path: path.to_path_buf(), source }
}

/// Stable id for a timestamp: `YYYYMMDDTHHMMSSZ-<8 hex>`, the hex derived from the boot clock.
#[must_use]
pub fn snapshot_id(ts: &Timestamp) -> String {
    let suffix = u32::try_from(ts.boot_ns & 0xffff_ffff).unwrap_or(0);
    SessionId::new(ts.wall_ms, suffix).as_str().to_string()
}

/// Writes the snapshot as `<snapshots dir>/<id>.json` (mode 0600, atomic rename) and returns its path.
/// The directory is created with mode 0700.
///
/// # Errors
/// [`SnapshotError::Io`] or [`SnapshotError::Json`].
pub fn save_snapshot(paths: &Paths, snapshot: &InventorySnapshot) -> Result<PathBuf, SnapshotError> {
    let dir = paths.snapshots_dir();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(io_err(&dir))?;
    let id = snapshot.id();
    let final_path = dir.join(format!("{id}.json"));
    let tmp_path = dir.join(format!(".{id}.json.tmp"));
    let json = snapshot.to_json_pretty()?;
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(io_err(&tmp_path))?;
        f.write_all(json.as_bytes()).map_err(io_err(&tmp_path))?;
        f.sync_all().map_err(io_err(&tmp_path))?;
    }
    std::fs::rename(&tmp_path, &final_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        io_err(&final_path)(e)
    })?;
    Ok(final_path)
}

/// Loads a snapshot file.
///
/// # Errors
/// [`SnapshotError::Io`] (including oversize files), [`SnapshotError::Json`] or [`SnapshotError::Schema`].
pub fn load_snapshot(path: &Path) -> Result<InventorySnapshot, SnapshotError> {
    let meta = std::fs::metadata(path).map_err(io_err(path))?;
    if meta.len() > MAX_SNAPSHOT_BYTES {
        return Err(SnapshotError::Schema(format!(
            "{} is {} bytes, over the {MAX_SNAPSHOT_BYTES} limit",
            path.display(),
            meta.len()
        )));
    }
    let text = std::fs::read_to_string(path).map_err(io_err(path))?;
    InventorySnapshot::from_json_str(&text)
}

/// Summary of a stored snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    /// Snapshot id (file stem).
    pub id: String,
    /// When it was taken.
    pub taken_at: Timestamp,
    /// Layout version it was written with.
    pub schema_version: u32,
}

/// One file in the snapshots directory.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotEntry {
    /// File path.
    pub path: PathBuf,
    /// Parsed summary, or why the file could not be read (corrupt, too new, ...).
    pub meta: Result<SnapshotMeta, String>,
}

/// Lists stored snapshots, newest first. Unreadable files are listed with their error and sort last;
/// a missing directory is an empty list.
///
/// # Errors
/// [`SnapshotError::Io`] if the directory exists but cannot be read.
pub fn list_snapshots(paths: &Paths) -> Result<Vec<SnapshotEntry>, SnapshotError> {
    let dir = paths.snapshots_dir();
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(SnapshotError::Io { path: dir, source: e }),
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !name.ends_with(".json") || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let stem = name.trim_end_matches(".json").to_string();
        let meta = load_snapshot(&path).map_err(|e| e.to_string()).map(|s| SnapshotMeta {
            id: stem,
            taken_at: s.taken_at,
            schema_version: s.schema_version,
        });
        out.push(SnapshotEntry { path, meta });
    }
    out.sort_by(|a, b| match (&a.meta, &b.meta) {
        (Ok(x), Ok(y)) => y.taken_at.cmp(&x.taken_at).then_with(|| a.path.cmp(&b.path)),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => a.path.cmp(&b.path),
    });
    Ok(out)
}

/// The schema version this build writes (re-exported for tooling).
#[must_use]
pub const fn current_schema_version() -> u32 {
    SCHEMA_VERSION
}
