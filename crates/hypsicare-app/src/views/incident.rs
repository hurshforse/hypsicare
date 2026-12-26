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
use crate::widgets::chips::{CHIP_EXTRA, confidence_text};
use crate::widgets::{
    StateHints, caption, chip, confidence_chip, describe_missing, page_header, prose, sanitize_inline, section_heading,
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

/// The widest the report is laid out.
const REPORT_WIDTH: f32 = 1000.0;
/// The button that copies one finding.
const COPY: &str = "Copy as Markdown";
/// From this width the report stands in two columns.
const TWO_COLUMNS_FROM: f32 = 1600.0;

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
        Novelty::NearIncident => "Near the incident",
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
            // never show the report of one request under the words of another, also not when the new one fails
            self.report.take_value();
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
                    if crate::widgets::selectable_label(ui, Some(&s.id) == shown, session_label(s)).clicked() {
                        self.chosen = Some(s.id.clone());
                    }
                }
            });
            // only where the range is what is being analysed: otherwise there is nothing to drop
            let fell_back = self
                .report
                .value()
                .is_some_and(|r| self.asked.as_ref().is_some_and(|a| r.windows.incident_point_ms != a.incident_ms));
            if ctx.state.time_selection.is_some()
                && self.asked.as_ref().is_some_and(|a| a.incident_ms.is_some())
                && !fell_back
                && ui
                    .button("Use the last saved data instead")
                    .on_hover_text("Forget the range selected in the Timeline")
                    .clicked()
            {
                ctx.state.time_selection = None;
            }
        });
    }

    /// Says which recording and window are analysed and why, since the view picks them on its own.
    fn why_this(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, list: &[SessionSummary]) {
        let Some(req) = self.asked.clone() else { return };
        let point = self.report.value().and_then(|r| r.windows.incident_point_ms);
        let unterminated = list.iter().any(|s| s.id == req.session && s.state == Some(SessionState::Unterminated));
        let why = if req.incident_ms.is_some() {
            if point.is_some() && point != req.incident_ms {
                "The range selected in the Timeline is outside this recording's newest boot, so its last saved data is analysed."
            } else {
                "Analysing around the range selected in the Timeline."
            }
        } else if ctx.state.time_selection.is_some() {
            "The range selected in the Timeline was not taken from the recording shown here, so this is its last saved data."
        } else if self.chosen.is_some() {
            "Analysing the end of the recording you chose."
        } else if unterminated {
            "Nothing is selected, so this is the newest recording that ended without a stop record."
        } else {
            "Nothing is selected and no recording ended without a stop record, so this is the newest recording."
        };
        ui.horizontal_wrapped(|ui| {
            caption(ui, why);
            if req.incident_ms.is_none()
                && ui
                    .button("Choose a time in the Timeline")
                    .on_hover_text("Drag across the lanes there, then press Create incident report")
                    .clicked()
            {
                ctx.state.selected_session = Some(req.session.clone());
                ctx.navigate(ViewId::Timeline);
            }
        });
    }

    fn summary(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, r: &IncidentReport) {
        let t = ctx.tokens();
        section_heading(ui, "Confidence summary");
        card(ui, &t, |ui| {
            let a = &r.assessment;
            // the answer first: the headline, then how sure it is
            prose(ui, RichText::new(sanitize_inline(&a.headline, 500)).strong().color(t.text));
            ui.add_space(theme::SPACE / 2.0);
            ui.horizontal_wrapped(|ui| {
                let color = match a.state {
                    AssessmentState::VerifiedFaultReport => t.crit,
                    AssessmentState::SuspectedCause => t.warn,
                    AssessmentState::WeakSignalsOnly | AssessmentState::Inconclusive => t.text_dim,
                };
                chip(ui, assessment_title(a.state), color, matches!(a.state, AssessmentState::Inconclusive));
                caption(ui, format!("{} verified · {} suspected · {} uncertain", a.verified, a.suspected, a.uncertain));
            });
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
                    bullet(ui, format!("{}: {what}", metric_name(&ch.path)))
                        .on_hover_text(sanitize_inline(&ch.path, 80));
                }
            }
            if !c.services.is_empty() {
                ui.label(RichText::new("Services").strong());
                for s in &c.services {
                    bullet(
                        ui,
                        format!(
                            "{} UTC: {} went from {} to {}",
                            format_utc_clock(s.at.wall_ms),
                            sanitize_inline(&s.unit, 80),
                            sanitize_inline(&s.from, 40),
                            sanitize_inline(&s.to, 40)
                        ),
                    );
                }
            }
            if !c.metric_shifts.is_empty() {
                ui.label(RichText::new("Measurements").strong());
                let prefs = ctx.prefs();
                for s in &c.metric_shifts {
                    // the link has its own line, so that it is never squeezed beside a long sentence
                    bullet(ui, shift_text(s, prefs)).on_hover_text(sanitize_inline(s.metric.as_str(), 60));
                    let target = EvidenceTarget::Metric { metric: s.metric.clone(), range: r.windows.incident };
                    ctx.evidence_link(ui, "Open graph", &target);
                    if let Some(n) = &s.note {
                        caption(ui, format!("Not used as evidence: {}", sanitize_inline(n, 200)));
                    }
                }
            }
            if !c.annotations.is_empty() {
                ui.label(RichText::new("Your notes").strong());
                for a in &c.annotations {
                    bullet(
                        ui,
                        format!(
                            "{} UTC: {}",
                            format_utc_clock(a.event.ts.wall_ms),
                            sanitize_inline(&a.event.message, 200)
                        ),
                    );
                    ctx.evidence_link(ui, "Open", &EvidenceTarget::Event(a.event.origin.clone()));
                }
            }
        });
    }

    fn finding_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &Finding) {
        let t = ctx.tokens();
        let mut copy = false;
        card(ui, &t, |ui| {
            let title = sanitize_inline(&f.title, 200);
            let button =
                ui.spacing().button_padding.x * 2.0 + crate::widgets::text_width(ui, COPY, &egui::TextStyle::Button);
            let chips: f32 = [confidence_text(f.confidence), novelty_text(f.novelty)]
                .iter()
                .map(|c| crate::widgets::text_width(ui, c, &egui::TextStyle::Body) + CHIP_EXTRA)
                .sum();
            // one row where everything fits on it, the button at the right edge
            let wide = crate::widgets::text_width(ui, &title, &egui::TextStyle::Body) + chips + button + 60.0
                <= ui.available_width();
            let mut copy_button = |ui: &mut Ui| {
                let b = ui.button(COPY);
                b.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::Button,
                        true,
                        format!("Copy finding {} as Markdown", sanitize_inline(&f.title, 60)),
                    )
                });
                copy = b.on_hover_text("Copies this finding with its evidence, identifiers replaced").clicked();
            };
            let marks = |ui: &mut Ui| {
                confidence_chip(ui, f.confidence);
                chip(ui, novelty_text(f.novelty), t.text_dim, true);
            };
            if wide {
                ui.horizontal(|ui| {
                    severity_dot(ui, f.severity);
                    ui.label(RichText::new(title).strong());
                    marks(ui);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), &mut copy_button);
                });
            } else {
                // the title has its own line: chips do not wrap inside a row that a long title has filled
                ui.horizontal(|ui| {
                    severity_dot(ui, f.severity);
                    ui.add(egui::Label::new(RichText::new(title).strong()).wrap());
                });
                ui.horizontal_wrapped(|ui| {
                    marks(ui);
                    copy_button(ui);
                });
            }
            prose(ui, sanitize_inline(&f.summary, 600));
            for e in &f.evidence {
                let what = caption(ui, format!("Evidence: {}", sanitize_inline(&e.description, 600)));
                if !e.metrics.is_empty() {
                    // the ids behind the graph links' names
                    let ids: Vec<String> = e.metrics.iter().map(|(m, _)| sanitize_inline(m.as_str(), 60)).collect();
                    what.on_hover_text(ids.join("\n"));
                }
                if e.events.is_empty() && e.metrics.is_empty() && e.test.is_none() {
                    continue;
                }
                ui.horizontal_wrapped(|ui| {
                    for (i, o) in e.events.iter().enumerate() {
                        ctx.evidence_link(ui, &format!("Event {}", i + 1), &EvidenceTarget::Event(o.clone()));
                    }
                    for (m, range) in &e.metrics {
                        let label = format!("{} graph", metric_name(m.as_str()));
                        let target = EvidenceTarget::Metric { metric: m.clone(), range: *range };
                        ctx.evidence_link(ui, &label, &target);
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
                bullet(ui, sanitize_inline(m, 300));
            }
            for f in &r.findings {
                for m in &f.missing {
                    any = true;
                    bullet(ui, format!("{}: {}", sanitize_inline(&f.title, 80), sanitize_inline(m, 300)));
                }
            }
            for x in &r.excluded {
                any = true;
                bullet(ui, format!("Not used as evidence: {}", sanitize_inline(x, 200)));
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
                prose(ui, sanitize_inline(&s.rationale, 500));
                let titles = finding_titles(r, s);
                if !titles.is_empty() {
                    caption(ui, format!("Would narrow down: {}", titles.join("; ")));
                }
                let setup = format!("Set up \"{}\" in Stability", sanitize_inline(&s.spec.name, 60));
                if ui.horizontal(|ui| ui.add(egui::Button::new(setup).wrap()).clicked()).inner {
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
                    prose(ui, format!("{}. {}", i + 1, sanitize_inline(step, 300)));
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
            ui.label("Share this report:");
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

    fn first_half(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        self.summary(ui, ctx, r);
        ui.add_space(theme::SPACE / 2.0);
        self.actions(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.what_changed(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.supporting(ui, ctx, r);
    }

    fn second_half(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        self.missing(ui, ctx, r);
        ui.add_space(theme::SPACE);
        self.tests(ui, ctx, r);
    }

    fn report_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, r: &IncidentReport) {
        if ui.available_width() >= TWO_COLUMNS_FROM {
            // read down the left column (the summary, steps 1 and 2), then down the right one (3 and 4)
            ui.columns(2, |c| {
                // a column is a justified layout, which would stretch words and buttons apart
                let plain = egui::Layout::top_down(egui::Align::Min);
                c[0].with_layout(plain, |ui| self.first_half(ui, ctx, r));
                c[1].with_layout(plain, |ui| self.second_half(ui, ctx, r));
            });
        } else {
            self.first_half(ui, ctx, r);
            ui.add_space(theme::SPACE);
            self.second_half(ui, ctx, r);
        }
        ui.add_space(theme::SPACE);
        for c in &r.caveats {
            caption(ui, sanitize_inline(c, 300));
        }
    }
}

/// The order the report answers in, shown while there is no report to read it from.
fn steps_outline(ui: &mut Ui) {
    caption(ui, "The report starts with a confidence summary, then answers in this order:");
    for step in [
        "1. What changed before the failure?",
        "2. Which measurements and events support it?",
        "3. What is missing or inconclusive?",
        "4. Which test narrows it down?",
    ] {
        caption(ui, step);
    }
}

fn finding_titles(r: &IncidentReport, s: &SuggestedTest) -> Vec<String> {
    s.for_findings
        .iter()
        .filter_map(|id| r.findings.iter().find(|f| &f.id == id).map(|f| sanitize_inline(&f.title, 120)))
        .collect()
}

/// A metric or inventory path in the words the other screens use. An id that has none stays as it is.
fn metric_name(id: &str) -> String {
    let known = match id {
        "cpu.total.util" => "CPU use",
        "cpu.rapl.package_0.power" => "CPU power",
        "mem.used" => "Memory used",
        "hwmon.nvme.composite" => "Drive temperature",
        "kernel.release" => "Kernel version",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    if let Some(known) = super::network::known_metric(id) {
        return known.to_string();
    }
    if let Some((n, what)) = id.strip_prefix("gpu.").and_then(|rest| rest.split_once('.'))
        && let Ok(n) = n.parse::<u32>()
    {
        let what = match what {
            "temp" => "temperature",
            "power" => "power",
            "util" => "use",
            "temp_junction" => "junction temperature",
            "clock.core" => "clock",
            "clock.mem" => "memory clock",
            "fan_rpm" => "fan speed",
            "fan_pct" => "fan duty",
            "vram.used" => "memory used",
            _ => "",
        };
        if !what.is_empty() {
            // the first GPU needs no number; a second one does
            return if n == 0 { format!("GPU {what}") } else { format!("GPU {n} {what}") };
        }
    }
    sanitize_inline(id, 60)
}

/// A bulleted paragraph: the text wraps beside its bullet, not under it.
fn bullet(ui: &mut Ui, text: impl Into<String>) -> egui::Response {
    ui.horizontal_top(|ui| {
        ui.label("\u{2022}");
        ui.vertical(|ui| prose(ui, text.into())).inner
    })
    .inner
}

fn shift_text(s: &MetricShift, prefs: crate::units::UnitPrefs) -> String {
    let basis = match s.basis {
        ShiftBasis::BaselineWindow => "in the half hour before".to_string(),
        ShiftBasis::EarlierBoots { boots } => format!("in {boots} earlier boots"),
    };
    format!(
        "{}: median {} against {} {basis}",
        metric_name(s.metric.as_str()),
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
            .id_salt("incident-page")
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL | egui::scroll_area::ScrollSource::SCROLL_BAR)
            .show(ui, |ui| {
                // a report is read top to bottom: a wide window does not stretch it
                let room = ui.available_width();
                let widest = if room >= TWO_COLUMNS_FROM { 2.0 * REPORT_WIDTH } else { REPORT_WIDTH };
                // a sliver beside the report looks like a fault, not like a margin
                ui.set_max_width(if room - widest < 80.0 { room } else { widest });
                ui.add_space(theme::SPACE);
                let t = ctx.tokens();
                let about = "What changed, what supports it, what is missing, and which test narrows it down.";
                page_header(ui, &t, "Incident", about, |_| {});
                ui.add_space(theme::SPACE);
                let shown = report.as_ref().map(|r| r.session.clone()).or_else(|| self.asked.as_ref().map(|a| a.session.clone()));
                self.toolbar(ui, ctx, shown.as_ref());
                if let Some(list) = self.sessions.value() {
                    self.why_this(ui, ctx, list);
                }
                ui.add_space(theme::SPACE);
                if no_sessions {
                    let t = ctx.tokens();
                    card(ui, &t, |ui| {
                        ui.label(RichText::new("No recordings are stored yet").strong());
                        caption(ui, "An incident report is built from a stored recording. Record while you work or test, then come back.");
                        steps_outline(ui);
                        if ui.button("Open recorder settings").clicked() {
                            ctx.navigate(ViewId::Settings);
                        }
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
                        crate::widgets::loading(ui, "Analysing the recording\u{2026}");
                        steps_outline(ui);
                    }
                }
                ui.add_space(theme::SPACE);
            });
    }
}
