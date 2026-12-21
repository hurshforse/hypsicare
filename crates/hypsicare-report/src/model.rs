//! Request and outcome types of the export: [`ExportRequest`] in, [`ExportPreview`] / [`ExportResult`] out.

use hypsicare_analyze::Scope;
use hypsicare_core::{
    BootId, EventOrigin, IpPolicy, MetricId, RedactionContext, RedactionCounts, SessionId, SysRoot, TestRunId,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// An explicit selection inside a scope: only these events, metrics and tests. A field that is `None`
/// does not narrow that kind; `Some(vec![])` selects none of it. A selection can only narrow a scope, never
/// widen it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    /// Events, identified by their origin (`kind` + `locator`). Every event with that origin is included.
    pub events: Option<Vec<EventOrigin>>,
    /// Metrics by id.
    pub metrics: Option<Vec<MetricId>>,
    /// Test runs by id.
    pub tests: Option<Vec<TestRunId>>,
}

impl Selection {
    /// `true` if any kind is narrowed.
    #[must_use]
    pub fn is_narrowing(&self) -> bool {
        self.events.is_some() || self.metrics.is_some() || self.tests.is_some()
    }
}

/// What to export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)] // one value per request; boxing would complicate every match
pub enum ExportScope {
    /// Exactly what `scope` shows (a [`Scope::CurrentView`] carries the user's time range, event filter
    /// and metric list), optionally narrowed further to an explicit [`Selection`].
    Selected {
        /// Session, view or everything, as the query layer understands it.
        scope: Scope,
        /// Entries picked by hand inside the scope.
        selection: Option<Selection>,
    },
    /// Every retained session and source.
    Everything,
}

impl ExportScope {
    /// A scope without a hand-picked selection.
    #[must_use]
    pub fn of(scope: Scope) -> Self {
        Self::Selected { scope, selection: None }
    }

    /// The query-layer scope.
    #[must_use]
    pub fn scope(&self) -> Scope {
        match self {
            Self::Selected { scope, .. } => scope.clone(),
            Self::Everything => Scope::All,
        }
    }

    /// The selection, if one narrows the scope.
    #[must_use]
    pub fn selection(&self) -> Option<&Selection> {
        match self {
            Self::Selected { selection: Some(s), .. } if s.is_narrowing() => Some(s),
            _ => None,
        }
    }
}

/// How identifying data is treated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedactionPolicy {
    /// Replace identifying data (hostnames, users, MACs, public IPs, serials, UUIDs, SSIDs, emails and
    /// secrets) with stable placeholders. Turning this off is allowed but is stated at the top of the index
    /// and in the preview warnings.
    pub enabled: bool,
    /// Literal values to remove wherever they appear (the machine's hostname, user name, serials, SSIDs).
    pub context: RedactionContext,
    /// Treatment of private and link-local addresses.
    pub ip_policy: IpPolicy,
    /// Also remove the hostnames recorded in the exported sessions' own `SessionStart` records, and the serial
    /// numbers, WWIDs and Wi-Fi names of their inventory snapshots.
    pub learn_hostnames_from_recordings: bool,
}

impl Default for RedactionPolicy {
    /// Patterns only: the context is empty, so a host name, user name or serial number that does not look
    /// like one is not recognised. This is deterministic (tests, golden files) but is **not** what an
    /// application should use; see [`RedactionPolicy::for_machine`] and [`ExportRequest::new`].
    fn default() -> Self {
        Self {
            enabled: true,
            context: RedactionContext::new(),
            ip_policy: IpPolicy::MaskAll,
            learn_hostnames_from_recordings: true,
        }
    }
}

impl RedactionPolicy {
    /// The default policy plus this machine's hostname, user, home directory and DMI serials, read through
    /// `root` (use [`SysRoot::real`] in the application). [`ExportRequest::new`] does this for you.
    #[must_use]
    pub fn for_machine(root: &SysRoot) -> Self {
        Self { context: RedactionContext::detect(root), ..Self::default() }
    }
}

/// File layout of an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layout {
    /// One file when the content fits [`ExportOptions::single_file_max_bytes`], otherwise a directory.
    Auto,
    /// Always one Markdown file.
    SingleFile,
    /// Always an `index.md` plus parts.
    Directory,
}

/// Tunables of an export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportOptions {
    /// Include the incident report (the four questions) per session.
    pub include_incident_report: bool,
    /// Include the previous-run analysis for sessions that ended without a clean stop.
    pub include_previous_run: bool,
    /// Include the inventory snapshot and the changes during the session.
    pub include_inventory: bool,
    /// Buckets per metric series (clamped to `1..=2000`).
    pub series_buckets: usize,
    /// Most table rows in one events or metrics file (at least 10).
    pub max_rows_per_file: usize,
    /// Size bound of one part in bytes (at least 16 KiB). Every kind of part (events, metrics, tests, summary,
    /// inventory, incident report, previous run) is cut between lines to stay within it, repeating a table's
    /// header (or reopening a fenced block) in the next part; a part exceeds the bound only by one line, and a
    /// line is at most about 32 KiB because every field of untrusted text is cut (2000 characters for
    /// messages, 300 for identifier columns). The index and a single-file export are not split.
    pub max_part_bytes: usize,
    /// Largest size at which [`Layout::Auto`] still produces a single file.
    pub single_file_max_bytes: usize,
    /// The layout.
    pub layout: Layout,
    /// At most this many events per session are written (the export says so when it cuts); `None` is
    /// unlimited.
    pub max_events_per_session: Option<u64>,
    /// Allow writing into a destination that holds other files (never overwrites a file that is not part of
    /// an earlier Hypsicare export).
    pub allow_non_empty_destination: bool,
    /// When set, the index states "generated at" this time (unix ms). By default the output contains no
    /// wall-clock reading, so identical input gives identical bytes.
    pub generated_at_ms: Option<i64>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_incident_report: true,
            include_previous_run: true,
            include_inventory: true,
            series_buckets: 120,
            max_rows_per_file: 2000,
            max_part_bytes: 256 * 1024,
            single_file_max_bytes: 512 * 1024,
            layout: Layout::Auto,
            max_events_per_session: Some(200_000),
            allow_non_empty_destination: false,
            generated_at_ms: None,
        }
    }
}

/// A complete export request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportRequest {
    /// What to export.
    pub scope: ExportScope,
    /// How to redact.
    pub redaction: RedactionPolicy,
    /// Tunables.
    pub options: ExportOptions,
}

impl ExportRequest {
    /// A request with default options whose redaction knows this machine: its host name, user name, home
    /// directory and readable DMI serial numbers are read once, here ([`RedactionPolicy::for_machine`] over
    /// [`SysRoot::real`]), so they are removed wherever they appear. Use [`ExportRequest::with_redaction`]
    /// for a fixed policy (tests, or a machine other than the local one).
    #[must_use]
    pub fn new(scope: ExportScope) -> Self {
        Self::for_root(scope, &SysRoot::real())
    }

    /// As [`ExportRequest::new`], reading the machine's identifiers through `root`.
    #[must_use]
    pub fn for_root(scope: ExportScope, root: &SysRoot) -> Self {
        Self::with_redaction(scope, RedactionPolicy::for_machine(root))
    }

    /// A request with default options and exactly this redaction policy.
    #[must_use]
    pub fn with_redaction(scope: ExportScope, redaction: RedactionPolicy) -> Self {
        Self { scope, redaction, options: ExportOptions::default() }
    }

    /// Everything retained; redaction as in [`ExportRequest::new`].
    #[must_use]
    pub fn everything() -> Self {
        Self::new(ExportScope::Everything)
    }
}

/// What a file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SectionKind {
    /// `index.md`.
    Index,
    /// Session summary.
    Summary,
    /// Incident report.
    Incident,
    /// Previous-run analysis.
    PreviousRun,
    /// Test results.
    Tests,
    /// Inventory snapshot.
    Inventory,
    /// Events table.
    Events,
    /// Metric series.
    Metrics,
    /// Everything in one file.
    Combined,
}

impl SectionKind {
    /// Short plain-language name.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Summary => "session summary",
            Self::Incident => "incident report",
            Self::PreviousRun => "previous run",
            Self::Tests => "tests",
            Self::Inventory => "inventory",
            Self::Events => "events",
            Self::Metrics => "metrics",
            Self::Combined => "single file",
        }
    }
}

/// One file of the export (planned in a preview, written by an export).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportFile {
    /// Path relative to the destination directory, `/`-separated.
    pub path: String,
    /// Size in bytes.
    pub bytes: u64,
    /// What it holds.
    pub section: SectionKind,
    /// Table rows or items in it.
    pub rows: u64,
}

/// The layout actually used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutUsed {
    /// One file.
    SingleFile,
    /// `index.md` plus parts.
    Directory,
}

/// A session covered by the export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCoverage {
    /// The session.
    pub id: SessionId,
    /// Plain-language state: active, ended cleanly (reason), unterminated, or not shown.
    pub state: String,
    /// First record, unix ms.
    pub start_ms: Option<i64>,
    /// Last record, unix ms.
    pub last_record_ms: Option<i64>,
    /// Boots in the part of the session that is covered.
    pub boots: Vec<BootId>,
}

/// Row counts per section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportCounts {
    /// Sessions covered.
    pub sessions: u64,
    /// Distinct boots covered.
    pub boots: u64,
    /// Event rows written.
    pub events: u64,
    /// Metric series written.
    pub metric_series: u64,
    /// Metric table rows written (merged missing runs count as one).
    pub metric_rows: u64,
    /// Test runs written.
    pub tests: u64,
    /// Findings written (incident reports and test results).
    pub findings: u64,
    /// Recorded gaps listed.
    pub gaps: u64,
    /// Service changes listed.
    pub service_changes: u64,
    /// Inventory snapshots covered.
    pub inventory_snapshots: u64,
    /// Incident reports written.
    pub incident_reports: u64,
    /// Previous-run reports written.
    pub previous_run_reports: u64,
}

/// What kind of data is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MissingKind {
    /// A sensor or metric has no value (all samples unavailable, or never recorded).
    UnavailableMetric,
    /// A metric lost samples to unavailable readings, gaps or missing batches.
    PartialMetric,
    /// A recorded gap in the recording.
    Gap,
    /// The session has no end record (this alone does not establish that Linux crashed).
    UnterminatedSession,
    /// Logs that were asked for are not retained or not readable.
    LogsNotRetained,
    /// A section has no data in the scope.
    NoData,
    /// Output was cut by a limit.
    Truncated,
    /// Damaged or undecodable frames in the recording.
    DamagedRecording,
    /// Data the scope withholds (for example tests that straddle a view's edge).
    Withheld,
    /// An analysis could not be produced.
    AnalysisUnavailable,
    /// The selection names something that is not in the scope.
    SelectionUnmatched,
}

impl MissingKind {
    /// Short plain-language label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::UnavailableMetric => "sensor without any value",
            Self::PartialMetric => "metric with missing values",
            Self::Gap => "recording gap",
            Self::UnterminatedSession => "unterminated session",
            Self::LogsNotRetained => "logs not retained",
            Self::NoData => "no data",
            Self::Truncated => "cut by a limit",
            Self::DamagedRecording => "damaged recording",
            Self::Withheld => "withheld by the scope",
            Self::AnalysisUnavailable => "analysis not available",
            Self::SelectionUnmatched => "selection not found",
        }
    }
}

/// One entry of the missing-data list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingItem {
    /// The session, when the item belongs to one.
    pub session: Option<SessionId>,
    /// Category.
    pub kind: MissingKind,
    /// Plain text (redacted and neutralised, not Markdown-escaped).
    pub detail: String,
}

/// What an export would contain, computed by a real dry run without writing anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportPreview {
    /// The scope in plain language.
    pub scope_summary: String,
    /// Layout the export would use.
    pub layout: LayoutUsed,
    /// Sessions covered.
    pub sessions: Vec<SessionCoverage>,
    /// Counts per section.
    pub counts: ExportCounts,
    /// Files that would be written, sorted by path.
    pub files: Vec<ExportFile>,
    /// Total size of those files (exact, not an estimate: it comes from the dry run).
    pub estimated_bytes: u64,
    /// Redactions by category, from running the redactor over the real content.
    pub redactions: RedactionCounts,
    /// `false` when the request turns redaction off.
    pub redaction_enabled: bool,
    /// Sections and sensors without data, gaps, unterminated sessions, logs not retained.
    pub missing: Vec<MissingItem>,
    /// Things the user should know before sharing (redaction off, selections that drop analyses, limits).
    pub warnings: Vec<String>,
}

/// What an export wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportResult {
    /// The destination directory.
    pub dest: PathBuf,
    /// Layout used.
    pub layout: LayoutUsed,
    /// Files written, sorted by path (the bookkeeping marker `.hypsicare-export.json` is not listed).
    pub files: Vec<ExportFile>,
    /// Total bytes of those files.
    pub total_bytes: u64,
    /// Sessions covered.
    pub sessions: Vec<SessionCoverage>,
    /// Counts per section.
    pub counts: ExportCounts,
    /// Redactions by category.
    pub redactions: RedactionCounts,
    /// Missing-data list.
    pub missing: Vec<MissingItem>,
    /// Warnings.
    pub warnings: Vec<String>,
}

/// Stage of an export, for progress reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Reading the scope and preparing redaction.
    Preparing,
    /// Producing content.
    Rendering,
    /// Moving files into the destination.
    Writing,
}

/// A progress report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// Stage.
    pub phase: Phase,
    /// Session being processed.
    pub session: Option<SessionId>,
    /// Section being processed.
    pub section: Option<SectionKind>,
    /// Files produced so far.
    pub files_done: u64,
    /// Bytes produced so far.
    pub bytes_done: u64,
}
