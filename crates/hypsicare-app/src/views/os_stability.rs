//! The OS stability view: findings of the stability analysis grouped by what they mean (new near an
//! incident, repeated, routine background), the boot timing and pressure they were judged against, and the
//! responsiveness probe (`docs/UI_DESIGN.md` section 5).
//!
//! Data comes through [`StabilityProvider`]: the real one reads the journal of all retained boots, the boot
//! analysis, pressure and failed units through `hypsicare-sysmgmt`; the demo one is a fixed synthetic
//! report. The probe is a prebuilt test (`hypsicare-sysmgmt`) started on the shared test runner, behind the
//! confirmation dialog, so the top-bar chip, Stop all, Results and the recorder see it like any other test.

pub(in crate::views) mod demo;

use super::services::ui::{card, count_word, kv, tag, toggle_chip};
use super::{View, ViewCtx};
use crate::nav::{Badge, EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::{format_seconds, format_utc_datetime};
use crate::widgets::{
    ConfirmRequest, PasswordPrompt, StateHints, caption, card_grid, confidence_chip, describe_missing, page_header,
    prose, reading_label, sanitize_inline, section_heading, severity_dot, split_right, state_label, verdict_chip,
};
use egui::{RichText, Ui};
use hypsicare_core::{
    CancelToken, Event, EventOrigin, Finding, Missing, Novelty, Reading, RealCommandRunner, Severity, SysRoot,
    TestKind, TestResult, TestSpec,
};
use hypsicare_sysmgmt::events::{EventQuery, JournalReader, KmsgReader, UnifiedEvents};
use hypsicare_sysmgmt::services::{ServiceScope, service_manager_for};
use hypsicare_sysmgmt::stability::{
    BootAnalysis, PressureSnapshot, PsiLine, ResourcePressure, StabilityConfig, StabilityInput, StabilityReport,
    analyze_stability, fetch_boot_analysis, read_pressure,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Width of the probe and boot column.
const SIDE_W: f32 = 330.0;
/// The narrowest the findings may get beside it.
const MIN_FINDINGS_W: f32 = 440.0;
/// Newest journal events read across all retained boots.
const EVENT_LIMIT: usize = 30_000;
/// Event lines quoted under a finding.
const QUOTED_EVENTS: usize = 3;

/// Everything one analysis produced.
#[derive(Debug, Clone)]
pub(crate) struct StabilityData {
    /// Findings and the boots they were judged across.
    pub report: StabilityReport,
    /// Boot timing and blame, when readable.
    pub boot: Option<BootAnalysis>,
    /// Pressure stall information.
    pub pressure: Reading<PressureSnapshot>,
    /// Sources that could not be read.
    pub gaps: Vec<String>,
    /// The events the findings cite.
    pub events: Vec<Event>,
}

/// What the view needs from the system.
pub(crate) trait StabilityProvider: Send + Sync {
    /// Reads and analyses. `Err` says why nothing could be read.
    fn load(&self, cancel: &CancelToken) -> Result<StabilityData, Missing>;
    /// Why the responsiveness probe cannot run here (`None` when it can).
    fn probe_blocker(&self) -> Option<String>;
    /// `true` for the synthetic provider.
    fn is_demo(&self) -> bool;
}

/// The real machine.
struct RealStability;

impl StabilityProvider for RealStability {
    fn load(&self, cancel: &CancelToken) -> Result<StabilityData, Missing> {
        let root = SysRoot::real();
        let runner = Arc::new(RealCommandRunner);
        let query = EventQuery { limit: EVENT_LIMIT, ..EventQuery::default() };
        let unified = UnifiedEvents::new()
            .with_source(Box::new(JournalReader::new(runner.clone())))
            .add_fallback(Box::new(KmsgReader::new(&root)));
        let res = unified.read(&query, cancel);
        let gaps: Vec<String> =
            res.sources.iter().filter_map(|s| s.unavailable.as_ref().map(|m| format!("{}: {m}", s.source))).collect();
        if res.events.is_empty() && !gaps.is_empty() {
            return Err(Missing::error(gaps.join("; ")));
        }
        let boot = fetch_boot_analysis(runner.as_ref());
        let pressure = read_pressure(&root);
        let mgr = service_manager_for(&root, runner);
        let failed = mgr.failed_units(ServiceScope::System);
        let mut input = StabilityInput::new(&res.events);
        input.boot = Some(&boot);
        input.pressure = Some(&pressure);
        input.failed_units = Some(&failed);
        input.source_gaps = gaps.clone();
        let report = analyze_stability(&input, &StabilityConfig::default());
        Ok(StabilityData { report, boot: Some(boot), pressure, gaps, events: res.events })
    }

    fn probe_blocker(&self) -> Option<String> {
        None
    }

    fn is_demo(&self) -> bool {
        false
    }
}

// ---- grouping -----------------------------------------------------------------------------------------------

/// The groups of the page, in the order they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Group {
    NewNearIncident,
    Repeated,
    Routine,
    NoHistory,
}

impl Group {
    const ALL: [Group; 4] = [Group::NewNearIncident, Group::Repeated, Group::Routine, Group::NoHistory];

    fn title(self) -> &'static str {
        match self {
            Group::NewNearIncident => "New near an incident",
            Group::Repeated => "Repeated",
            Group::Routine => "Routine background",
            Group::NoHistory => "No history to compare",
        }
    }

    fn explanation(self) -> &'static str {
        match self {
            Group::NewNearIncident => "First seen, or close to a crash, freeze or reboot. Look at these first.",
            Group::Repeated => "Seen before and coming back, or faster than before.",
            Group::Routine => "Present in earlier boots at a similar rate. Usually background noise.",
            Group::NoHistory => "Whether these are usual cannot be said: no earlier data to compare with.",
        }
    }

    fn of(n: Novelty) -> Group {
        match n {
            Novelty::New | Novelty::NearIncident => Group::NewNearIncident,
            Novelty::Repeated => Group::Repeated,
            Novelty::Routine => Group::Routine,
            Novelty::Unknown => Group::NoHistory,
        }
    }
}

/// The category a finding id belongs to (UI_DESIGN section 5).
fn category(id: &str) -> &'static str {
    let rest = id.strip_prefix("stability.").unwrap_or(id);
    let head = rest.split('.').next().unwrap_or(rest);
    match head {
        "boot-delay" => "Boot delay",
        "failed-units" | "unit-failed" => "Failed unit",
        "crash" => "Crash",
        "kernel-warn" | "kernel-oops" => "Kernel warning",
        "lockup" => "Lockup",
        "oom-kill" => "OOM kill",
        "resource-pressure" => "Pressure",
        "thermal" => "Thermal",
        "storage" => "Storage timeout",
        "gpu-reset" => "GPU reset",
        "mce" | "pcie-aer" | "edac" => "Hardware error",
        "driver-reset" => "Driver reset",
        "filesystem-error" => "Filesystem",
        "watchdog" => "Watchdog",
        _ => "Other",
    }
}

fn novelty_word(n: Novelty) -> &'static str {
    match n {
        Novelty::New => "new",
        Novelty::NearIncident => "near an incident",
        Novelty::Repeated => "repeated",
        Novelty::Routine => "routine",
        Novelty::Unknown => "no history",
    }
}

fn badge_for(findings: &[Finding]) -> Option<Badge> {
    let important: Vec<&Finding> =
        findings.iter().filter(|f| matches!(Group::of(f.novelty), Group::NewNearIncident)).collect();
    if important
        .iter()
        .any(|f| f.confidence == hypsicare_core::Confidence::Verified && f.severity.is_at_least(Severity::Error))
    {
        Some(Badge::Errors)
    } else if important.is_empty() {
        None
    } else {
        Some(Badge::Suspected)
    }
}

// ---- the probe ----------------------------------------------------------------------------------------------

/// One probe phase as the panel shows it.
#[derive(Debug, Clone, PartialEq)]
struct Phase {
    label: &'static str,
    /// `(p50, p99, max)` in microseconds, or why the phase has none.
    stats: Reading<(f64, f64, f64)>,
}

fn phases_of(r: &TestResult) -> Vec<Phase> {
    let score = |name: &str| r.scores.iter().find(|s| s.name == name).map(|s| s.value);
    [
        ("Scheduler wake-up", "wakeup_overshoot", "scheduler wake-up"),
        ("Write + fsync", "fsync", "fsync"),
        ("Process spawn", "spawn", "spawn"),
    ]
    .into_iter()
    .map(|(label, prefix, note_key)| {
        let stats =
            match (score(&format!("{prefix}_p50")), score(&format!("{prefix}_p99")), score(&format!("{prefix}_max"))) {
                (Some(a), Some(b), Some(c)) => Reading::Value((a, b, c)),
                _ => {
                    let why = r
                        .notes
                        .iter()
                        .find(|n| n.to_lowercase().starts_with(&note_key.to_lowercase()))
                        .cloned()
                        .unwrap_or_else(|| "the phase produced no samples".into());
                    Reading::Unavailable(Missing::unsupported(why))
                }
            };
        Phase { label, stats }
    })
    .collect()
}

/// Microseconds as the most readable unit.
fn format_latency(us: f64) -> String {
    if us < 1000.0 {
        format!("{us:.0} us")
    } else if us < 1_000_000.0 {
        format!("{:.1} ms", us / 1000.0)
    } else {
        format_seconds(us / 1e6)
    }
}

fn psi_text(l: &PsiLine) -> String {
    format!("{:.1} %", l.avg300)
}

// ---- the view -----------------------------------------------------------------------------------------------

/// The OS stability view.
#[derive(Default)]
pub struct OsStabilityView {
    badge_probe: super::BadgeProbe,
    provider: Option<Arc<dyn StabilityProvider>>,
    load: Async<StabilityData>,
    load_error: Option<Missing>,
    loaded_once: bool,
    ev_index: HashMap<EventOrigin, usize>,
    only_important: bool,
    probe_pending: bool,
    example: Option<TestResult>,
}

impl std::fmt::Debug for OsStabilityView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsStabilityView").finish_non_exhaustive()
    }
}

impl OsStabilityView {
    fn with_provider(p: Arc<dyn StabilityProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    /// A view on the synthetic demo machine (what `--demo` shows).
    #[must_use]
    pub fn demo() -> Self {
        Self::with_provider(Arc::new(demo::DemoStability::new(hypsicare_core::Timestamp::now().wall_ms)))
    }

    /// A demo view of a machine with a clean history.
    #[must_use]
    pub fn demo_empty() -> Self {
        Self::with_provider(Arc::new(demo::DemoStability::empty(hypsicare_core::Timestamp::now().wall_ms)))
    }

    /// A demo view whose journal cannot be read.
    #[must_use]
    pub fn demo_unreadable() -> Self {
        Self::with_provider(Arc::new(demo::DemoStability::failing(hypsicare_core::Timestamp::now().wall_ms)))
    }

    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn StabilityProvider> {
        if let Some(p) = &self.provider {
            return Arc::clone(p);
        }
        let p: Arc<dyn StabilityProvider> = if ctx.state.synthetic {
            Arc::new(demo::DemoStability::new(ctx.now_ms()))
        } else {
            Arc::new(RealStability)
        };
        self.provider = Some(Arc::clone(&p));
        p
    }

    fn start_load(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        self.load.start(&ctx.services.jobs, "os-stability", move |cancel| p.load(cancel));
    }

    fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.load.poll() {
            match self.load.value() {
                Some(d) => {
                    self.ev_index = d.events.iter().enumerate().map(|(i, e)| (e.origin.clone(), i)).collect();
                    self.load_error = None;
                    ctx.state.set_badge(ViewId::OsStability, badge_for(&d.report.findings));
                }
                None => {
                    self.load_error = self.load.error().cloned();
                    ctx.state.set_badge(ViewId::OsStability, None);
                }
            }
            self.loaded_once = true;
        }
        if self.probe_pending
            && let Some(answer) = ctx.confirmed("stability-probe")
        {
            self.probe_pending = false;
            if answer {
                if ctx.state.synthetic {
                    let mut spec = TestSpec::new(TestKind::OsResponsiveness, "Responsiveness probe");
                    spec.duration_limit = Some(Duration::from_secs(5));
                    ctx.services.tests.start(&ctx.services.slow_jobs, spec);
                } else {
                    // the real probe runs on the shared runner: chip, Stop all, Results and the recorder see it
                    let probe = hypsicare_sysmgmt::stability::ResponsivenessProbe::new(Default::default());
                    ctx.services.tests.start_prebuilt(&ctx.services.slow_jobs, Box::new(probe));
                }
            }
        }
    }

    fn request_probe(&mut self, ctx: &mut ViewCtx<'_>) {
        ctx.confirm(ConfirmRequest {
            id: "stability-probe".into(),
            title: "Run the responsiveness probe?".into(),
            summary: "Measures how quickly this computer reacts: 200 timer wake-ups, 30 small writes with fsync into a private temporary folder (4 KiB each) and 20 starts of a trivial program. It takes at most 5 seconds, changes nothing and removes its temporary file.".into(),
            command: None,
            password: PasswordPrompt::None,
            confirm_label: "Run probe".into(),
            destructive: false,
        });
        self.probe_pending = true;
    }

    // ---- drawing -----------------------------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let counts = self.load.value().map(|d| {
            let n = d.report.findings.len();
            let boots = d.report.boots.len();
            let focus = d
                .report
                .focus_boot
                .as_ref()
                .map(|b| {
                    let s = b.0.as_str();
                    format!(" \u{b7} boot {}", &s[s.len().saturating_sub(6)..])
                })
                .unwrap_or_default();
            format!(
                "{} \u{b7} {}{focus}",
                count_word(n, "finding", "findings"),
                count_word(boots, "boot analysed", "boots analysed")
            )
        });
        let subtitle = "What the system logs say went wrong with Linux on this computer.";
        page_header(ui, &t, "OS stability", subtitle, |ui| {
            if let Some(c) = counts {
                ui.label(RichText::new(c).color(t.text_faint).size(theme::SIZE_CAPTION));
            }
            if self.load.is_loading() {
                ui.spinner();
            }
            if ui.button("Refresh").on_hover_text("Reads the logs and analyses them again").clicked() {
                self.start_load(ctx);
            }
        });
    }

    /// The answer before the evidence: what, if anything, to look at first.
    fn answer(ui: &mut Ui, t: &Tokens, d: &StabilityData) {
        let (text, urgent) = answer_text(&d.report.findings);
        let color = if urgent { t.warn } else { t.text };
        card(ui, t, |ui| {
            prose(ui, RichText::new(text).strong().color(color));
            if !d.gaps.is_empty() {
                prose(
                    ui,
                    RichText::new(
                        "Some sources could not be read, so this is not a clean bill of health. They are listed after the findings.",
                    )
                    .color(t.text_dim),
                );
            }
        });
    }

    fn side(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let d = self.load.value().cloned();
        ui.spacing_mut().item_spacing.y = 3.0;
        self.probe_card(ui, ctx);
        if let Some(d) = &d {
            ui.add_space(6.0);
            ui.separator();
            boot_card(ui, &t, d.boot.as_ref());
            ui.add_space(6.0);
            ui.separator();
            pressure_card(ui, &t, &d.pressure);
        }
    }

    fn probe_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        section_heading(ui, "Responsiveness probe");
        let blocker = self.provider.as_ref().and_then(|p| p.probe_blocker());
        let running: Option<(Option<f32>, String)> = ctx
            .services
            .tests
            .running()
            .iter()
            .find(|r| r.kind == TestKind::OsResponsiveness)
            .map(|r| (r.fraction, r.phase.clone()));
        let last: Option<TestResult> =
            ctx.services.tests.finished().filter(|r| r.spec.kind == TestKind::OsResponsiveness).last().cloned();
        let demo = self.provider.as_ref().is_some_and(|p| p.is_demo());
        if last.is_none() && demo && self.example.is_none() {
            self.example = Some(demo::example_result(ctx.now_ms()));
        }
        let (shown, is_example) = match (&last, &self.example) {
            (Some(r), _) => (Some(r.clone()), false),
            (None, Some(e)) if demo => (Some(e.clone()), true),
            _ => (None, false),
        };
        ui.add(egui::Label::new(
            RichText::new("Times timer wake-ups, small writes with fsync and process starts, to see how fast this computer reacts. It applies no pass/fail threshold.")
                .color(t.text_dim)
                .size(theme::SIZE_CAPTION + 0.5),
        ).wrap());
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let busy = running.is_some() || self.probe_pending;
            let resp = ui.add_enabled(blocker.is_none() && !busy, egui::Button::new("Run probe\u{2026}"));
            let resp = match &blocker {
                Some(b) => resp.on_disabled_hover_text(b.clone()),
                None => resp.on_hover_text("Asks first; takes at most 5 seconds"),
            };
            if resp.clicked() {
                self.request_probe(ctx);
            }
            if let Some((frac, phase)) = &running {
                ui.spinner();
                let p = frac.map_or(String::new(), |f| format!(" {:.0} %", f * 100.0));
                caption(ui, format!("{}{p}", sanitize_inline(phase, 40)));
            }
        });
        if let Some(b) = &blocker {
            ui.add(egui::Label::new(RichText::new(b).color(t.warn).size(theme::SIZE_CAPTION + 0.5)).wrap());
        }
        if let Some(r) = shown {
            ui.add_space(6.0);
            // the chips keep a line each so that neither is broken apart in a narrow column
            ui.vertical(|ui| {
                verdict_chip(ui, &r.verdict);
                if is_example {
                    tag(
                        ui,
                        "example, synthetic",
                        t.text_faint,
                        "Shown until you run the probe. Not measured on this computer.",
                    );
                } else {
                    caption(ui, format_utc_datetime(r.ended.wall_ms));
                }
            });
            let phases = phases_of(&r);
            caption(ui, "Per phase: p50 \u{b7} p99 \u{b7} max");
            for p in &phases {
                kv(ui, &t, p.label, |ui| match &p.stats {
                    Reading::Value((a, b, c)) => {
                        ui.label(
                            RichText::new(format!(
                                "{} \u{b7} {} \u{b7} {}",
                                format_latency(*a),
                                format_latency(*b),
                                format_latency(*c)
                            ))
                            .monospace()
                            .color(t.text)
                            .size(theme::SIZE_CAPTION + 0.5),
                        );
                    }
                    Reading::Unavailable(m) => {
                        state_label(ui, &describe_missing(m, &StateHints::thing(p.label)));
                    }
                });
            }
            if let Some(Reading::Unavailable(m)) = phases.iter().map(|p| &p.stats).find(|s| s.is_unavailable()) {
                caption(ui, sanitize_inline(&m.detail, 200));
            }
        } else if blocker.is_none() && running.is_none() {
            caption(ui, "Not run yet.");
        }
    }

    fn findings(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        if self.load.is_loading() && !self.loaded_once {
            ui.add_space(16.0);
            crate::widgets::loading(ui, "Reading the stability analysis\u{2026}");
            return;
        }
        if let Some(m) = &self.load_error {
            ui.add_space(8.0);
            state_label(ui, &describe_missing(m, &StateHints::thing("system log")));
            if !m.detail.is_empty() {
                caption(ui, sanitize_inline(&m.detail, 300));
            }
            caption(ui, "Check that the system journal can be read, then try again.");
            if ui.button("Try again").clicked() {
                self.start_load(ctx);
            }
            return;
        }
        let Some(d) = self.load.value().cloned() else { return };
        ui.add_space(6.0);
        Self::answer(ui, &t, &d);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, "Findings");
            ui.add_space(8.0);
            let chip = toggle_chip(ui, &t, "Only new near an incident", self.only_important, None);
            if self.only_important {
                crate::widgets::mark_selected(ui, &chip);
            }
            if chip.on_hover_text("Hides repeated and routine findings").clicked() {
                self.only_important = !self.only_important;
            }
        });
        for g in Group::ALL {
            if self.only_important && g != Group::NewNearIncident {
                continue;
            }
            let fs: Vec<&Finding> = d.report.findings.iter().filter(|f| Group::of(f.novelty) == g).collect();
            if fs.is_empty() && g != Group::NewNearIncident {
                continue;
            }
            let title = format!("{} ({})", g.title(), fs.len());
            egui::CollapsingHeader::new(RichText::new(title).strong().color(t.text))
                .id_salt(g.title())
                .default_open(g != Group::Routine)
                .show(ui, |ui| {
                    caption(ui, g.explanation());
                    if fs.is_empty() {
                        caption(ui, "Nothing in this group.");
                    }
                    ui.add_space(4.0);
                    // wide screens show the findings side by side
                    card_grid(ui, fs.len(), 600.0, 3, |ui, i| {
                        // a column is a justified layout, which would stretch the words of each line apart
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            self.finding_card(ui, ctx, &t, fs[i], &d);
                            ui.add_space(4.0);
                        });
                    });
                });
        }
        if !d.gaps.is_empty() || !d.report.notes.is_empty() {
            ui.add_space(8.0);
            section_heading(ui, "What the analysis could not see");
            for g in &d.gaps {
                caption(ui, sanitize_inline(g, 240));
            }
            for n in &d.report.notes {
                caption(ui, sanitize_inline(n, 240));
            }
        }
    }

    fn finding_card(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, f: &Finding, d: &StabilityData) {
        card(ui, t, |ui| {
            ui.horizontal_wrapped(|ui| {
                severity_dot(ui, f.severity);
                tag(ui, category(&f.id), t.accent_2, "The kind of problem");
                confidence_chip(ui, f.confidence);
                tag(ui, novelty_word(f.novelty), t.text_dim, "How this compares with earlier boots");
            });
            prose(ui, RichText::new(sanitize_inline(&f.title, 200)).strong().color(t.text));
            prose(ui, RichText::new(sanitize_inline(&f.summary, 500)).color(t.text_dim));
            for e in &f.evidence {
                ui.add_space(2.0);
                caption(ui, format!("Evidence: {}", sanitize_inline(&e.description, 240)));
                for o in e.events.iter().take(QUOTED_EVENTS) {
                    if let Some(ev) = self.ev_index.get(o).and_then(|i| d.events.get(*i)) {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(crate::units::format_utc_clock(ev.ts.wall_ms))
                                    .monospace()
                                    .color(t.text_faint)
                                    .size(theme::SIZE_CAPTION),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(sanitize_inline(&ev.message, 150)).size(theme::SIZE_CAPTION + 0.5),
                                )
                                .wrap(),
                            );
                        });
                    }
                }
                if !e.events.is_empty() || !e.metrics.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        for (i, o) in e.events.iter().enumerate() {
                            ctx.evidence_link(ui, &format!("event {}", i + 1), &EvidenceTarget::Event(o.clone()));
                        }
                        for (m, range) in &e.metrics {
                            ctx.evidence_link(
                                ui,
                                "metric window",
                                &EvidenceTarget::Metric { metric: m.clone(), range: *range },
                            );
                        }
                    });
                }
            }
            for m in &f.missing {
                caption(ui, format!("Missing: {}", sanitize_inline(m, 240)));
            }
            for n in &f.next_tests {
                caption(ui, format!("Next test: {}", sanitize_inline(n, 240)));
            }
        });
    }
}

/// The plain answer above the findings, and whether something wants looking at first.
fn answer_text(findings: &[Finding]) -> (String, bool) {
    let count = |g: Group| findings.iter().filter(|f| Group::of(f.novelty) == g).count();
    let near = count(Group::NewNearIncident);
    if near > 0 {
        let what = count_word(near, "finding is", "findings are");
        return (format!("Look here first: {what} new or close to a crash, freeze or reboot."), true);
    }
    if findings.is_empty() {
        return ("The analysis found nothing to report in the logs it could read.".to_string(), false);
    }
    let parts: Vec<String> = [
        (count(Group::Repeated), "repeated"),
        (count(Group::Routine), "routine"),
        (count(Group::NoHistory), "with no earlier data to compare with"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    (format!("Nothing is new or close to an incident. Listed below: {}.", parts.join(", ")), false)
}

fn boot_card(ui: &mut Ui, t: &Tokens, boot: Option<&BootAnalysis>) {
    section_heading(ui, "Boot timing");
    let Some(b) = boot else {
        state_label(ui, &describe_missing(&Missing::not_sampled(), &StateHints::thing("boot timing")));
        return;
    };
    let dur = |ui: &mut Ui, label: &str, r: &Reading<Duration>| {
        kv(ui, t, label, |ui| {
            reading_label(ui, r, &StateHints::thing(label), |d| format_seconds(d.as_secs_f64()));
        });
    };
    match &b.timing {
        Reading::Value(bt) => {
            dur(ui, "Firmware", &bt.firmware);
            dur(ui, "Loader", &bt.loader);
            dur(ui, "Kernel", &bt.kernel);
            dur(ui, "Initrd", &bt.initrd);
            dur(ui, "Userspace", &bt.userspace);
            dur(ui, "Operating system", &bt.os_time());
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("boot timing")));
        }
    }
    match &b.blame {
        Reading::Value(v) if !v.is_empty() => {
            caption(ui, "Slowest units").on_hover_text("The services that took longest to start");
            for e in v.iter().take(3) {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format_seconds(e.duration.as_secs_f64())).monospace().color(t.text_dim));
                    ui.add(egui::Label::new(RichText::new(sanitize_inline(&e.unit, 50)).color(t.text)).truncate());
                });
            }
        }
        Reading::Value(_) => {}
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("boot blame list")));
        }
    }
}

fn pressure_card(ui: &mut Ui, t: &Tokens, p: &Reading<PressureSnapshot>) {
    section_heading(ui, "Pressure (5 min average)").on_hover_text(
        "Pressure stall information: \"some\" means at least one task waited, \"full\" means all of them did.",
    );
    match p {
        Reading::Value(s) => {
            let line = |ui: &mut Ui, label: &str, r: &ResourcePressure| {
                kv(ui, t, label, |ui| {
                    ui.label(RichText::new("some").color(t.text_faint).size(theme::SIZE_CAPTION));
                    reading_label(ui, &r.some, &StateHints::thing(label), psi_text);
                    ui.label(RichText::new("full").color(t.text_faint).size(theme::SIZE_CAPTION));
                    reading_label(ui, &r.full, &StateHints::thing(label), psi_text);
                });
            };
            line(ui, "CPU", &s.cpu);
            line(ui, "Memory", &s.memory);
            line(ui, "I/O", &s.io);
            caption(ui, "Share of the time tasks were stalled waiting for the resource.");
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("pressure stall information")));
        }
    }
}

impl View for OsStabilityView {
    fn id(&self) -> ViewId {
        ViewId::OsStability
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.start_load(ctx);
    }

    fn background_tick(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        let mut probe = std::mem::take(&mut self.badge_probe);
        probe.tick(ctx, ViewId::OsStability, super::BADGE_REFRESH_SLOW, move |_| {
            Some(Box::new(move |cancel| Ok(badge_for(&p.load(cancel)?.report.findings))))
        });
        self.badge_probe = probe;
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.poll(ctx);
        if self.load.is_loading() || !ctx.services.tests.running().is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
        self.header(ui, ctx);
        ui.add_space(4.0);
        let t = ctx.tokens();
        // narrow: one page, findings first, then the probe and the boot readings
        if ui.available_width() < SIDE_W + MIN_FINDINGS_W {
            egui::ScrollArea::vertical().id_salt("stability-page").auto_shrink([false, false]).show(ui, |ui| {
                self.findings(ui, ctx);
                ui.add_space(8.0);
                ui.separator();
                self.side(ui, ctx);
                ui.add_space(12.0);
            });
            return;
        }
        let cell = std::cell::RefCell::new((self, ctx));
        split_right(
            ui,
            &t,
            SIDE_W,
            |ui| {
                let mut g = cell.borrow_mut();
                let (this, ctx) = &mut *g;
                egui::ScrollArea::vertical().id_salt("stability-main").auto_shrink([false, false]).show(ui, |ui| {
                    this.findings(ui, ctx);
                    ui.add_space(12.0);
                });
            },
            |ui| {
                let mut g = cell.borrow_mut();
                let (this, ctx) = &mut *g;
                egui::ScrollArea::vertical()
                    .id_salt("stability-side")
                    .auto_shrink([false, false])
                    .show(ui, |ui| this.side(ui, ctx));
            },
        );
    }
}

#[cfg(test)]
mod tests;
