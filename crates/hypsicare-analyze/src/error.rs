//! The error type shared by every query and analysis entry point.

use hypsicare_core::{MetricId, SessionId};
use hypsicare_store::StoreError;

/// Why a query or an analysis could not be answered.
///
/// Missing *data* is not an error: it is reported inside the result (a `Reading::Unavailable`, a `missing`
/// list). Errors mean the request itself cannot be served.
#[derive(Debug, thiserror::Error)]
pub enum AnalyzeError {
    /// The request names data outside the [`crate::Scope`] the query layer was created with.
    #[error("outside the sharing scope: {what}")]
    OutOfScope {
        /// What was asked for (human text, never log content).
        what: String,
    },
    /// No such session in the store.
    #[error("session {0} not found")]
    UnknownSession(SessionId),
    /// The metric is not in the session's metric table.
    #[error("metric {0} is not recorded in this session")]
    UnknownMetric(MetricId),
    /// A pagination cursor is malformed, belongs to another query or scope, or points nowhere.
    #[error("invalid cursor: {0}")]
    InvalidCursor(String),
    /// The request is malformed (empty metric list where one is needed, impossible parameter, ...).
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// A time or item the analysis needs does not exist (for example no incident time for a cleanly
    /// ended session).
    #[error("not applicable: {0}")]
    NotApplicable(String),
    /// The operation was cancelled through its token.
    #[error("operation cancelled")]
    Cancelled,
    /// The store failed.
    #[error("store error: {0}")]
    Store(StoreError),
}

/// Result alias of this crate.
pub type Result<T> = std::result::Result<T, AnalyzeError>;

impl From<StoreError> for AnalyzeError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Cancelled(_) => Self::Cancelled,
            StoreError::UnknownMetric(m) => Self::UnknownMetric(m),
            StoreError::InvalidCursor(s) => Self::InvalidCursor(s),
            StoreError::NotFound(s) => match SessionId::parse(&s) {
                Ok(id) => Self::UnknownSession(id),
                Err(_) => Self::Store(StoreError::NotFound(s)),
            },
            other => Self::Store(other),
        }
    }
}

impl From<hypsicare_core::Cancelled> for AnalyzeError {
    fn from(_: hypsicare_core::Cancelled) -> Self {
        Self::Cancelled
    }
}
