//! The Previous run view: what the last recording that stopped without a stop record can and cannot say
//! about how it ended (UI_DESIGN section 5, "Previous run").
//!
//! The view opens at the last saved sample of the newest unterminated recording (or the one chosen) and
//! shows the headline facts, the classification of the ending in careful words, the final minutes on the
//! same lanes as the Timeline, the tests that were interrupted, the previous boot's system log (or exactly
//! why it is unavailable) and what is missing. A recording that stops proves nothing about Linux by itself;
//! the fixed caveat says so, and "crash" appears only where there is positive evidence of one.
//!
//! Data comes from `hypsicare-analyze` through [`PreviousRunData`]. The system journal is reached through
//! [`SystemJournal`], an app-side adapter over `hypsicare-sysmgmt` that runs `journalctl` with argv only on
//! a job thread. Demo mode and the tests use [`super::timeline::demo`].

use super::timeline::demo::World;
use super::timeline::lanes::{LaneOptions, LaneState, lane_label};
use super::timeline::{
    card, labelled_combo, missing_of, newest_first, picked_item, session_label, span_text, strip_hint, strip_ui,
};
use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme;
use crate::units::{format_bytes, format_utc_clock, format_utc_datetime};
use crate::widgets::{
    StateHints, WidthClass, caption, chip, confidence_chip, count, describe_missing, page_header, prose,
    sanitize_inline, section_heading, severity_dot, state_label, text_width,
};
use egui::{RichText, Ui};
use hypsicare_analyze::previous_run::{
    AlignedEvent, CrashEvidenceKind, EndingClass, JournalBatch, JournalBoot, JournalSource, LogsUnavailable, NextBoot,
    NextBootSource, PreviousBootLogs, PreviousRunReport, PreviousRunRequest, RecordingEnd, build_previous_run,
};
use hypsicare_analyze::query::{SessionSummary, TestEntry, UNFINISHED_TEST_REASON};
use hypsicare_analyze::{AnalyzeError, Query, Scope};
use hypsicare_core::{
    BootId, CancelToken, CommandRunner, CommandSpec, Confidence, MetricId, Missing, Paths, Reading, RealCommandRunner,
    SessionId, SysRoot, TimeRange, Unavailable,
};
use hypsicare_store::{SessionState, Store};
use hypsicare_sysmgmt::events::{BootSelector, EventQuery, EventSourceReader, JournalReader};
use std::sync::Arc;
use std::time::Duration;

/// The fixed caveat shown with every ending (UI_DESIGN, "Previous run"). Its wording is part of the contract.
pub(crate) const CAVEAT: &str = "A recording that stops does not by itself show that Linux crashed. Sudden power loss can erase the last few seconds of unsaved data.";

/// Final-window lengths offered, in minutes.
const FINAL_CHOICES: [u32; 3] = [5, 10, 30];
/// Most previous-boot log lines drawn.
const MAX_LOG_LINES: usize = 60;

/// The outcome of asking for a previous run.
#[derive(Debug, Clone)]
pub(crate) enum RunOutcome {
    /// There is a recording to show.
    Report(Box<PreviousRunReport>),
    /// There is none, and why.
    Nothing(String),
}

/// Where the Previous run view gets its data. Every call runs on a job thread.
pub(crate) trait PreviousRunData: Send + Sync {
    /// The stored sessions, newest first.
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing>;
    /// The analysis of a session (default: the newest unterminated one that is not being written).
    fn report(&self, req: &PreviousRunRequest, cancel: &CancelToken) -> Result<RunOutcome, Missing>;
}

/// An adapter that lets the previous-run analysis read the system journal through `journalctl`.
///
/// Runs only argv, never a shell, with a timeout and an output cap, and only ever reads.
pub(crate) struct SystemJournal {
    runner: Arc<dyn CommandRunner>,
    reader: JournalReader,
}

impl SystemJournal {
    /// A journal that runs `journalctl` through `runner` (the real runner in the application).
    pub(crate) fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { reader: JournalReader::new(Arc::clone(&runner)).with_timeout(Duration::from_secs(15)), runner }
    }
}

/// Classifies the failure text of `journalctl` into a typed reason.
fn journal_failure(stderr: &str) -> Missing {
    let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("journalctl failed").trim().to_string();
    let low = stderr.to_lowercase();
    if low.contains("permission") || low.contains("insufficient permissions") || low.contains("not seeing messages") {
        Missing::with_detail(Unavailable::PermissionDenied, first)
    } else if low.contains("no journal files") || low.contains("no persistent journal") {
        Missing::with_detail(Unavailable::NotPresent, first)
    } else {
        Missing::with_detail(Unavailable::Error, first)
    }
}

/// Parses `journalctl --list-boots --output=json`: `[{"boot_id": "...", "first_entry": us, "last_entry": us}]`.
pub(crate) fn parse_boot_list(stdout: &[u8]) -> Result<Vec<JournalBoot>, Missing> {
    let v: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|e| Missing::with_detail(Unavailable::Error, format!("journalctl --list-boots: {e}")))?;
    let arr = v.as_array().ok_or_else(|| Missing::with_detail(Unavailable::Error, "unexpected boot list"))?;
    let us = |x: &serde_json::Value| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok()));
    Ok(arr
        .iter()
        .filter_map(|b| {
            let id = BootId::parse(b.get("boot_id")?.as_str()?).ok()?;
            Some(JournalBoot {
                boot_id: id,
                first_ms: us(b.get("first_entry")?)? / 1000,
                last_ms: us(b.get("last_entry")?)? / 1000,
            })
        })
        .collect())
}

impl JournalSource for SystemJournal {
    fn boots(&self, cancel: &CancelToken) -> Reading<Vec<JournalBoot>> {
        let spec = CommandSpec::new("journalctl", ["--list-boots", "--output=json", "--no-pager"])
            .timeout(Duration::from_secs(10))
            .output_cap(1024 * 1024)
            .with_cancel(cancel.clone());
        match self.runner.run(&spec) {
            Err(m) => Reading::Unavailable(m),
            Ok(out) if !out.exit.success() => Reading::Unavailable(journal_failure(&out.stderr_lossy())),
            Ok(out) => match parse_boot_list(&out.stdout) {
                Ok(b) => Reading::Value(b),
                Err(m) => Reading::Unavailable(m),
            },
        }
    }

    fn read_boot(
        &self,
        boot: &BootId,
        range: Option<TimeRange>,
        limit: usize,
        cancel: &CancelToken,
    ) -> Reading<JournalBatch> {
        let q = EventQuery { boot: BootSelector::Id(boot.clone()), range, limit, ..EventQuery::default() };
        match self.reader.read(&q, cancel) {
            Reading::Unavailable(m) => Reading::Unavailable(m),
            Reading::Value(b) if b.events.is_empty() => {
                Reading::Unavailable(Missing::not_present("the journal holds no entries of that boot"))
            }
            Reading::Value(b) => Reading::Value(JournalBatch {
                events: b.events,
                truncated: b.truncated,
                malformed: b.malformed,
                notes: b.notes,
            }),
        }
    }
}

/// The real provider: the stored recordings plus a journal.
pub(crate) struct StorePreviousRun {
    paths: Paths,
    journal: Arc<dyn JournalSource>,
    /// Ask the running system for its boot id (only for the real journal; never in tests).
    read_current_boot: bool,
}

impl StorePreviousRun {
    /// A provider over the recordings under `paths`. With `journal` the given source is used and the
    /// running system is not asked anything; without it the system journal is read through `journalctl`.
    pub(crate) fn new(paths: Paths, journal: Option<Arc<dyn JournalSource>>) -> Self {
        match journal {
            Some(journal) => Self { paths, journal, read_current_boot: false },
            None => Self {
                paths,
                journal: Arc::new(SystemJournal::new(Arc::new(RealCommandRunner::new()))),
                read_current_boot: true,
            },
        }
    }

    fn query(&self, cancel: &CancelToken) -> Query {
        Query::new(&Store::with_saved_results(&self.paths), Scope::All).with_cancel(cancel.clone())
    }
}

impl PreviousRunData for StorePreviousRun {
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        self.query(cancel).list_sessions().map(newest_first).map_err(|e| missing_of(&e))
    }

    fn report(&self, req: &PreviousRunRequest, cancel: &CancelToken) -> Result<RunOutcome, Missing> {
        let mut req = req.clone();
        if self.read_current_boot && req.current_boot.is_none() {
            req.current_boot = BootId::read(&SysRoot::real()).into_value();
        }
        match build_previous_run(&self.query(cancel), &req, Some(self.journal.as_ref())) {
            Ok(r) => Ok(RunOutcome::Report(Box::new(r))),
            Err(AnalyzeError::NotApplicable(why)) => Ok(RunOutcome::Nothing(why)),
            Err(e) => Err(missing_of(&e)),
        }
    }
}

/// The deterministic demo provider.
pub(crate) struct DemoPreviousRun {
    world: World,
}

impl DemoPreviousRun {
    /// A demo world at `now_ms`.
    pub(crate) fn new(now_ms: i64) -> Self {
        Self { world: World::new(now_ms) }
    }
}

impl PreviousRunData for DemoPreviousRun {
    fn sessions(&self, _: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        Ok(self.world.summaries())
    }

    fn report(&self, req: &PreviousRunRequest, _: &CancelToken) -> Result<RunOutcome, Missing> {
        let defs = self.world.defs();
        // The demo's ids carry their start second, and the notice and this provider read the clock apart:
        // the part after the date says which demo recording is meant.
        let kind = |id: &SessionId| id.as_str().rsplit('-').next().map(str::to_owned);
        let def = match &req.session {
            Some(id) => defs.into_iter().find(|d| kind(&d.id) == kind(id)),
            None => defs.into_iter().find(|d| d.is_unterminated()),
        };
        let Some(def) = def else {
            return match &req.session {
                Some(id) => Err(Missing::not_present(format!("session {id}"))),
                None => Ok(RunOutcome::Nothing("no recording ended without a stop record".into())),
            };
        };
        match self.world.previous_run(&def, req.final_minutes) {
            Ok(r) => Ok(RunOutcome::Report(Box::new(r))),
            Err(why) => Ok(RunOutcome::Nothing(why)),
        }
    }
}

/// From this width the ending and the headline facts stand side by side.
const TWO_COLUMNS_FROM: f32 = 1300.0;

/// The words for how a recording's own end record reads.
fn recording_end_text(e: RecordingEnd) -> &'static str {
    match e {
        RecordingEnd::CleanStop => "with a stop record: the recorder was stopped on purpose",
        RecordingEnd::Signal => "with an end record: the recorder received a stop signal",
        RecordingEnd::Shutdown => "with an end record: the system was shutting down",
        RecordingEnd::OtherReason => "with an end record whose reason this version does not know",
        RecordingEnd::NoEndRecord => "without any end record",
    }
}

/// The headline of the ending classification; how sure it is stands in the chip beside it. "Crash" appears only for
/// positive evidence of one.
pub(crate) fn ending_title(c: &EndingClass) -> &'static str {
    match c {
        EndingClass::EvidenceOfCrash { .. } => "Evidence of a crash",
        EndingClass::CleanShutdownSeen => "Clean shutdown seen",
        EndingClass::PowerLossOrHardResetSuspected => "Power loss or hard reset",
        EndingClass::RecorderStoppedOnly => "Only the recorder stopped",
        EndingClass::Unknown => "Cause of the stop unknown",
    }
}

/// The headline of a whole assessment: the class, qualified by how sure the analysis is. Kernel reports that a
/// system often survives (a lockup, a stall, a plain oops) are *not* shown as a crash: they are reports.
pub(crate) fn ending_headline(a: &hypsicare_analyze::previous_run::EndingAssessment) -> &'static str {
    match (&a.class, a.confidence) {
        (EndingClass::EvidenceOfCrash { .. }, Confidence::Verified) => "Evidence of a crash",
        (EndingClass::EvidenceOfCrash { .. }, _) => "Possible crash, not established",
        (c, _) => ending_title(c),
    }
}

/// The words for a journal that could not be read, reason by reason.
pub(crate) fn logs_unavailable_text(r: LogsUnavailable) -> &'static str {
    match r {
        LogsUnavailable::NotQueried => "The system journal was not asked for this view.",
        LogsUnavailable::JournalAbsent => {
            "This computer has no system journal that could be read (journalctl is not available)."
        }
        LogsUnavailable::PermissionDenied => {
            "The journal of the previous boot may not be read by this user, so its last lines are not shown."
        }
        LogsUnavailable::BootNotRetained => "The journal no longer holds that boot (it was rotated or removed).",
        LogsUnavailable::Error => "Reading the journal failed, so the last lines of that boot are not shown.",
    }
}

fn next_boot_text(n: &NextBoot, last_sample_ms: Option<i64>) -> String {
    let via = match n.source {
        NextBootSource::SameSession => "a later start record in the same recording",
        NextBootSource::LaterSession => "the first record of a later recording",
        NextBootSource::JournalBootList => "the system journal's boot list",
    };
    let after = last_sample_ms
        .map(|s| n.first_seen_ms - s)
        .filter(|d| *d >= 0)
        .map(|d| format!(", {} after the last saved sample", span_text(d)))
        .unwrap_or_default();
    format!("{} UTC (from {via}{after})", format_utc_datetime(n.first_seen_ms))
}

/// A point of a list: the bullet, and the text beside it on every line.
fn bullet(ui: &mut Ui, text: impl Into<egui::WidgetText>) {
    ui.horizontal_top(|ui| {
        ui.label("•");
        prose(ui, text);
    });
}

/// A reason of the analysis as a sentence of the page.
fn sentence(why: &str) -> String {
    let why = sanitize_inline(why, 300);
    let mut chars = why.chars();
    let first: String = chars.next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
    let end = if why.ends_with(['.', '…']) { "" } else { "." };
    format!("{first}{}{end}", chars.as_str())
}

/// `37 bytes`, `11.0 KiB`.
fn bytes_text(n: u64) -> String {
    if n < 1024 { count(n, "byte", "bytes") } else { format_bytes(n as f64) }
}

/// What the lanes of the final minutes answer to.
const LANES_HINT: &str = "Click a mark for its details. Ctrl+scroll zooms; scroll sideways or drag with the right button to pan; double click shows the whole window again.";
/// From this width a picked item stands on one row above the lanes.
const PICKED_ON_ONE_ROW: f32 = 760.0;

/// The Previous run view.
pub struct PreviousRunView {
    data: Option<Arc<dyn PreviousRunData>>,
    journal: Option<Arc<dyn JournalSource>>,
    sessions: Async<Vec<SessionSummary>>,
    sessions_asked: bool,
    report: Async<RunOutcome>,
    asked: Option<(Option<SessionId>, u32)>,
    chosen: Option<SessionId>,
    final_minutes: u32,
    lanes: LaneState,
}

impl Default for PreviousRunView {
    fn default() -> Self {
        Self {
            data: None,
            journal: None,
            sessions: Async::default(),
            sessions_asked: false,
            report: Async::default(),
            asked: None,
            chosen: None,
            final_minutes: 10,
            lanes: LaneState::default(),
        }
    }
}

impl PreviousRunView {
    /// A view that reads the previous boot's log from `journal` instead of the system journal. Used by
    /// tests and by hosts that already hold the log; the real application uses [`Default`].
    #[must_use]
    pub fn with_journal(journal: Arc<dyn JournalSource>) -> Self {
        Self { journal: Some(journal), ..Self::default() }
    }

    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn PreviousRunData> {
        if self.data.is_none() {
            self.data = Some(if ctx.state.synthetic {
                Arc::new(DemoPreviousRun::new(ctx.now_ms()))
            } else {
                Arc::new(StorePreviousRun::new(ctx.state.paths.clone(), self.journal.clone()))
            });
        }
        self.data.as_ref().map(Arc::clone).unwrap_or_else(|| Arc::new(DemoPreviousRun::new(0)))
    }

    fn take_focus(&mut self, ctx: &mut ViewCtx<'_>) {
        if matches!(ctx.state.focus, Some(EvidenceTarget::Session(_)))
            && let Some(EvidenceTarget::Session(id)) = ctx.state.focus.take()
        {
            self.chosen = Some(id);
        }
    }

    fn desired_session(&self, ctx: &ViewCtx<'_>) -> Option<SessionId> {
        self.chosen.clone().or_else(|| ctx.state.previous_run.notice.as_ref().map(|n| n.session.clone()))
    }

    fn load(&mut self, ctx: &mut ViewCtx<'_>) {
        self.sessions.poll();
        self.report.poll();
        if !self.sessions_asked {
            let data = self.provider(ctx);
            self.sessions.start(&ctx.services.jobs, "previous-run-sessions", move |c| data.sessions(c));
            self.sessions_asked = true;
        }
        let want = (self.desired_session(ctx), self.final_minutes);
        if self.asked.as_ref() != Some(&want) {
            let data = self.provider(ctx);
            let req =
                PreviousRunRequest { session: want.0.clone(), final_minutes: want.1, ..PreviousRunRequest::default() };
            // never show one report under another recording's name or another window, also not when the new one fails
            self.report.take_value();
            self.report.start(&ctx.services.jobs, "previous-run", move |c| data.report(&req, c));
            self.asked = Some(want);
            self.lanes = LaneState::default();
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, current: Option<&SessionId>) {
        let candidates: Vec<SessionSummary> = self
            .sessions
            .value()
            .map(|l| l.iter().filter(|s| s.state != Some(SessionState::Active)).cloned().collect())
            .unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let shown = candidates.iter().find(|s| Some(&s.id) == current).map_or_else(
                || match &ctx.state.previous_run.notice {
                    Some(_) if self.chosen.is_none() => "The one named in the notice".to_string(),
                    _ => "Newest one without a stop record".to_string(),
                },
                session_label,
            );
            labelled_combo(ui, "Recording", 320.0, shown, |ui| {
                if crate::widgets::selectable_label(ui, self.chosen.is_none(), "Newest one without a stop record")
                    .clicked()
                {
                    self.chosen = None;
                    ctx.state.previous_run.notice = None;
                }
                for s in &candidates {
                    if crate::widgets::selectable_label(ui, Some(&s.id) == self.chosen.as_ref(), session_label(s))
                        .clicked()
                    {
                        self.chosen = Some(s.id.clone());
                    }
                }
            });
            labelled_combo(ui, "Final minutes", 90.0, format!("{} min", self.final_minutes), |ui| {
                for m in FINAL_CHOICES {
                    crate::widgets::selectable_value(ui, &mut self.final_minutes, m, format!("{m} min"));
                }
            });
        });
        if self.chosen.is_none() && current.is_some() {
            caption(
                ui,
                if ctx.state.previous_run.notice.is_some() {
                    "This is the recording named in the notice about an unclean end."
                } else {
                    "This is the newest recording without a stop record."
                },
            );
        }
    }

    fn headline(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, r: &PreviousRunReport) {
        let t = ctx.tokens();
        section_heading(ui, "Headline facts");
        card(ui, &t, |ui| {
            let stacked = WidthClass::of_ui(ui).is_compact();
            let mut row = |k: &str, v: String| {
                let key = RichText::new(k).color(t.text_dim);
                if stacked {
                    // the name close to its value, so that the pairs stand apart
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(key);
                        prose(ui, v);
                    });
                } else {
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(140.0, 0.0),
                            egui::Layout::left_to_right(egui::Align::Min),
                            |ui| {
                                ui.set_min_width(140.0);
                                ui.label(key);
                            },
                        );
                        prose(ui, v);
                    });
                }
            };
            row("Boot started", format!("{} UTC", format_utc_datetime(r.boot_range.start_ms)));
            row(
                "Last saved sample",
                r.last_sample.map_or_else(
                    || "none: the recording holds no metric sample".to_string(),
                    |s| {
                        format!(
                            "{} UTC, {} into the boot",
                            format_utc_datetime(s.wall_ms),
                            span_text(s.wall_ms - r.boot_range.start_ms)
                        )
                    },
                ),
            );
            row(
                "Last record written",
                r.last_record
                    .map_or_else(|| "unknown".to_string(), |s| format!("{} UTC", format_utc_datetime(s.wall_ms))),
            );
            row(
                "Boot",
                r.boot_id.as_ref().map_or_else(
                    || "unknown".to_string(),
                    |b| b.as_str().chars().rev().take(8).collect::<String>().chars().rev().collect(),
                ),
            );
            row("The recording ended", recording_end_text(r.recording_end).to_string());
            row(
                "Next start seen",
                r.next_boot.as_ref().map_or_else(
                    || "not seen: no later start of the computer is known".to_string(),
                    |n| next_boot_text(n, r.last_sample.map(|s| s.wall_ms)),
                ),
            );
        });
    }

    fn ending(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &PreviousRunReport) {
        let t = ctx.tokens();
        section_heading(ui, "How the recording ended");
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                let (color, outline) = match &r.ending.class {
                    EndingClass::EvidenceOfCrash { .. } if r.ending.confidence == Confidence::Verified => {
                        (t.crit, false)
                    }
                    EndingClass::EvidenceOfCrash { .. } => (t.warn, false),
                    EndingClass::PowerLossOrHardResetSuspected => (t.warn, false),
                    EndingClass::CleanShutdownSeen | EndingClass::RecorderStoppedOnly => (t.ok, false),
                    EndingClass::Unknown => (t.text_dim, true),
                };
                chip(ui, ending_headline(&r.ending), color, outline);
                // "cause unknown" says already how sure it is
                if r.ending.class != EndingClass::Unknown {
                    confidence_chip(ui, r.ending.confidence);
                }
            });
            ui.add_space(theme::SPACE / 2.0);
            prose(ui, sanitize_inline(&r.ending.summary, 500));
            if let EndingClass::EvidenceOfCrash { kinds } = &r.ending.class {
                for k in kinds {
                    caption(ui, format!("Seen: {}", CrashEvidenceKind::describe(*k)));
                }
            }
            if !r.ending.reasons.is_empty() {
                ui.add_space(theme::SPACE / 2.0);
                caption(ui, "Why this is the reading:");
                for reason in &r.ending.reasons {
                    bullet(ui, sanitize_inline(reason, 300));
                }
            }
            if !r.ending.evidence.is_empty() {
                ui.add_space(theme::SPACE / 2.0);
                caption(ui, "Evidence:");
                for e in &r.ending.evidence {
                    prose(ui, sanitize_inline(&e.description, 300));
                    if let Some(o) = &e.origin {
                        ctx.evidence_link(ui, "Open in Events", &EvidenceTarget::Event(o.clone()));
                    }
                }
            }
            if !r.ending.missing.is_empty() {
                ui.add_space(theme::SPACE / 2.0);
                caption(ui, "Not known:");
                for m in &r.ending.missing {
                    bullet(ui, sanitize_inline(m, 300));
                }
            }
            ui.add_space(theme::SPACE / 2.0);
            prose(ui, RichText::new(CAVEAT).color(t.text_dim));
        });
    }

    fn final_minutes_lanes(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &PreviousRunReport) {
        section_heading(ui, "Final minutes");
        // what a click picks shows above the lanes, in sight of them
        let rows = if ui.available_width() >= PICKED_ON_ONE_ROW { 1 } else { 2 };
        let mut strip = strip_ui(ui, ctx, rows, LANES_HINT);
        if self.lanes.picked.is_some() {
            picked_item(&mut strip, ctx, &mut self.lanes, rows);
        } else {
            strip_hint(&mut strip, LANES_HINT);
        }
        let marker_ms = r.last_sample.map(|s| s.wall_ms);
        let label = "last saved sample";
        let opts = LaneOptions {
            id: "previous-run",
            prefs: ctx.prefs(),
            bounds: (r.final_window.start_ms as f64, r.final_window.end_ms.max(r.final_window.start_ms + 2000) as f64),
            graph_height: 84.0,
            selection: None,
            interactive: true,
            marker: marker_ms.map(|m| (m, label)),
            events_empty: "no warnings or errors here",
        };
        self.lanes.show(ui, &r.timeline, &opts);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Open the whole recording in the Timeline").clicked() {
                ctx.state.selected_session = Some(r.session.clone());
                ctx.state.time_selection = Some(r.final_window);
                ctx.navigate(ViewId::Timeline);
            }
            if ui.button("Create incident report").clicked() {
                ctx.state.selected_session = Some(r.session.clone());
                ctx.state.time_selection = Some(r.final_window);
                ctx.navigate(ViewId::Incident);
            }
        });
        for m in &r.timeline.missing {
            caption(ui, format!("Missing: {}", sanitize_inline(m, 240)));
        }
    }

    fn unfinished(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, tests: &[TestEntry]) {
        let t = ctx.tokens();
        section_heading(ui, "Unfinished tests");
        card(ui, &t, |ui| {
            if tests.is_empty() {
                ui.label("No test was running when the recording ended.");
                return;
            }
            // a chip has one line, which a very narrow window cannot hold with the reason
            let whole = format!("Interrupted — {UNFINISHED_TEST_REASON}");
            let fits = text_width(ui, &whole, &egui::TextStyle::Small) + 18.0 <= ui.available_width();
            for e in tests {
                ui.horizontal_wrapped(|ui| {
                    // rows of one test are closer than the tests; each is as high as a control already
                    ui.spacing_mut().item_spacing.y = 0.0;
                    chip(ui, if fits { &whole } else { "Interrupted" }, t.warn, false);
                    ui.label(RichText::new(sanitize_inline(e.name.as_deref().unwrap_or("Unnamed test"), 120)).strong());
                    for (what, at) in [("started", e.started), ("last seen", e.last_seen)] {
                        let Some(at) = at else { continue };
                        let text = RichText::new(format!("{what} {} UTC", format_utc_clock(at.wall_ms)));
                        // goes to the next row as a whole, never broken after "started"
                        ui.add(egui::Label::new(text.size(theme::SIZE_CAPTION).color(t.text_faint)).extend());
                    }
                });
                if !fits {
                    caption(ui, sentence(UNFINISHED_TEST_REASON));
                }
                if e.error_count > 0 {
                    let problems = count(e.error_count, "problem was", "problems were");
                    caption(ui, format!("{problems} recorded before it stopped."));
                }
            }
            ctx.evidence_link(ui, "Open in Results", &EvidenceTarget::View(ViewId::Results));
        });
    }

    fn logs(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &PreviousRunReport) {
        let t = ctx.tokens();
        section_heading(ui, "Previous-boot logs");
        card(ui, &t, |ui| match &r.previous_boot_logs {
            PreviousBootLogs::Available { events, truncated, malformed, notes, dropped_other_boot, .. } => {
                caption(
                    ui,
                    format!(
                        "{} of the system log of that boot, aligned to the last saved sample (0 s). Earlier lines are negative.",
                        count(events.len() as u64, "line", "lines")
                    ),
                );
                if events.is_empty() {
                    ui.label("The log holds no lines in this window.");
                }
                let offset = |a: &AlignedEvent| format!("{:+} s", a.offset_ms / 1000);
                let shown = events.iter().take(MAX_LOG_LINES);
                // one column for the times, as wide as the longest of them
                let widths = shown.clone().map(|a| text_width(ui, &offset(a), &egui::TextStyle::Monospace));
                let column = widths.fold(0.0, f32::max).ceil();
                for a in shown {
                    log_line(ui, ctx, column, &offset(a), a);
                }
                if events.len() > MAX_LOG_LINES {
                    caption(ui, format!("{} more lines are in the Events view.", events.len() - MAX_LOG_LINES));
                }
                if *truncated {
                    caption(ui, "More lines existed than were read.");
                }
                if *malformed > 0 {
                    caption(ui, format!("{malformed} log entries could not be read and were skipped."));
                }
                if *dropped_other_boot > 0 {
                    caption(ui, format!("{dropped_other_boot} lines of other boots were left out."));
                }
                for n in notes {
                    caption(ui, sanitize_inline(n, 240));
                }
            }
            PreviousBootLogs::Unavailable { reason, detail } => {
                ui.label(RichText::new("Not available").strong());
                ui.label(logs_unavailable_text(*reason));
                if !detail.is_empty() {
                    caption(ui, format!("Detail: {}", sanitize_inline(detail, 240)));
                }
            }
        });
    }

    /// The lanes' name of a metric: the one the graphs above have, else its id.
    fn metric_name(r: &PreviousRunReport, id: &MetricId) -> String {
        let lane = r.timeline.lanes.metrics.iter().find(|l| &l.metric == id);
        lane.map_or_else(|| sanitize_inline(id.as_str(), 60), lane_label)
    }

    fn missing_samples(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, r: &PreviousRunReport) {
        let t = ctx.tokens();
        let m = &r.missing_samples;
        section_heading(ui, "Missing samples");
        card(ui, &t, |ui| {
            if let Some(ms) = m.expected_interval_ms {
                prose(ui, format!("The recorder samples every {}.", span_text(i64::try_from(ms).unwrap_or(i64::MAX))));
            }
            match m.silent_tail_ms {
                Some(d) if d > 0 => {
                    prose(
                        ui,
                        format!(
                            "Other records continued for {} after the last sample; no sample was saved in that time.",
                            span_text(d.max(1000))
                        ),
                    );
                }
                _ => {
                    prose(ui, "The last record is the last sample.");
                }
            }
            if m.gaps.is_empty() {
                prose(ui, "The recorder wrote no gap in the final window.");
            }
            for g in &m.gaps {
                prose(
                    ui,
                    format!(
                        "Gap {} to {} UTC ({}): {}",
                        format_utc_clock(g.from_ms),
                        format_utc_clock(g.to_ms),
                        span_text(g.duration_ms),
                        sanitize_inline(&g.reason, 160)
                    ),
                );
            }
            for u in &m.unavailable_metrics {
                let reasons: Vec<String> = u
                    .reasons
                    .iter()
                    .map(|(why, n)| format!("{} in {}", why.label(), count(*n, "sample", "samples")))
                    .collect();
                let never = if u.never_had_a_value { " (never had a value)" } else { "" };
                prose(ui, format!("{}: {}{never}", Self::metric_name(r, &u.metric), reasons.join(", ")))
                    .on_hover_text(sanitize_inline(u.metric.as_str(), 120));
            }
            if m.torn_tail_bytes > 0 {
                prose(
                    ui,
                    format!(
                        "The last write of the recording is incomplete ({} at the end of the newest segment are not a valid record). A killed recorder, a full disk or a machine that stopped each leave this; it does not say which.",
                        bytes_text(m.torn_tail_bytes)
                    ),
                );
            }
            if m.unsynced_tail_bytes > 0 {
                prose(
                    ui,
                    format!(
                        "{} were written after the last save to disk; they may not have reached it.",
                        bytes_text(m.unsynced_tail_bytes)
                    ),
                );
            }
            if m.skipped_frames > 0 {
                let skipped = crate::widgets::count(m.skipped_frames, "damaged record was", "damaged records were");
                caption(ui, format!("{skipped} skipped while reading."));
            }
            // what the card about the ending has listed is not said again
            for x in r.missing.iter().filter(|x| !r.ending.missing.contains(x)) {
                caption(ui, format!("Not known: {}", sanitize_inline(x, 240)));
            }
        });
    }

    fn report_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &PreviousRunReport) {
        let two_columns = ui.available_width() >= TWO_COLUMNS_FROM;
        if two_columns {
            ui.columns(2, |c| {
                // a column is a justified layout, which would stretch words apart
                let plain = egui::Layout::top_down(egui::Align::Min);
                c[0].with_layout(plain, |ui| self.ending(ui, ctx, r));
                // the two short cards are about as tall together as the long one
                c[1].with_layout(plain, |ui| {
                    self.headline(ui, ctx, r);
                    ui.add_space(theme::SPACE);
                    self.unfinished(ui, ctx, &r.unfinished_tests);
                });
            });
        } else {
            self.ending(ui, ctx, r);
            ui.add_space(theme::SPACE);
            self.headline(ui, ctx, r);
        }
        ui.add_space(theme::SPACE);
        self.final_minutes_lanes(ui, ctx, r);
        ui.add_space(theme::SPACE);
        if !two_columns {
            self.unfinished(ui, ctx, &r.unfinished_tests);
            ui.add_space(theme::SPACE);
        }
        self.logs(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.missing_samples(ui, ctx, r);
    }
}

/// A line of the previous boot's log: its time against the last sample in a `column` of that width, its severity, the
/// way to it, and the message, whose further lines begin under its first one.
fn log_line(ui: &mut Ui, ctx: &mut ViewCtx<'_>, column: f32, offset: &str, a: &AlignedEvent) {
    let dim = ctx.tokens().text_dim;
    ui.horizontal_top(|ui| {
        let cell = |w: f32| egui::vec2(w, theme::BUTTON_HEIGHT);
        ui.allocate_ui_with_layout(cell(column), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.set_min_size(cell(column));
            ui.label(RichText::new(offset).monospace().color(dim));
        });
        ui.allocate_ui_with_layout(cell(10.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            severity_dot(ui, a.event.severity);
        });
        // before the message, so that a long one cannot squeeze the link
        ctx.evidence_link(ui, "Open", &EvidenceTarget::Event(a.event.origin.clone()));
        ui.vertical(|ui| {
            // the first line stands on the line of the controls before it
            ui.add_space((theme::BUTTON_HEIGHT - ui.text_style_height(&egui::TextStyle::Body)) / 2.0);
            ui.add(egui::Label::new(sanitize_inline(&a.event.message, 240)).wrap());
        });
    });
}

impl View for PreviousRunView {
    fn id(&self) -> ViewId {
        ViewId::PreviousRun
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.take_focus(ctx);
        self.sessions_asked = false;
        self.asked = None;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.report.cancel();
        self.sessions.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.take_focus(ctx);
        self.load(ctx);
        let outcome = self.report.value().cloned();
        let error = self.report.error().cloned();
        egui::ScrollArea::vertical()
            .id_salt("previous-run-page")
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL | egui::scroll_area::ScrollSource::SCROLL_BAR)
            .show(ui, |ui| {
                ui.add_space(theme::SPACE);
                let t = ctx.tokens();
                let about = "What the last recording that did not end cleanly shows about how it ended.";
                page_header(ui, &t, "Previous run", about, |_| {});
                ui.add_space(theme::SPACE);
                let current = match &outcome {
                    Some(RunOutcome::Report(r)) => Some(r.session.clone()),
                    _ => self.chosen.clone(),
                };
                self.toolbar(ui, ctx, current.as_ref());
                ui.add_space(theme::SPACE);
                match (outcome, error) {
                    (Some(RunOutcome::Report(r)), _) => self.report_ui(ui, ctx, &r),
                    (Some(RunOutcome::Nothing(why)), _) => {
                        let t = ctx.tokens();
                        let asked = self.desired_session(ctx).is_some();
                        let others = self
                            .sessions
                            .value()
                            .is_some_and(|l| l.iter().any(|s| s.state != Some(SessionState::Active)));
                        card(ui, &t, |ui| {
                            ui.label(RichText::new("No earlier recording to show").strong());
                            ui.label(if asked {
                                sentence(&why)
                            } else {
                                "There is no stored recording that ended without a stop record.".to_string()
                            });
                            caption(
                                ui,
                                if others {
                                    "Choose a recording above to see how it ended, or open the Timeline for the current one."
                                } else {
                                    "Recordings are written while Hypsicare is running with recording on. One that ends without a clean stop is shown here at the next start."
                                },
                            );
                            if ui.button("Open the Timeline").clicked() {
                                ctx.navigate(ViewId::Timeline);
                            }
                        });
                    }
                    (None, Some(m)) => {
                        state_label(ui, &describe_missing(&m, &StateHints::thing("the previous run")));
                        caption(ui, "The recording could not be analysed.");
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Try again").clicked() {
                                self.asked = None;
                            }
                            // the notice may name a recording that is gone: the other one is a click away
                            if self.chosen.is_none()
                                && ctx.state.previous_run.notice.is_some()
                                && ui.button("Show the newest one without a stop record").clicked()
                            {
                                ctx.state.previous_run.notice = None;
                            }
                        });
                    }
                    (None, None) => {
                        crate::widgets::loading(ui, "Reading the recording…");
                    }
                }
                ui.add_space(theme::SPACE);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    fn journal(runner: &Arc<ScriptedCommandRunner>) -> SystemJournal {
        SystemJournal::new(Arc::clone(runner) as Arc<dyn CommandRunner>)
    }

    const ARGS: [&str; 3] = ["--list-boots", "--output=json", "--no-pager"];

    #[test]
    fn the_boot_list_is_parsed_and_hostile_entries_are_skipped() {
        let json = r#"[{"index":-1,"boot_id":"9f3c21a7b04d4e1c8a6f0d2b7c5e1a34","first_entry":1760000000000000,"last_entry":"1760003600000000"},
                       {"index":0,"boot_id":"not a boot id","first_entry":1,"last_entry":2},
                       {"boot_id":"c4e91b27d0a84f3e9b1c7d6a5e2f8031"},
                       42]"#;
        let boots = parse_boot_list(json.as_bytes()).unwrap();
        assert_eq!(boots.len(), 1);
        assert_eq!(boots[0].first_ms, 1_760_000_000_000);
        assert_eq!(boots[0].last_ms, 1_760_003_600_000);
        assert!(parse_boot_list(b"not json").is_err());
        assert!(parse_boot_list(b"{}").is_err());
        assert!(parse_boot_list(b"[]").unwrap().is_empty());
    }

    #[test]
    fn listing_boots_runs_only_journalctl_with_a_fixed_argv() {
        let runner = Arc::new(ScriptedCommandRunner::new());
        runner.ok(
            "journalctl",
            &ARGS,
            r#"[{"boot_id":"9f3c21a7b04d4e1c8a6f0d2b7c5e1a34","first_entry":1000000,"last_entry":2000000}]"#,
        );
        let boots = journal(&runner).boots(&CancelToken::new());
        assert_eq!(boots.value().map(Vec::len), Some(1), "{boots:?}");
        let expected: Vec<String> =
            ["journalctl", "--list-boots", "--output=json", "--no-pager"].map(String::from).to_vec();
        assert_eq!(runner.calls(), vec![expected]);
    }

    #[test]
    fn journal_failures_are_typed() {
        let cases = [
            (
                "Hint: You are currently not seeing messages from other users and the system.",
                Unavailable::PermissionDenied,
            ),
            ("No journal files were found.", Unavailable::NotPresent),
            ("something else went wrong", Unavailable::Error),
        ];
        for (stderr, kind) in cases {
            let runner = Arc::new(ScriptedCommandRunner::new());
            runner.exit("journalctl", &ARGS, 1, "", stderr);
            match journal(&runner).boots(&CancelToken::new()) {
                Reading::Unavailable(m) => assert_eq!(m.kind, kind, "{stderr}"),
                other => panic!("{other:?}"),
            }
        }
        let runner = Arc::new(ScriptedCommandRunner::new());
        runner.absent("journalctl");
        match journal(&runner).boots(&CancelToken::new()) {
            Reading::Unavailable(m) => assert_eq!(m.kind, Unavailable::ServiceAbsent),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_wording_never_calls_a_stop_a_crash() {
        for c in [
            EndingClass::CleanShutdownSeen,
            EndingClass::PowerLossOrHardResetSuspected,
            EndingClass::RecorderStoppedOnly,
            EndingClass::Unknown,
        ] {
            assert!(!ending_title(&c).to_lowercase().contains("crash"), "{c:?}");
        }
        assert_eq!(ending_title(&EndingClass::EvidenceOfCrash { kinds: Vec::new() }), "Evidence of a crash");
        assert!(CAVEAT.starts_with(hypsicare_analyze::previous_run::CAVEAT_RECORDING_INTERRUPTION));
        assert!(CAVEAT.ends_with(hypsicare_analyze::previous_run::CAVEAT_POWER_LOSS));
    }

    #[test]
    fn a_survivable_kernel_report_is_not_headlined_as_a_crash() {
        use hypsicare_analyze::previous_run::EndingAssessment;
        let a = |confidence| EndingAssessment {
            class: EndingClass::EvidenceOfCrash { kinds: vec![CrashEvidenceKind::Lockup] },
            confidence,
            summary: String::new(),
            reasons: Vec::new(),
            evidence: Vec::new(),
            missing: Vec::new(),
        };
        assert_eq!(ending_headline(&a(Confidence::Verified)), "Evidence of a crash");
        for c in [Confidence::Suspected, Confidence::Uncertain, Confidence::Unknown] {
            assert_eq!(ending_headline(&a(c)), "Possible crash, not established", "{c:?}");
        }
        // The unclean-recovery-only class is not a kernel report either: the wording holds for both.
        let mut unclean = a(Confidence::Suspected);
        unclean.class = EndingClass::EvidenceOfCrash { kinds: vec![CrashEvidenceKind::UncleanFilesystemRecovery] };
        assert_eq!(ending_headline(&unclean), "Possible crash, not established");
    }

    #[test]
    fn every_unavailable_reason_has_its_own_words() {
        let all = [
            LogsUnavailable::NotQueried,
            LogsUnavailable::JournalAbsent,
            LogsUnavailable::PermissionDenied,
            LogsUnavailable::BootNotRetained,
            LogsUnavailable::Error,
        ];
        let words: std::collections::BTreeSet<_> = all.iter().map(|r| logs_unavailable_text(*r)).collect();
        assert_eq!(words.len(), all.len());
    }

    #[test]
    fn the_demo_finds_the_noticed_recording_when_the_clock_moved_between_the_two_readings() {
        let now = 1_797_735_600_000;
        let data = DemoPreviousRun::new(now);
        // the notice was made a second later than the provider
        let id = SessionId::new(now + 1000 - 3 * 3_600_000, 0xD3_70);
        let req = PreviousRunRequest { session: Some(id), final_minutes: 10, ..PreviousRunRequest::default() };
        let out = data.report(&req, &CancelToken::new());
        assert!(matches!(out, Ok(RunOutcome::Report(_))), "{out:?}");
    }

    #[test]
    fn an_old_report_is_not_left_standing_when_the_next_reading_fails() {
        use crate::views::services::ui::testkit::{NOW_MS, harness, texts, wait};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct OnlyOnce(DemoPreviousRun, AtomicUsize);
        impl PreviousRunData for OnlyOnce {
            fn sessions(&self, c: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
                self.0.sessions(c)
            }
            fn report(&self, r: &PreviousRunRequest, c: &CancelToken) -> Result<RunOutcome, Missing> {
                if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
                    return self.0.report(r, c);
                }
                Err(Missing::error("gone"))
            }
        }
        let data = Arc::new(OnlyOnce(DemoPreviousRun::new(NOW_MS), AtomicUsize::new(0)));
        let view = PreviousRunView { data: Some(data), ..PreviousRunView::default() };
        let mut h = harness(view, (1280.0, 2400.0));
        wait(&mut h, "the first report", |v, _| v.report.value().is_some());
        assert!(texts(&h).iter().any(|t| t == "Headline facts"));
        // the same recording, a longer window, and this time it cannot be read
        h.state_mut().0.final_minutes = 30;
        wait(&mut h, "the failure", |v, _| v.report.error().is_some());
        let shown = texts(&h);
        assert!(shown.iter().any(|t| t == "Try again"), "{shown:?}");
        assert!(!shown.iter().any(|t| t == "Headline facts"), "{shown:?}");
    }
}
