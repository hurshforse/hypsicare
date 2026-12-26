//! `hypsicare-analyze`: the one scope-bound data-access layer and the analyses built on it
//! (`docs/ARCHITECTURE.md` section 7).
//!
//! * [`query`]: sessions, boots, metric catalogue, bucketed series with explicit missing buckets, event
//!   search with scope-bound cursors, tests (finished and unfinished), inventory snapshots and diffs, gaps.
//!   The GUI, the MCP server and the Markdown export all read through [`Query`], so what one can see the
//!   others can see, and no more.
//! * [`scope`]: the serialisable [`Scope`] (`CurrentView`, `Session`, `All`). It is enforced on every
//!   request and again on every result; unknown scope fields are rejected, never ignored.
//! * [`inventory`]: data-only decoding and diffing of stored inventory snapshots (no collector crate is
//!   linked: the read-only MCP server links this crate).
//! * [`timeline`]: unified lanes (tests, events, services, recording state with gaps, boots, annotations,
//!   metric series).
//! * [`previous_run`]: what the recording shows about a run that ended without a clean stop, classified
//!   honestly, with the system journal injected through [`previous_run::JournalSource`].
//! * [`incident`]: four questions about an incident (what changed, what is the evidence, what is missing,
//!   which tests would narrow it down).
//! * [`compare`]: two test runs or two recordings side by side, with an overclocking summary.
//!
//! Rules every module follows: missing data is `Reading::Unavailable` or an explicit entry in a `missing`
//! list, never zero and never a pass; confidence is `Verified` only for deterministic facts; output is
//! deterministic (ordered maps, no clock reads, no non-finite numbers); hostile input (log text, device
//! names, cursors, ranges) never panics and never reaches a path or a command unvalidated.

#![forbid(unsafe_code)]

pub mod compare;
pub mod error;
pub mod incident;
pub mod inventory;
pub mod previous_run;
pub mod query;
mod recorder_notes;
pub mod scope;
pub(crate) mod stats;
pub mod timeline;
pub(crate) mod trust;

pub use error::{AnalyzeError, Result};
pub use query::Query;

/// `1 record`, `3 records`: a number with the words that fit it.
pub(crate) fn counted<N: std::fmt::Display + PartialEq + From<u8>>(n: N, one: &str, many: &str) -> String {
    format!("{n} {}", if n == N::from(1) { one } else { many })
}
pub use scope::Scope;
