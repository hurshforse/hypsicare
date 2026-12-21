//! The store's error type.

use hypsicare_core::{CancelReason, MetricId, SessionId};
use std::path::PathBuf;

/// Everything that can go wrong in the store.
///
/// Note that *degraded writing* (low disk, caps, `ENOSPC`) is deliberately **not** an error: the writer
/// reports it through [`crate::AppendOutcome`] and [`crate::WriterMode`] so a recorder never dies of it.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A filesystem operation failed.
    #[error("i/o error on {path}: {source}")]
    Io {
        /// File or directory involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// No such session directory.
    #[error("session {0} not found")]
    NotFound(String),
    /// Another live writer holds the session's advisory lock.
    #[error("session {0} is locked by another writer")]
    AlreadyLocked(String),
    /// The session directory has no readable segment to continue from.
    #[error("session {0} has no segments")]
    NoSegments(String),
    /// A record's encoding exceeds the frame size limit.
    #[error("record encodes to {size} bytes, the frame limit is {max}")]
    RecordTooLarge {
        /// Encoded size.
        size: usize,
        /// Maximum payload size.
        max: usize,
    },
    /// A record could not be encoded (for example it holds a malformed id).
    #[error("record cannot be encoded: {0}")]
    Encode(String),
    /// The writer was already finished.
    #[error("session writer is closed")]
    Closed,
    /// The session already has a clean `SessionEnd` and reopening it was not requested.
    #[error("session {0} already ended cleanly")]
    SessionEnded(String),
    /// A metric index was redefined with a different description (indices are append-only).
    #[error("metric index {index} is already defined with a different description")]
    MetricConflict {
        /// The conflicting index.
        index: u32,
    },
    /// The metric is not in the session's metric table.
    #[error("metric {0:?} is not in this session")]
    UnknownMetric(MetricId),
    /// A pagination cursor does not point at a frame of this session.
    #[error("invalid cursor: {0}")]
    InvalidCursor(String),
    /// A session id failed validation.
    #[error("malformed session id {0:?}")]
    InvalidSessionId(String),
    /// The session is being written right now and the operation needs it to be idle.
    #[error("session {0} is active")]
    Active(String),
    /// The session is pinned and the operation would remove it.
    #[error("session {0} is pinned")]
    Pinned(String),
    /// The operation was cancelled through its token.
    #[error("operation cancelled ({0:?})")]
    Cancelled(CancelReason),
}

impl StoreError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }

    /// An I/O error from reading or scanning a file: a cancelled scan becomes [`StoreError::Cancelled`].
    pub(crate) fn scan(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        match crate::format::scan_cancelled(&source) {
            Some(reason) => Self::Cancelled(reason),
            None => Self::Io { path: path.into(), source },
        }
    }

    pub(crate) fn not_found(id: &SessionId) -> Self {
        Self::NotFound(id.as_str().to_string())
    }
}

/// Result alias.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Maps a token's state to an error.
pub(crate) fn check_cancel(cancel: &hypsicare_core::CancelToken) -> Result<()> {
    cancel.check().map_err(|c| StoreError::Cancelled(c.0))
}

/// `true` for `ENOSPC` / `EDQUOT` style failures.
#[must_use]
pub fn is_disk_full(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(28 | 122))
        || matches!(err.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded)
}
