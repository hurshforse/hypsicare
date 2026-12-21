//! The Incident view: what the recording can say about one failure, as the four questions of
//! `docs/ARCHITECTURE.md` (UI_DESIGN section 5, "Incident").
//!
//! 1. *What changed before the failure?*  2. *Which measurements and events support it?*
//! 3. *What is missing or inconclusive?*  4. *Which targeted test narrows it down?*
//!
//! Every statement carries evidence chips that open the source (an event in Events, a metric window in the
//! Timeline), a confidence summary comes first, and the suggested tests are buttons that preconfigure the
//! Stability view through [`crate::state::AppState::suggest_test`]. Nothing here starts a test or changes the system.
//!
//! Data comes from `hypsicare-analyze` through [`IncidentData`]; demo mode and the tests use
//! [`super::timeline::demo`].

use super::scope::CopyMarkdown;
use super::timeline::demo::World;
use super::timeline::{card, labelled_combo, missing_of, newest_first, session_label};
use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::state::{ExportEntry, StabilityHandoff};
use crate::theme;
use crate::units::{format_utc_clock, format_utc_datetime, format_value};
use crate::widgets::{
    StateHints, caption, chip, confidence_chip, describe_missing, page_title, sanitize_inline, section_heading,
    severity_dot, state_label,
};
use egui::{RichText, Ui};
use hypsicare_analyze::incident::{
    AssessmentState, IncidentReport, IncidentRequest, MetricShift, ShiftBasis, SuggestedTest, build_incident,
};
use hypsicare_analyze::inventory::ChangeKind;
use hypsicare_analyze::query::SessionSummary;
use hypsicare_analyze::{AnalyzeError, Query, Scope};
use hypsicare_core::{CancelToken, Finding, Missing, Novelty, Paths, SessionId};
use hypsicare_store::{SessionState, Store};
use std::sync::Arc;

/// Where the Incident view gets its data. Every call runs on a job thread.
pub(crate) trait IncidentData: Send + Sync {
    /// The stored sessions, newest first.
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing>;
    /// The analysis of one incident.
    fn report(&self, req: &IncidentRequest, cancel: &CancelToken) -> Result<IncidentReport, Missing>;
}

/// The real provider: the stored recordings.
pub(crate) struct StoreIncident {
    paths: Paths,
}

impl StoreIncident {
    /// A provider over the recordings under `paths`.
    pub(crate) fn new(paths: Paths) -> Self {
        Self { paths }
    }

    fn query(&self, cancel: &CancelToken) -> Query {
        Query::new(&Store::with_saved_results(&self.paths), Scope::All).with_cancel(cancel.clone())
    }
}

impl IncidentData for StoreIncident {
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        self.query(cancel).list_sessions().map(newest_first).map_err(|e| missing_of(&e))
    }

    fn report(&self, req: &IncidentRequest, cancel: &CancelToken) -> Result<IncidentReport, Missing> {
        let q = self.query(cancel);
        match build_incident(&q, req) {
            // The chosen time lies outside the newest boot of the session: analyse the end of it instead.
            // The report states the window it analysed, and the view shows it.
            Err(AnalyzeError::InvalidRequest(_)) if req.incident_ms.is_some() => {
                let mut again = req.clone();
                again.incident_ms = None;
                build_incident(&q, &again).map_err(|e| missing_of(&e))
            }
            other => other.map_err(|e| missing_of(&e)),
        }
    }
}

/// The deterministic demo provider.
pub(crate) struct DemoIncident {
    world: World,
}

impl DemoIncident {
    /// A demo world at `now_ms`.
    pub(crate) fn new(now_ms: i64) -> Self {
        Self { world: World::new(now_ms) }
    }
}

impl IncidentData for DemoIncident {
    fn sessions(&self, _: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        Ok(self.world.summaries())
    }

    fn report(&self, req: &IncidentRequest, _: &CancelToken) -> Result<IncidentReport, Missing> {
        let def =
            self.world.def(&req.session).ok_or_else(|| Missing::not_present(format!("session {}", req.session)))?;
        self.world
            .incident(&def, req.incident_ms)
            .map_err(|e| Missing::with_detail(hypsicare_core::Unavailable::Error, e))
    }
}

/// The words of the overall assessment.
pub(crate) fn assessment_title(s: AssessmentState) -> &'static str {
    match s {
        AssessmentState::Inconclusive => "Inconclusive",
        AssessmentState::WeakSignalsOnly => "Weak signals only",
        AssessmentState::SuspectedCause => "Suspected cause",
        AssessmentState::VerifiedFaultReport => "Fault report found",
    }
}

/// The words of a finding's novelty.
pub(crate) fn novelty_text(n: Novelty) -> &'static str {
    match n {
        Novelty::Routine => "Routine background",
        Novelty::New => "New",
        Novelty::Repeated => "Repeated",
        Novelty::NearIncident => "New near the incident",
        Novelty::Unknown => "Novelty unknown",
    }
}

/// The Incident view.
#[derive(Default)]
pub struct IncidentView {
    data: Option<Arc<dyn IncidentData>>,
    sessions: Async<Vec<SessionSummary>>,
    sessions_asked: bool,
    report: Async<IncidentReport>,
    asked: Option<IncidentRequest>,
    chosen: Option<SessionId>,
    copy: CopyMarkdown,
}

impl IncidentView {
    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn IncidentData> {
        Arc::clone(self.data.get_or_insert_with(|| {
            if ctx.state.synthetic {
                Arc::new(DemoIncident::new(ctx.now_ms()))
            } else {
                Arc::new(StoreIncident::new(ctx.state.paths.clone()))
            }
        }))
    }

    /// What to analyse: the range selected in the Timeline, else the chosen recording, else the newest one
    /// that ended without a stop record (its last saved data, whichever of metrics and events ends later), else the
    /// newest one.
    fn target(&self, ctx: &ViewCtx<'_>, list: &[SessionSummary]) -> Option<IncidentRequest> {
        let known = |id: &SessionId| list.iter().find(|s| &s.id == id);
        let with_selection = ctx
            .state
            .time_selection
            .zip(ctx.state.selected_session.clone())
            .filter(|(_, s)| known(s).is_some() && self.chosen.as_ref().is_none_or(|c| c == s));
        if let Some((sel, session)) = with_selection {
            let span = known(&session).and_then(|s| s.span);
            let end = sel.end_ms.saturating_sub(1).max(sel.start_ms);
            let end = span.map_or(end, |sp| end.clamp(sp.start_ms, (sp.end_ms - 1).max(sp.start_ms)));
            let minutes = ((sel.len_ms() + 59_999) / 60_000).clamp(1, 240);
            let mut req = IncidentRequest::new(session);
            req.incident_ms = Some(end);
            req.before_minutes = u32::try_from(minutes).unwrap_or(10);
            req.after_minutes = 1;
            return Some(req);
        }
        let session = self
            .chosen
            .as_ref()
            .and_then(known)
            .or_else(|| list.iter().find(|s| s.state == Some(SessionState::Unterminated)))
            .or_else(|| list.first())?;
        Some(IncidentRequest::new(session.id.clone()))
    }

    fn load(&mut self, ctx: &mut ViewCtx<'_>) {
        self.sessions.poll();
        self.report.poll();
        if !self.sessions_asked {
            let data = self.provider(ctx);
            self.sessions.start(&ctx.services.jobs, "incident-sessions", move |c| data.sessions(c));
            self.sessions_asked = true;
        }
        let Some(list) = self.sessions.value().cloned() else { return };
        let Some(req) = self.target(ctx, &list) else { return };
        if self.asked.as_ref() != Some(&req) {
            let data = self.provider(ctx);
            let r = req.clone();
            self.report.start(&ctx.services.jobs, "incident-report", move |c| data.report(&r, c));
            self.asked = Some(req);
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, shown: Option<&SessionId>) {
        let list: Vec<SessionSummary> = self.sessions.value().cloned().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let text = list.iter().find(|s| Some(&s.id) == shown).map_or_else(|| "none".to_string(), session_label);
            labelled_combo(ui, "Recording", 320.0, text, |ui| {
                for s in &list {
                    if ui.selectable_label(Some(&s.id) == shown, session_label(s)).clicked() {
                        self.chosen = Some(s.id.clone());
                    }
                }
            });
            if ctx.state.time_selection.is_some()
                && ui
                    .button("Use the last saved data instead")
                    .on_hover_text("Forget the range selected in the Timeline")
                    .clicked()
            {
                ctx.state.time_selection = None;
            }
        });
    }

    fn summary(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, r: &IncidentReport) {
        let t = ctx.tokens();
        section_heading(ui, "Confidence summary");
        card(ui, &t, |ui| {
            let a = &r.assessment;
            ui.horizontal_wrapped(|ui| {
                let color = match a.state {
                    AssessmentState::VerifiedFaultReport => t.accent_2,
                    AssessmentState::SuspectedCause => t.warn,
                    AssessmentState::WeakSignalsOnly | AssessmentState::Inconclusive => t.text_dim,
                };
                chip(ui, assessment_title(a.state), color, matches!(a.state, AssessmentState::Inconclusive));
                caption(ui, format!("{} verified · {} suspected · {} uncertain", a.verified, a.suspected, a.uncertain));
            });
            ui.add_space(theme::SPACE / 2.0);
            ui.label(sanitize_inline(&a.headline, 500));
            let w = &r.windows;
            caption(
                ui,
                format!(
                    "Analysed window {} to {} UTC{}; baseline {} to {} UTC.",
                    format_utc_clock(w.incident.start_ms),
                    format_utc_clock(w.incident.end_ms),
                    w.incident_point_ms.map_or(String::new(), |p| format!(" around {} UTC", format_utc_clock(p))),
                    format_utc_clock(w.baseline.start_ms),
                    format_utc_clock(w.baseline.end_ms),
                ),
            );
            if !r.hypotheses.is_empty() {
                ui.add_space(theme::SPACE / 2.0);
                caption(ui, "Possible explanations, with what speaks against each:");
                for h in &r.hypotheses {
                    ui.horizontal_wrapped(|ui| {
                        confidence_chip(ui, h.confidence);
                        ui.label(RichText::new(sanitize_inline(&h.title, 200)).strong());
                    });
                    for against in &h.against {
                        caption(ui, format!("Against: {}", sanitize_inline(against, 240)));
                    }
                }
            }
        });
    }

    fn what_changed(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        let t = ctx.tokens();
        section_heading(ui, "1. What changed before the failure?");
        card(ui, &t, |ui| {
            let c = &r.what_changed;
            let empty = c.inventory.as_ref().is_none_or(|i| i.changes.is_empty())
                && c.services.is_empty()
                && c.metric_shifts.is_empty()
                && c.annotations.is_empty();
            if empty {
                ui.label("Nothing that was recorded changed in this window.");
                if c.inventory.is_none() {
                    caption(ui, "No earlier inventory snapshot was available to compare with.");
                }
            }
            if let Some(inv) = &c.inventory {
                if !inv.changes.is_empty() {
                    ui.label(RichText::new("Hardware and software").strong());
                    caption(ui, sanitize_inline(&inv.compared, 200));
                }
                for ch in &inv.changes {
                    let what = match ch.kind {
                        ChangeKind::Added => format!("added {}", sanitize_inline(ch.new.as_deref().unwrap_or("?"), 80)),
                        ChangeKind::Removed => {
                            format!("removed {}", sanitize_inline(ch.old.as_deref().unwrap_or("?"), 80))
                        }
                        ChangeKind::Changed => format!(
                            "{} to {}",
                            sanitize_inline(ch.old.as_deref().unwrap_or("?"), 80),
                            sanitize_inline(ch.new.as_deref().unwrap_or("?"), 80)
                        ),
                    };
                    ui.label(format!("• {}: {what}", sanitize_inline(&ch.path, 80)));
                }
            }
            if !c.services.is_empty() {
                ui.label(RichText::new("Services").strong());
                for s in &c.services {
                    ui.label(format!(
                        "• {} UTC: {} went from {} to {}",
                        format_utc_clock(s.at.wall_ms),
                        sanitize_inline(&s.unit, 80),
                        sanitize_inline(&s.from, 40),
                        sanitize_inline(&s.to, 40)
                    ));
                }
            }
            if !c.metric_shifts.is_empty() {
                ui.label(RichText::new("Measurements").strong());
                let prefs = ctx.prefs();
                for s in &c.metric_shifts {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("• {}", shift_text(s, prefs)));
                        let target = EvidenceTarget::Metric { metric: s.metric.clone(), range: r.windows.incident };
                        ctx.evidence_link(ui, "Open graph", &target);
                    });
                    if let Some(n) = &s.note {
                        caption(ui, format!("Not used as evidence: {}", sanitize_inline(n, 200)));
                    }
                }
            }
            if !c.annotations.is_empty() {
                ui.label(RichText::new("Your notes").strong());
                for a in &c.annotations {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!(
                            "• {} UTC: {}",
                            format_utc_clock(a.event.ts.wall_ms),
                            sanitize_inline(&a.event.message, 200)
                        ));
                        ctx.evidence_link(ui, "Open", &EvidenceTarget::Event(a.event.origin.clone()));
                    });
                }
            }
        });
    }

    fn finding_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &Finding) {
        let t = ctx.tokens();
        let mut copy = false;
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                severity_dot(ui, f.severity);
                ui.label(RichText::new(sanitize_inline(&f.title, 200)).strong());
                confidence_chip(ui, f.confidence);
                chip(ui, novelty_text(f.novelty), t.text_dim, true);
                let b = ui.small_button("Copy as Markdown");
                b.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Button,
                        true,
                        format!("Copy finding {} as Markdown", sanitize_inline(&f.title, 60)),
                    )
                });
                copy = b.on_hover_text("Copies this finding with its evidence, identifiers replaced").clicked();
            });
            ui.label(sanitize_inline(&f.summary, 600));
            for e in &f.evidence {
                ui.horizontal_wrapped(|ui| {
                    caption(ui, format!("Evidence: {}", sanitize_inline(&e.description, 200)));
                    for (i, o) in e.events.iter().enumerate() {
                        ctx.evidence_link(ui, &format!("Event {}", i + 1), &EvidenceTarget::Event(o.clone()));
                    }
                    for (m, range) in &e.metrics {
                        let label = format!("{} graph", sanitize_inline(m.as_str(), 40));
                        ctx.evidence_link(ui, &label, &EvidenceTarget::Metric { metric: m.clone(), range: *range });
                    }
                    if let Some(run) = &e.test {
                        ctx.evidence_link(ui, "Test result", &EvidenceTarget::TestRun(run.clone()));
                    }
                });
            }
        });
        if copy && !self.copy.is_busy() {
            let finding = f.clone();
            self.copy.start(ctx, move |redactor, _| {
                Ok(hypsicare_report::snippet::finding_to_markdown(&finding, Some(redactor)))
            });
        }
    }

    fn supporting(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        section_heading(ui, "2. Which measurements and events support it?");
        if r.findings.is_empty() {
            let t = ctx.tokens();
            card(ui, &t, |ui| {
                ui.label("No event or measurement in this window stands out as evidence.");
            });
        }
        for f in &r.findings {
            self.finding_card(ui, ctx, f);
            ui.add_space(theme::SPACE / 2.0);
        }
    }

    fn missing(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, r: &IncidentReport) {
        let t = ctx.tokens();
        section_heading(ui, "3. What is missing or inconclusive?");
        card(ui, &t, |ui| {
            let mut any = false;
            for m in &r.missing {
                any = true;
                ui.label(format!("• {}", sanitize_inline(m, 300)));
            }
            for f in &r.findings {
                for m in &f.missing {
                    any = true;
                    ui.label(format!("• {}: {}", sanitize_inline(&f.title, 80), sanitize_inline(m, 300)));
                }
            }
            for x in &r.excluded {
                any = true;
                ui.label(format!("• Not used as evidence: {}", sanitize_inline(x, 200)));
            }
            if !any {
                ui.label("Nothing was reported as missing. That does not make the analysis complete.");
            }
        });
    }

    fn tests(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        let t = ctx.tokens();
        section_heading(ui, "4. Which test narrows it down?");
        if r.suggested_tests.is_empty() && r.offline_guidance.is_empty() {
            card(ui, &t, |ui| {
                ui.label("No targeted test is suggested for what was found.");
            });
        }
        for s in &r.suggested_tests {
            card(ui, &t, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(sanitize_inline(&s.spec.name, 120)).strong());
                    if s.needs_user_approval {
                        caption(ui, "Starts only after you press Start in Stability.");
                    }
                });
                ui.label(sanitize_inline(&s.rationale, 500));
                let titles = finding_titles(r, s);
                if !titles.is_empty() {
                    caption(ui, format!("Would narrow down: {}", titles.join("; ")));
                }
                if ui.button(format!("Set up \"{}\" in Stability", sanitize_inline(&s.spec.name, 60))).clicked() {
                    let handoff = StabilityHandoff {
                        suggestion_id: s.id.clone(),
                        spec: s.spec.clone(),
                        rationale: s.rationale.clone(),
                        for_findings: titles,
                        session: r.session.clone(),
                    };
                    ctx.state.suggest_test(handoff);
                }
            });
            ui.add_space(theme::SPACE / 2.0);
        }
        for g in &r.offline_guidance {
            card(ui, &t, |ui| {
                ui.label(RichText::new(sanitize_inline(&g.title, 120)).strong());
                for (i, step) in g.steps.iter().enumerate() {
                    ui.label(format!("{}. {}", i + 1, sanitize_inline(step, 300)));
                }
                caption(ui, sanitize_inline(&g.rationale, 400));
            });
            ui.add_space(theme::SPACE / 2.0);
        }
    }

    /// Collects the evidence of `r` as the application's export selection and goes to `to`.
    fn hand_off(&self, ctx: &mut ViewCtx<'_>, r: &IncidentReport, to: ViewId) {
        let ex = ctx.export();
        ex.clear();
        ex.add(ExportEntry::Session(r.session.clone()));
        for f in &r.findings {
            for e in &f.evidence {
                for o in &e.events {
                    ex.add(ExportEntry::Event(o.clone()));
                }
                for (m, range) in &e.metrics {
                    ex.add(ExportEntry::Metric { metric: m.clone(), range: *range });
                }
                if let Some(t) = &e.test {
                    ex.add(ExportEntry::Test(t.clone()));
                }
            }
        }
        for s in &r.what_changed.metric_shifts {
            ex.add(ExportEntry::Metric { metric: s.metric.clone(), range: r.windows.incident });
        }
        ex.filters.push(format!(
            "incident report: {} to {} UTC, {} findings",
            format_utc_datetime(r.windows.incident.start_ms),
            format_utc_datetime(r.windows.incident.end_ms),
            r.findings.len()
        ));
        ctx.state.share_range(r.windows.incident, Some(r.session.clone()), to);
    }

    fn actions(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        let mut copy = false;
        ui.horizontal_wrapped(|ui| {
            if ui.button("Export Markdown").on_hover_text("Collect this report for a Markdown export").clicked() {
                self.hand_off(ctx, r, ViewId::Export);
            }
            if ui.button("Share with AI").on_hover_text("Collect this report to share with an AI assistant").clicked() {
                self.hand_off(ctx, r, ViewId::AiAccess);
            }
            let b = ui.add_enabled(!self.copy.is_busy(), egui::Button::new("Copy as Markdown"));
            if b.on_hover_text("Copies the whole report as Markdown, with identifiers replaced").clicked() {
                copy = true;
            }
        });
        if copy {
            let report = r.clone();
            self.copy.start(ctx, move |redactor, _| {
                Ok(hypsicare_report::snippet::incident_to_markdown(&report, Some(redactor)))
            });
        }
    }

    fn report_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        self.actions(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.summary(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.what_changed(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.supporting(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.missing(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.tests(ui, ctx, r);
        ui.add_space(theme::SPACE);
        for c in &r.caveats {
            caption(ui, sanitize_inline(c, 300));
        }
    }
}

fn finding_titles(r: &IncidentReport, s: &SuggestedTest) -> Vec<String> {
    s.for_findings
        .iter()
        .filter_map(|id| r.findings.iter().find(|f| &f.id == id).map(|f| sanitize_inline(&f.title, 120)))
        .collect()
}

fn shift_text(s: &MetricShift, prefs: crate::units::UnitPrefs) -> String {
    let basis = match s.basis {
        ShiftBasis::BaselineWindow => "in the half hour before".to_string(),
        ShiftBasis::EarlierBoots { boots } => format!("in {boots} earlier boots"),
    };
    format!(
        "{}: median {} against {} {basis}",
        sanitize_inline(s.metric.as_str(), 60),
        format_value(s.unit, s.window_median, prefs),
        format_value(s.unit, s.baseline_median, prefs),
    )
}

impl View for IncidentView {
    fn id(&self) -> ViewId {
        ViewId::Incident
    }

    fn on_show(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.sessions_asked = false;
        self.asked = None;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.report.cancel();
        self.sessions.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.load(ctx);
        self.copy.poll(ui, ctx);
        let report = self.report.value().cloned();
        let error = self.report.error().cloned();
        let sessions_error = self.sessions.error().cloned();
        let no_sessions = self.sessions.value().is_some_and(Vec::is_empty);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL | egui::scroll_area::ScrollSource::SCROLL_BAR)
            .show(ui, |ui| {
                ui.add_space(theme::SPACE);
                page_title(ui, "Incident");
                caption(ui, "What changed, what supports it, what is missing, and which test narrows it down.");
                ui.add_space(theme::SPACE);
                let shown = report.as_ref().map(|r| r.session.clone()).or_else(|| self.asked.as_ref().map(|a| a.session.clone()));
                self.toolbar(ui, ctx, shown.as_ref());
                ui.add_space(theme::SPACE);
                if no_sessions {
                    let t = ctx.tokens();
                    card(ui, &t, |ui| {
                        ui.label(RichText::new("No recordings are stored yet").strong());
                        caption(ui, "An incident report is built from a stored recording. Record while you work or test, then come back.");
                    });
                    return;
                }
                if let Some(m) = sessions_error {
                    state_label(ui, &describe_missing(&m, &StateHints::thing("the recordings")));
                    caption(ui, "Stored recordings could not be listed.");
                    if ui.button("Try again").clicked() {
                        self.sessions_asked = false;
                    }
                    return;
                }
                match (report, error) {
                    (Some(r), _) => self.report_ui(ui, ctx, &r),
                    (None, Some(m)) => {
                        state_label(ui, &describe_missing(&m, &StateHints::thing("the incident report")));
                        caption(ui, "The recording could not be analysed.");
                        if ui.button("Try again").clicked() {
                            self.asked = None;
                        }
                    }
                    (None, None) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            caption(ui, "Analysing the recording…");
                        });
                    }
                }
                ui.add_space(theme::SPACE);
            });
    }
}
