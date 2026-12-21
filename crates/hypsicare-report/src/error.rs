//! The error type of the export.

use hypsicare_analyze::error::AnalyzeError;
use std::path::PathBuf;

/// Why a preview or an export could not be produced.
///
/// Missing *data* is never an error: it is listed in the preview and in the export's own "missing data"
/// section. Errors mean the request itself cannot be served or the destination is not safe.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    /// The scope could not be read.
    #[error("analysis failed: {0}")]
    Analyze(AnalyzeError),
    /// An I/O operation on the destination failed.
    #[error("I/O error on {path}: {source}")]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// The operation was cancelled; nothing was written (or an earlier export in the destination is
    /// untouched).
    #[error("export cancelled")]
    Cancelled,
    /// The request is inconsistent.
    #[error("invalid export request: {0}")]
    InvalidRequest(String),
    /// The destination is a symlink, not a directory, or otherwise not safe to write into.
    #[error("unsafe destination: {0}")]
    UnsafeDestination(String),
    /// The destination holds files that are not a previous Hypsicare export.
    #[error("destination {0} is not empty and is not a previous Hypsicare export")]
    DestinationNotEmpty(PathBuf),
    /// A file the export would create exists and does not belong to a previous export.
    #[error("refusing to overwrite {0}: it is not part of a previous Hypsicare export")]
    WouldOverwrite(PathBuf),
    /// A single-file export would exceed the in-memory limit.
    #[error("export too large for a single file ({0} bytes); use the directory layout")]
    TooLargeForSingleFile(u64),
}

impl From<AnalyzeError> for ReportError {
    fn from(e: AnalyzeError) -> Self {
        match e {
            AnalyzeError::Cancelled => Self::Cancelled,
            other => Self::Analyze(other),
        }
    }
}

impl ReportError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}

/// Result alias of this crate.
pub type Result<T> = std::result::Result<T, ReportError>;
