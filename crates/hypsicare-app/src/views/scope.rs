//! What the user has collected, in the vocabulary of the analysis layer, and the data providers that AI
//! access and Export share.
//!
//! The shell keeps a selection ([`crate::state::ExportSelection`], the brushed time range, the open
//! session). [`Collected`] reads it once and turns it into an analysis [`Scope`] (a *view* of one session:
//! range, event filter and metrics) and a report [`Selection`] (the hand-picked events, metrics and tests).
//! Two providers implement [`ShareData`]: the real one over the stored recordings and a deterministic demo
//! one, so both views can show every state in `--demo` without ever touching a recording.

use super::timeline::demo::World;
use super::timeline::{missing_of, newest_first};
use crate::privacy::{PrivacyHandle, PrivacyPolicy};
use crate::state::{AppState, ExportEntry};
use crate::units::{format_utc_clock, format_utc_datetime};
use hypsicare_analyze::query::{EventRequest, SessionSummary};
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{
    CancelToken, EventFilter, EventOrigin, MetricId, Missing, Paths, RedactionCategory, Redactor, SessionId, TestRunId,
    TimeRange,
};
use hypsicare_report::{
    ExportCounts, ExportFile, ExportOptions, ExportPreview, ExportRequest, ExportResult, ExportScope, LayoutUsed,
    MissingItem, MissingKind, Progress, ReportError, SectionKind, Selection, SessionCoverage,
};
use hypsicare_store::{SessionState, Store};

/// The selection of the shell as the analysis layer understands it.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Collected {
    /// Sessions named by the selection, then the session being looked at.
    pub candidates: Vec<SessionId>,
    /// The brushed range, or the hull of the collected metric windows.
    pub range: Option<TimeRange>,
    /// Metrics collected, without duplicates, in the order added.
    pub metrics: Vec<MetricId>,
    /// Individually picked events.
    pub events: Vec<EventOrigin>,
    /// Individually picked test runs.
    pub tests: Vec<TestRunId>,
    /// The event filter in force where the selection was made; `None` means every event.
    pub filter: Option<EventFilter>,
    /// The same filters in words.
    pub filter_notes: Vec<String>,
    /// Number of entries in the shell's selection.
    pub entries: usize,
}

/// How the session of a "current view" was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Basis {
    /// The selection or the open view names it.
    Named,
    /// Nothing names a session: the newest recording is assumed.
    Newest,
}

impl Collected {
    /// Reads the shell's selection.
    pub(crate) fn from_state(state: &AppState) -> Self {
        let mut c = Self::default();
        let mut hull: Option<TimeRange> = None;
        for e in &state.export.entries {
            match e {
                ExportEntry::Session(s) => {
                    if !c.candidates.contains(s) {
                        c.candidates.push(s.clone());
                    }
                }
                ExportEntry::Event(o) => c.events.push(o.clone()),
                ExportEntry::Test(t) => c.tests.push(t.clone()),
                ExportEntry::Metric { metric, range } => {
                    if !c.metrics.contains(metric) {
                        c.metrics.push(metric.clone());
                    }
                    hull = Some(match hull {
                        Some(h) => TimeRange::new(h.start_ms.min(range.start_ms), h.end_ms.max(range.end_ms)),
                        None => *range,
                    });
                }
            }
        }
        if let Some(s) = &state.selected_session
            && !c.candidates.contains(s)
        {
            c.candidates.push(s.clone());
        }
        c.range = state.export.range.or(state.time_selection).or(hull);
        c.filter = state.export.event_filter.clone();
        c.filter_notes = state.export.filters.clone();
        c.entries = state.export.entries.len();
        c
    }

    /// `true` when the user collected something (entries or a range), not merely opened a session.
    pub(crate) fn has_selection(&self) -> bool {
        self.entries > 0 || self.range.is_some()
    }

    /// The session a "current view" is about: the chosen one if it exists, else the first named one that
    /// exists, else the newest recording.
    pub(crate) fn pick_session(
        &self,
        sessions: &[SessionSummary],
        chosen: Option<&SessionId>,
    ) -> Option<(SessionId, Basis)> {
        let exists = |id: &SessionId| sessions.iter().any(|s| &s.id == id);
        if let Some(c) = chosen.filter(|c| exists(c)) {
            return Some((c.clone(), Basis::Named));
        }
        if let Some(c) = self.candidates.iter().find(|c| exists(c)) {
            return Some((c.clone(), Basis::Named));
        }
        sessions.iter().max_by_key(|s| s.id.clone()).map(|s| (s.id.clone(), Basis::Newest))
    }

    /// The view of `session` that the selection describes. Without a collected range the whole `span` of
    /// the recording is used; `None` when neither exists (an empty recording).
    pub(crate) fn view(&self, session: &SessionId, span: Option<TimeRange>) -> Option<Scope> {
        let range = self.range.or(span)?;
        let filter = self.filter.clone().unwrap_or_default();
        Some(Scope::view(session.clone(), range, &filter, self.metrics.clone()))
    }

    /// `true` when nothing narrows the session (no range, metric or filter was collected): an export then
    /// takes the whole recording.
    pub(crate) fn is_whole_session(&self) -> bool {
        self.range.is_none() && self.metrics.is_empty() && self.filter.is_none()
    }

    /// The hand-picked entries, narrowing only the kinds that have picks.
    pub(crate) fn selection(&self) -> Option<Selection> {
        let sel = Selection {
            events: (!self.events.is_empty()).then(|| self.events.clone()),
            metrics: (!self.metrics.is_empty()).then(|| self.metrics.clone()),
            tests: (!self.tests.is_empty()).then(|| self.tests.clone()),
        };
        sel.is_narrowing().then_some(sel)
    }

    /// The selection in words, one line per aspect, for the cards of both views.
    pub(crate) fn lines(&self, session: Option<&SessionId>, whole_session: bool) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(s) = session {
            out.push(format!("Session {s}"));
        }
        out.push(match self.range {
            Some(r) => format!("Range {} to {} UTC", format_utc_datetime(r.start_ms), format_utc_clock(r.end_ms)),
            None => "Range: the whole recording".to_string(),
        });
        let m = self.metrics.len();
        out.push(if whole_session {
            "Metrics: every recorded metric".to_string()
        } else if m == 0 {
            "Metrics: none collected, so no metric series".to_string()
        } else {
            format!("Metrics: {m} ({})", join_short(self.metrics.iter().map(MetricId::as_str), 3))
        });
        out.push(match (&self.filter, self.events.len()) {
            (None, 0) => "Events: all events in the range".to_string(),
            (None, n) => format!("Events: {n} picked by hand; no filter was recorded"),
            (Some(f), n) => {
                let what = filter_words(f);
                if n == 0 { format!("Events: {what}") } else { format!("Events: {n} picked by hand ({what})") }
            }
        });
        if !self.tests.is_empty() {
            out.push(format!("Tests: {} picked", self.tests.len()));
        }
        out
    }
}

/// `a, b, c and 4 more`.
fn join_short<'a>(items: impl Iterator<Item = &'a str>, shown: usize) -> String {
    let all: Vec<&str> = items.collect();
    let mut s = all.iter().take(shown).copied().collect::<Vec<_>>().join(", ");
    if all.len() > shown {
        s.push_str(&format!(" and {} more", all.len() - shown));
    }
    s
}

/// A filter in words.
pub(crate) fn filter_words(f: &EventFilter) -> String {
    let mut parts = Vec::new();
    if let Some(s) = f.min_severity {
        parts.push(format!("{} or worse", s.name()));
    }
    if !f.sources.is_empty() {
        parts.push(crate::widgets::chips::count(f.sources.len(), "source", "sources"));
    }
    for (k, v) in [("component", &f.component), ("process", &f.process), ("unit", &f.unit), ("text", &f.text)] {
        if let Some(v) = v {
            parts.push(format!("{k} {}", crate::widgets::sanitize_inline(v, 40)));
        }
    }
    if !f.tags.is_empty() {
        parts.push(crate::widgets::chips::count(f.tags.len(), "tag", "tags"));
    }
    if parts.is_empty() { "all events".to_string() } else { parts.join(", ") }
}

/// What a scope covers, in one line.
pub(crate) fn scope_sentence(scope: &Scope) -> String {
    match scope {
        Scope::All => "everything retained: every stored recording, including ones recorded later".to_string(),
        Scope::Session { id } => format!("the whole session {id}"),
        Scope::CurrentView(v) => {
            let m = v.metrics.len();
            format!(
                "a view of session {}: {} to {} UTC, {}, {}",
                v.session,
                format_utc_datetime(v.range.start_ms),
                format_utc_clock(v.range.end_ms),
                filter_words(&v.filter_as_event_filter()),
                if m == 0 { "no metric series".to_string() } else { format!("{m} metric series") }
            )
        }
    }
}

/// What an export of `scope` covers, in one line. An export is a snapshot: it never contains recordings
/// made after it ran, so [`Scope::All`] is worded as "stored now", unlike a grant ([`scope_sentence`]).
pub(crate) fn export_scope_sentence(scope: &Scope) -> String {
    match scope {
        Scope::All => "everything retained: every recording stored now".to_string(),
        other => scope_sentence(other),
    }
}

/// `ViewScope`'s filter as an [`EventFilter`] (for wording only).
trait ViewFilterWords {
    fn filter_as_event_filter(&self) -> EventFilter;
}

impl ViewFilterWords for hypsicare_analyze::scope::ViewScope {
    fn filter_as_event_filter(&self) -> EventFilter {
        self.filter.to_event_filter(None)
    }
}

/// One redaction example: a recorded line before and after.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sample {
    /// When it happened (unix ms), if known.
    pub at_ms: Option<i64>,
    /// The line as recorded.
    pub before: String,
    /// The line as an AI client (or an export) would see it.
    pub after: String,
}

/// The result of a redaction dry run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DryRun {
    /// The report pipeline's preview of the scope with redaction on.
    pub preview: ExportPreview,
    /// Lines the redactor changed, with before and after.
    pub samples: Vec<Sample>,
    /// Events looked at for the samples.
    pub scanned: u64,
    /// Events the preview read per session at most.
    pub event_cap: u64,
    /// What the Settings policy asks for that AI clients do not get (see [`crate::privacy`]).
    pub gap: DryRunGap,
}

/// The difference between the Settings policy and what `hypsicare-mcp` applies, measured on the data.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct DryRunGap {
    /// The policy asks for more than the MCP server does (extra names, or readable private addresses).
    pub policy_differs: bool,
    /// Names the user added in Settings that still appear in the text an AI client would see, with how many
    /// scanned lines carry each. Empty when none of them occurs in the scanned lines.
    pub names_left_in_text: Vec<(String, u64)>,
}

/// Everything the two views need from the recordings. Every call runs on a job thread.
pub(crate) trait ShareData: Send + Sync {
    /// The stored sessions, newest first.
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing>;
    /// The request for `scope`, with machine-aware redaction (`redact`) and `options`.
    fn request(&self, scope: ExportScope, redact: bool, options: ExportOptions) -> ExportRequest;
    /// A real dry run of the export pipeline.
    fn preview(&self, req: &ExportRequest, cancel: &CancelToken) -> Result<ExportPreview, ReportError>;
    /// Writes the export.
    fn export(
        &self,
        req: &ExportRequest,
        dest: &std::path::Path,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<ExportResult, ReportError>;
    /// The redaction dry run for a grant over `scope`.
    fn dry_run(&self, scope: &Scope, cancel: &CancelToken) -> Result<DryRun, Missing>;
    /// `true` when exporting really writes files (not in demo mode).
    fn writes_files(&self) -> bool;
}

/// Events the redaction dry run reads per session at most.
pub(crate) const DRY_RUN_EVENT_CAP: u64 = 2000;
/// Events looked at for the before/after lines.
const SAMPLE_SCAN: usize = 400;
/// Before/after lines shown.
const SAMPLES_SHOWN: usize = 5;

/// The provider over the stored recordings.
pub(crate) struct StoreShare {
    paths: Paths,
    privacy: PrivacyHandle,
}

impl StoreShare {
    /// A provider over the recordings under `paths`; exports use the policy in `privacy` as it is when they
    /// are asked for.
    pub(crate) fn new(paths: Paths, privacy: PrivacyHandle) -> Self {
        Self { paths, privacy }
    }

    fn store(&self) -> Store {
        Store::with_saved_results(&self.paths)
    }
}

impl ShareData for StoreShare {
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        let q = Query::new(&self.store(), Scope::All).with_cancel(cancel.clone());
        q.list_sessions().map(newest_first).map_err(|e| missing_of(&e))
    }

    fn request(&self, scope: ExportScope, redact: bool, options: ExportOptions) -> ExportRequest {
        let mut r = ExportRequest::new(scope);
        self.privacy.get().apply_to(&mut r.redaction);
        r.redaction.enabled = redact;
        r.options = options;
        r
    }

    fn preview(&self, req: &ExportRequest, cancel: &CancelToken) -> Result<ExportPreview, ReportError> {
        hypsicare_report::preview_with(&self.store(), req, cancel, &mut |_| {})
    }

    fn export(
        &self,
        req: &ExportRequest,
        dest: &std::path::Path,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<ExportResult, ReportError> {
        hypsicare_report::export(&self.store(), req, dest, cancel, progress)
    }

    fn dry_run(&self, scope: &Scope, cancel: &CancelToken) -> Result<DryRun, Missing> {
        let store = self.store();
        let options = ExportOptions {
            include_incident_report: false,
            include_previous_run: false,
            include_inventory: false,
            max_events_per_session: Some(DRY_RUN_EVENT_CAP),
            series_buckets: 12,
            ..ExportOptions::default()
        };
        // AI clients get what hypsicare-mcp applies, not the Settings policy (which it does not read): the
        // counts come from a request without the policy's additions.
        let mut req = ExportRequest::new(ExportScope::of(scope.clone()));
        req.options = options;
        let preview = hypsicare_report::preview_with(&store, &req, cancel, &mut |_| {})
            .map_err(|e| Missing::error(e.to_string()))?;
        let policy = self.privacy.get();
        let mut left: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        // Before/after lines: the newest session in scope, through the very redactor an MCP connection uses.
        let q = Query::new(&store, scope.clone()).with_cancel(cancel.clone());
        let mut samples = Vec::new();
        let mut scanned = 0_u64;
        let target = match scope.only_session() {
            Some(id) => Some(id.clone()),
            None => q.list_sessions().ok().and_then(|l| l.into_iter().map(|s| s.id).max()),
        };
        if let Some(id) = target
            && let Ok(sq) = q.session(&id)
            && let Ok(found) = sq.events(&EventRequest {
                filter: EventFilter::any(),
                limit: SAMPLE_SCAN,
                want_total: false,
                order: hypsicare_store::Order::Newest,
                ..EventRequest::default()
            })
        {
            let shield = hypsicare_mcp::shield::Shield::new(&hypsicare_mcp::shield::context_from_environment());
            // The server also knows the serial numbers and Wi-Fi names of the session's recorded inventories.
            if let Ok(reader) = store.open_session_with(&id, cancel)
                && let Ok(list) = reader.inventories(cancel)
            {
                for inv in list.iter().take(64) {
                    shield.extend_context(&hypsicare_core::RedactionContext::from_inventory_json(&inv.snapshot.json));
                }
            }
            for hit in found.events {
                scanned += 1;
                let after = shield.redact_str(&hit.event.message);
                for name in names_left(&after, &policy.mcp_gap().extra_names) {
                    *left.entry(name).or_insert(0) += 1;
                }
                if after != hit.event.message && samples.len() < SAMPLES_SHOWN {
                    samples.push(Sample { at_ms: Some(hit.event.ts.wall_ms), before: hit.event.message, after });
                }
            }
        }
        let gap =
            DryRunGap { policy_differs: !policy.mcp_gap().is_empty(), names_left_in_text: left.into_iter().collect() };
        Ok(DryRun { preview, samples, scanned, event_cap: DRY_RUN_EVENT_CAP, gap })
    }

    fn writes_files(&self) -> bool {
        true
    }
}

/// The deterministic demo provider: nothing is read from or written to the machine.
pub(crate) struct DemoShare {
    world: World,
    privacy: PrivacyHandle,
}

/// The names of `names` that still occur in `text` (case-insensitive). A name that is shorter than three
/// characters is not looked for: it would match inside ordinary words.
pub(crate) fn names_left(text: &str, names: &[String]) -> Vec<String> {
    let lower = text.to_lowercase();
    names.iter().filter(|n| n.chars().count() >= 3 && lower.contains(&n.to_lowercase())).cloned().collect()
}

/// Recorded-looking lines with identifiers, redacted for the demo previews.
const DEMO_LINES: [&str; 6] = [
    "wlan0: associated with 3c:52:82:aa:10:5e (192.168.1.23)",
    "NetworkManager: user demo@example.org authenticated against 10.4.7.9",
    "usb 1-2: SerialNumber: DEMO-SN-48213 attached",
    "token=ghp_demoDEMOdemoDEMOdemoDEMOdemoDEMO12 rejected by proxy",
    "nvme0: I/O 214 QID 3 timeout, aborting",
    "kernel: Out of memory: Killed process 4211 (cc1plus)",
];

impl DemoShare {
    /// The demo world at `now_ms`.
    pub(crate) fn new(now_ms: i64, privacy: PrivacyHandle) -> Self {
        Self { world: World::new(now_ms), privacy }
    }

    fn redacted_demo_lines(&self) -> (hypsicare_core::RedactionCounts, Vec<Sample>) {
        let r = Redactor::new();
        let mut samples = Vec::new();
        for line in DEMO_LINES {
            let after = r.redact(line).into_owned();
            if after != line {
                samples.push(Sample { at_ms: None, before: line.to_string(), after });
            }
        }
        (r.counts(), samples)
    }

    fn demo_preview(&self, scope: &ExportScope) -> ExportPreview {
        let (redactions, _) = self.redacted_demo_lines();
        let sessions: Vec<SessionCoverage> = self
            .world
            .summaries()
            .iter()
            .filter(|s| scope.scope().allows_session(&s.id))
            .map(|s| SessionCoverage {
                id: s.id.clone(),
                state: match s.state {
                    Some(SessionState::Active) => "recording now".into(),
                    Some(SessionState::EndedCleanly(_)) => "stopped normally".into(),
                    Some(SessionState::Unterminated) => "ended without a stop record".into(),
                    None => "state unknown".into(),
                },
                start_ms: s.start_ms,
                last_record_ms: s.last_record_ms,
                boots: s.boot_ids.clone(),
            })
            .collect();
        let n = sessions.len() as u64;
        let files = vec![
            ExportFile { path: "index.md".into(), bytes: 3_412, section: SectionKind::Index, rows: 0 },
            ExportFile {
                path: "session-summary.md".into(),
                bytes: 5_870 * n.max(1),
                section: SectionKind::Summary,
                rows: n,
            },
            ExportFile {
                path: "events.md".into(),
                bytes: 48_200 * n.max(1),
                section: SectionKind::Events,
                rows: 140 * n,
            },
            ExportFile {
                path: "metrics.md".into(),
                bytes: 21_900 * n.max(1),
                section: SectionKind::Metrics,
                rows: 240 * n,
            },
            ExportFile { path: "tests.md".into(), bytes: 2_300 * n.max(1), section: SectionKind::Tests, rows: 2 * n },
        ];
        let estimated_bytes = files.iter().map(|f| f.bytes).sum();
        ExportPreview {
            scope_summary: format!("Demo data: {}", export_scope_sentence(&scope.scope())),
            layout: LayoutUsed::Directory,
            sessions,
            counts: ExportCounts {
                sessions: n,
                events: 140 * n,
                metric_series: 6 * n,
                tests: 2 * n,
                ..ExportCounts::default()
            },
            files,
            estimated_bytes,
            redactions,
            redaction_enabled: true,
            missing: vec![
                MissingItem {
                    session: None,
                    kind: MissingKind::UnavailableMetric,
                    detail: "fan speed was not readable (unsupported by the driver)".into(),
                },
                MissingItem { session: None, kind: MissingKind::Gap, detail: "one recording gap of 60 s".into() },
            ],
            warnings: vec!["Demo data: this preview is synthetic and nothing can be written.".into()],
        }
    }
}

impl ShareData for DemoShare {
    fn sessions(&self, _: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        Ok(self.world.summaries())
    }

    fn request(&self, scope: ExportScope, redact: bool, options: ExportOptions) -> ExportRequest {
        let mut r = ExportRequest::with_redaction(scope, hypsicare_report::RedactionPolicy::default());
        self.privacy.get().apply_to(&mut r.redaction);
        r.redaction.enabled = redact;
        r.options = options;
        r
    }

    fn preview(&self, req: &ExportRequest, _: &CancelToken) -> Result<ExportPreview, ReportError> {
        let mut p = self.demo_preview(&req.scope);
        p.redaction_enabled = req.redaction.enabled;
        if !req.redaction.enabled {
            p.warnings.push("Redaction is OFF: identifiers would be written as they are recorded.".into());
        }
        Ok(p)
    }

    fn export(
        &self,
        req: &ExportRequest,
        dest: &std::path::Path,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<ExportResult, ReportError> {
        if cancel.is_cancelled() {
            return Err(ReportError::Cancelled);
        }
        let p = self.demo_preview(&req.scope);
        progress(&Progress {
            phase: hypsicare_report::Phase::Writing,
            session: None,
            section: None,
            files_done: p.files.len() as u64,
            bytes_done: p.estimated_bytes,
        });
        let mut warnings = p.warnings;
        warnings.push("Demo data: no file was written.".into());
        Ok(ExportResult {
            dest: dest.to_path_buf(),
            layout: p.layout,
            total_bytes: p.estimated_bytes,
            files: p.files,
            sessions: p.sessions,
            counts: p.counts,
            redactions: p.redactions,
            missing: p.missing,
            warnings,
        })
    }

    fn dry_run(&self, scope: &Scope, _: &CancelToken) -> Result<DryRun, Missing> {
        let (_, samples) = self.redacted_demo_lines();
        let preview = self.demo_preview(&ExportScope::of(scope.clone()));
        let gap = self.privacy.get().mcp_gap();
        let left: std::collections::BTreeMap<String, u64> = DEMO_LINES
            .iter()
            .flat_map(|l| {
                let after = Redactor::new().redact(l).into_owned();
                names_left(&after, &gap.extra_names)
            })
            .fold(std::collections::BTreeMap::new(), |mut m, n| {
                *m.entry(n).or_insert(0) += 1;
                m
            });
        let gap = DryRunGap { policy_differs: !gap.is_empty(), names_left_in_text: left.into_iter().collect() };
        Ok(DryRun { preview, samples, scanned: DEMO_LINES.len() as u64, event_cap: DRY_RUN_EVENT_CAP, gap })
    }

    fn writes_files(&self) -> bool {
        false
    }
}

/// The provider for the data source in `state`: demo data in `--demo`, the recordings otherwise.
pub(crate) fn provider(state: &AppState, now_ms: i64) -> std::sync::Arc<dyn ShareData> {
    if state.synthetic {
        std::sync::Arc::new(DemoShare::new(now_ms, state.privacy.clone()))
    } else {
        std::sync::Arc::new(StoreShare::new(state.paths.clone(), state.privacy.clone()))
    }
}

/// `RedactionCategory` rows of a preview as `(label, occurrences, unique)`.
pub(crate) fn redaction_rows(p: &ExportPreview) -> Vec<(&'static str, u64, u64)> {
    p.redactions.rows().into_iter().map(|(c, o, u): (RedactionCategory, u64, u64)| (c.label(), o, u)).collect()
}

/// The redactor every "Copy as Markdown" uses under `policy`. It knows this machine (host name, user, home
/// folder, serial numbers) and the policy's extra names and address treatment. The same redactor is
/// returned for as long as the policy does not change, so that a placeholder keeps its meaning across copies;
/// a changed policy builds a new one. Detecting the machine reads a few files (once per run), so this is only
/// ever called on a job thread.
pub(crate) fn machine_redactor(policy: &PrivacyPolicy) -> std::sync::Arc<Redactor> {
    static MACHINE: std::sync::OnceLock<hypsicare_core::RedactionContext> = std::sync::OnceLock::new();
    static SHARED: std::sync::Mutex<Option<(PrivacyPolicy, std::sync::Arc<Redactor>)>> = std::sync::Mutex::new(None);
    let mut slot = SHARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((p, r)) = slot.as_ref()
        && p == policy
    {
        return r.clone();
    }
    let machine = MACHINE.get_or_init(|| hypsicare_core::RedactionContext::detect(&hypsicare_core::SysRoot::real()));
    let r = std::sync::Arc::new(policy.redactor(machine));
    *slot = Some((policy.clone(), r.clone()));
    r
}

/// A "Copy as Markdown" action: renders one item with `hypsicare-report`'s snippet functions on a job,
/// redacted, and puts the text on the clipboard when it is ready.
#[derive(Default)]
pub(crate) struct CopyMarkdown {
    job: crate::services::jobs::Async<String>,
}

impl CopyMarkdown {
    /// Starts rendering. `render` gets the redactor (a plain one in demo mode, the machine's otherwise).
    pub(crate) fn start(
        &mut self,
        ctx: &super::ViewCtx<'_>,
        render: impl FnOnce(&Redactor, &CancelToken) -> Result<String, Missing> + Send + 'static,
    ) {
        let synthetic = ctx.state.synthetic;
        let policy = ctx.state.privacy.get();
        self.job.start(&ctx.services.jobs, "copy-markdown", move |cancel| {
            if synthetic {
                render(&policy.redactor(&hypsicare_core::RedactionContext::new()), cancel)
            } else {
                render(&machine_redactor(&policy), cancel)
            }
        });
    }

    /// Hands a finished text to the clipboard and says so; reports a failure.
    pub(crate) fn poll(&mut self, ui: &egui::Ui, ctx: &mut super::ViewCtx<'_>) {
        if !self.job.poll() {
            return;
        }
        if let Some(text) = self.job.take_value() {
            let n = text.len();
            ui.ctx().copy_text(text);
            ctx.toast_ok(format!("Copied as Markdown ({n} characters, identifiers replaced)"));
        } else if let Some(e) = self.job.error() {
            ctx.toast_error(format!("Nothing was copied: {}", crate::widgets::sanitize_inline(&e.detail, 200)));
        }
    }

    /// `true` while a copy is being prepared.
    pub(crate) fn is_busy(&self) -> bool {
        self.job.is_loading()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_brush_is_not_collected_as_a_range() {
        let dir = tempfile::tempdir().unwrap();
        let paths = hypsicare_core::Paths::under(dir.path());
        let loaded = crate::state::LoadedSettings {
            settings: crate::state::Settings::default(),
            first_run: false,
            warning: None,
        };
        let mut state = AppState::new(paths, loaded);
        state.live_brush = Some(TimeRange::new(1_000, 2_000));
        let c = Collected::from_state(&state);
        assert_eq!(c.range, None, "a range of live data belongs to no recording");
        assert!(!c.has_selection());
        state.time_selection = Some(TimeRange::new(5_000, 6_000));
        assert_eq!(Collected::from_state(&state).range, Some(TimeRange::new(5_000, 6_000)));
    }

    fn policy(ip: hypsicare_core::IpPolicy, names: &[&str]) -> PrivacyPolicy {
        PrivacyPolicy {
            ip,
            hostnames: names.iter().map(|n| (*n).to_string()).collect(),
            usernames: Vec::new(),
            ssids: Vec::new(),
        }
    }

    /// A store with one ended session holding events with the given messages.
    fn store_with_events(dir: &std::path::Path, messages: &[&str]) -> Paths {
        store_with_events_and_inventory(dir, messages, None)
    }

    /// As [`store_with_events`], with an inventory snapshot recorded first.
    fn store_with_events_and_inventory(
        dir: &std::path::Path,
        messages: &[&str],
        inventory: Option<serde_json::Value>,
    ) -> Paths {
        use hypsicare_core::{
            BootId, EndReason, Event, EventSource, HostIdent, Reading, Record, RecorderConfig, Severity, Timestamp,
        };
        let paths = Paths::under(dir);
        let store = Store::with_saved_results(&paths);
        let base = 1_800_000_000_000_i64;
        let mut w = hypsicare_store::SessionWriter::create(
            &store,
            hypsicare_store::NewSession {
                session: Some(SessionId::new(base, 7)),
                boot_id: BootId("b".repeat(32)),
                ts: Timestamp::new(base, 0),
                app_version: "test".into(),
                host: HostIdent {
                    hostname: Reading::Value("testhost".into()),
                    kernel_release: Reading::Value("6.0".into()),
                    os_pretty_name: Reading::Value("Linux".into()),
                    arch: "x86_64".into(),
                },
                recorder_config: RecorderConfig::default(),
            },
            hypsicare_store::WriterConfig::default(),
        )
        .expect("session");
        if let Some(json) = inventory {
            w.append(&Record::Inventory(hypsicare_core::Opaque::new("hypsicare.inventory/1", json)))
                .expect("inventory");
        }
        for (i, m) in messages.iter().enumerate() {
            let at = base + 1_000 * (i as i64 + 1);
            let e = Event::new(
                Timestamp::new(at, 0),
                Severity::Warning,
                EventSource::Journal,
                *m,
                hypsicare_core::EventOrigin::new("test", format!("e{i}")),
            );
            w.append(&Record::Event(e)).expect("append");
        }
        w.append(&Record::SessionEnd { ts: Timestamp::new(base + 60_000, 0), reason: EndReason::CleanStop })
            .expect("end");
        drop(w);
        paths
    }

    #[test]
    fn an_export_request_follows_the_policy_in_force_when_it_is_made() {
        let dir = tempfile::tempdir().expect("tempdir");
        let handle = PrivacyHandle::default();
        let share = StoreShare::new(Paths::under(dir.path()), handle.clone());
        let r = share.request(ExportScope::Everything, true, ExportOptions::default());
        assert_eq!(r.redaction.ip_policy, hypsicare_core::IpPolicy::MaskAll);
        assert!(!r.redaction.context.hostnames.contains(&"oldbox".to_string()));
        handle.set(policy(hypsicare_core::IpPolicy::KeepNonPublic, &["oldbox"]));
        let r = share.request(ExportScope::Everything, true, ExportOptions::default());
        assert_eq!(r.redaction.ip_policy, hypsicare_core::IpPolicy::KeepNonPublic, "the saved choice reaches Export");
        assert!(r.redaction.context.hostnames.contains(&"oldbox".to_string()));
        assert!(r.redaction.enabled);
        let off = share.request(ExportScope::Everything, false, ExportOptions::default());
        assert!(!off.redaction.enabled, "the Export toggle still decides whether redaction runs");
        let demo = DemoShare::new(1_800_000_000_000, handle);
        let r = demo.request(ExportScope::Everything, true, ExportOptions::default());
        assert_eq!(r.redaction.ip_policy, hypsicare_core::IpPolicy::KeepNonPublic);
        assert!(r.redaction.context.hostnames.contains(&"oldbox".to_string()));
    }

    #[test]
    fn copy_as_markdown_follows_the_policy_and_rebuilds_when_it_changes() {
        let strict = PrivacyPolicy::default();
        let a = machine_redactor(&strict);
        assert!(std::sync::Arc::ptr_eq(&a, &machine_redactor(&strict)), "one redactor while the policy is unchanged");
        let keep = policy(hypsicare_core::IpPolicy::KeepNonPublic, &[]);
        let masked = a.redact("peer 192.168.1.20").into_owned();
        let kept = machine_redactor(&keep).redact("peer 192.168.1.20").into_owned();
        assert!(!masked.contains("192.168.1.20"), "{masked}");
        assert!(kept.contains("192.168.1.20"), "{kept}");
        // and back: a policy that is saved again takes effect, the old redactor is not stuck in a cache
        assert!(!machine_redactor(&strict).redact("peer 192.168.1.20").into_owned().contains("192.168.1.20"));
    }

    #[test]
    fn everything_retained_includes_results_saved_without_a_recording() {
        use hypsicare_core::{TestKind, TestResult, TestRunId, TestSpec, Timestamp, Verdict};
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let res = TestResult::with_verdict(
            TestRunId("saved-1".into()),
            TestSpec::new(TestKind::CpuStress, "CPU stress"),
            Timestamp::new(1_800_000_000_000, 0),
            Timestamp::new(1_800_000_300_000, 0),
            Verdict::CompletedNoErrors,
        );
        crate::services::results_store::ResultsStore::new(&paths).save(&res).expect("saved");
        let share = StoreShare::new(paths, PrivacyHandle::new(PrivacyPolicy::default()));
        let sessions = share.store().list_sessions().expect("list");
        assert_eq!(sessions.len(), 1, "a result saved without a recording must be part of Everything: {sessions:?}");
    }

    #[test]
    fn the_ai_preview_shows_what_mcp_does_and_flags_names_it_would_leave_visible() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = store_with_events(dir.path(), &["link to quokkabox is up", "nothing to see"]);
        let handle = PrivacyHandle::new(policy(hypsicare_core::IpPolicy::MaskAll, &["quokkabox"]));
        let share = StoreShare::new(paths.clone(), handle.clone());
        let d = share.dry_run(&Scope::All, &CancelToken::new()).expect("dry run");
        assert!(d.gap.policy_differs);
        assert_eq!(d.gap.names_left_in_text, [("quokkabox".to_string(), 1)], "{:?}", d.gap);
        // a policy that adds nothing has nothing to flag
        handle.set(PrivacyPolicy::default());
        let d = share.dry_run(&Scope::All, &CancelToken::new()).expect("dry run");
        assert!(!d.gap.policy_differs && d.gap.names_left_in_text.is_empty());
        // the keep-private-addresses choice is a difference too (the safe direction)
        handle.set(policy(hypsicare_core::IpPolicy::KeepNonPublic, &[]));
        let d = share.dry_run(&Scope::All, &CancelToken::new()).expect("dry run");
        assert!(d.gap.policy_differs && d.gap.names_left_in_text.is_empty());
    }

    #[test]
    fn the_ai_preview_knows_the_serials_of_the_recorded_inventory_like_the_server_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inventory = serde_json::json!({
            "schema_version": 1,
            "sections": {"drives": {"drives": [{"name": "sda", "serial": {"Value": "ZQAPPSERIAL4242"}}]}}
        });
        let paths = store_with_events_and_inventory(
            dir.path(),
            &[
                "disk ZQAPPSERIAL4242 timed out",
                r"Timed out waiting for device dev-disk-by\x2did-ata\x2dFoo_ZQOTHER9999999\x2dpart1.device",
            ],
            Some(inventory),
        );
        let share = StoreShare::new(paths, PrivacyHandle::new(PrivacyPolicy::default()));
        let d = share.dry_run(&Scope::All, &CancelToken::new()).expect("dry run");
        let after: String = d.samples.iter().map(|s| s.after.clone()).collect::<Vec<_>>().join("\n");
        assert!(!after.contains("ZQAPPSERIAL4242") && !after.contains("ZQOTHER9999999"), "{after}");
        assert_eq!(d.samples.len(), 2, "both lines changed: {after}");
    }

    #[test]
    fn short_names_are_not_looked_for_in_text() {
        assert!(names_left("a root of trees", &["ro".to_string()]).is_empty());
        assert_eq!(names_left("Link to QuokkaBox", &["quokkabox".to_string()]), ["quokkabox"]);
    }

    #[test]
    fn an_export_is_a_snapshot_but_a_grant_covers_later_recordings() {
        assert!(scope_sentence(&Scope::All).contains("recorded later"), "a grant does cover later recordings");
        let export = export_scope_sentence(&Scope::All);
        assert!(!export.contains("later"), "an export never includes later recordings: {export}");
        assert!(export.contains("stored now"));
        let s = Scope::Session { id: SessionId::new(1, 1) };
        assert_eq!(export_scope_sentence(&s), scope_sentence(&s));
    }
}
