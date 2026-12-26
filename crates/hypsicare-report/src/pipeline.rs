//! The one rendering pipeline behind both [`crate::preview`] and [`crate::export`].
//!
//! It walks the scope through the analysis crate's query layer in a fixed order, passes every piece of
//! text through one [`Scrub`] (so placeholders are numbered by first occurrence in that same order), and
//! hands finished parts to an [`Assembler`]. A preview runs it with a sink that only counts; an export runs
//! it with a staging sink. Because it is the same code, preview and export agree by construction.

use crate::analysis::{self, CHANGE_COLS, EvRef, GAP_COLS, Links, NARROW, SERVICE_COLS, TestView};
use crate::error::{ReportError, Result};
use crate::fmt::{NA, counted, duration_ms, format_number, iso, severity_label, unavailable_label, uptime};
use crate::md::{heading, split_body, table, table_head, table_row};
use crate::model::{
    ExportCounts, ExportFile, ExportOptions, ExportRequest, LayoutUsed, MissingItem, MissingKind, Phase, Progress,
    SectionKind, Selection, SessionCoverage,
};
use crate::parts::{Assembler, FileSink, Part, part_link};
use crate::scrub::Scrub;
use crate::text::escape_inline;
use hypsicare_analyze::error::AnalyzeError;
use hypsicare_analyze::incident::{IncidentReport, IncidentRequest, build_incident};
use hypsicare_analyze::previous_run::{PreviousRunReport, PreviousRunRequest, build_previous_run};
use hypsicare_analyze::query::{
    BootSpan, EventHit, EventRequest, MAX_EVENT_PAGE, SeriesResult, SessionQuery, SessionSummary, TestState,
};
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{BootId, CancelToken, EventFilter, IpPolicy, RedactionCounts, Redactor, SessionId, Severity};
use hypsicare_store::{BucketStatus, SessionState, Store};
use std::collections::{BTreeMap, BTreeSet};

/// Sessions (newest first) that get an incident report or previous-run analysis in one export.
const MAX_ANALYSED_SESSIONS: usize = 32;
/// Most tests rendered per session.
const MAX_TESTS_PER_SESSION: usize = 1000;
/// Most gap or service-change rows rendered per session.
const MAX_LIST_ROWS: usize = 500;
/// Most rows of one flattened inventory snapshot.
const MAX_INVENTORY_ROWS: usize = 1500;
/// Most change rows between the first and the last inventory snapshot.
const MAX_INVENTORY_CHANGES: usize = 300;
/// Most entries in the missing-data list.
const MAX_MISSING: usize = 1000;
/// Longest detail text of one missing-data entry, in characters: the list is written into the index, which
/// is not split into parts, so its size is bounded by this and [`MAX_MISSING`].
const MAX_MISSING_DETAIL_CHARS: usize = 300;

/// Section order inside a session (also the order in a single file).
const RANK_SUMMARY: u32 = 0;
const RANK_INCIDENT: u32 = 1;
const RANK_PREVIOUS: u32 = 2;
const RANK_TESTS: u32 = 3;
const RANK_INVENTORY: u32 = 4;
const RANK_EVENTS: u32 = 5;
const RANK_METRICS: u32 = 6;

/// What a pipeline run produced (besides the files, which went to the sink).
#[derive(Debug)]
pub(crate) struct Outcome {
    pub(crate) scope_summary: String,
    pub(crate) layout: LayoutUsed,
    pub(crate) sessions: Vec<SessionCoverage>,
    pub(crate) counts: ExportCounts,
    pub(crate) files: Vec<ExportFile>,
    pub(crate) redactions: RedactionCounts,
    pub(crate) redaction_enabled: bool,
    pub(crate) missing: Vec<MissingItem>,
    pub(crate) warnings: Vec<String>,
}

/// Clamps option values to what the renderers support.
pub(crate) fn normalise(o: &ExportOptions) -> ExportOptions {
    let mut o = o.clone();
    o.series_buckets = o.series_buckets.clamp(1, hypsicare_analyze::query::MAX_SERIES_BUCKETS);
    o.max_rows_per_file = o.max_rows_per_file.max(10);
    o.max_part_bytes = o.max_part_bytes.max(16 * 1024);
    o
}

/// Accumulates table rows or blocks into bounded parts.
struct Pager {
    session_idx: u32,
    label: String,
    session_id: String,
    base: &'static str,
    section: SectionKind,
    rank: u32,
    seq: u32,
    head: String,
    buf: String,
    rows: u64,
    /// Items seen so far (an item cut across parts counts once).
    item_no: u64,
    /// Number of the first and the last item that has text in the part being built.
    part_first: u64,
    part_last: u64,
    max_rows: usize,
    max_bytes: usize,
    noun: &'static str,
}

impl Pager {
    #[allow(clippy::too_many_arguments)]
    fn new(
        session_idx: u32,
        label: &str,
        session_id: &SessionId,
        base: &'static str,
        section: SectionKind,
        rank: u32,
        head: String,
        noun: &'static str,
        o: &ExportOptions,
    ) -> Self {
        Self {
            session_idx,
            label: label.to_string(),
            session_id: session_id.as_str().to_string(),
            base,
            section,
            rank,
            seq: 0,
            head,
            buf: String::new(),
            rows: 0,
            item_no: 0,
            part_first: 0,
            part_last: 0,
            max_rows: o.max_rows_per_file,
            max_bytes: o.max_part_bytes,
            noun,
        }
    }

    fn path_for(&self, seq: u32) -> String {
        format!("sessions/{}/{}-{seq:03}.md", self.session_id, self.base)
    }

    fn title_for(&self, seq: u32) -> String {
        format!("Session {} {} {seq:03}", self.label, self.base)
    }

    /// Adds one item (a table row, or a block such as a metric series) and returns the parts that this
    /// closed and the number of the part in which the item starts. An item that would push the current part past `max_part_bytes` closes it first, and an item
    /// that is larger than a part by itself is cut between lines (see [`split_body`]), so a part exceeds
    /// the limit by at most one line.
    fn push(&mut self, text: &str, rows: u64) -> (Vec<Part>, u32) {
        let mut out = Vec::new();
        let mut landed = self.seq + 1;
        let budget = self.max_bytes.saturating_sub(self.head.len() + 128).max(1024);
        let pieces = if text.len() > budget { split_body(text, budget) } else { vec![text.to_string()] };
        for (i, piece) in pieces.iter().enumerate() {
            if !self.buf.is_empty() && self.buf.len() + piece.len() > budget {
                out.extend(self.flush());
            }
            if self.buf.is_empty() {
                self.part_first = if i == 0 { self.item_no + 1 } else { self.item_no };
            }
            if i == 0 {
                self.item_no += 1;
                landed = self.seq + 1;
            }
            self.part_last = self.item_no;
            self.buf.push_str(piece);
            self.rows += if i == 0 { rows } else { 0 };
            if self.rows >= self.max_rows as u64 {
                out.extend(self.flush());
            }
        }
        (out, landed)
    }

    fn flush(&mut self) -> Option<Part> {
        if self.buf.is_empty() {
            return None;
        }
        self.seq += 1;
        let mut body = format!(
            "{} {} to {} of session {} ({}).\n\n",
            self.noun, self.part_first, self.part_last, self.label, "numbered in the order they appear in this export"
        );
        body.push_str(&self.head);
        body.push_str(&self.buf);
        let part = Part {
            rank: (self.session_idx, self.rank, self.seq),
            path: self.path_for(self.seq),
            title: self.title_for(self.seq),
            section: self.section,
            body,
            rows: self.rows,
        };
        self.rows = 0;
        self.buf.clear();
        Some(part)
    }
}

/// One part of a document that was cut to size.
struct DocPiece {
    path: String,
    title: String,
    body: String,
}

/// Section results needed by the summary and by the index.
#[derive(Default)]
struct SessionParts {
    list: Vec<(String, String, String, u64)>,
}

pub(crate) struct Run<'a> {
    q: Query,
    scrub: Scrub<'static>,
    opts: ExportOptions,
    selection: Option<&'a Selection>,
    sel_events: Option<BTreeSet<(String, String)>>,
    sel_metrics: Option<BTreeSet<String>>,
    sel_tests: Option<BTreeSet<String>>,
    matched_events: BTreeSet<(String, String)>,
    matched_metrics: BTreeSet<String>,
    matched_tests: BTreeSet<String>,
    cancel: &'a CancelToken,
    progress: &'a mut dyn FnMut(&Progress),
    asm: Assembler<'a>,
    counts: ExportCounts,
    missing: Vec<MissingItem>,
    missing_overflow: u64,
    warnings: Vec<String>,
    coverage: Vec<SessionCoverage>,
    boots_seen: BTreeSet<BootId>,
    scope: Scope,
}

/// Runs the pipeline.
pub(crate) fn run(
    store: &Store,
    req: &ExportRequest,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(&Progress),
    sink: &mut dyn FileSink,
) -> Result<Outcome> {
    let opts = normalise(&req.options);
    let scope = req.scope.scope();
    let q = Query::new(store, scope.clone()).with_cancel(cancel.clone());
    progress(&Progress { phase: Phase::Preparing, session: None, section: None, files_done: 0, bytes_done: 0 });
    let sessions = q.list_sessions()?;

    let mut ctx = req.redaction.context.clone();
    if req.redaction.enabled && req.redaction.learn_hostnames_from_recordings {
        for s in &sessions {
            if cancel.is_cancelled() {
                return Err(ReportError::Cancelled);
            }
            if let Ok(r) = store.open_session_with(&s.id, cancel)
                && let Ok(starts) = r.session_starts_scan(cancel)
            {
                for st in starts.items {
                    if let Some(h) = st.host.hostname.value() {
                        ctx.hostnames.push(h.clone());
                    }
                }
            }
            // Serial numbers, WWIDs and Wi-Fi names of the recorded inventories: they are literals, so a drive
            // serial inside `/org/freedesktop/UDisks2/drives/<model>_<serial>` or a bare SSID is replaced
            // with the same placeholder as the inventory's own field.
            if let Ok(r) = store.open_session_with(&s.id, cancel)
                && let Ok(inv) = r.inventories_scan(cancel)
            {
                for snap in inv.items.iter().take(MAX_INVENTORIES_LEARNED) {
                    let found = hypsicare_core::RedactionContext::from_inventory_json(&snap.snapshot.json);
                    ctx.serials.extend(found.serials);
                    ctx.ssids.extend(found.ssids);
                }
            }
        }
    }
    let ip_policy: IpPolicy = req.redaction.ip_policy;
    let scrub = Scrub::new(Redactor::with_context(&ctx).with_ip_policy(ip_policy), req.redaction.enabled);
    if req.redaction.enabled {
        learn_names(&q, &sessions, scrub.redactor(), cancel)?;
    }

    let selection = req.scope.selection();
    let to_set = |v: &Option<Vec<hypsicare_core::EventOrigin>>| {
        v.as_ref().map(|l| l.iter().map(|o| (o.kind.clone(), o.locator.clone())).collect::<BTreeSet<_>>())
    };
    let mut run = Run {
        q,
        scrub,
        sel_events: selection.and_then(|s| to_set(&s.events)),
        sel_metrics: selection.and_then(|s| s.metrics.as_ref().map(|l| l.iter().map(|m| m.0.clone()).collect())),
        sel_tests: selection.and_then(|s| s.tests.as_ref().map(|l| l.iter().map(|t| t.0.clone()).collect())),
        matched_events: BTreeSet::new(),
        matched_metrics: BTreeSet::new(),
        matched_tests: BTreeSet::new(),
        selection,
        cancel,
        progress,
        asm: Assembler::new(opts.layout, opts.single_file_max_bytes, sink),
        opts,
        counts: ExportCounts::default(),
        missing: Vec::new(),
        missing_overflow: 0,
        warnings: Vec::new(),
        coverage: Vec::new(),
        boots_seen: BTreeSet::new(),
        scope,
    };
    if !req.redaction.enabled {
        run.warnings.push(
            "Redaction is OFF: hostnames, user names, addresses, serial numbers and secrets are written as they \
             are recorded. Do not share this export."
                .to_string(),
        );
    }
    if let Some(sel) = selection {
        let mut what = Vec::new();
        if sel.events.is_some() {
            what.push("events");
        }
        if sel.metrics.is_some() {
            what.push("metrics");
        }
        if sel.tests.is_some() {
            what.push("tests");
        }
        run.warnings.push(format!(
            "The selection narrows {} to the entries you picked. Incident reports and previous-run analyses read \
             the whole scope, so they are left out of this export rather than citing entries you did not select.",
            what.join(", ")
        ));
    }
    if req.redaction.enabled && no_machine_literals(&req.redaction.context) {
        run.warnings.push(
            "Redaction knows nothing about this machine's user or hardware (no user name, home directory or serial \
             number was supplied), so only text that looks like an address, token or identifier is replaced; a \
             plain user name or serial number written in a log line is not. Build the request with \
             `ExportRequest::new` or `RedactionPolicy::for_machine` to include them."
                .to_string(),
        );
    }
    if sessions.is_empty() {
        run.warnings.push("No session is in this scope: the export contains no recorded data.".to_string());
    }
    let analysed_from = sessions.len().saturating_sub(MAX_ANALYSED_SESSIONS);
    if analysed_from > 0 && (run.opts.include_incident_report || run.opts.include_previous_run) {
        run.warnings.push(format!(
            "Incident reports and previous-run analyses are produced for the newest {MAX_ANALYSED_SESSIONS} \
             sessions only; {analysed_from} older {} none.",
            if analysed_from == 1 { "session has" } else { "sessions have" }
        ));
    }
    for (i, s) in sessions.iter().enumerate() {
        run.check()?;
        run.render_session(i, s, i >= analysed_from)?;
    }
    run.report_unmatched_selection();
    run.counts.boots = run.boots_seen.len() as u64;

    let scope_summary = run.scope_sentence();
    let toc_single = run.asm.is_single();
    let index = run.index_body(toc_single);
    let files = run.asm.finish(&index)?;
    let layout = if toc_single { LayoutUsed::SingleFile } else { LayoutUsed::Directory };
    Ok(Outcome {
        scope_summary,
        layout,
        sessions: run.coverage,
        counts: run.counts,
        files,
        redactions: run.scrub.counts(),
        redaction_enabled: run.scrub.redacting(),
        missing: run.missing,
        warnings: run.warnings,
    })
}

/// Snapshots per session whose serial numbers and Wi-Fi names are learned.
const MAX_INVENTORIES_LEARNED: usize = 64;
/// Events (over all sessions) read by [`learn_names`].
const MAX_LEARN_EVENTS: usize = 100_000;

/// Reads the Wi-Fi names that log lines give away (`connection 'Name'`, `SSID="Name"`) before anything is
/// written, so the name is replaced wherever it stands in the export, not only after the first line that
/// reveals it. Nothing is replaced here and nothing is written; a session that cannot be read is skipped (the
/// export itself reports it).
fn learn_names(q: &Query, sessions: &[SessionSummary], red: &Redactor, cancel: &CancelToken) -> Result<()> {
    let mut seen = 0_usize;
    for s in sessions {
        let Ok(sq) = q.session(&s.id) else { continue };
        let mut cursor = None;
        loop {
            if cancel.is_cancelled() {
                return Err(ReportError::Cancelled);
            }
            let req = EventRequest {
                filter: EventFilter::any(),
                limit: MAX_EVENT_PAGE,
                cursor: cursor.clone(),
                order: hypsicare_store::Order::Oldest,
                want_total: false,
            };
            let Ok(page) = sq.events(&req) else { break };
            for hit in &page.events {
                red.learn_text(&hit.event.message);
            }
            seen += page.events.len();
            match page.next {
                Some(c) if seen < MAX_LEARN_EVENTS => cursor = Some(c),
                _ => break,
            }
        }
        if seen >= MAX_LEARN_EVENTS {
            break;
        }
    }
    Ok(())
}

/// `true` if the caller supplied no user name, home directory or serial number. (Host names do not count:
/// the recordings carry their own and are learned from, so a host name alone says nothing about whether
/// the caller thought about the user and the hardware identifiers.)
fn no_machine_literals(c: &hypsicare_core::RedactionContext) -> bool {
    c.usernames.is_empty() && c.home_dirs.is_empty() && c.serials.is_empty()
}

fn state_text(s: &SessionSummary) -> String {
    match s.state {
        Some(SessionState::Active) => "recording in progress".to_string(),
        Some(SessionState::EndedCleanly(r)) => format!("ended cleanly ({r:?})"),
        Some(SessionState::Unterminated) => "unterminated: no end record was written".to_string(),
        None => "not shown: the view ends before the session's last record".to_string(),
    }
}

impl Run<'_> {
    fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() { Err(ReportError::Cancelled) } else { Ok(()) }
    }

    fn report(&mut self, session: Option<&SessionId>, section: Option<SectionKind>) {
        let p = Progress {
            phase: Phase::Rendering,
            session: session.cloned(),
            section,
            files_done: self.asm.files_so_far(),
            bytes_done: self.asm.bytes_so_far(),
        };
        (self.progress)(&p);
    }

    fn miss(&mut self, session: Option<&SessionId>, kind: MissingKind, detail: &str) {
        if self.missing.len() >= MAX_MISSING {
            self.missing_overflow += 1;
            return;
        }
        let detail = self.scrub.raw_line_n(detail, MAX_MISSING_DETAIL_CHARS);
        self.missing.push(MissingItem { session: session.cloned(), kind, detail });
    }

    fn add(&mut self, part: Option<Part>) -> Result<()> {
        if let Some(p) = part {
            self.asm.add(p)?;
        }
        Ok(())
    }

    /// Runs `f`; a cancellation is passed on, any other failure becomes a missing-data entry.
    fn soft<T>(
        &mut self,
        s: &SessionId,
        kind: MissingKind,
        what: &str,
        r: std::result::Result<T, AnalyzeError>,
    ) -> Result<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(AnalyzeError::Cancelled) => Err(ReportError::Cancelled),
            Err(e) => {
                self.miss(Some(s), kind, &format!("{what}: {e}"));
                Ok(None)
            }
        }
    }

    fn render_session(&mut self, idx: usize, s: &SessionSummary, analyse: bool) -> Result<()> {
        let label = format!("S{}", idx + 1);
        let idx32 = u32::try_from(idx).unwrap_or(u32::MAX);
        self.counts.sessions += 1;
        self.coverage.push(SessionCoverage {
            id: s.id.clone(),
            state: state_text(s),
            start_ms: s.start_ms,
            last_record_ms: s.last_record_ms,
            boots: s.boot_ids.clone(),
        });
        self.report(Some(&s.id), None);
        let sq = match self.q.session(&s.id) {
            Ok(x) => x,
            Err(AnalyzeError::Cancelled) => return Err(ReportError::Cancelled),
            Err(e) => {
                self.miss(
                    Some(&s.id),
                    MissingKind::AnalysisUnavailable,
                    &format!("the session could not be opened: {e}"),
                );
                return Ok(());
            }
        };
        let spans = self
            .soft(&s.id, MissingKind::AnalysisUnavailable, "boots could not be listed", sq.boot_spans())?
            .unwrap_or_default();
        let mut boot_labels: BTreeMap<BootId, String> = BTreeMap::new();
        let mut boot_order: Vec<BootId> = Vec::new();
        for b in s.boot_ids.iter().chain(spans.iter().map(|b| &b.boot_id)) {
            if !boot_labels.contains_key(b) {
                boot_labels.insert(b.clone(), format!("B{}", boot_labels.len() + 1));
                boot_order.push(b.clone());
            }
        }

        if s.state == Some(SessionState::Unterminated) {
            self.miss(
                Some(&s.id),
                MissingKind::UnterminatedSession,
                "the session has no end record; this alone does not show that Linux crashed",
            );
        }
        if let Some(rec) = &s.recovery
            && (rec.skipped_frames > 0 || rec.torn_bytes > 0)
        {
            self.miss(
                Some(&s.id),
                MissingKind::DamagedRecording,
                &format!(
                    "recovery found {} and {}; some records may be missing",
                    counted(rec.torn_bytes, "torn byte", "torn bytes"),
                    counted(rec.skipped_frames, "damaged or undecodable frame", "damaged or undecodable frames")
                ),
            );
        }

        // Analyses first: their evidence decides which events get a link target.
        let mut incident_report: Option<IncidentReport> = None;
        let mut previous: Option<PreviousRunReport> = None;
        if self.selection.is_none() && analyse {
            if self.opts.include_incident_report {
                let r = build_incident(&self.q, &IncidentRequest::new(s.id.clone()));
                incident_report =
                    self.soft(&s.id, MissingKind::AnalysisUnavailable, "incident report not available", r)?;
            }
            if self.opts.include_previous_run && s.state == Some(SessionState::Unterminated) {
                let r = build_previous_run(
                    &self.q,
                    &PreviousRunRequest { session: Some(s.id.clone()), ..PreviousRunRequest::default() },
                    None,
                );
                previous =
                    self.soft(&s.id, MissingKind::AnalysisUnavailable, "previous-run analysis not available", r)?;
            }
        }
        let mut wanted: BTreeSet<(String, String)> = BTreeSet::new();
        if let Some(r) = &incident_report {
            for f in &r.findings {
                for e in &f.evidence {
                    wanted.extend(e.events.iter().map(|o| (o.kind.clone(), o.locator.clone())));
                }
            }
        }
        if let Some(r) = &previous {
            for e in &r.ending.evidence {
                if let Some(o) = &e.origin {
                    wanted.insert((o.kind.clone(), o.locator.clone()));
                }
            }
        }

        let mut links = Links::default();
        let mut parts = SessionParts::default();

        self.render_events(idx32, &label, &sq, &boot_labels, &wanted, &mut links, &mut parts)?;
        self.render_metrics(idx32, &label, &sq, &spans, &mut links, &mut parts)?;
        self.render_tests(idx32, &label, &sq, &mut links, &mut parts)?;
        if self.opts.include_inventory {
            self.render_inventory(idx32, &label, &sq, &mut parts)?;
        }
        if let Some(r) = &incident_report {
            self.report(Some(&s.id), Some(SectionKind::Incident));
            let (body, n) = analysis::incident(&self.scrub, &links, r, 3);
            self.counts.findings += n;
            self.counts.incident_reports += 1;
            self.push_doc(
                idx32,
                &label,
                &s.id,
                "incident",
                "incident report",
                SectionKind::Incident,
                RANK_INCIDENT,
                body,
                1,
                &mut parts,
            )?;
        }
        if let Some(r) = &previous {
            self.report(Some(&s.id), Some(SectionKind::PreviousRun));
            let body = analysis::previous_run(&self.scrub, &links, r, 3);
            self.counts.previous_run_reports += 1;
            self.push_doc(
                idx32,
                &label,
                &s.id,
                "previous-run",
                "previous run",
                SectionKind::PreviousRun,
                RANK_PREVIOUS,
                body,
                1,
                &mut parts,
            )?;
        }
        self.render_summary(idx32, &label, s, &sq, &spans, &boot_labels, &boot_order, &parts, analyse)?;
        self.boots_seen.extend(boot_order);
        Ok(())
    }

    /// Cuts a document body into parts of at most `max_part_bytes` (a part may exceed it by one line).
    /// One part is `sessions/<id>/<file>.md`; several are `<file>-001.md` and so on.
    fn split_doc(&self, id: &SessionId, file: &str, title_word: &str, label: &str, body: &str) -> Vec<DocPiece> {
        let pieces = split_body(body, self.opts.max_part_bytes);
        let many = pieces.len() > 1;
        pieces
            .into_iter()
            .enumerate()
            .map(|(i, body)| DocPiece {
                path: if many {
                    format!("sessions/{}/{file}-{:03}.md", id.as_str(), i + 1)
                } else {
                    format!("sessions/{}/{file}.md", id.as_str())
                },
                title: if many {
                    format!("Session {label} {title_word} {:03}", i + 1)
                } else {
                    format!("Session {label} {title_word}")
                },
                body,
            })
            .collect()
    }

    /// Hands the pieces of one document to the assembler and lists them for the session summary.
    #[allow(clippy::too_many_arguments)]
    fn add_doc(
        &mut self,
        idx: u32,
        title_word: &str,
        section: SectionKind,
        rank: u32,
        pieces: Vec<DocPiece>,
        rows: u64,
        parts: &mut SessionParts,
    ) -> Result<()> {
        self.check()?;
        let n = pieces.len();
        for (i, p) in pieces.into_iter().enumerate() {
            let seq = u32::try_from(i + 1).unwrap_or(u32::MAX);
            let rows = if i == 0 { rows } else { 0 };
            let what = if n > 1 { format!("{title_word}, file {} of {n}", i + 1) } else { title_word.to_string() };
            parts.list.push((what, p.path.clone(), p.title.clone(), rows));
            self.asm.add(Part { rank: (idx, rank, seq), path: p.path, title: p.title, section, body: p.body, rows })?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn push_doc(
        &mut self,
        idx: u32,
        label: &str,
        id: &SessionId,
        file: &str,
        title_word: &str,
        section: SectionKind,
        rank: u32,
        body: String,
        rows: u64,
        parts: &mut SessionParts,
    ) -> Result<()> {
        let pieces = self.split_doc(id, file, title_word, label, &body);
        self.add_doc(idx, title_word, section, rank, pieces, rows, parts)
    }

    // ---------------------------------------------------------------- events

    #[allow(clippy::too_many_arguments)]
    fn render_events(
        &mut self,
        idx: u32,
        label: &str,
        sq: &SessionQuery,
        boots: &BTreeMap<BootId, String>,
        wanted: &BTreeSet<(String, String)>,
        links: &mut Links,
        parts: &mut SessionParts,
    ) -> Result<()> {
        let id = sq.id().clone();
        self.report(Some(&id), Some(SectionKind::Events));
        let head = table_head(&[
            "Ref",
            "Time (UTC)",
            "Boot",
            "Boot time",
            "Severity",
            "Source",
            "Origin",
            "Where",
            "Tags",
            "Message",
        ]);
        let mut pager =
            Pager::new(idx, label, &id, "events", SectionKind::Events, RANK_EVENTS, head, "Events", &self.opts);
        let cap = self.opts.max_events_per_session.unwrap_or(u64::MAX);
        let mut written = 0_u64;
        let mut cursor = None;
        let mut skipped = 0_u64;
        let mut cut = false;
        'pages: loop {
            self.check()?;
            let req = EventRequest {
                filter: EventFilter::any(),
                limit: MAX_EVENT_PAGE,
                cursor: cursor.clone(),
                order: hypsicare_store::Order::Oldest,
                want_total: false,
            };
            let page =
                match self.soft(&id, MissingKind::AnalysisUnavailable, "events could not be read", sq.events(&req))? {
                    Some(p) => p,
                    None => break,
                };
            skipped += page.skipped_frames;
            for hit in &page.events {
                self.check()?;
                let key = (hit.event.origin.kind.clone(), hit.event.origin.locator.clone());
                if let Some(sel) = &self.sel_events {
                    if !sel.contains(&key) {
                        continue;
                    }
                    self.matched_events.insert(key.clone());
                }
                if written >= cap {
                    cut = true;
                    break 'pages;
                }
                written += 1;
                let ref_id = format!("{label}-E{written:06}");
                let row = self.event_row(&ref_id, hit, boots);
                let (closed, landed) = pager.push(&row, 1);
                if wanted.contains(&key) {
                    let (path, title) = (pager.path_for(landed), pager.title_for(landed));
                    links.events.entry(key).or_insert(EvRef { id: ref_id.clone(), path, title });
                }
                for part in closed {
                    self.asm.add(part)?;
                }
            }
            match page.next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        let last = pager.flush();
        self.add(last)?;
        self.counts.events += written;
        if skipped > 0 {
            self.miss(
                Some(&id),
                MissingKind::DamagedRecording,
                &format!(
                    "{} skipped while reading events",
                    counted(skipped, "damaged frame was", "damaged frames were")
                ),
            );
        }
        if cut {
            self.miss(
                Some(&id),
                MissingKind::Truncated,
                &format!("only the first {written} events of this session are written (limit of this export)"),
            );
        }
        if written == 0 {
            self.miss(
                Some(&id),
                MissingKind::NoData,
                "no events in this scope (the logs may not have been recorded or retained)",
            );
        } else {
            let first = pager.title_for(1);
            let n_parts = pager.seq;
            parts.list.push((
                format!("events ({} in {})", counted(written, "row", "rows"), counted(n_parts, "file", "files")),
                pager.path_for(1),
                first,
                written,
            ));
        }
        Ok(())
    }

    fn event_row(&self, ref_id: &str, hit: &EventHit, boots: &BTreeMap<BootId, String>) -> String {
        let s = &self.scrub;
        let e = &hit.event;
        let boot = e.boot_id.as_ref().and_then(|b| boots.get(b).cloned()).unwrap_or_else(|| NA.to_string());
        let mut wh = Vec::new();
        if let Some(c) = &e.component {
            wh.push(format!("component={c}"));
        }
        if let Some(u) = &e.unit {
            wh.push(format!("unit={u}"));
        }
        if let Some(p) = &e.process {
            match e.pid {
                Some(pid) => wh.push(format!("process={p}[{pid}]")),
                None => wh.push(format!("process={p}")),
            }
        } else if let Some(pid) = e.pid {
            wh.push(format!("pid={pid}"));
        }
        let tags = if e.tags.is_empty() {
            NA.to_string()
        } else {
            e.tags.iter().map(|t| format!("{t:?}")).collect::<Vec<_>>().join(", ")
        };
        table_row(&[
            ref_id.to_string(),
            iso(e.ts.wall_ms),
            boot,
            uptime(&e.ts),
            severity_label(e.severity).to_string(),
            format!("{:?}", e.source),
            s.cell_n(&format!("{}: {}", e.origin.kind, e.origin.locator), NARROW),
            if wh.is_empty() { NA.to_string() } else { s.cell_n(&wh.join(" "), NARROW) },
            tags,
            s.cell(&e.message),
        ])
    }

    // --------------------------------------------------------------- metrics

    fn render_metrics(
        &mut self,
        idx: u32,
        label: &str,
        sq: &SessionQuery,
        spans: &[BootSpan],
        links: &mut Links,
        parts: &mut SessionParts,
    ) -> Result<()> {
        let id = sq.id().clone();
        self.report(Some(&id), Some(SectionKind::Metrics));
        let Some(cat) =
            self.soft(&id, MissingKind::AnalysisUnavailable, "the metric catalogue could not be read", sq.catalogue())?
        else {
            return Ok(());
        };
        let mut pager = Pager::new(
            idx,
            label,
            &id,
            "metrics",
            SectionKind::Metrics,
            RANK_METRICS,
            String::new(),
            "Series",
            &self.opts,
        );
        // No finer than the recorder samples: a bucket narrower than the sampling interval is empty by construction.
        let interval =
            i64::try_from(spans.iter().map(|b| b.metrics_interval_ms).max().unwrap_or(0)).unwrap_or(i64::MAX).max(1);
        let span_ms = sq.span().map_or(0, |r| r.len_ms()).max(1);
        let buckets = usize::try_from(span_ms / interval).unwrap_or(1).clamp(1, self.opts.series_buckets);
        let mut n = 0_u64;
        for entry in cat {
            self.check()?;
            if let Some(sel) = &self.sel_metrics {
                if !sel.contains(entry.id.as_str()) {
                    continue;
                }
                self.matched_metrics.insert(entry.id.0.clone());
            }
            let r = match self.soft(
                &id,
                MissingKind::AnalysisUnavailable,
                &format!("metric {} could not be read", entry.id),
                sq.series(&entry.id, None, buckets),
            )? {
                Some(r) => r,
                None => continue,
            };
            n += 1;
            let (block, rows) = self.series_block(label, n, &r, spans, sq);
            self.note_series_missing(&id, &r);
            self.counts.metric_series += 1;
            self.counts.metric_rows += rows;
            let (closed, landed) = pager.push(&block, rows);
            if links.metrics.is_none() {
                links.metrics = Some((pager.path_for(landed), pager.title_for(landed)));
            }
            for part in closed {
                self.asm.add(part)?;
            }
        }
        let last = pager.flush();
        self.add(last)?;
        if n == 0 {
            self.miss(Some(&id), MissingKind::NoData, "no metric series in this scope");
            links.metrics = None;
        } else {
            parts.list.push((
                format!("metrics ({n} series in {})", counted(pager.seq, "file", "files")),
                pager.path_for(1),
                pager.title_for(1),
                n,
            ));
        }
        Ok(())
    }

    fn note_series_missing(&mut self, session: &SessionId, r: &SeriesResult) {
        let total = r.series.buckets.len();
        let (mut gap, mut unavailable, mut none) = (0_u64, 0_u64, 0_u64);
        let mut reasons: BTreeMap<&'static str, u64> = BTreeMap::new();
        for b in &r.series.buckets {
            match b.status() {
                BucketStatus::Data => {}
                BucketStatus::Gap => gap += 1,
                BucketStatus::NoSamples => none += 1,
                BucketStatus::Unavailable => {
                    unavailable += 1;
                    if let Some(u) = b.unavailable {
                        *reasons.entry(unavailable_label(u)).or_default() += b.missing;
                    }
                }
            }
        }
        let why = {
            let mut p = Vec::new();
            if unavailable > 0 {
                let rs = reasons.iter().map(|(k, v)| format!("{k} \u{d7}{v}")).collect::<Vec<_>>().join(", ");
                p.push(format!("{} ({rs})", counted(unavailable, "unavailable bucket", "unavailable buckets")));
            }
            if gap > 0 {
                p.push(format!("{} inside a recorded gap", counted(gap, "bucket", "buckets")));
            }
            if none > 0 {
                p.push(format!("{} without samples", counted(none, "bucket", "buckets")));
            }
            p.join("; ")
        };
        if r.stats.is_none() {
            self.miss(
                Some(session),
                MissingKind::UnavailableMetric,
                &format!("metric {}: no value in the range; {why}", r.metric),
            );
        } else if r.missing_buckets > 0 {
            self.miss(
                Some(session),
                MissingKind::PartialMetric,
                &format!(
                    "metric {}: {} of {total} {} no value; {why}",
                    r.metric,
                    r.missing_buckets,
                    match (total == 1, r.missing_buckets == 1) {
                        (true, _) => "bucket has",
                        (false, true) => "buckets has",
                        (false, false) => "buckets have",
                    }
                ),
            );
        }
        if r.series.skipped_frames > 0 {
            self.miss(
                Some(session),
                MissingKind::DamagedRecording,
                &format!(
                    "metric {}: {} skipped",
                    r.metric,
                    counted(r.series.skipped_frames, "damaged frame", "damaged frames")
                ),
            );
        }
    }

    /// Time since boot for a bucket start, from the boot's first record. `None` when the span was clipped
    /// by a view (the boot clock of the original start no longer matches) or no span covers the time.
    fn bucket_uptime(&self, spans: &[BootSpan], wall_ms: i64) -> String {
        let view_start = match &self.scope {
            Scope::CurrentView(v) => Some(v.range.start_ms),
            _ => None,
        };
        for b in spans {
            if b.range().contains(wall_ms) && wall_ms >= b.start.wall_ms {
                if view_start == Some(b.start.wall_ms) || b.start.boot_ns == 0 {
                    return "n/a".to_string();
                }
                let delta_ns = u64::try_from(wall_ms - b.start.wall_ms).unwrap_or(0).saturating_mul(1_000_000);
                return crate::fmt::uptime_ns(b.start.boot_ns.saturating_add(delta_ns));
            }
        }
        "n/a".to_string()
    }

    fn series_block(
        &self,
        label: &str,
        n: u64,
        r: &SeriesResult,
        spans: &[BootSpan],
        _sq: &SessionQuery,
    ) -> (String, u64) {
        let s = &self.scrub;
        let mut o = heading(4, &format!("Series {label}-M{n:03}"));
        let unit = if r.unit.symbol().is_empty() {
            format!("{:?}", r.unit)
        } else {
            format!("{:?} ({})", r.unit, r.unit.symbol())
        };
        o.push_str(&format!(
            "- Metric: {} \u{2014} {}\n- Unit: {unit}\n- Source: {}\n- Range: {} to {} (bucket width {}); {} in range; {} of {} without a value{}\n",
            s.code(r.metric.as_str()),
            s.plain(&r.label),
            s.code(&r.source),
            iso(r.range.start_ms),
            iso(r.range.end_ms),
            duration_ms(r.series.bucket_ms),
            counted(r.series.samples, "sample", "samples"),
            r.missing_buckets,
            counted(r.series.buckets.len(), "bucket", "buckets"),
            if r.clamped { "; the scope shortened the range" } else { "" },
        ));
        match &r.stats {
            Some(st) => o.push_str(&format!(
                "- Stats over values only: current {} \u{b7} min {} \u{b7} avg {} \u{b7} max {} \u{b7} n {} \u{b7} {} unavailable and not counted\n\n",
                format_number(st.current),
                format_number(st.min),
                format_number(st.avg),
                format_number(st.max),
                st.n,
                counted(st.missing, "sample", "samples")
            )),
            None => o.push_str(
                "- Stats: none. No value exists in this range (every sample was unavailable, or none was recorded). Nothing is shown as zero.\n\n",
            ),
        }
        o.push_str(&table_head(&["Start (UTC)", "Boot time", "Min", "Avg", "Max", "Values", "State"]));
        let mut rows = 0_u64;
        let b = &r.series.buckets;
        let mut i = 0;
        while i < b.len() {
            let st = b[i].status();
            if let Some(d) = &b[i].stats {
                let state = if b[i].missing > 0 {
                    format!("value, {} unavailable", counted(b[i].missing, "sample", "samples"))
                } else {
                    "value".to_string()
                };
                o.push_str(&table_row(&[
                    iso(b[i].start_ms),
                    self.bucket_uptime(spans, b[i].start_ms),
                    format_number(d.min),
                    format_number(d.avg),
                    format_number(d.max),
                    d.n.to_string(),
                    state,
                ]));
                i += 1;
            } else {
                let key = (st, b[i].unavailable);
                let mut j = i + 1;
                while j < b.len() && b[j].stats.is_none() && (b[j].status(), b[j].unavailable) == key {
                    j += 1;
                }
                let samples: u64 = b[i..j].iter().map(|x| x.missing).sum();
                let what = match st {
                    BucketStatus::Gap => "gap (recorded gap, no samples)".to_string(),
                    BucketStatus::NoSamples => "no samples".to_string(),
                    BucketStatus::Unavailable => format!(
                        "unavailable: {} ({})",
                        b[i].unavailable.map_or("unknown reason", unavailable_label),
                        counted(samples, "sample", "samples")
                    ),
                    _ => "no value".to_string(),
                };
                let state =
                    if j - i > 1 { format!("{what}; {} buckets until {}", j - i, iso(b[j - 1].end_ms)) } else { what };
                o.push_str(&table_row(&[
                    iso(b[i].start_ms),
                    self.bucket_uptime(spans, b[i].start_ms),
                    NA.to_string(),
                    NA.to_string(),
                    NA.to_string(),
                    NA.to_string(),
                    state,
                ]));
                i = j;
            }
            rows += 1;
        }
        o.push('\n');
        (o, rows)
    }

    // ----------------------------------------------------------------- tests

    fn render_tests(
        &mut self,
        idx: u32,
        label: &str,
        sq: &SessionQuery,
        links: &mut Links,
        parts: &mut SessionParts,
    ) -> Result<()> {
        let id = sq.id().clone();
        self.report(Some(&id), Some(SectionKind::Tests));
        let Some(res) = self.soft(&id, MissingKind::AnalysisUnavailable, "tests could not be read", sq.tests())? else {
            return Ok(());
        };
        if res.skipped_frames > 0 {
            self.miss(
                Some(&id),
                MissingKind::DamagedRecording,
                &format!(
                    "{} skipped while reading tests; a finished test may be shown as unfinished",
                    counted(res.skipped_frames, "damaged frame", "damaged frames")
                ),
            );
        }
        if res.withheld > 0 {
            self.miss(
                Some(&id),
                MissingKind::Withheld,
                &format!(
                    "{} withheld",
                    counted(
                        res.withheld,
                        "test run straddles the edge of the view and is",
                        "test runs straddle the edge of the view and are"
                    )
                ),
            );
        }
        let mut selected = Vec::new();
        for t in &res.tests {
            if let Some(sel) = &self.sel_tests {
                if !sel.contains(t.run.as_str()) {
                    continue;
                }
                self.matched_tests.insert(t.run.0.clone());
            }
            selected.push(t);
        }
        if selected.is_empty() {
            self.miss(Some(&id), MissingKind::NoData, "no test runs in this scope");
            return Ok(());
        }
        let cut = selected.len().saturating_sub(MAX_TESTS_PER_SESSION);
        selected.truncate(MAX_TESTS_PER_SESSION);
        if cut > 0 {
            self.miss(
                Some(&id),
                MissingKind::Truncated,
                &format!(
                    "{} not written (limit of {MAX_TESTS_PER_SESSION} per session)",
                    counted(cut, "further test run is", "further test runs are")
                ),
            );
        }
        let mut body = String::from(
            "Verdict wording follows the legend in the index: a completed test says \"no errors detected\", never \"pass\" or \"hardware OK\". \
             A run without a result in a finished recording is shown as interrupted.\n\n",
        );
        let mut rows: Vec<Vec<String>> = Vec::with_capacity(selected.len());
        for (i, t) in selected.iter().enumerate() {
            self.check()?;
            rows.push(vec![
                format!("{label}-T{:02}", i + 1),
                self.scrub.cell_n(t.run.as_str(), NARROW),
                t.kind.map_or_else(|| NA.to_string(), |k| format!("{k:?}")),
                self.scrub.plain(&analysis::verdict_line(t)),
                t.started.map_or_else(|| NA.to_string(), |s| iso(s.wall_ms)),
                t.started.as_ref().map_or_else(|| NA.to_string(), uptime),
                t.span().map_or_else(|| NA.to_string(), |sp| duration_ms(sp.len_ms().saturating_sub(1))),
                t.error_count.to_string(),
            ]);
        }
        body.push_str(&table(
            &["Ref", "Run", "Kind", "Result", "Started (UTC)", "Boot time", "Duration", "Errors"],
            &rows,
        ));
        let mut findings = 0_u64;
        for (i, t) in selected.iter().enumerate() {
            self.check()?;
            let view = TestView::from_entry(t, format!("{label}-T{:02}", i + 1));
            findings += analysis::test(&self.scrub, &Links::default(), &view, 3, &mut body);
            if t.state == TestState::Running {
                body.push_str("This run may still be in progress; its result is not final.\n\n");
            }
        }
        self.counts.tests += selected.len() as u64;
        self.counts.findings += findings;
        let n = selected.len() as u64;
        let pieces = self.split_doc(&id, "tests", "tests", label, &body);
        drop(body);
        links.tests = pieces.first().map(|p| (p.path.clone(), p.title.clone()));
        // Which part holds which run, for evidence links (the heading of a run is crate-controlled text).
        let by_tag: BTreeMap<String, &str> =
            selected.iter().enumerate().map(|(i, t)| (format!("{label}-T{:02}", i + 1), t.run.as_str())).collect();
        for p in &pieces {
            for line in p.body.lines() {
                if let Some(tag) = line.strip_prefix("### Test ")
                    && let Some(run) = by_tag.get(tag)
                {
                    links.test_runs.entry((*run).to_string()).or_insert_with(|| (p.path.clone(), p.title.clone()));
                }
            }
        }
        self.add_doc(idx, "tests", SectionKind::Tests, RANK_TESTS, pieces, n, parts)
    }

    // ------------------------------------------------------------- inventory

    fn render_inventory(&mut self, idx: u32, label: &str, sq: &SessionQuery, parts: &mut SessionParts) -> Result<()> {
        let id = sq.id().clone();
        self.report(Some(&id), Some(SectionKind::Inventory));
        let Some(list) =
            self.soft(&id, MissingKind::AnalysisUnavailable, "inventory could not be read", sq.inventory())?
        else {
            return Ok(());
        };
        if list.withheld > 0 {
            self.miss(
                Some(&id),
                MissingKind::Withheld,
                &format!(
                    "{} withheld",
                    counted(
                        list.withheld,
                        "inventory snapshot cannot be placed inside the view and is",
                        "inventory snapshots cannot be placed inside the view and are"
                    )
                ),
            );
        }
        if list.skipped_frames > 0 {
            self.miss(
                Some(&id),
                MissingKind::DamagedRecording,
                &format!(
                    "{} skipped while reading inventory",
                    counted(list.skipped_frames, "damaged frame", "damaged frames")
                ),
            );
        }
        if list.entries.is_empty() {
            self.miss(Some(&id), MissingKind::NoData, "no inventory snapshot in this scope");
            return Ok(());
        }
        self.counts.inventory_snapshots += list.entries.len() as u64;
        let mut body = String::new();
        let rows: Vec<Vec<String>> = list
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                vec![
                    (i + 1).to_string(),
                    e.taken_at.map_or_else(
                        || e.approx_wall_ms.map_or_else(|| NA.to_string(), |m| format!("about {}", iso(m))),
                        |t| iso(t.wall_ms),
                    ),
                    e.taken_at.as_ref().map_or_else(|| NA.to_string(), uptime),
                    self.scrub.cell(&e.schema),
                    match (&e.snapshot, &e.decode_error) {
                        (Some(_), _) => "readable".to_string(),
                        (None, Some(err)) => format!("not readable: {}", self.scrub.plain(err)),
                        (None, None) => "not readable".to_string(),
                    },
                ]
            })
            .collect();
        body.push_str(&heading(3, "Snapshots"));
        body.push_str(&table(&["#", "Taken (UTC)", "Boot time", "Schema", "State"], &rows));
        let readable: Vec<&hypsicare_analyze::query::InventoryEntry> =
            list.entries.iter().filter(|e| e.snapshot.is_some()).collect();
        if let Some(last) = readable.last()
            && let Some(snap) = &last.snapshot
        {
            body.push_str(&heading(3, "Newest snapshot"));
            let red = self.scrub.json(snap);
            let mut flat = Vec::new();
            flatten(&red, String::new(), 0, &mut flat);
            let total = flat.len();
            let mut rows: Vec<Vec<String>> = Vec::new();
            for (p, v) in flat.into_iter().take(MAX_INVENTORY_ROWS) {
                self.check()?;
                rows.push(vec![self.scrub.cell_n(&p, NARROW), self.scrub.cell(&v)]);
            }
            body.push_str(&table(&["Path", "Value"], &rows));
            if total > MAX_INVENTORY_ROWS {
                let left = counted(total - MAX_INVENTORY_ROWS, "more value is", "more values are");
                body.push_str(&format!("{left} not shown.\n\n"));
                self.miss(
                    Some(&id),
                    MissingKind::Truncated,
                    &format!("the inventory snapshot has {total} values; the first {MAX_INVENTORY_ROWS} are written"),
                );
            }
        }
        if readable.len() >= 2
            && let (Some(first), Some(last)) = (readable.first(), readable.last())
            && let (Some(a), Some(b)) = (&first.snapshot, &last.snapshot)
        {
            body.push_str(&heading(3, "Changes between the first and the newest snapshot"));
            let changes = hypsicare_analyze::inventory::diff(a, b);
            if changes.is_empty() {
                body.push_str("No difference (volatile fields are ignored).\n\n");
            } else {
                let notable = changes.iter().filter(|c| c.notable).count();
                let all = counted(changes.len(), "change", "changes");
                body.push_str(&format!("{all}, {notable} notable.\n\n"));
                let rows = analysis::change_rows(&self.scrub, &changes[..changes.len().min(MAX_INVENTORY_CHANGES)]);
                body.push_str(&table(&CHANGE_COLS, &rows));
                if changes.len() > MAX_INVENTORY_CHANGES {
                    let left = counted(changes.len() - MAX_INVENTORY_CHANGES, "more change is", "more changes are");
                    body.push_str(&format!("{left} not shown.\n\n"));
                }
            }
        }
        let n = list.entries.len() as u64;
        self.push_doc(idx, label, &id, "inventory", "inventory", SectionKind::Inventory, RANK_INVENTORY, body, n, parts)
    }

    // --------------------------------------------------------------- summary

    #[allow(clippy::too_many_arguments)]
    fn render_summary(
        &mut self,
        idx: u32,
        label: &str,
        s: &SessionSummary,
        sq: &SessionQuery,
        spans: &[BootSpan],
        boot_labels: &BTreeMap<BootId, String>,
        boot_order: &[BootId],
        parts: &SessionParts,
        analysed: bool,
    ) -> Result<()> {
        let id = &s.id;
        self.check()?;
        self.report(Some(id), Some(SectionKind::Summary));
        let sc = &self.scrub;
        let ts_line = |ms: Option<i64>| ms.map_or_else(|| "none".to_string(), iso);
        let mut o = String::new();
        o.push_str(&format!(
            "- Session: {} ({label})\n- State: {}\n- First record: {}\n- Last record: {}\n- Last metric sample: {}\n",
            sc.code(id.as_str()),
            escape_inline(&state_text(s)),
            ts_line(s.start_ms),
            ts_line(s.last_record_ms),
            ts_line(s.last_sample_ms),
        ));
        if s.restricted {
            o.push_str("- The scope restricts this session: counts, sizes and the end of the recording outside the view are not shown.\n");
        }
        if let Some(rc) = &s.record_counts {
            let list = rc.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ");
            o.push_str(&format!("- Records stored: {}\n", escape_inline(&list)));
        }
        match &s.recovery {
            Some(r) if r.torn_bytes == 0 && r.skipped_frames == 0 && r.corrupt_regions == 0 => {
                o.push_str("- Recording integrity: no torn tail and no damaged frames were found\n");
            }
            Some(r) => o.push_str(&format!(
                "- Recording integrity: {} at the end, {}, {}. Data around them may be missing.\n",
                counted(r.torn_bytes, "torn byte", "torn bytes"),
                counted(r.corrupt_regions, "damaged region", "damaged regions"),
                counted(r.undecodable_frames, "undecodable frame", "undecodable frames")
            )),
            None => {}
        }
        if let Some(r) = &s.recovery
            && !matches!(s.state, Some(SessionState::EndedCleanly(_)))
            && r.unsynced_tail_bytes > 0
        {
            o.push_str(&format!(
                "- {} written after the last checkpoint and may not have reached the disk if the machine lost power.\n",
                counted(r.unsynced_tail_bytes, "byte was", "bytes were")
            ));
        }
        if s.state == Some(SessionState::Unterminated) {
            o.push_str("- No end record exists. That alone does not show that Linux crashed: the recorder may have been killed or the disk may have filled.\n");
        }
        o.push('\n');

        o.push_str(&heading(3, "Boots"));
        if boot_order.is_empty() {
            o.push_str("No boot is known for this session in this scope.\n\n");
        } else {
            let rows: Vec<Vec<String>> = boot_order
                .iter()
                .map(|b| {
                    let span = spans.iter().find(|sp| &sp.boot_id == b);
                    vec![
                        boot_labels.get(b).cloned().unwrap_or_default(),
                        sc.cell(b.as_str()),
                        span.map_or_else(|| NA.to_string(), |sp| iso(sp.start.wall_ms)),
                        span.map_or_else(|| NA.to_string(), |sp| uptime(&sp.start)),
                        span.map_or_else(
                            || NA.to_string(),
                            |sp| {
                                if sp.end_visible {
                                    iso(sp.end_ms)
                                } else {
                                    format!("{} (end of the view)", iso(sp.end_ms))
                                }
                            },
                        ),
                        span.map_or_else(
                            || NA.to_string(),
                            |sp| {
                                if sp.is_last {
                                    state_text(s)
                                } else {
                                    "continued by a later boot of this session".to_string()
                                }
                            },
                        ),
                        span.map_or_else(
                            || NA.to_string(),
                            |sp| duration_ms(i64::try_from(sp.metrics_interval_ms).unwrap_or(i64::MAX)),
                        ),
                    ]
                })
                .map(|mut r| {
                    r[5] = escape_inline(&r[5]);
                    r
                })
                .collect();
            o.push_str(&table(
                &[
                    "Boot",
                    "Boot id",
                    "Start (UTC)",
                    "Boot time",
                    "Until (UTC)",
                    "How the recording ended",
                    "Sampling interval",
                ],
                &rows,
            ));
        }

        // Gaps and service changes.
        let gaps = sq.gaps(None);
        let services = sq.service_changes(None);
        let mut gap_list = Vec::new();
        let mut service_list = Vec::new();
        match gaps {
            Ok(g) => {
                if g.skipped_frames > 0 {
                    self.miss(
                        Some(id),
                        MissingKind::DamagedRecording,
                        &format!(
                            "{}; a gap may be missing from the list",
                            counted(g.skipped_frames, "damaged gap record", "damaged gap records")
                        ),
                    );
                }
                gap_list = g.gaps;
            }
            Err(AnalyzeError::Cancelled) => return Err(ReportError::Cancelled),
            Err(e) => self.miss(Some(id), MissingKind::AnalysisUnavailable, &format!("gaps could not be read: {e}")),
        }
        match services {
            Ok(v) => service_list = v,
            Err(AnalyzeError::Cancelled) => return Err(ReportError::Cancelled),
            Err(e) => self.miss(
                Some(id),
                MissingKind::AnalysisUnavailable,
                &format!("service changes could not be read: {e}"),
            ),
        }
        self.counts.gaps += gap_list.len().min(MAX_LIST_ROWS) as u64;
        self.counts.service_changes += service_list.len().min(MAX_LIST_ROWS) as u64;
        let mut tail = String::new();
        tail.push_str(&heading(3, "Recorded gaps"));
        if gap_list.is_empty() {
            tail.push_str("No gap was recorded in this scope.\n\n");
        } else {
            let total_ms: i64 = gap_list.iter().map(|g| g.duration_ms).sum();
            tail.push_str(&format!(
                "{}, {} in total. Data is missing for these periods; it is not zero.\n\n",
                counted(gap_list.len(), "gap", "gaps"),
                duration_ms(total_ms)
            ));
            tail.push_str(&table(
                &GAP_COLS,
                &analysis::gap_rows(&self.scrub, &gap_list[..gap_list.len().min(MAX_LIST_ROWS)]),
            ));
            if gap_list.len() > MAX_LIST_ROWS {
                let left = counted(gap_list.len() - MAX_LIST_ROWS, "more gap is", "more gaps are");
                tail.push_str(&format!("{left} not listed.\n\n"));
            }
            for g in gap_list.iter().take(20) {
                let m = format!(
                    "recorded gap {} to {} ({}): {}",
                    iso(g.from_ms),
                    iso(g.to_ms),
                    duration_ms(g.duration_ms),
                    g.reason
                );
                self.miss(Some(id), MissingKind::Gap, &m);
            }
            if gap_list.len() > 20 {
                self.miss(
                    Some(id),
                    MissingKind::Gap,
                    &format!(
                        "{}; see the gap table of this session",
                        counted(gap_list.len() - 20, "more recorded gap", "more recorded gaps")
                    ),
                );
            }
        }
        tail.push_str(&heading(3, "Service state changes"));
        if service_list.is_empty() {
            tail.push_str("No service change was recorded in this scope.\n\n");
        } else {
            tail.push_str(&table(
                &SERVICE_COLS,
                &analysis::service_rows(&self.scrub, &service_list[..service_list.len().min(MAX_LIST_ROWS)]),
            ));
            if service_list.len() > MAX_LIST_ROWS {
                let left = counted(service_list.len() - MAX_LIST_ROWS, "more change is", "more changes are");
                tail.push_str(&format!("{left} not listed.\n\n"));
            }
        }

        o.push_str(&heading(3, "Files of this session"));
        if parts.list.is_empty() {
            o.push_str("This session contributes no further file: it has no events, metrics, tests or inventory in this scope.\n\n");
        } else {
            for (what, path, title, rows) in &parts.list {
                let count = if *rows > 0 { format!(" ({})", counted(*rows, "item", "items")) } else { String::new() };
                o.push_str(&format!("- {}{count}\n", part_link(&escape_inline(what), path, title)));
            }
            o.push('\n');
        }
        if !analysed || self.selection.is_some() {
            o.push_str("No incident report or previous-run analysis was produced for this session in this export.\n\n");
        } else if s.state != Some(SessionState::Unterminated) {
            o.push_str("A previous-run analysis is only produced for sessions that ended without an end record.\n\n");
        }
        o.push_str(&tail);
        // Cut to size like every other document; the summary does not list itself above.
        for (i, p) in self.split_doc(id, "summary", "summary", label, &o).into_iter().enumerate() {
            self.asm.add(Part {
                rank: (idx, RANK_SUMMARY, u32::try_from(i).unwrap_or(u32::MAX)),
                path: p.path,
                title: p.title,
                section: SectionKind::Summary,
                body: p.body,
                rows: u64::from(i == 0),
            })?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- index

    fn report_unmatched_selection(&mut self) {
        let mut notes = Vec::new();
        if let Some(sel) = &self.sel_events {
            let n = sel.difference(&self.matched_events).count();
            if n > 0 {
                let left = counted(n, "selected event is", "selected events are");
                notes.push(format!("{left} not in the scope and {} not exported", if n == 1 { "was" } else { "were" }));
            }
        }
        if let Some(sel) = &self.sel_metrics {
            let n = sel.difference(&self.matched_metrics).count();
            if n > 0 {
                let left = counted(n, "selected metric is", "selected metrics are");
                notes.push(format!("{left} not in the scope and {} not exported", if n == 1 { "was" } else { "were" }));
            }
        }
        if let Some(sel) = &self.sel_tests {
            let n = sel.difference(&self.matched_tests).count();
            if n > 0 {
                let left = counted(n, "selected test run is", "selected test runs are");
                notes.push(format!("{left} not in the scope and {} not exported", if n == 1 { "was" } else { "were" }));
            }
        }
        for n in notes {
            self.miss(None, MissingKind::SelectionUnmatched, &n);
        }
    }

    /// The scope in plain language (redacted, not escaped).
    fn scope_sentence(&self) -> String {
        let s = &self.scrub;
        let mut out = match &self.scope {
            Scope::All => {
                let n = self.counts.sessions;
                format!("Everything retained: {n} session{}", if n == 1 { "" } else { "s" })
            }
            Scope::Session { id } => format!("Session {id}: the whole recording"),
            Scope::CurrentView(v) => {
                let mut t = format!(
                    "A view of session {} from {} to {} showing {}",
                    v.session,
                    iso(v.range.start_ms),
                    iso(v.range.end_ms),
                    counted(v.metrics.len(), "metric", "metrics")
                );
                let f = &v.filter;
                let mut parts = Vec::new();
                if let Some(sev) = f.min_severity {
                    parts.push(format!("severity {} or worse", severity_label(sev)));
                }
                if !f.sources.is_empty() {
                    parts.push(format!("sources {:?}", f.sources));
                }
                if !f.tags.is_empty() {
                    parts.push(format!("tags {:?}", f.tags));
                }
                if let Some(c) = &f.component {
                    parts.push(format!("component {}", s.raw_line(c)));
                }
                if let Some(c) = &f.process {
                    parts.push(format!("process {}", s.raw_line(c)));
                }
                if let Some(c) = &f.unit {
                    parts.push(format!("unit {}", s.raw_line(c)));
                }
                if let Some(c) = &f.text {
                    parts.push(format!("text contains {}", s.raw_line(c)));
                }
                if f.boot.is_some() {
                    parts.push("one boot".to_string());
                }
                if parts.is_empty() {
                    t.push_str("; no event filter");
                } else {
                    t.push_str(&format!("; events filtered by {}", parts.join(", ")));
                }
                t
            }
        };
        if let Some(sel) = self.selection {
            let mut p = Vec::new();
            if let Some(e) = &sel.events {
                p.push(counted(e.len(), "selected event", "selected events"));
            }
            if let Some(m) = &sel.metrics {
                p.push(counted(m.len(), "selected metric", "selected metrics"));
            }
            if let Some(t) = &sel.tests {
                p.push(counted(t.len(), "selected test run", "selected test runs"));
            }
            out.push_str(&format!(", narrowed to {}", p.join(", ")));
        }
        out
    }

    fn index_body(&mut self, single: bool) -> String {
        let toc = self.asm.toc();
        let mut o = String::new();
        let scope_text = escape_inline(&self.scope_sentence());
        let notes: Vec<String> = self.missing.iter().map(|m| escape_inline(&m.detail)).collect();

        o.push_str(&heading(2, "Scope"));
        o.push_str(&format!("- Scope: {scope_text}\n"));
        o.push_str(&format!(
            "- Sessions: {}; boots: {}; events: {}; metric series: {}; test runs: {}; findings: {}; incident reports: {}; previous-run analyses: {}; inventory snapshots: {}\n",
            self.counts.sessions,
            self.boots_seen.len(),
            self.counts.events,
            self.counts.metric_series,
            self.counts.tests,
            self.counts.findings,
            self.counts.incident_reports,
            self.counts.previous_run_reports,
            self.counts.inventory_snapshots
        ));
        if let Some(ms) = self.opts.generated_at_ms {
            o.push_str(&format!("- Generated at (UTC): {}\n", iso(ms)));
        }
        o.push_str(&format!(
            "- Layout: {}\n\n",
            if single { "a single file" } else { "an index (this file) and parts, each of bounded size" }
        ));
        if !self.coverage.is_empty() {
            let rows: Vec<Vec<String>> = self
                .coverage
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    vec![
                        format!("S{}", i + 1),
                        self.scrub.code(c.id.as_str()),
                        escape_inline(&c.state),
                        c.start_ms.map_or_else(|| NA.to_string(), iso),
                        c.last_record_ms.map_or_else(|| NA.to_string(), iso),
                        c.boots.len().to_string(),
                    ]
                })
                .collect();
            o.push_str(&table(
                &["Label", "Session", "State", "First record (UTC)", "Last record (UTC)", "Boots"],
                &rows,
            ));
        }

        o.push_str(&heading(2, "Contents"));
        if toc.is_empty() {
            o.push_str("This export contains no parts: there was no data in the scope.\n\n");
        }
        let mut current: Option<u32> = None;
        for t in &toc {
            if current != Some(t.rank.0) {
                current = Some(t.rank.0);
                o.push_str(&format!("\n**Session S{}**\n\n", t.rank.0 + 1));
            }
            o.push_str(&format!(
                "- {} \u{2014} {}, {}\n",
                part_link(&t.title, &t.path, &t.title),
                t.section.label(),
                counted(t.rows, "item", "items")
            ));
        }
        o.push('\n');

        o.push_str(&heading(2, "Legend"));
        o.push_str(&legend());

        o.push_str(&heading(2, "How to read timestamps"));
        o.push_str(
            "- Every time is UTC in ISO 8601 with milliseconds (`2025-10-09T08:53:20.000Z`), taken from the wall clock \
             when the record was written.\n\
             - **Boot time** (`up HH:MM:SS.mmm`) is the monotonic time since the machine booted, recorded with each event. \
             It does not jump when the wall clock is corrected, so use it to order and subtract times inside one boot. \
             `n/a` means the record carries no boot clock.\n\
             - For metric rows the boot time is derived from the first record of the boot plus the wall-clock distance, \
             so it can be off if the wall clock was stepped; it is `n/a` where that cannot be established.\n\
             - Times from different boots must be compared by UTC time only.\n\
             - A time that is not valid is printed as `<invalid-time ...>`.\n\n",
        );

        o.push_str(&heading(2, "Redaction"));
        let counts = self.scrub.counts();
        if self.scrub.redacting() {
            o.push_str(
                "Identifying values were replaced before anything was written. The same value always has the same \
                 placeholder in every file of this export, so correlation survives (`<host-1>` is the same machine \
                 everywhere).\n\n",
            );
            let rows = counts.rows();
            if rows.is_empty() {
                o.push_str("Nothing needed replacing in the exported content.\n\n");
            } else {
                let rows: Vec<Vec<String>> =
                    rows.iter().map(|(c, n, u)| vec![c.label().to_string(), n.to_string(), u.to_string()]).collect();
                o.push_str(&table(&["Category", "Replacements", "Distinct values"], &rows));
            }
            o.push_str(
                "Redaction is pattern based and cannot be proven complete: read the export before you share it.\n\n",
            );
        } else {
            o.push_str("**Redaction was switched off for this export.** Hostnames, user names, addresses, serial numbers and secrets appear as recorded.\n\n");
        }

        o.push_str(&heading(2, "Missing data"));
        if notes.is_empty() {
            o.push_str("Nothing was reported missing in this scope.\n\n");
        } else {
            o.push_str("Missing data is stated, never filled in. These are the gaps, unavailable sensors, unterminated sessions, logs that are not retained and sections without data:\n\n");
            for (m, n) in self.missing.iter().zip(&notes) {
                let sess = m.session.as_ref().map_or_else(String::new, |s| format!("{s}: "));
                o.push_str(&format!("- **{}**: {sess}{n}\n", m.kind.label()));
            }
            if self.missing_overflow > 0 {
                let left = counted(self.missing_overflow, "further item is", "further items are");
                o.push_str(&format!("- {left} not listed.\n"));
            }
            o.push('\n');
        }

        o.push_str(&heading(2, "Warnings"));
        if self.warnings.is_empty() {
            o.push_str("None.\n");
        } else {
            for w in &self.warnings {
                o.push_str(&format!("- {}\n", escape_inline(w)));
            }
        }
        o
    }
}

/// The legend of data states, verdicts, confidence and severity.
fn legend() -> String {
    use hypsicare_core::Verdict;
    let mut o = String::new();
    o.push_str("**Data states** (cells of the metric tables):\n\n");
    o.push_str(&table(
        &["Cell", "Meaning"],
        &[
            vec!["a number".into(), "a value that was measured; min, avg and max cover values only".into()],
            vec!["\u{2014}".into(), "there is no number: see the state column. A missing value is never shown as 0".into()],
            vec!["gap".into(), "no samples because the recorder wrote a gap (recording was not running or data was dropped)".into()],
            vec!["no samples".into(), "no sample of this metric in the time slice and no recorded gap".into()],
            vec![
                "unavailable: not present / unsupported / needs permission / service absent / not sampled / asleep / read failed".into(),
                "the sensor was read and said why it has no value".into(),
            ],
        ],
    ));
    o.push_str("**Test verdicts** (never \"pass\", never \"hardware OK\"):\n\n");
    let verdicts = [
        (
            Verdict::CompletedNoErrors,
            "ran to completion; no error was detected. This does not prove the hardware is fine",
        ),
        (
            Verdict::VerifiedErrors { count: 3 },
            "deterministic mismatches against a known answer (3 stands for any count)",
        ),
        (
            Verdict::ProblemsDetected { count: 3 },
            "completed and found problems that are not known-answer mismatches, such as packet loss",
        ),
        (
            Verdict::Interrupted { reason: String::new() },
            "stopped early or the recording ended while it ran; the reason follows the dash",
        ),
        (Verdict::Failed { reason: String::new() }, "the test itself could not run correctly"),
        (Verdict::Unsupported { reason: String::new() }, "prerequisites are missing on this machine"),
    ];
    let rows: Vec<Vec<String>> =
        verdicts.iter().map(|(v, m)| vec![escape_inline(&v.headline()), (*m).to_string()]).collect();
    o.push_str(&table(&["Wording", "Meaning"], &rows));
    o.push_str("**Confidence of findings:** Verified (a deterministic fact such as an explicit hardware-error report), Suspected (consistent with a cause, alternatives remain), Uncertain (weak or indirect).\n\n");
    o.push_str(&format!(
        "**Severity** follows syslog: {}.\n\n",
        [
            Severity::Emergency,
            Severity::Alert,
            Severity::Critical,
            Severity::Error,
            Severity::Warning,
            Severity::Notice,
            Severity::Info,
            Severity::Debug
        ]
        .iter()
        .map(|s| severity_label(*s))
        .collect::<Vec<_>>()
        .join(", ")
    ));
    o.push_str("**References:** `S1-E000123` is event row 123 of session S1, `S1-M007` a metric series, `S1-T02` a test run. Evidence links point to the file that holds the row; search it for the reference.\n\n");
    o
}

/// Flattens JSON into `(path, scalar)` rows with a depth and fan-out bound.
fn flatten(v: &serde_json::Value, path: String, depth: usize, out: &mut Vec<(String, String)>) {
    use serde_json::Value;
    const MAX_DEPTH: usize = 12;
    const MAX_ROWS: usize = 20_000;
    if out.len() >= MAX_ROWS {
        return;
    }
    match v {
        Value::Object(m) if depth < MAX_DEPTH => {
            for (k, x) in m {
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                flatten(x, p, depth + 1, out);
            }
        }
        Value::Array(a) if depth < MAX_DEPTH => {
            for (i, x) in a.iter().enumerate() {
                flatten(x, format!("{path}[{i}]"), depth + 1, out);
            }
        }
        Value::Object(_) | Value::Array(_) => out.push((path, "(nested too deeply, not shown)".to_string())),
        Value::String(s) => out.push((path, s.clone())),
        Value::Null => out.push((path, "null".to_string())),
        other => out.push((path, other.to_string())),
    }
}
