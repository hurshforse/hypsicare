//! Error types: [`RecorderError`] for the library API, [`ControlError`] on the wire.

use hypsicare_core::PathsError;
use hypsicare_store::StoreError;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Everything that can stop the recorder from starting or a library call from completing.
#[derive(Debug, thiserror::Error)]
pub enum RecorderError {
    /// Another recorder of this user already holds the single-instance lock.
    #[error("another hypsicared is already running (lock file {lock}{})", .pid.map_or(String::new(), |p| format!(", pid {p}")))]
    AlreadyRunning {
        /// The lock file that is held.
        lock: PathBuf,
        /// Pid written by the holder, when readable.
        pid: Option<u32>,
    },
    /// Directories could not be resolved or created.
    #[error(transparent)]
    Paths(#[from] PathsError),
    /// The session store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A file-system or socket operation failed.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },
    /// The control socket path does not fit into `sockaddr_un`.
    #[error("control socket path is too long ({len} bytes, at most {max}): {path}")]
    SocketPathTooLong {
        /// The path.
        path: PathBuf,
        /// Its length in bytes.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// A configuration value or file is invalid.
    #[error("invalid configuration: {0}")]
    Config(String),
    /// The daemon process could not be started.
    #[error("cannot start hypsicared: {0}")]
    Spawn(String),
}

impl RecorderError {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io { context: context.into(), source }
    }
}

/// Machine-readable class of a refused control request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    /// The request could not be understood (invalid JSON, unknown variant, wrong field types).
    BadRequest,
    /// The request is well-formed but not allowed (for example a non-test record in `TestRecord`).
    Forbidden,
    /// The daemon is not recording, so there is nothing to forward the record to.
    NotRecording,
    /// A session is already being recorded; use `SetConfig`.
    AlreadyRecording,
    /// A configuration value is out of range or inconsistent.
    InvalidConfig,
    /// Too many control connections are open.
    Busy,
    /// The daemon is shutting down.
    ShuttingDown,
    /// The daemon failed to do what was asked; see the message.
    Internal,
    /// A code written by a newer version.
    #[serde(other)]
    Unknown,
}

/// A refused or failed control request, as sent to the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct ControlError {
    /// Class of the failure.
    pub code: ErrorCode,
    /// Human-readable explanation (never contains log content).
    pub message: String,
}

impl ControlError {
    /// Builds an error.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}
