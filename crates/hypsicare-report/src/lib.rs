//! `hypsicare-report`: Markdown export with preview and redaction (`docs/ARCHITECTURE.md` section 7).
//!
//! Everything is read through `hypsicare-analyze`'s [`Query`](hypsicare_analyze::Query) layer under its
//! [`Scope`](hypsicare_analyze::Scope), so the export, the GUI and the MCP server agree on what a scope
//! contains. Everything that leaves the machine passes through one [`Redactor`](hypsicare_core::Redactor).
//!
//! | piece | what it does |
//! |---|---|
//! | [`ExportRequest`] | scope (selected view, optional hand-picked selection, or everything), redaction policy, options |
//! | [`preview`] / [`preview_with`] | a real dry run: scope in words, sessions, counts, the exact file list and sizes, redactions by category, missing data, warnings; writes nothing |
//! | [`export`] | writes the files atomically into a destination directory |
//! | [`snippet`] | one incident report, finding or test result as a Markdown string (clipboard) |
//! | [`Scrub`] and [`text`] | the text pipeline that makes untrusted text inert |
//!
//! # Guarantees
//!
//! * Missing data is stated (`gap`, `unavailable: ...`, `no samples`, `n/a`), never printed as `0`.
//! * Untrusted text (log messages, unit and process names, device strings, analysis text) is neutralised
//!   (ANSI and control characters), redacted, made single-line, truncated and then escaped or put in a code
//!   span whose delimiter beats any backtick run. The export contains no raw HTML.
//! * The same input gives the same bytes: no clock is read; a "generated at" line appears only when the
//!   request supplies the time.
//! * The destination is written through a private staging directory and renamed into place; a cancelled or
//!   failed export leaves nothing behind (and an earlier export in the destination intact); symlinks are
//!   never followed; files are `0600`, directories `0700`. The destination must belong to the current user
//!   and not be writable by others. The marker file of a previous export is treated as untrusted: it lists
//!   a size and SHA-256 digest per file, and only a regular file that still matches is replaced, found by
//!   walking real directories with `openat`/`O_NOFOLLOW`.
//! * Every part of a directory export is cut between lines to stay within
//!   [`ExportOptions::max_part_bytes`] (plus at most one line), not only events and metrics; tables repeat
//!   their header in the continuation.
//! * Redaction never depends on how hidden characters (zero-width, bidi, control) or escape sequences are
//!   placed inside a value, and inventory changes are redacted with the names of the fields they belong to,
//!   so a changed serial number or password cannot appear in a change table.
//! * No network code.

#![forbid(unsafe_code)]

mod analysis;
pub mod error;
mod fmt;
mod fsio;
mod md;
mod model;
mod parts;
mod pipeline;
pub mod scrub;
pub mod snippet;
pub mod text;

pub use error::{ReportError, Result};
pub use fmt::format_number;
pub use fsio::MARKER_FILE;
pub use model::{
    ExportCounts, ExportFile, ExportOptions, ExportPreview, ExportRequest, ExportResult, ExportScope, Layout,
    LayoutUsed, MissingItem, MissingKind, Phase, Progress, RedactionPolicy, SectionKind, Selection, SessionCoverage,
};
pub use scrub::Scrub;

use hypsicare_core::CancelToken;
use hypsicare_store::Store;
use parts::FileSink;
use std::path::Path;

/// Discards content; used by the preview.
struct CountingSink;

impl FileSink for CountingSink {
    fn put(&mut self, _path: &str, _content: &[u8]) -> Result<()> {
        Ok(())
    }
}

/// What `request` would export, from a real dry run: the whole content is produced and redacted in
/// memory, one part at a time, and thrown away. Nothing is written anywhere. It reads as much data as the
/// export does, so for a large scope use [`preview_with`] to be able to cancel it.
///
/// # Errors
/// [`ReportError::Analyze`] when the scope cannot be read.
pub fn preview(store: &Store, request: &ExportRequest) -> Result<ExportPreview> {
    preview_with(store, request, &CancelToken::new(), &mut |_| {})
}

/// As [`preview`], with cancellation and progress reports.
///
/// # Errors
/// [`ReportError::Cancelled`] if `cancel` fires; otherwise as [`preview`].
pub fn preview_with(
    store: &Store,
    request: &ExportRequest,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(&Progress),
) -> Result<ExportPreview> {
    let o = pipeline::run(store, request, cancel, progress, &mut CountingSink)?;
    let estimated_bytes = o.files.iter().map(|f| f.bytes).sum();
    Ok(ExportPreview {
        scope_summary: o.scope_summary,
        layout: o.layout,
        sessions: o.sessions,
        counts: o.counts,
        files: o.files,
        estimated_bytes,
        redactions: o.redactions,
        redaction_enabled: o.redaction_enabled,
        missing: o.missing,
        warnings: o.warnings,
    })
}

/// Writes the export into `dest_dir`.
///
/// `dest_dir` is created (mode `0700`) if it does not exist. It must otherwise be empty, hold a previous
/// Hypsicare export (see [`MARKER_FILE`]; that export is replaced), or the request must set
/// [`ExportOptions::allow_non_empty_destination`]. Nothing in the destination changes until the content is
/// complete; cancelling (or any error) before that leaves the destination as it was.
///
/// # Errors
/// [`ReportError::Cancelled`], [`ReportError::UnsafeDestination`], [`ReportError::DestinationNotEmpty`],
/// [`ReportError::WouldOverwrite`], [`ReportError::Io`], or a failure to read the scope.
pub fn export(
    store: &Store,
    request: &ExportRequest,
    dest_dir: &Path,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(&Progress),
) -> Result<ExportResult> {
    let dest = fsio::prepare(dest_dir, request.options.allow_non_empty_destination)?;
    let mut staging = dest.stage()?;
    let o = pipeline::run(store, request, cancel, progress, &mut staging)?;
    if cancel.is_cancelled() {
        return Err(ReportError::Cancelled);
    }
    progress(&Progress {
        phase: Phase::Writing,
        session: None,
        section: None,
        files_done: o.files.len() as u64,
        bytes_done: o.files.iter().map(|f| f.bytes).sum(),
    });
    staging.commit(&o.files, o.layout)?;
    let total_bytes = o.files.iter().map(|f| f.bytes).sum();
    Ok(ExportResult {
        dest: dest_dir.to_path_buf(),
        layout: o.layout,
        files: o.files,
        total_bytes,
        sessions: o.sessions,
        counts: o.counts,
        redactions: o.redactions,
        missing: o.missing,
        warnings: o.warnings,
    })
}
