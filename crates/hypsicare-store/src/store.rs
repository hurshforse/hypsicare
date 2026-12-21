//! [`Store`]: the sessions directory: listing, opening, pinning, retention.

use crate::error::{Result, StoreError, check_cancel};
use crate::info::SessionInfo;
use crate::io::{RealIo, StoreIo};
use crate::layout::{self, dir_size};
use crate::reader::SessionReader;
use crate::writer::{NewSession, SessionWriter, WriterConfig};
use hypsicare_core::{BootId, CancelToken, Paths, SessionId, Timestamp};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const DELETING_PREFIX: &str = ".deleting-";

/// When to remove finished sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Remove sessions whose last activity is older than this.
    pub max_age: Option<Duration>,
    /// Remove the oldest sessions until the whole store fits in this many bytes.
    pub max_total_bytes: Option<u64>,
    /// Never remove the newest session that has no `SessionEnd` and no live writer: it is the evidence
    /// of what happened before an unexpected stop. If this makes the size target unreachable, the report
    /// says so ([`RetentionReport::over_budget`]).
    pub keep_latest_unterminated: bool,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self { max_age: None, max_total_bytes: None, keep_latest_unterminated: true }
    }
}

/// Why a session was removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemovalReason {
    /// Older than the maximum age.
    Age,
    /// Removed to bring the store under its size cap.
    Size,
}

/// One removed session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemovedSession {
    /// Which session.
    pub id: SessionId,
    /// Bytes freed.
    pub bytes: u64,
    /// Why.
    pub reason: RemovalReason,
}

/// Outcome of a retention sweep.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RetentionReport {
    /// Sessions removed.
    pub removed: Vec<RemovedSession>,
    /// Sessions skipped because a writer is alive.
    pub kept_active: u32,
    /// Sessions skipped because they are pinned.
    pub kept_pinned: u32,
    /// `1` if the newest unterminated session was protected.
    pub kept_latest_unterminated: u32,
    /// Store size before the sweep.
    pub bytes_before: u64,
    /// Store size after the sweep.
    pub bytes_after: u64,
    /// `true` if the size cap could not be met because only protected sessions remain.
    pub over_budget: bool,
}

/// The sessions directory.
#[derive(Debug, Clone)]
pub struct Store {
    sessions_dir: PathBuf,
    /// Further session roots that are listed and read like the primary one (saved test results, see
    /// [`Store::with_saved_results`]). New sessions are never created there and retention never sweeps them.
    overlay: Vec<PathBuf>,
    io: Arc<dyn StoreIo>,
}

impl Store {
    /// The store at `<data>/sessions` of the given paths.
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        Self::at(paths.sessions_dir())
    }

    /// A store rooted at an explicit sessions directory (created on first write).
    #[must_use]
    pub fn at(sessions_dir: impl Into<PathBuf>) -> Self {
        Self { sessions_dir: sessions_dir.into(), overlay: Vec::new(), io: Arc::new(RealIo) }
    }

    /// The recorded sessions of `paths` together with the saved test results (`<data>/results`), which are
    /// ordinary sessions in their own directory (one small session per finished test, written whether or not a
    /// recording ran). Readers that must agree with the Results view (export, MCP) use this; the recorder keeps
    /// using [`Store::new`], and a retention sweep of this store only ever touches the recorded sessions.
    #[must_use]
    pub fn with_saved_results(paths: &Paths) -> Self {
        Self::new(paths).with_overlay(paths.results_dir())
    }

    /// Also lists and reads the sessions found in `dir` (read-mostly: see [`Store::with_saved_results`]).
    #[must_use]
    pub fn with_overlay(mut self, dir: impl Into<PathBuf>) -> Self {
        self.overlay.push(dir.into());
        self
    }

    /// Replaces the I/O layer (fault injection in tests).
    #[must_use]
    pub fn with_io(mut self, io: Arc<dyn StoreIo>) -> Self {
        self.io = io;
        self
    }

    pub(crate) fn io(&self) -> &Arc<dyn StoreIo> {
        &self.io
    }

    /// The sessions directory.
    #[must_use]
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Directory of one session (an id that is not well-formed maps to an inert path, never outside).
    #[must_use]
    pub fn session_dir(&self, id: &SessionId) -> PathBuf {
        if SessionId::parse(id.as_str()).is_ok() {
            let primary = self.sessions_dir.join(id.as_str());
            if !primary.is_dir()
                && let Some(found) = self.overlay.iter().map(|d| d.join(id.as_str())).find(|p| p.is_dir())
            {
                return found;
            }
            primary
        } else {
            self.sessions_dir.join(".invalid-session-id")
        }
    }

    /// Starts a new session. See [`SessionWriter::create`].
    ///
    /// # Errors
    /// As [`SessionWriter::create`].
    pub fn create_session(&self, new: NewSession, cfg: WriterConfig) -> Result<SessionWriter> {
        SessionWriter::create(self, new, cfg)
    }

    /// Continues an existing session. See [`SessionWriter::open_append`].
    ///
    /// # Errors
    /// As [`SessionWriter::open_append`].
    pub fn reopen_session(&self, id: &SessionId, boot_id: BootId, cfg: WriterConfig) -> Result<SessionWriter> {
        SessionWriter::open_append(self, id, boot_id, cfg)
    }

    /// Opens a reader for one session. Works while a writer is live and after one died.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::Io`].
    pub fn open_session(&self, id: &SessionId) -> Result<SessionReader> {
        self.open_session_with(id, &CancelToken::new())
    }

    /// [`Self::open_session`] that stops scanning when `cancel` fires.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::Io`], [`StoreError::Cancelled`].
    pub fn open_session_with(&self, id: &SessionId, cancel: &CancelToken) -> Result<SessionReader> {
        SessionReader::open_dir_cancellable(id.clone(), &self.session_dir(id), cancel)
    }

    fn ids_in(dir: &Path) -> Result<Vec<SessionId>> {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::io(dir, e)),
        };
        Ok(rd
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().to_str().and_then(|n| SessionId::parse(n).ok()))
            .collect())
    }

    fn session_ids(&self) -> Result<Vec<SessionId>> {
        let mut ids = Self::ids_in(&self.sessions_dir)?;
        for dir in &self.overlay {
            // An overlay that cannot be read must not hide the primary sessions.
            match Self::ids_in(dir) {
                Ok(more) => ids.extend(more),
                Err(e) => tracing::warn!(dir = %dir.display(), error = %e, "overlay sessions directory skipped"),
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Metadata of every session, newest first. A session whose files cannot be read is skipped (and
    /// logged) rather than failing the whole listing; directories that are not valid session ids,
    /// symlinks and dot-directories are ignored.
    ///
    /// # Errors
    /// [`StoreError::Io`] if the sessions directory itself cannot be read.
    ///
    /// Figures for segments covered by a sidecar index are index-derived (see
    /// [`crate::RecoveryReport::unverified_bytes`]); this is what keeps listing cheap.
    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.list_sessions_with(&CancelToken::new())
    }

    /// [`Self::list_sessions`] that stops when `cancel` fires (also in the middle of one session's scan).
    ///
    /// # Errors
    /// [`StoreError::Io`], [`StoreError::Cancelled`].
    pub fn list_sessions_with(&self, cancel: &CancelToken) -> Result<Vec<SessionInfo>> {
        let mut out = Vec::new();
        for id in self.session_ids()?.into_iter().rev() {
            check_cancel(cancel)?;
            match self.session_info_with(&id, cancel) {
                Ok(i) => out.push(i),
                Err(e @ StoreError::Cancelled(_)) => return Err(e),
                Err(e) => tracing::warn!(session = %id.as_str(), error = %e, "session skipped in listing"),
            }
        }
        Ok(out)
    }

    /// Metadata of one session.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::Io`].
    pub fn session_info(&self, id: &SessionId) -> Result<SessionInfo> {
        self.session_info_with(id, &CancelToken::new())
    }

    /// [`Self::session_info`] with cancellation.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::Io`], [`StoreError::Cancelled`].
    pub fn session_info_with(&self, id: &SessionId, cancel: &CancelToken) -> Result<SessionInfo> {
        Ok(self.open_session_with(id, cancel)?.info())
    }

    /// Total bytes of all sessions.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.session_ids().unwrap_or_default().iter().map(|i| dir_size(&self.session_dir(i))).sum()
    }

    pub(crate) fn total_bytes_except(&self, id: &SessionId) -> u64 {
        self.session_ids().unwrap_or_default().iter().filter(|i| *i != id).map(|i| dir_size(&self.session_dir(i))).sum()
    }

    fn require_dir(&self, id: &SessionId) -> Result<PathBuf> {
        let dir = self.session_dir(id);
        if dir.is_dir() { Ok(dir) } else { Err(StoreError::not_found(id)) }
    }

    /// Protects a session from retention and deletion.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::Io`].
    pub fn pin(&self, id: &SessionId) -> Result<()> {
        let dir = self.require_dir(id)?;
        layout::set_pinned(&dir, true).map_err(|e| StoreError::io(&dir, e))
    }

    /// Removes the protection.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::Io`].
    pub fn unpin(&self, id: &SessionId) -> Result<()> {
        let dir = self.require_dir(id)?;
        layout::set_pinned(&dir, false).map_err(|e| StoreError::io(&dir, e))
    }

    /// Whether a session is pinned.
    #[must_use]
    pub fn is_pinned(&self, id: &SessionId) -> bool {
        layout::is_pinned(&self.session_dir(id))
    }

    /// Deletes one session. Refuses an active session and a pinned one.
    ///
    /// # Errors
    /// [`StoreError::Active`], [`StoreError::Pinned`], [`StoreError::NotFound`], [`StoreError::Io`].
    pub fn delete_session(&self, id: &SessionId) -> Result<u64> {
        let dir = self.require_dir(id)?;
        self.delete_dir(id, &dir)
    }

    /// Takes the writer lock (so no writer can start meanwhile), then renames the directory out of the
    /// listing and removes it.
    fn delete_dir(&self, id: &SessionId, dir: &Path) -> Result<u64> {
        let Some(lock) = layout::try_lock(dir) else { return Err(StoreError::Active(id.as_str().into())) };
        if layout::is_pinned(dir) {
            return Err(StoreError::Pinned(id.as_str().into()));
        }
        let bytes = dir_size(dir);
        let doomed = self.sessions_dir.join(format!("{DELETING_PREFIX}{}", id.as_str()));
        let _ = std::fs::remove_dir_all(&doomed);
        std::fs::rename(dir, &doomed).map_err(|e| StoreError::io(dir, e))?;
        drop(lock);
        std::fs::remove_dir_all(&doomed).map_err(|e| StoreError::io(&doomed, e))?;
        Ok(bytes)
    }

    /// Applies a retention policy now. See [`Self::retention_sweep_at`].
    ///
    /// # Errors
    /// As [`Self::retention_sweep_at`].
    pub fn retention_sweep(&self, policy: &RetentionPolicy, cancel: &CancelToken) -> Result<RetentionReport> {
        self.retention_sweep_at(policy, Timestamp::now().wall_ms, cancel)
    }

    /// Removes sessions by age and by total size, oldest first, with `now_ms` as the current time.
    ///
    /// Never removes: a session with a live writer (checked by taking its lock right before deleting),
    /// a pinned session, or (by default) the newest unterminated session. Leftovers of an interrupted
    /// delete are cleaned up first.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`] for the sessions directory. A session that fails
    /// to delete is logged and skipped.
    pub fn retention_sweep_at(
        &self,
        policy: &RetentionPolicy,
        now_ms: i64,
        cancel: &CancelToken,
    ) -> Result<RetentionReport> {
        check_cancel(cancel)?;
        if !self.overlay.is_empty() {
            // Retention is the recorder's business over the recorded sessions only: saved results are never swept.
            let mut primary = self.clone();
            primary.overlay.clear();
            return primary.retention_sweep_at(policy, now_ms, cancel);
        }
        let mut report = RetentionReport::default();
        if let Ok(rd) = std::fs::read_dir(&self.sessions_dir) {
            for e in rd.filter_map(std::result::Result::ok) {
                if e.file_name().to_str().is_some_and(|n| n.starts_with(DELETING_PREFIX)) {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let infos = self.list_sessions_with(cancel)?;
        report.bytes_before = infos.iter().map(|i| i.size_bytes).sum();
        let protected = policy
            .keep_latest_unterminated
            .then(|| {
                infos.iter().filter(|i| i.state() == crate::SessionState::Unterminated).map(|i| i.id.clone()).max()
            })
            .flatten();
        let activity = |i: &SessionInfo| i.last_record.map(|t| t.wall_ms).or(i.start_ms).unwrap_or(0);
        let mut candidates: Vec<&SessionInfo> = Vec::new();
        for i in &infos {
            if i.writer_active {
                report.kept_active += 1;
            } else if i.pinned {
                report.kept_pinned += 1;
            } else if Some(&i.id) == protected.as_ref() {
                report.kept_latest_unterminated += 1;
            } else {
                candidates.push(i);
            }
        }
        candidates.sort_by(|a, b| (activity(a), &a.id).cmp(&(activity(b), &b.id)));
        let mut total = report.bytes_before;
        let mut removed_ids = Vec::new();
        let remove = |i: &SessionInfo, reason: RemovalReason, total: &mut u64, report: &mut RetentionReport| match self
            .delete_dir(&i.id, &self.session_dir(&i.id))
        {
            Ok(bytes) => {
                *total = total.saturating_sub(bytes);
                report.removed.push(RemovedSession { id: i.id.clone(), bytes, reason });
                true
            }
            Err(StoreError::Active(_)) => {
                report.kept_active += 1;
                false
            }
            Err(StoreError::Pinned(_)) => {
                report.kept_pinned += 1;
                false
            }
            Err(e) => {
                tracing::warn!(session = %i.id.as_str(), error = %e, "retention could not remove session");
                false
            }
        };
        if let Some(max_age) = policy.max_age {
            let limit = i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX);
            for i in &candidates {
                check_cancel(cancel)?;
                if now_ms.saturating_sub(activity(i)) > limit && remove(i, RemovalReason::Age, &mut total, &mut report)
                {
                    removed_ids.push(i.id.clone());
                }
            }
        }
        if let Some(cap) = policy.max_total_bytes {
            for i in candidates.iter().filter(|i| !removed_ids.contains(&i.id)) {
                if total <= cap {
                    break;
                }
                check_cancel(cancel)?;
                remove(i, RemovalReason::Size, &mut total, &mut report);
            }
            report.over_budget = total > cap;
        }
        report.bytes_after = total;
        Ok(report)
    }
}
