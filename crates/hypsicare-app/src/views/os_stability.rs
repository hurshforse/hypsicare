//! The OS stability view: findings of the stability analysis grouped by what they mean (new near an
//! incident, repeated, routine background), the boot timing and pressure they were judged against, and the
//! responsiveness probe (`docs/UI_DESIGN.md` section 5).
//!
//! Data comes through [`StabilityProvider`]: the real one reads the journal of all retained boots, the boot
//! analysis, pressure and failed units through `hypsicare-sysmgmt`; the demo one is a fixed synthetic
//! report. The probe is a prebuilt test (`hypsicare-sysmgmt`) started on the shared test runner, behind the
//! confirmation dialog, so the top-bar chip, Stop all, Results and the recorder see it like any other test.

pub(in crate::views) mod demo;

use super::board::sentence;
use super::services::ui::{card, count_word, tag, toggle_chip};
use super::{View, ViewCtx};
use crate::nav::{Badge, EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::{format_seconds, format_utc_datetime};
use crate::widgets::{
    ConfirmRequest, PasswordPrompt, StateHints, caption, card_grid, confidence_chip, describe_missing, page_header,
    prose, sanitize_inline, section_heading, severity_dot, split_right, state_label, verdict_chip,
};
use egui::{Align, Layout, RichText, Ui, UiBuilder, vec2};
use hypsicare_core::{
    CancelToken, Event, EventOrigin, Finding, Missing, Novelty, Reading, RealCommandRunner, Severity, SysRoot,
    TestKind, TestResult, TestSpec,
};
use hypsicare_sysmgmt::events::{EventQuery, JournalReader, KmsgReader, SourceStatus, UnifiedEvents, UnifiedResult};
use hypsicare_sysmgmt::services::{ServiceScope, service_manager_for};
use hypsicare_sysmgmt::stability::analysis::{NO_EARLIER_BOOTS, NO_INCIDENT_TIME};
use hypsicare_sysmgmt::stability::{
    BootAnalysis, BootMemory, PressureSnapshot, PsiLine, StabilityConfig, StabilityInput, StabilityReport,
    analyze_stability, read_pressure,
};
use std::collections::{HashMap, HashSet};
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
/// Event links under a finding: a row or two, not a wall of them. Half are the first events, half the last.
const LINKED_EVENTS: usize = 8;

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
    /// The rail badge [`Self::load`] would lead to, without the parts only the page shows.
    fn badge(&self, cancel: &CancelToken) -> Result<Option<Badge>, Missing> {
        self.load(cancel).map(|d| badge_for(&d.report.findings))
    }
    /// Makes the next [`Self::load`] ask anew for what is remembered (the boot analysis). May wait: for jobs.
    fn forget(&self) {}
    /// Why the responsiveness probe cannot run here (`None` when it can).
    fn probe_blocker(&self) -> Option<String>;
    /// `true` for the synthetic provider.
    fn is_demo(&self) -> bool;
}

/// The real machine.
#[derive(Default)]
struct RealStability {
    boot: BootMemory,
}

impl RealStability {
    fn read(
        &self,
        cancel: &CancelToken,
        boot: impl FnOnce(&BootMemory, &RealCommandRunner) -> BootAnalysis,
    ) -> Result<StabilityData, Missing> {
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
        let boot = boot(&self.boot, runner.as_ref());
        let pressure = read_pressure(&root);
        let mgr = service_manager_for(&root, runner);
        let failed = mgr.failed_units(ServiceScope::System);
        let mut input = StabilityInput::new(&res.events);
        input.boot = Some(&boot);
        input.pressure = Some(&pressure);
        input.failed_units = Some(&failed);
        input.source_gaps = gaps.clone();
        let mut report = analyze_stability(&input, &StabilityConfig::default());
        report.notes.extend(cut_note(&res));
        Ok(StabilityData { events: cited(res.events, &report), report, boot: Some(boot), pressure, gaps })
    }
}

impl StabilityProvider for RealStability {
    fn load(&self, cancel: &CancelToken) -> Result<StabilityData, Missing> {
        self.read(cancel, |b, r| b.full(r))
    }

    fn badge(&self, cancel: &CancelToken) -> Result<Option<Badge>, Missing> {
        self.read(cancel, |b, r| b.times(r)).map(|d| badge_for(&d.report.findings))
    }

    fn forget(&self) {
        self.boot.forget();
    }

    fn probe_blocker(&self) -> Option<String> {
        None
    }

    fn is_demo(&self) -> bool {
        false
    }
}

/// Says how far back the log was read when there is more of it than the page reads.
fn cut_note(res: &UnifiedResult) -> Option<String> {
    let full = |s: &SourceStatus| s.events as u64 + s.malformed >= EVENT_LIMIT as u64;
    let oldest = res.events.iter().map(|e| e.ts.wall_ms).min()?;
    res.sources.iter().any(|s| s.truncated || full(s)).then(|| {
        format!(
            "only the newest {} log entries were read; they go back to {} UTC",
            res.events.len(),
            format_utc_datetime(oldest)
        )
    })
}

/// The events the findings of `report` cite: the page needs none of the many others that were read.
fn cited(mut events: Vec<Event>, report: &StabilityReport) -> Vec<Event> {
    let wanted: HashSet<&EventOrigin> =
        report.findings.iter().flat_map(|f| &f.evidence).flat_map(|e| &e.events).collect();
    events.retain(|e| wanted.contains(&e.origin));
    events
}

// ---- grouping -----------------------------------------------------------------------------------------------

/// The groups of the page, in the order they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Group {
    NewNearIncident,
    Repeated,
    NoHistory,
    Routine,
}

impl Group {
    const ALL: [Group; 4] = [Group::NewNearIncident, Group::Repeated, Group::NoHistory, Group::Routine];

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

/// Whether the data holds a boot to compare the analysed one with.
fn has_history(report: &StabilityReport) -> bool {
    report.boots.iter().filter(|b| b.boot_id.is_some()).count() > 1
}

/// The rail badge: findings that are new or near an incident, and serious ones that nothing says are usual here.
fn badge_for(findings: &[Finding]) -> Option<Badge> {
    let important: Vec<&Finding> = findings
        .iter()
        .filter(|f| match Group::of(f.novelty) {
            Group::NewNearIncident => true,
            Group::NoHistory => f.severity.is_at_least(Severity::Warning),
            Group::Repeated | Group::Routine => false,
        })
        .collect();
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

/// Microseconds in milliseconds: one unit and two decimals, so that the figures of a column can be compared.
fn format_latency(us: f64) -> String {
    if us > 0.0 && us < 5.0 {
        "< 0.01 ms".to_string()
    } else if us < 1_000_000.0 {
        format!("{:.2} ms", us / 1000.0)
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
    load: Async<Arc<StabilityData>>,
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
            Arc::new(RealStability::default())
        };
        self.provider = Some(Arc::clone(&p));
        p
    }

    /// Reads the logs and analyses them; `anew` also asks for what is otherwise remembered.
    fn start_load(&mut self, ctx: &mut ViewCtx<'_>, anew: bool) {
        let p = self.provider(ctx);
        self.badge_probe.yield_to_view();
        self.load.start(&ctx.services.jobs, "os-stability", move |cancel| {
            if anew {
                p.forget();
            }
            p.load(cancel).map(Arc::new)
        });
    }

    fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.load.poll() {
            self.load_error = self.load.error().cloned();
            // logs that could not be read say nothing about findings: the page and the badge stay as they were
            if self.load_error.is_none()
                && let Some(d) = self.load.value()
            {
                self.ev_index = d.events.iter().enumerate().map(|(i, e)| (e.origin.clone(), i)).collect();
                ctx.state.set_badge(ViewId::OsStability, badge_for(&d.report.findings));
                self.badge_probe.answered(super::BADGE_OS_STABILITY);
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
        ui.add_space(theme::SPACE);
        page_header(ui, &t, "OS stability", subtitle, |ui| {
            if let Some(c) = counts {
                ui.label(RichText::new(c).color(t.text_faint).size(theme::SIZE_CAPTION));
            }
            if self.load.is_loading() {
                crate::widgets::spinner(ui);
            }
            if ui.button("Refresh").on_hover_text("Reads the logs and analyses them again").clicked() {
                self.start_load(ctx, true);
            }
        });
    }

    /// The answer before the evidence: what, if anything, to look at first.
    fn answer(ui: &mut Ui, t: &Tokens, d: &StabilityData) {
        let (text, urgent) = answer_text(&d.report.findings, has_history(&d.report));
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
                crate::widgets::spinner(ui);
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
                    caption(ui, format!("{} UTC", format_utc_datetime(r.ended.wall_ms)));
                }
            });
            let phases = phases_of(&r);
            ui.add_space(theme::SPACE);
            figures(
                ui,
                "",
                PROBE_COLUMN,
                PROBE_HEADS.map(|(head, tip)| {
                    move |ui: &mut Ui| {
                        caption(ui, head).on_hover_text(tip);
                    }
                }),
            );
            for p in &phases {
                match &p.stats {
                    Reading::Value((a, b, c)) => figures(
                        ui,
                        p.label,
                        PROBE_COLUMN,
                        [*a, *b, *c].map(|us| {
                            move |ui: &mut Ui| {
                                ui.label(figure(format_latency(us), &t));
                            }
                        }),
                    ),
                    // the reason takes the room of all three figures
                    Reading::Unavailable(m) => figures(
                        ui,
                        p.label,
                        3.0 * PROBE_COLUMN,
                        [|ui: &mut Ui| {
                            state_label(ui, &describe_missing(m, &StateHints::thing(p.label)));
                        }],
                    ),
                }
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
        if let Some(m) = self.load_error.as_ref().filter(|_| self.load.value().is_none()) {
            ui.add_space(8.0);
            state_label(ui, &describe_missing(m, &StateHints::thing("system log")));
            if !m.detail.is_empty() {
                caption(ui, sanitize_inline(&m.detail, 300));
            }
            caption(ui, "Check that the system journal can be read, then try again.");
            if ui.button("Try again").clicked() {
                self.start_load(ctx, true);
            }
            return;
        }
        let Some(d) = self.load.value().cloned() else { return };
        ui.add_space(6.0);
        if let Some(m) = &self.load_error {
            super::services::ui::earlier_result(ui, &t, m);
            ui.add_space(6.0);
        }
        Self::answer(ui, &t, &d);
        ui.add_space(6.0);
        // with nothing to compare with, no finding can be called new: neither the filter nor its group says anything
        let can_be_new =
            has_history(&d.report) || d.report.findings.iter().any(|f| Group::of(f.novelty) == Group::NewNearIncident);
        let only_important = self.only_important && can_be_new;
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, "Findings");
            if !can_be_new {
                return;
            }
            ui.add_space(8.0);
            let chip = toggle_chip(ui, &t, "Only new near an incident", only_important, None);
            if only_important {
                crate::widgets::mark_selected(ui, &chip);
            }
            if chip.on_hover_text("Hides all other findings").clicked() {
                self.only_important = !self.only_important;
            }
        });
        for g in Group::ALL {
            if only_important && g != Group::NewNearIncident {
                continue;
            }
            let fs: Vec<&Finding> = d.report.findings.iter().filter(|f| Group::of(f.novelty) == g).collect();
            if fs.is_empty() && (g != Group::NewNearIncident || !can_be_new) {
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
        // that no earlier boot is there is among the notes
        let no_incident = d.report.findings.iter().any(|f| f.missing.iter().any(|m| m == NO_INCIDENT_TIME));
        let unseen: Vec<&str> = (d.gaps.iter().chain(&d.report.notes).map(String::as_str))
            .chain(no_incident.then_some(NO_INCIDENT_TIME))
            .collect();
        if !unseen.is_empty() {
            ui.add_space(8.0);
            section_heading(ui, "What the analysis could not see");
            for text in unseen {
                caption(ui, sentence(&sanitize_inline(text, 240)));
            }
        }
    }

    fn finding_card(&self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, f: &Finding, d: &StabilityData) {
        card(ui, t, |ui| {
            ui.horizontal_wrapped(|ui| {
                severity_dot(ui, f.severity);
                tag(ui, category(&f.id), t.text_dim, "The kind of problem");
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
                        // the message wraps in its own column, so that the times stand free at the left
                        ui.horizontal_top(|ui| {
                            ui.label(
                                RichText::new(format!("{} UTC", crate::units::format_utc_clock(ev.ts.wall_ms)))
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
                        let left_out = e.events.len().saturating_sub(LINKED_EVENTS);
                        for (i, o) in e.events.iter().enumerate() {
                            if left_out > 0 && i == LINKED_EVENTS / 2 {
                                caption(ui, format!("{left_out} more"));
                            }
                            if left_out > 0 && (LINKED_EVENTS / 2..LINKED_EVENTS / 2 + left_out).contains(&i) {
                                continue;
                            }
                            ctx.evidence_link(ui, &format!("Event {}", i + 1), &EvidenceTarget::Event(o.clone()));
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
            // what every finding lacks is said once, below them all
            for m in f.missing.iter().filter(|m| !lacked_by_all(m, d)) {
                caption(ui, format!("Missing: {}", sanitize_inline(m, 240)));
            }
            for n in &f.next_tests {
                caption(ui, format!("Next test: {}", sanitize_inline(n, 240)));
            }
        });
    }
}

/// Whether a "missing" line is about the whole analysis and not about its finding.
fn lacked_by_all(line: &str, d: &StabilityData) -> bool {
    line == NO_EARLIER_BOOTS || line == NO_INCIDENT_TIME || d.gaps.iter().any(|g| g == line)
}

/// The plain answer above the findings, and whether something wants looking at first. `history` is whether an
/// earlier boot was there to compare with.
fn answer_text(findings: &[Finding], history: bool) -> (String, bool) {
    let count = |g: Group| findings.iter().filter(|f| Group::of(f.novelty) == g).count();
    let near = count(Group::NewNearIncident);
    if near > 0 {
        let what = count_word(near, "finding is", "findings are");
        return (format!("Look here first: {what} new or close to a crash, freeze or reboot."), true);
    }
    if findings.is_empty() {
        return ("The analysis found nothing to report in the logs it could read.".to_string(), false);
    }
    if !history {
        let what = count_word(findings.len(), "finding", "findings");
        return (
            format!("{what} in this boot. The log entries that were read hold no earlier boot to compare with."),
            false,
        );
    }
    let parts: Vec<String> = [
        (count(Group::Repeated), "repeated"),
        (count(Group::NoHistory), "with no earlier data to compare with"),
        (count(Group::Routine), "routine"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    (format!("Nothing is new or close to an incident. Listed below: {}.", parts.join(", ")), false)
}

// ---- the figures at the side --------------------------------------------------------------------------------

/// Width of a column of latencies: the longest is `9999.99 ms`.
const PROBE_COLUMN: f32 = 66.0;
/// Width of a column of the pressure table, which also holds the word `unsupported`.
const PRESSURE_COLUMN: f32 = 100.0;
/// The heads of the probe's columns and what they mean.
const PROBE_HEADS: [(&str, &str); 3] = [
    ("Typical", "The median: half of the measured times were shorter"),
    ("99 %", "99 of 100 measured times were shorter"),
    ("Worst", "The longest time measured"),
];
/// The widest a table of figures gets: on a wide page the figures stay near their labels.
const FIGURES_MAX: f32 = 340.0;
/// Height of a line of figures.
const FIGURES_LINE: f32 = 20.0;

/// A number of the side column.
fn figure(text: String, t: &Tokens) -> RichText {
    RichText::new(text).monospace().color(t.text).size(theme::SIZE_CAPTION + 0.5)
}

/// One line of a table of figures: the label at the left and `cells`, each right-aligned in a column of
/// `column` points, at the right.
fn figures<const N: usize>(ui: &mut Ui, label: &str, column: f32, cells: [impl FnOnce(&mut Ui); N]) {
    let t = theme::current(ui.ctx()).tokens;
    let width = ui.available_width().min(FIGURES_MAX);
    let (line, _) = ui.allocate_exact_size(vec2(width, FIGURES_LINE), egui::Sense::hover());
    let mut cell = |rect: egui::Rect, layout: Layout| ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
    let first = line.right() - column * N as f32;
    if !label.is_empty() {
        let mut ui = cell(line.with_max_x(first), Layout::left_to_right(Align::Center));
        let text = RichText::new(label).color(t.text_dim).size(theme::SIZE_CAPTION + 0.5);
        ui.add(egui::Label::new(text).truncate());
    }
    for (i, add) in cells.into_iter().enumerate() {
        let x = first + column * i as f32;
        add(&mut cell(line.with_min_x(x).with_max_x(x + column), Layout::right_to_left(Align::Center)));
    }
}

fn boot_card(ui: &mut Ui, t: &Tokens, boot: Option<&BootAnalysis>) {
    section_heading(ui, "Boot timing");
    let Some(b) = boot else {
        state_label(ui, &describe_missing(&Missing::not_sampled(), &StateHints::thing("boot timing")));
        return;
    };
    let seconds = |d: &Duration| format_seconds(d.as_secs_f64());
    match &b.timing {
        Reading::Value(bt) => {
            for (label, r) in [
                ("Firmware", &bt.firmware),
                ("Loader", &bt.loader),
                ("Kernel", &bt.kernel),
                ("Initrd", &bt.initrd),
                ("Userspace", &bt.userspace),
                ("Operating system", &bt.os_time()),
            ] {
                figures(ui, label, TIME_COLUMN, [|ui: &mut Ui| reading_figure(ui, t, label, r, seconds)]);
            }
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("boot timing")));
        }
    }
    match &b.blame {
        Reading::Value(v) if !v.is_empty() => {
            ui.add_space(theme::SPACE);
            caption(ui, "Slowest units").on_hover_text("The services that took longest to start");
            for e in v.iter().take(3) {
                figures(
                    ui,
                    &sanitize_inline(&e.unit, 50),
                    UNIT_TIME_COLUMN,
                    [|ui: &mut Ui| {
                        ui.label(figure(seconds(&e.duration), t));
                    }],
                );
            }
        }
        Reading::Value(_) => {}
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("boot blame list")));
        }
    }
}

/// Width of the times of the boot phases, which can also be a state.
const TIME_COLUMN: f32 = 140.0;
/// Width of the times of the slowest units, which leaves the room to their names.
const UNIT_TIME_COLUMN: f32 = 80.0;

/// A reading in a table of figures: the number, or the state it is in.
fn reading_figure<T>(ui: &mut Ui, t: &Tokens, thing: &str, r: &Reading<T>, text: impl FnOnce(&T) -> String) {
    match r {
        Reading::Value(v) => ui.label(figure(text(v), t)),
        Reading::Unavailable(m) => state_label(ui, &describe_missing(m, &StateHints::thing(thing))),
    };
}

fn pressure_card(ui: &mut Ui, t: &Tokens, p: &Reading<PressureSnapshot>) {
    section_heading(ui, "Pressure (5 min average)");
    match p {
        Reading::Value(s) => {
            caption(ui, "Share of the time that tasks had to wait for the resource.");
            let heads = [
                ("Some waited", "At least one task was waiting; the kernel calls it \"some\""),
                ("All waited", "All tasks were waiting at once, so no work was done; the kernel calls it \"full\""),
            ];
            figures(
                ui,
                "",
                PRESSURE_COLUMN,
                heads.map(|(head, tip)| {
                    move |ui: &mut Ui| {
                        caption(ui, head).on_hover_text(tip);
                    }
                }),
            );
            for (label, r) in [("CPU", &s.cpu), ("Memory", &s.memory), ("I/O", &s.io)] {
                figures(
                    ui,
                    label,
                    PRESSURE_COLUMN,
                    [&r.some, &r.full].map(|line| move |ui: &mut Ui| reading_figure(ui, t, label, line, psi_text)),
                );
            }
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
        self.start_load(ctx, false);
    }

    fn background_tick(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        let mut probe = std::mem::take(&mut self.badge_probe);
        probe.tick(ctx, ViewId::OsStability, super::BADGE_OS_STABILITY, move |_| {
            Some(Box::new(move |cancel| p.badge(cancel)))
        });
        self.badge_probe = probe;
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.poll(ctx);
        if self.load.is_loading() || !ctx.services.tests.running().is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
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
