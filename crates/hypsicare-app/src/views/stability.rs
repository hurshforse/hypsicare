//! The Stability view: component checklist with per-component options, presets, global controls, the
//! persistent resource estimate, and the live run panel (one lane per running test, synchronised graphs,
//! finished lanes as verdict rows). See `docs/UI_DESIGN.md` section 5.
//!
//! Starting tests: [`StabilityView`] turns the plan into specs ([`model::build_specs`]), checks a storage
//! target in a job, asks for confirmation (showing every spec), then hands the specs to the shared test
//! control ([`crate::services::testctl`]). Tests and `--demo` run against fakes: nothing here touches the
//! machine except through that service.

#[path = "stability/lanes.rs"]
mod lanes;
#[path = "stability/model.rs"]
mod model;
#[path = "stability/provider.rs"]
mod provider;

use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::history::Histories;
use crate::services::jobs::Async;
use crate::services::recorder::RecorderStatus;
use crate::services::testctl::RunningTest;
use crate::state::{AppAction, StabilityHandoff};
use crate::theme::{self, SeriesKind, Tokens};
use crate::units::{UnitPrefs, format_bytes, format_seconds, format_utc_clock};
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, XLabels, YAxis};
use crate::widgets::{
    ConfirmRequest, PasswordPrompt, StateHints, caption, confidence_chip, describe_missing, page_title, reading_value,
    sanitize_inline, section_heading, state_label, verdict_chip,
};
use egui::{Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui};
use hypsicare_core::{Missing, Reading, TestKind, TestResult, TestRunId, TestSpec, Unavailable, Unit, Verdict};
use hypsicare_engines::cpu::stress::WorkingSet;
use hypsicare_engines::ram::OFFLINE_TESTING_GUIDANCE;
use hypsicare_gpu::compute::{ComputeMode, ComputeWorkload};
use model::{
    Component, CpuMode, Env, Plan, PresetChoice, RAM_PATTERNS, RamAmount, StorageMode, WRITE_PATTERNS, build_specs,
    estimate, estimate_line, memory_lines, preset_of_name,
};
use provider::{DemoProvider, GpuInfo, HostInfo, RealProvider, StabilityProvider, TargetKind};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Id of the confirmation the Start button opens.
/// How long tests wait for a recorder that was asked to start recording.
const RECORDER_WAIT: Duration = Duration::from_secs(10);

const CONFIRM_ID: &str = "stability-start";
/// Width of the left column (checklist and controls).
const LEFT_WIDTH: f32 = 430.0;
/// The graph sync group of the live panel.
const SYNC: &str = "stability-graphs";
/// Finished rows shown before "Show all".
const FINISHED_VISIBLE: usize = 8;

/// What a storage target check is for.
#[derive(Debug, Clone, PartialEq)]
struct TargetCheck {
    path: String,
    mode: StorageMode,
    result: Reading<TargetKind>,
}

/// The Stability view.
pub struct StabilityView {
    provider: Option<Arc<dyn StabilityProvider>>,
    host: Async<HostInfo>,
    gpus: Async<Reading<Vec<GpuInfo>>>,
    gpus_requested: bool,
    plan: Plan,
    defaults_applied: bool,
    start_recording_too: bool,
    check: Async<TargetCheck>,
    /// The Start button was pressed and the view waits for the storage check before it asks.
    awaiting_check: bool,
    last_check: Option<TargetCheck>,
    pending: Option<Vec<TestSpec>>,
    pending_record: bool,
    /// Tests waiting for the recorder to report that it records, so `TestStarted` is not lost.
    awaiting_recorder: Option<(Vec<TestSpec>, Instant)>,
    problems: Vec<String>,
    seed: Vec<TestResult>,
    seeded: bool,
    expanded: BTreeSet<String>,
    show_all_finished: bool,
    offline_open: bool,
    started_total: usize,
    /// The test the Incident view suggested, shown above the checklist until dismissed.
    suggestion: Option<Suggestion>,
    /// A finished run whose "Compare in Results" button was pressed this frame.
    compare_run: Option<TestRunId>,
}

/// A suggested test taken from the shell's hand-off, and what could be done with it.
struct Suggestion {
    handoff: StabilityHandoff,
    /// `Some(why)` when the test does not belong to this checklist and nothing was preselected.
    elsewhere: Option<String>,
}

impl Default for StabilityView {
    fn default() -> Self {
        Self {
            provider: None,
            host: Async::default(),
            gpus: Async::default(),
            gpus_requested: false,
            plan: Plan::default(),
            defaults_applied: false,
            start_recording_too: true,
            check: Async::default(),
            awaiting_check: false,
            last_check: None,
            pending: None,
            pending_record: false,
            awaiting_recorder: None,
            problems: Vec::new(),
            seed: Vec::new(),
            seeded: false,
            expanded: BTreeSet::new(),
            show_all_finished: false,
            offline_open: false,
            started_total: 0,
            suggestion: None,
            compare_run: None,
        }
    }
}

impl std::fmt::Debug for StabilityView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StabilityView").field("plan", &self.plan).finish_non_exhaustive()
    }
}

/// Read-only facts the left column draws from.
struct LeftFacts<'a> {
    t: Tokens,
    host: Option<&'a HostInfo>,
    gpus: Option<&'a Reading<Vec<GpuInfo>>>,
    gpus_loading: bool,
    check: Option<&'a TargetCheck>,
    prefs: UnitPrefs,
}

/// What the left column asks the view to do after drawing.
#[derive(Default)]
struct LeftEvents {
    check_target: bool,
    wants_gpus: bool,
    offline: bool,
    start: bool,
}

fn card<R>(ui: &mut Ui, t: &Tokens, active: bool, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(t.bg_raised)
        .stroke(Stroke::new(1.0, if active { t.accent } else { t.line }))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A drag value whose accessible name is the label drawn before it.
fn ldrag(ui: &mut Ui, label: &str, dv: egui::DragValue<'_>) -> egui::Response {
    let l = ui.label(label);
    ui.add(dv).labelled_by(l.id)
}

/// A combo box whose accessible name is the label drawn before it.
fn lcombo(ui: &mut Ui, salt: &str, label: &str, text: &str, add: impl FnOnce(&mut Ui)) {
    let l = ui.label(label);
    egui::ComboBox::from_id_salt(salt).selected_text(text.to_string()).show_ui(ui, add).response.labelled_by(l.id);
}

fn legend_dot(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn sample_of(h: &Histories, id: &str, from: i64, to: i64) -> Reading<(Vec<GraphPoint>, bool)> {
    let w = h.window_info(id, from, to);
    if w.points.is_empty() {
        return Reading::Unavailable(Missing::not_present(format!("{id} is not recorded on this machine")));
    }
    if w.points.iter().all(|p| p.v.is_none()) {
        let why = w.points.iter().find_map(|p| p.why).unwrap_or(Unavailable::NotSampled);
        return Reading::Unavailable(Missing::new(why));
    }
    Reading::new((w.points, w.coarse))
}

/// One series of a graph: the candidate metric ids (the first that exists wins), its label and colour.
struct SeriesSpec {
    label: &'static str,
    ids: Vec<String>,
    kind: SeriesKind,
}

struct GraphGroup {
    title: &'static str,
    unit: Unit,
    series: Vec<SeriesSpec>,
}

fn graph_groups(h: &Histories) -> Vec<GraphGroup> {
    let s = |label, ids: &[&str], kind| SeriesSpec { label, ids: ids.iter().map(|i| (*i).to_string()).collect(), kind };
    let rapl = {
        // Package domains only: the core, uncore and DRAM sub-domains are parts of a package, and on AMD the "core"
        // domain is a single core's counter.
        let mut ids = h.ids_matching("cpu.rapl.package", ".power");
        if ids.is_empty() {
            ids.push("cpu.rapl.package_0.power".to_string());
        }
        ids
    };
    vec![
        GraphGroup {
            title: "Temperature",
            unit: Unit::Celsius,
            series: vec![
                s(
                    "CPU package",
                    &["cpu.package.0.temp", "cpu.package.0.tctl", "hwmon.k10temp.tctl", "hwmon.coretemp.package_id_0"],
                    SeriesKind::Temperature,
                ),
                s("GPU", &["gpu.0.temp", "gpu.0.temp_junction"], SeriesKind::Gpu),
            ],
        },
        GraphGroup {
            title: "Power",
            unit: Unit::Watts,
            series: vec![
                SeriesSpec { label: "CPU package", ids: rapl, kind: SeriesKind::Power },
                s("GPU", &["gpu.0.power"], SeriesKind::Gpu),
            ],
        },
        GraphGroup {
            title: "Clocks",
            unit: Unit::Hertz,
            series: vec![
                s("CPU core 0", &["cpu.core.0.freq"], SeriesKind::Cpu),
                s("GPU core", &["gpu.0.clock.core"], SeriesKind::Gpu),
                s("GPU memory", &["gpu.0.clock.mem"], SeriesKind::Vram),
            ],
        },
        GraphGroup {
            title: "Throttling",
            unit: Unit::Count,
            series: vec![s("CPU thermal throttle events", &["thermal.throttle.core.count"], SeriesKind::Fan)],
        },
    ]
}

/// Words for a lane's phase, never raw engine text.
fn phase_text(lane: &RunningTest) -> String {
    if lane.stopping { "stopping".to_string() } else { sanitize_inline(&lane.phase, 60) }
}

impl StabilityView {
    /// The plan being edited.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    fn env(&self, ctx: &ViewCtx<'_>) -> Option<Env> {
        let host = self.host.value()?;
        Some(Env {
            host: host.facts.clone(),
            default_workers: ctx.state.settings.test_default_workers,
            memory_margin_percent: ctx.state.settings.test_memory_margin_percent,
            vram_total: ctx.services.histories.latest("gpu.0.vram.total").into_value().map(|v| v.max(0.0) as u64),
        })
    }

    fn installed_memory(&self) -> Reading<u64> {
        match self.host.value() {
            Some(h) => match h.facts.mem_total {
                Some(t) => Reading::new(t),
                None => Reading::Unavailable(Missing::error("MemTotal could not be read")),
            },
            None => Reading::not_sampled(),
        }
    }

    /// The storage target of the plan as it is now: the path and the mode a check has to match.
    fn current_target(&self) -> (String, StorageMode) {
        match self.plan.storage.mode {
            StorageMode::ReadVerify => (self.plan.storage.read_path.clone(), StorageMode::ReadVerify),
            StorageMode::WriteTest => (self.plan.storage.write_dir.clone(), StorageMode::WriteTest),
        }
    }

    /// `true` when `c` is the check of the plan's current target (a check of an earlier path or mode says
    /// nothing about this one).
    fn check_is_current(&self, c: &TargetCheck) -> bool {
        let (path, mode) = self.current_target();
        c.path == path && c.mode == mode
    }

    fn begin_check(&mut self, ctx: &ViewCtx<'_>) {
        let Some(p) = self.provider.clone() else { return };
        let (path, mode) = self.current_target();
        if path.trim().is_empty() {
            return;
        }
        self.check.start(&ctx.services.jobs, "stability-target-check", move |_| {
            let result = p.check_target(&path);
            Ok(TargetCheck { path, mode, result })
        });
    }

    /// The problem with a checked target for its mode, if any.
    fn target_problem(c: &TargetCheck) -> Option<String> {
        match (&c.result, c.mode) {
            (Reading::Unavailable(m), _) => Some(format!(
                "Storage: {} ({})",
                describe_missing(m, &StateHints::thing("the target")).words,
                sanitize_inline(&m.detail, 120)
            )),
            (Reading::Value(TargetKind::Directory), StorageMode::ReadVerify) => {
                Some("Storage: read verification needs a file or a device, but this is a directory.".to_string())
            }
            (Reading::Value(TargetKind::File(_) | TargetKind::Device), StorageMode::WriteTest) => {
                Some("Storage: the write test needs a directory for its temporary file.".to_string())
            }
            (Reading::Value(TargetKind::File(0)), StorageMode::ReadVerify) => {
                Some("Storage: the file is empty, so there is nothing to verify.".to_string())
            }
            _ => None,
        }
    }

    fn open_confirm(&mut self, ctx: &mut ViewCtx<'_>, specs: Vec<TestSpec>, env: &Env) {
        let mut lines = Vec::new();
        for s in &specs {
            let dur =
                s.duration_limit.map_or("until its work is done".to_string(), |d| format_seconds(d.as_secs_f64()));
            let mut extra = String::new();
            if let Some(w) = s.budget.workers {
                extra.push_str(&format!(" workers={w}"));
            }
            if let Some(d) = s.budget.disk_bytes {
                extra.push_str(&format!(" disk-cap={}", format_bytes(d as f64)));
            }
            if s.stop.on_first_error {
                extra.push_str(" stop-on-first-error");
            }
            if let Some(n) = s.stop.max_errors {
                extra.push_str(&format!(" max-errors={n}"));
            }
            if let Some(c) = s.stop.max_temp_c {
                extra.push_str(&format!(" max-temp={c:.0}C"));
            }
            lines.push(format!("{}  [{}]  {dur}{extra}", sanitize_inline(&s.name, 60), s.kind.name()));
            lines.extend(memory_lines(s, env));
            if let Some(p) = s.params.get("dir").and_then(|v| v.as_str()) {
                lines.push(format!("    writes a temporary file in {}", sanitize_inline(p, 120)));
            }
            if let Some(p) = s.params.get("path").and_then(|v| v.as_str()) {
                lines.push(format!("    reads {} (read-only)", sanitize_inline(p, 120)));
            }
        }
        let writes = specs.iter().any(|s| s.kind == TestKind::StorageWrite);
        let heavy = specs.iter().any(|s| matches!(s.kind, TestKind::CpuStress | TestKind::Ram | TestKind::GpuCompute));
        let mut summary = format!(
            "{} test{} will start now and run in this window's process as your user. ",
            specs.len(),
            if specs.len() == 1 { "" } else { "s" }
        );
        if heavy {
            summary.push_str(
                "The machine will be heavily loaded and may become slow; Stop all (Ctrl+.) ends every test. ",
            );
        }
        if specs.iter().any(|s| s.kind == TestKind::GpuCompute && s.params["mode"] == "heat") {
            summary.push_str("GPU heat stress targets full load without checking calculations. Selected temperature limits require a working sensor. ");
        }
        if writes {
            summary.push_str("The write test wears flash storage in proportion to what it writes. ");
        }
        summary.push_str("No password prompt follows.");
        ctx.confirm(ConfirmRequest {
            id: CONFIRM_ID.into(),
            title: "Start stability tests?".into(),
            summary,
            command: Some(lines.join("\n")),
            password: PasswordPrompt::None,
            confirm_label: "Start tests".into(),
            destructive: false,
        });
        self.pending = Some(specs);
    }

    /// Takes a test suggested by another view ([`crate::state::AppState::suggest_test`]) and preselects what
    /// fits the checklist. Nothing starts: the user still presses Start and confirms.
    fn take_suggestion(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(handoff) = ctx.state.stability_request.take() else { return };
        let elsewhere = match self.plan.for_suggestion(&handoff.spec) {
            Ok(plan) => {
                self.plan = plan;
                self.last_check = None;
                None
            }
            Err(why) => Some(why),
        };
        self.suggestion = Some(Suggestion { handoff, elsewhere });
    }

    fn suggestion_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let Some(s) = &self.suggestion else { return };
        let t = ctx.tokens();
        let mut dismiss = false;
        let mut open_moose = false;
        card(ui, &t, true, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("Suggested: {}", sanitize_inline(&s.handoff.spec.name, 100))).strong());
                if ui.small_button("Dismiss").clicked() {
                    dismiss = true;
                }
            });
            ui.label(sanitize_inline(&s.handoff.rationale, 400));
            if !s.handoff.for_findings.is_empty() {
                caption(ui, format!("Would narrow down: {}", s.handoff.for_findings.join("; ")));
            }
            match &s.elsewhere {
                None => {
                    caption(ui, "Prepared below. Nothing has started: review the options, then press Start.");
                }
                Some(why) => {
                    ui.label(sanitize_inline(why, 200));
                    if matches!(s.handoff.spec.kind, TestKind::GpuStress | TestKind::GpuMooseBench)
                        && ui.button("Open Hypsi Bench").clicked()
                    {
                        open_moose = true;
                    }
                }
            }
        });
        ui.add_space(theme::SPACE / 2.0);
        if open_moose {
            ctx.navigate(ViewId::MooseBench);
        }
        if dismiss {
            self.suggestion = None;
        }
    }

    fn launch(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(specs) = self.pending.take() else { return };
        let recording = matches!(ctx.services.recorder.status(), RecorderStatus::Recording { .. });
        if self.pending_record && !recording {
            // The tests start once the recorder says it records: a test that begins first writes its
            // `TestStarted` record before the session exists, and the timeline would never know it.
            ctx.request(AppAction::StartRecording);
            ctx.toast_info("Starting the recording, then the tests");
            self.awaiting_recorder = Some((specs, Instant::now()));
            return;
        }
        self.start_now(ctx, specs);
    }

    fn start_now(&mut self, ctx: &mut ViewCtx<'_>, specs: Vec<TestSpec>) {
        ctx.services.tests.start_all(&ctx.services.slow_jobs, specs.clone());
        self.started_total += specs.len();
        ctx.toast_info(format!("Starting {} test{}", specs.len(), if specs.len() == 1 { "" } else { "s" }));
    }

    /// Starts the tests that wait for the recorder as soon as it records, or after [`RECORDER_WAIT`] / when
    /// it cannot be reached, saying that they run without a timeline.
    fn release_after_recorder(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some((_, since)) = &self.awaiting_recorder else { return };
        let status = ctx.services.recorder.status();
        let recording = matches!(status, RecorderStatus::Recording { .. });
        let gave_up = since.elapsed() >= RECORDER_WAIT || matches!(status, RecorderStatus::Unreachable { .. });
        if !recording && !gave_up {
            return;
        }
        if let Some((specs, _)) = self.awaiting_recorder.take() {
            if !recording {
                ctx.toast_warn("The recorder did not start recording: the tests run, but not on the timeline.");
            }
            self.start_now(ctx, specs);
        }
    }

    // ---- left column ---------------------------------------------------------------------------------

    fn presets_row(&mut self, ui: &mut Ui, t: &Tokens) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.spacing_mut().button_padding.x = 6.0;
            for p in PresetChoice::ALL {
                let selected = self.plan.preset == p;
                let text = RichText::new(p.label()).color(if selected { t.bg_window } else { t.text });
                let b = egui::Button::new(text)
                    .fill(if selected { t.accent } else { t.bg_raised })
                    .stroke(Stroke::new(1.0, if selected { t.accent } else { t.line }));
                if ui.add(b).on_hover_text(p.describe()).clicked() {
                    self.plan.apply_preset(p);
                }
            }
        });
    }

    fn checklist(&mut self, ui: &mut Ui, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        for c in Component::ALL {
            let on = self.plan.has(c);
            card(ui, &f.t, on, |ui| {
                ui.horizontal(|ui| {
                    let mut tick = on;
                    if ui.checkbox(&mut tick, RichText::new(c.label()).strong()).changed() {
                        if tick {
                            self.plan.enabled.insert(c);
                            if matches!(c, Component::Gpu | Component::Vram) {
                                ev.wants_gpus = true;
                            }
                        } else {
                            self.plan.enabled.remove(&c);
                        }
                    }
                    caption(ui, c.blurb());
                });
                if self.plan.has(c) {
                    ui.add_space(theme::SPACE);
                    ui.indent(("opts", c.label()), |ui| self.options(ui, c, f, ev));
                }
            });
            ui.add_space(theme::SPACE);
        }
    }

    fn options(&mut self, ui: &mut Ui, c: Component, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        match c {
            Component::Cpu => self.cpu_options(ui, f),
            Component::Ram => self.ram_options(ui, f, ev),
            Component::Storage => self.storage_options(ui, f, ev),
            Component::Gpu => self.gpu_options(ui, f),
            Component::Vram => self.vram_options(ui, f),
        }
    }

    fn cpu_options(&mut self, ui: &mut Ui, f: &LeftFacts<'_>) {
        let logical = f.host.map_or(256, |h| h.facts.logical_cpus.max(1));
        let o = &mut self.plan.cpu;
        ui.label(RichText::new("Kernels").color(f.t.text_dim));
        ui.horizontal_wrapped(|ui| {
            for k in hypsicare_engines::cpu::KernelKind::ALL {
                let mut on = o.kernels.contains(&k);
                if ui.checkbox(&mut on, k.name()).changed() {
                    if on {
                        o.kernels.insert(k);
                    } else {
                        o.kernels.remove(&k);
                    }
                }
            }
        });
        ui.horizontal(|ui| {
            lcombo(ui, "cpu-ws", "Working set", o.working_set.name(), |ui| {
                for w in [WorkingSet::Small, WorkingSet::Medium, WorkingSet::Large, WorkingSet::Blend] {
                    ui.selectable_value(&mut o.working_set, w, w.name());
                }
            });
            lcombo(ui, "cpu-mode", "Mode", o.mode.label(), |ui| {
                for m in CpuMode::ALL {
                    ui.selectable_value(&mut o.mode, m, m.label());
                }
            });
        });
        if o.mode == CpuMode::Burst {
            ui.horizontal(|ui| {
                ldrag(ui, "Load", egui::DragValue::new(&mut o.burst_load_s).range(1..=3600).suffix(" s"));
                ldrag(ui, "Idle", egui::DragValue::new(&mut o.burst_idle_s).range(1..=3600).suffix(" s"));
            });
        }
        ui.horizontal(|ui| {
            let tl = ui.label("Threads");
            let mut n = o.threads.unwrap_or(0);
            let r = ui
                .add(
                    egui::DragValue::new(&mut n)
                        .range(0..=logical)
                        .custom_formatter(|v, _| if v < 0.5 { "auto".to_string() } else { format!("{v:.0}") })
                        .custom_parser(|s| {
                            if s.trim().eq_ignore_ascii_case("auto") { Some(0.0) } else { s.trim().parse().ok() }
                        }),
                )
                .labelled_by(tl.id);
            if r.changed() {
                o.threads = (n > 0).then_some(n);
            }
            caption(ui, format!("of {logical} logical CPUs; auto uses the configured default"));
        });
    }

    fn ram_options(&mut self, ui: &mut Ui, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        let o = &mut self.plan.ram;
        ui.horizontal(|ui| {
            let al = ui.label("Amount");
            let mut percent = matches!(o.amount, RamAmount::PercentOfAvailable(_));
            let label = if percent { "% of available" } else { "GiB" };
            egui::ComboBox::from_id_salt("ram-amount-kind")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    if ui.selectable_value(&mut percent, true, "% of available").clicked() {
                        o.amount = RamAmount::PercentOfAvailable(25.0);
                    }
                    if ui.selectable_value(&mut percent, false, "GiB").clicked() {
                        o.amount = RamAmount::Gib(4.0);
                    }
                })
                .response
                .labelled_by(al.id);
            match &mut o.amount {
                RamAmount::PercentOfAvailable(p) => {
                    ui.add(egui::DragValue::new(p).range(1.0..=90.0).speed(0.5).suffix(" %")).labelled_by(al.id);
                }
                RamAmount::Gib(g) => {
                    ui.add(egui::DragValue::new(g).range(0.25..=4096.0).speed(0.25).suffix(" GiB")).labelled_by(al.id);
                }
            }
        });
        let total = f.host.and_then(|h| h.facts.mem_total);
        caption(
            ui,
            match total {
                Some(t) => {
                    format!("{} installed; the configured safety margin always stays free.", format_bytes(t as f64))
                }
                None => "Installed memory not read yet.".to_string(),
            },
        );
        egui::CollapsingHeader::new(format!("Patterns ({} of {})", o.patterns.len(), RAM_PATTERNS.len()))
            .id_salt("ram-patterns")
            .default_open(false)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (i, p) in RAM_PATTERNS.iter().enumerate() {
                        let mut on = o.patterns.contains(&i);
                        if ui.checkbox(&mut on, p.name()).changed() {
                            if on {
                                o.patterns.insert(i);
                            } else {
                                o.patterns.remove(&i);
                            }
                        }
                    }
                });
            });
        ui.horizontal(|ui| {
            let mut limit = o.passes.is_some();
            let sa = ui.checkbox(&mut limit, "Stop after");
            if sa.changed() {
                o.passes = limit.then_some(1);
            }
            if let Some(p) = &mut o.passes {
                ui.add(egui::DragValue::new(p).range(1..=1000).suffix(" passes")).labelled_by(sa.id);
            } else {
                caption(ui, "passes: runs until the duration ends");
            }
        });
        ui.checkbox(&mut o.mlock, "Lock pages in RAM (mlock)")
            .on_hover_text("Stops the kernel from swapping the tested pages out. Needs a sufficient memlock limit; the test says if it could not lock.");
        ev.offline |= ui.link("When to use an offline memory test").clicked();
    }

    fn storage_options(&mut self, ui: &mut Ui, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        let default_dir = f.host.map(|h| h.default_write_dir.display().to_string());
        let o = &mut self.plan.storage;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut o.mode, StorageMode::ReadVerify, "Read verify");
            ui.selectable_value(&mut o.mode, StorageMode::WriteTest, "Write test (bounded temporary file)");
        });
        match o.mode {
            StorageMode::ReadVerify => {
                ui.horizontal(|ui| {
                    ui.label("File or device");
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut o.read_path)
                            .desired_width(190.0)
                            .hint_text("/path/to/file-or-device"),
                    );
                    ev.check_target |= r.lost_focus() && !o.read_path.trim().is_empty();
                });
                ui.horizontal(|ui| {
                    ldrag(
                        ui,
                        "Read at most",
                        egui::DragValue::new(&mut o.read_limit_mib).range(1..=1_048_576).suffix(" MiB"),
                    );
                });
                caption(ui, "Reads every block twice and compares. Nothing is written.");
            }
            StorageMode::WriteTest => {
                if o.write_dir.is_empty()
                    && let Some(d) = default_dir
                {
                    o.write_dir = d;
                }
                ui.horizontal(|ui| {
                    ui.label("Directory");
                    let r =
                        ui.add(egui::TextEdit::singleline(&mut o.write_dir).desired_width(230.0).hint_text("/var/tmp"));
                    ev.check_target |= r.lost_focus() && !o.write_dir.trim().is_empty();
                });
                ui.horizontal(|ui| {
                    ldrag(ui, "Cap", egui::DragValue::new(&mut o.write_cap_mib).range(1..=65_536).suffix(" MiB"));
                    caption(ui, "the temporary file never grows beyond this");
                });
                ui.horizontal_wrapped(|ui| {
                    for (i, p) in WRITE_PATTERNS.iter().enumerate() {
                        let mut on = o.write_patterns.contains(&i);
                        if ui.checkbox(&mut on, p.name()).changed() {
                            if on {
                                o.write_patterns.insert(i);
                            } else {
                                o.write_patterns.remove(&i);
                            }
                        }
                    }
                });
                let patterns = o.write_patterns.len() as u64;
                caption(
                    ui,
                    format!(
                        "Writes {} in total ({} x {patterns} pattern{}), then deletes the file. /tmp is often RAM: pick a directory on the disk to test.",
                        format_bytes(((o.write_cap_mib * patterns) << 20) as f64),
                        format_bytes((o.write_cap_mib << 20) as f64),
                        if patterns == 1 { "" } else { "s" }
                    ),
                );
            }
        }
        if let Some(c) = f.check {
            let current = match o.mode {
                StorageMode::ReadVerify => c.path.trim() == o.read_path.trim() && c.mode == StorageMode::ReadVerify,
                StorageMode::WriteTest => c.path.trim() == o.write_dir.trim() && c.mode == StorageMode::WriteTest,
            };
            if current {
                match (&c.result, Self::target_problem(c)) {
                    (Reading::Unavailable(m), _) => {
                        state_label(ui, &describe_missing(m, &StateHints::thing("this path")));
                    }
                    (Reading::Value(k), None) => {
                        caption(
                            ui,
                            match k {
                                TargetKind::File(n) => format!("A file of {}.", format_bytes(*n as f64)),
                                TargetKind::Device => "A block device that you can read.".to_string(),
                                TargetKind::Directory => "A directory.".to_string(),
                            },
                        );
                    }
                    (_, Some(p)) => {
                        ui.label(RichText::new(p).color(f.t.warn));
                    }
                }
            }
        }
    }

    fn gpu_status(ui: &mut Ui, f: &LeftFacts<'_>) {
        match f.gpus {
            None => {
                ui.horizontal(|ui| {
                    if f.gpus_loading {
                        ui.spinner();
                    }
                    caption(ui, "Looking for graphics adapters");
                });
            }
            Some(Reading::Unavailable(m)) => {
                state_label(ui, &describe_missing(m, &StateHints::thing("a graphics adapter")));
            }
            Some(Reading::Value(list)) => match list.iter().find(|g| !g.is_software()) {
                Some(g) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Runs on");
                        ui.label(RichText::new(sanitize_inline(&g.name, 60)).strong());
                        match &g.driver {
                            Reading::Value(d) => {
                                caption(ui, format!("driver {}", sanitize_inline(d, 40)));
                            }
                            Reading::Unavailable(m) => {
                                state_label(ui, &describe_missing(m, &StateHints::thing("the driver version")));
                            }
                        }
                    });
                }
                None => {
                    ui.label(
                        RichText::new("Only a software renderer was found: the GPU tests need a hardware GPU and will report that they could not run.")
                            .color(f.t.warn),
                    );
                }
            },
        }
    }

    fn gpu_options(&mut self, ui: &mut Ui, f: &LeftFacts<'_>) {
        Self::gpu_status(ui, f);
        let o = &mut self.plan.gpu;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut o.mode, ComputeMode::Burst, "Burst");
            ui.selectable_value(&mut o.mode, ComputeMode::Sustained, "Sustained");
            ui.selectable_value(&mut o.mode, ComputeMode::Heat, "Heat stress");
        });
        if o.mode == ComputeMode::Heat {
            caption(
                ui,
                "Continuous floating-point load for the selected duration. This mode generates heat without checking calculations. VRAM tests share the GPU.",
            );
            return;
        }
        ui.horizontal(|ui| {
            let wl = ui.label("Workload");
            let name = |w: ComputeWorkload| match w {
                ComputeWorkload::Hash => "Hash chain",
                ComputeWorkload::ModMul => "Modular arithmetic",
                ComputeWorkload::MatMul => "Matrix multiply",
                ComputeWorkload::All => "All three",
            };
            egui::ComboBox::from_id_salt("gpu-workload")
                .selected_text(name(o.workload))
                .show_ui(ui, |ui| {
                    for w in
                        [ComputeWorkload::All, ComputeWorkload::Hash, ComputeWorkload::ModMul, ComputeWorkload::MatMul]
                    {
                        ui.selectable_value(&mut o.workload, w, name(w));
                    }
                })
                .response
                .labelled_by(wl.id);
        });
        caption(
            ui,
            if o.mode == ComputeMode::Sustained {
                "Repeats for the selected duration and checks results against a CPU reference."
            } else {
                "Checks each result against a CPU reference."
            },
        );
    }

    fn vram_options(&mut self, ui: &mut Ui, f: &LeftFacts<'_>) {
        Self::gpu_status(ui, f);
        let o = &mut self.plan.vram;
        ui.horizontal(|ui| {
            let mut auto = o.mib.is_none();
            let ac = ui.checkbox(&mut auto, "Automatic amount");
            if ac.changed() {
                o.mib = if auto { None } else { Some(512) };
            }
            if let Some(m) = &mut o.mib {
                ui.add(egui::DragValue::new(m).range(16..=262_144).suffix(" MiB")).labelled_by(ac.id);
            } else {
                caption(ui, "up to 1 GiB and 80 % of the installed VRAM");
            }
        });
        ui.horizontal(|ui| {
            ldrag(ui, "Passes", egui::DragValue::new(&mut o.passes).range(1..=100));
        });
    }

    fn globals(&mut self, ui: &mut Ui, f: &LeftFacts<'_>) {
        let g = &mut self.plan.globals;
        ui.horizontal(|ui| {
            ldrag(ui, "Duration", egui::DragValue::new(&mut g.duration_min).range(1..=1440).suffix(" min"));
            caption(ui, "of the open-ended tests");
        });
        ui.checkbox(&mut g.stop_on_first_error, "Stop on first error");
        ui.horizontal(|ui| {
            let mut on = g.temp_limit_c.is_some();
            let tc = ui.checkbox(&mut on, "Temperature limit");
            if tc.changed() {
                g.temp_limit_c = on.then_some(90.0);
            }
            if let Some(c) = &mut g.temp_limit_c {
                ui.add(egui::DragValue::new(c).range(40.0..=115.0).suffix(" \u{b0}C")).labelled_by(tc.id);
            }
        });
        caption(
            ui,
            "Stops CPU and RAM tests at the CPU sensor and GPU compute and VRAM tests at the GPU core sensor. \
             Storage tests are not covered.",
        );
        if let Some(h) = f.host {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(RichText::new("CPU sensor:").color(f.t.text_faint));
                reading_value(ui, &h.temperature, Unit::Celsius, f.prefs, &StateHints::thing("CPU temperature sensor"));
            });
            if g.temp_limit_c.is_some() && h.temperature.is_unavailable() {
                ui.label(
                    RichText::new(
                        "The limit is not enforced for CPU and RAM tests: there is no CPU temperature sensor to watch.",
                    )
                    .color(f.t.warn),
                );
            }
        }
        ui.horizontal(|ui| {
            let mut on = g.max_errors.is_some();
            let me = ui.checkbox(&mut on, "Max errors");
            if me.changed() {
                g.max_errors = on.then_some(10);
            }
            if let Some(n) = &mut g.max_errors {
                ui.add(egui::DragValue::new(n).range(1..=1_000_000)).labelled_by(me.id);
            }
        });
    }

    fn footer(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        let env = self.env(ctx);
        let rec = ctx.services.recorder.status();
        let specs = env.as_ref().map(|e| build_specs(&self.plan, e));
        ui.add_space(theme::SPACE);
        match (&env, &specs) {
            (Some(e), Some(Ok(s))) => {
                let est = estimate(s, e);
                ui.label(RichText::new(estimate_line(&est, &e.host)).strong());
                if est.engine.threads > e.host.logical_cpus {
                    caption(ui, "More threads than logical CPUs: the tests share cores.");
                }
                for b in &est.blockers {
                    ui.label(RichText::new(sanitize_inline(b, 160)).color(f.t.crit));
                }
                for n in est.engine.notes.iter().filter(|n| !n.starts_with("would not run")).take(2) {
                    caption(ui, sanitize_inline(n, 160));
                }
            }
            (Some(_), Some(Err(why))) => {
                for w in why {
                    ui.label(RichText::new(w).color(f.t.warn));
                }
            }
            _ => {
                caption(ui, "Reading this machine's facts\u{2026}");
            }
        }
        for p in &self.problems {
            ui.label(RichText::new(sanitize_inline(p, 200)).color(f.t.crit));
        }
        match &rec {
            RecorderStatus::NotRecording => {
                ui.checkbox(&mut self.start_recording_too, "Start recording too").on_hover_text(
                    "Saves the sensors, events and these tests in a recording you can review later. The recording keeps going when you close this window; a shutdown ends it.",
                );
            }
            RecorderStatus::Unreachable { reason } => {
                ui.label(
                    RichText::new(format!(
                        "Recorder unreachable: these tests will not be recorded ({})",
                        sanitize_inline(reason, 80)
                    ))
                    .size(theme::SIZE_CAPTION)
                    .color(f.t.info),
                );
            }
            RecorderStatus::Recording { .. } => {
                caption(ui, "Recording: the tests will appear on the timeline.");
            }
        }
        let n = self.plan.enabled.len();
        let ready = matches!(&specs, Some(Ok(_)))
            && env
                .as_ref()
                .zip(specs.as_ref().and_then(|s| s.as_ref().ok()))
                .is_some_and(|(e, s)| estimate(s, e).blockers.is_empty())
            && !self.awaiting_check
            && self.pending.is_none();
        let label = format!("Start {n} test{}", if n == 1 { "" } else { "s" });
        let b = egui::Button::new(RichText::new(label).strong().color(f.t.bg_window))
            .fill(f.t.accent)
            .min_size(egui::vec2(ui.available_width(), 30.0));
        ev.start |= ui.add_enabled(ready, b).clicked();
    }

    // ---- right column --------------------------------------------------------------------------------

    fn run_header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let n = ctx.services.tests.running().len();
        ui.horizontal(|ui| {
            section_heading(ui, "Live run");
            caption(ui, if n == 0 { "nothing running".to_string() } else { format!("{n} running") });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let t = ctx.tokens();
                let b = egui::Button::new(RichText::new("Stop all").color(if n > 0 { t.crit } else { t.text_faint }));
                if ui.add_enabled(n > 0, b).on_hover_text("Stops every running test (Ctrl+.)").clicked() {
                    ctx.request(AppAction::StopAllTests);
                }
            });
        });
    }

    fn lane(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, lane: &RunningTest, stop: &mut Vec<TestRunId>) {
        let t = ctx.tokens();
        let now = ctx.now_ms();
        let installed = self.installed_memory();
        card(ui, &t, true, |ui| {
            ui.push_id(&lane.run.0, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(sanitize_inline(&lane.name, 60)).strong());
                    caption(ui, phase_text(lane));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let b = egui::Button::new("Stop");
                        if ui.add_enabled(!lane.stopping, b).on_hover_text("Stops this test").clicked() {
                            stop.push(lane.run.clone());
                        }
                        caption(ui, lanes::elapsed_text(lane, now));
                    });
                });
                let bar = egui::ProgressBar::new(lane.fraction.unwrap_or(0.0)).desired_height(10.0).fill(t.accent_2);
                let bar = if lane.fraction.is_some() { bar.show_percentage() } else { bar };
                let bar = if lane.fraction.is_none() { bar.animate(true) } else { bar };
                ui.add(bar);
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    let ec = if lane.errors > 0 { t.crit } else { t.text_dim };
                    ui.label(RichText::new(format!("Errors {}", lane.errors)).color(ec).strong());
                    ui.label(RichText::new("\u{b7}").color(t.text_faint));
                    match lanes::time_to_first_error(lane) {
                        Some(s) => ui.label(
                            RichText::new(format!("first error after {}", format_seconds(s as f64))).color(t.crit),
                        ),
                        None => ui.label(RichText::new("time to first error: none so far").color(t.text_dim)),
                    };
                    for (k, v) in lanes::lane_rates(lane) {
                        ui.label(RichText::new("\u{b7}").color(t.text_faint));
                        ui.label(RichText::new(format!("{k} {v}")).color(t.text_dim));
                    }
                });
                if let Some(m) = &lane.last_mismatch {
                    ui.label(
                        RichText::new(format!("latest mismatch: {}", sanitize_inline(m, 100))).color(t.crit).size(theme::SIZE_CAPTION),
                    );
                }
                if lane.kind == TestKind::Ram {
                    match lanes::live_coverage_sentence(lane, &installed) {
                        Some(s) => {
                            ui.label(RichText::new(s).color(t.text));
                        }
                        None => {
                            ui.label(
                                RichText::new("coverage: waiting for the first region to be tested; memory not accessible while Linux is running cannot be tested by this test")
                                    .color(t.text_faint),
                            );
                        }
                    }
                    if ui.link("When to use an offline memory test").clicked() {
                        self.offline_open = !self.offline_open;
                    }
                }
            });
        });
    }

    fn offline_panel(&mut self, ui: &mut Ui, t: &Tokens) {
        if !self.offline_open {
            return;
        }
        card(ui, t, false, |ui| {
            ui.horizontal(|ui| {
                section_heading(ui, "When to use an offline memory test");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Close").clicked() {
                        self.offline_open = false;
                    }
                });
            });
            ui.label(OFFLINE_TESTING_GUIDANCE);
        });
        ui.add_space(theme::SPACE);
    }

    fn finished_row(&mut self, ui: &mut Ui, t: &Tokens, res: &TestResult, installed: &Reading<u64>, demo: bool) {
        let key = res.run.0.clone();
        let open = self.expanded.contains(&key);
        card(ui, t, false, |ui| {
            ui.push_id(&key, |ui| {
                ui.horizontal(|ui| {
                    let arrow = if open { "Hide" } else { "Details" };
                    ui.label(RichText::new(sanitize_inline(&res.spec.name, 60)).strong());
                    if demo {
                        caption(ui, "demo data");
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !demo
                            && ui
                                .small_button("Compare in Results")
                                .on_hover_text("Opens Results with this run picked; pick a second run to compare")
                                .clicked()
                        {
                            self.compare_run = Some(res.run.clone());
                        }
                        if ui.small_button(arrow).clicked() {
                            if open {
                                self.expanded.remove(&key);
                            } else {
                                self.expanded.insert(key.clone());
                            }
                        }
                        let dur = (res.ended.wall_ms - res.started.wall_ms).max(0) as f64 / 1000.0;
                        caption(ui, format!("{} \u{b7} {}", format_utc_clock(res.ended.wall_ms), format_seconds(dur)));
                    });
                });
                verdict_chip(ui, &res.verdict);
                if res.spec.kind == TestKind::Ram {
                    ui.label(RichText::new(lanes::finished_coverage_sentence(res, installed)).color(t.text_dim));
                    if ui.link("When to use an offline memory test").clicked() {
                        self.offline_open = !self.offline_open;
                    }
                }
                if open {
                    ui.add_space(theme::SPACE);
                    self.finished_details(ui, t, res);
                }
            });
        });
        ui.add_space(theme::SPACE);
    }

    fn finished_details(&self, ui: &mut Ui, t: &Tokens, res: &TestResult) {
        let errors = match &res.verdict {
            Verdict::VerifiedErrors { count } | Verdict::ProblemsDetected { count } => Some(*count),
            _ => None,
        };
        ui.horizontal_wrapped(|ui| {
            if let Some(n) = errors {
                ui.label(RichText::new(format!("{n} error{}", if n == 1 { "" } else { "s" })).color(t.crit));
            }
            match res.time_to_first_error {
                Some(d) => {
                    ui.label(format!("first error after {}", format_seconds(d.as_secs_f64())));
                }
                None if errors.is_some() => {
                    ui.label("time to first error not recorded");
                }
                None => {}
            }
            if let Some(p) = preset_of_name(&res.spec.name) {
                caption(ui, format!("preset {p}"));
            }
        });
        for s in &res.scores {
            ui.label(
                RichText::new(format!(
                    "{}: {:.1} {}",
                    sanitize_inline(&s.name, 40),
                    s.value,
                    sanitize_inline(&s.unit, 16)
                ))
                .color(t.text_dim),
            );
        }
        for m in res.mismatches.iter().take(5) {
            ui.label(
                RichText::new(format!(
                    "{} expected {} got {}",
                    sanitize_inline(&m.location, 80),
                    sanitize_inline(&m.expected, 24),
                    sanitize_inline(&m.actual, 24)
                ))
                .color(t.crit)
                .monospace()
                .size(theme::SIZE_CAPTION),
            );
        }
        if res.mismatches.len() > 5 {
            caption(ui, format!("and {} more mismatches", res.mismatches.len() - 5));
        }
        for n in res.notes.iter().take(4) {
            caption(ui, sanitize_inline(n, 200));
        }
        for f in res.findings.iter().take(3) {
            ui.horizontal(|ui| {
                confidence_chip(ui, f.confidence);
                ui.label(sanitize_inline(&f.title, 100));
            });
        }
        if let Verdict::Failed { reason } | Verdict::Unsupported { reason } | Verdict::Interrupted { reason } =
            &res.verdict
        {
            ui.label(RichText::new(sanitize_inline(reason, 200)).color(t.text_dim));
        }
    }

    fn graphs(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let (from, to) = ctx.window();
        let t = ctx.tokens();
        let th = ctx.theme();
        let prefs = ctx.prefs();
        let h = &ctx.services.histories;
        let interval = ctx.state.interval.as_millis() as f64;
        let gap_default = (interval * 3.0).max(2500.0);
        type GraphCard = (GraphGroup, Vec<GraphSeries>, Vec<(&'static str, Missing)>, f64);
        let mut cards: Vec<GraphCard> = Vec::new();
        for group in graph_groups(h) {
            let mut drawn: Vec<GraphSeries> = Vec::new();
            let mut missing: Vec<(&'static str, Missing)> = Vec::new();
            let mut gap = gap_default;
            for s in &group.series {
                let mut found: Option<Reading<(Vec<GraphPoint>, bool)>> = None;
                for id in &s.ids {
                    let r = sample_of(h, id, from, to);
                    let ok = r.is_value();
                    if found.is_none() || ok {
                        found = Some(r);
                    }
                    if ok {
                        break;
                    }
                }
                match found {
                    Some(Reading::Value((points, coarse))) => {
                        if coarse {
                            gap = gap.max(90_000.0);
                        }
                        drawn.push(GraphSeries::new(s.label, th.series_color(s.kind), group.unit, points));
                    }
                    Some(Reading::Unavailable(m)) => missing.push((s.label, m)),
                    None => missing.push((s.label, Missing::not_present("no such sensor"))),
                }
            }
            cards.push((group, drawn, missing, gap));
        }
        for pair in cards.chunks(2) {
            ui.columns(2, |cols| {
                for (col, (group, drawn, missing, gap)) in cols.iter_mut().zip(pair) {
                    card(col, &t, false, |ui| {
                        ui.set_min_height(168.0);
                        ui.horizontal_wrapped(|ui| {
                            section_heading(ui, group.title);
                            for s in drawn {
                                legend_dot(ui, s.color);
                                caption(ui, s.label.clone());
                            }
                        });
                        if !drawn.is_empty() {
                            TimeGraph::new(("stab-graph", group.title), group.title, drawn, (from as f64, to as f64))
                                .height(96.0)
                                .y_axis(YAxis::Auto {
                                    zero_based: group.unit != Unit::Celsius && group.unit != Unit::Hertz,
                                })
                                .gap_threshold_ms(*gap)
                                .sync_group(SYNC)
                                .x_labels(XLabels::RelativeToNow(to as f64))
                                .prefs(prefs)
                                .show(ui);
                        }
                        for (label, m) in missing {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("{label}:")).color(t.text_dim));
                                state_label(ui, &describe_missing(m, &StateHints::thing(&label.to_lowercase())));
                            });
                        }
                    });
                }
            });
            ui.add_space(theme::SPACE);
        }
    }

    fn right_column(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        self.run_header(ui, ctx);
        ui.add_space(theme::SPACE);
        let running: Vec<RunningTest> = ctx.services.tests.running().to_vec();
        let mut stop = Vec::new();
        for l in &running {
            self.lane(ui, ctx, l, &mut stop);
            ui.add_space(theme::SPACE);
        }
        for r in stop {
            ctx.services.tests.stop(&r);
        }
        self.offline_panel(ui, &t);
        self.graphs(ui, ctx);
        let installed = self.installed_memory();
        let real: Vec<TestResult> = ctx.services.tests.finished().cloned().collect();
        let n_total = real.len() + self.seed.len();
        if running.is_empty() && n_total == 0 {
            card(ui, &t, false, |ui| {
                ui.label(RichText::new("No test is running.").strong());
                ui.label(
                    RichText::new("Choose a preset or tick components on the left, then press Start. Results appear here as verdict rows and are kept in Results; with a recording running, the sensor readings around them are kept too.")
                        .color(t.text_dim),
                );
            });
            ui.add_space(theme::SPACE);
        }
        if n_total > 0 {
            ui.horizontal(|ui| {
                section_heading(ui, "Finished");
                caption(ui, format!("{n_total} in this session"));
            });
            ui.add_space(theme::SPACE);
            let limit = if self.show_all_finished { usize::MAX } else { FINISHED_VISIBLE };
            let rows: Vec<(TestResult, bool)> = real
                .iter()
                .rev()
                .map(|r| (r.clone(), false))
                .chain(self.seed.iter().map(|r| (r.clone(), true)))
                .collect();
            for (r, demo) in rows.iter().take(limit) {
                self.finished_row(ui, &t, r, &installed, *demo);
            }
            if rows.len() > FINISHED_VISIBLE
                && ui.button(if self.show_all_finished { "Show fewer" } else { "Show all" }).clicked()
            {
                self.show_all_finished = !self.show_all_finished;
            }
            ui.add_space(theme::SPACE);
        }
    }
}

impl View for StabilityView {
    fn id(&self) -> ViewId {
        ViewId::Stability
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.take_suggestion(ctx);
        if self.provider.is_none() {
            self.provider = Some(if ctx.state.synthetic {
                Arc::new(DemoProvider) as Arc<dyn StabilityProvider>
            } else {
                Arc::new(RealProvider)
            });
        }
        if let Some(p) = self.provider.clone() {
            if self.host.value().is_none() {
                let q = Arc::clone(&p);
                self.host.start(&ctx.services.jobs, "stability-host", move |_| q.host());
            }
            if !self.seeded {
                self.seeded = true;
                self.seed = p.seed_results(ctx.now_ms());
            }
        }
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.check.cancel();
    }

    fn background_tick(&mut self, ctx: &mut ViewCtx<'_>) {
        // tests waiting for the recorder must not wait for the view to be on screen
        self.release_after_recorder(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if let Some(run) = self.compare_run.take() {
            ctx.state.open_test_run(run);
        }
        self.host.poll();
        self.gpus.poll();
        if self.check.poll()
            && let Some(c) = self.check.value().cloned()
        {
            self.last_check = Some(c);
        }
        if self.host.value().is_some() && !self.defaults_applied {
            self.defaults_applied = true;
            if let Some(h) = self.host.value()
                && self.plan.storage.write_dir.is_empty()
            {
                self.plan.storage.write_dir = h.default_write_dir.display().to_string();
            }
        }
        // the answer to the confirmation we opened
        if let Some(yes) = ctx.confirmed(CONFIRM_ID) {
            if yes {
                self.launch(ctx);
            } else {
                self.pending = None;
            }
        }
        self.release_after_recorder(ctx);
        if self.awaiting_recorder.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        // the storage check the Start button waits for
        if self.awaiting_check && !self.check.is_loading() {
            let current = self.last_check.clone().filter(|c| self.check_is_current(c));
            if current.is_none()
                && self.check.error().is_none()
                && !self.current_target().0.trim().is_empty()
                && self.provider.is_some()
            {
                // The check on hand belongs to another path or mode, or was cancelled when the view was
                // left: check the target Start was pressed for, and keep waiting for that answer.
                self.begin_check(ctx);
            } else {
                self.awaiting_check = false;
                self.problems.clear();
                if let Some(c) = current {
                    if let Some(p) = Self::target_problem(&c) {
                        self.problems.push(p);
                    }
                } else {
                    self.problems.push("Storage: the target could not be checked.".to_string());
                }
                if self.problems.is_empty()
                    && let Some(env) = self.env(ctx)
                    && let Ok(specs) = build_specs(&self.plan, &env)
                {
                    self.pending_record = self.start_recording_too;
                    self.open_confirm(ctx, specs, &env);
                }
            }
        }

        if self.gpus_requested
            && self.gpus.value().is_none()
            && !self.gpus.is_loading()
            && self.gpus.error().is_none()
            && let Some(p) = self.provider.clone()
        {
            self.gpus.start(&ctx.services.jobs, "stability-gpus", move |_| Ok(p.gpus()));
        }

        let before = self.plan.clone();
        let t = ctx.tokens();
        ui.add_space(theme::SPACE);
        ui.horizontal(|ui| {
            page_title(ui, self.title());
            caption(ui, "Select components to run together. GPU compute offers verification or heat stress. A test that finds nothing says \"No errors detected\", never that the hardware is good.");
        });
        ui.add_space(theme::SPACE);
        self.suggestion_card(ui, ctx);

        let host = self.host.value().cloned();
        let gpus = self.gpus.value().cloned();
        let check = self.last_check.clone();
        let facts_t = t;
        let prefs = ctx.prefs();
        let gpus_loading = self.gpus.is_loading();
        let mut ev = LeftEvents::default();

        egui::Panel::left("stability-left").exact_size(LEFT_WIDTH).resizable(false).frame(Frame::new()).show(
            ui,
            |ui| {
                let facts = LeftFacts {
                    t: facts_t,
                    host: host.as_ref(),
                    gpus: gpus.as_ref(),
                    gpus_loading,
                    check: check.as_ref(),
                    prefs,
                };
                egui::Panel::bottom("stability-footer")
                    .resizable(false)
                    .frame(
                        Frame::new()
                            .fill(t.bg_window)
                            .stroke(Stroke::new(1.0, t.line))
                            .inner_margin(Margin::symmetric(0, 6)),
                    )
                    .show(ui, |ui| self.footer(ui, ctx, &facts, &mut ev));
                egui::ScrollArea::vertical().id_salt("stability-left-scroll").auto_shrink([false, false]).show(
                    ui,
                    |ui| {
                        ui.set_width(LEFT_WIDTH - 14.0);
                        self.presets_row(ui, &t);
                        ui.add_space(theme::SPACE * 2.0);
                        self.checklist(ui, &facts, &mut ev);
                        section_heading(ui, "Limits");
                        ui.add_space(theme::SPACE);
                        card(ui, &t, false, |ui| self.globals(ui, &facts));
                        ui.add_space(theme::SPACE);
                    },
                );
            },
        );
        egui::CentralPanel::default()
            .frame(Frame::new().inner_margin(Margin { left: 12, right: 0, top: 0, bottom: 0 }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("stability-right-scroll").auto_shrink([false, false]).show(
                    ui,
                    |ui| {
                        self.right_column(ui, ctx);
                    },
                );
            });

        if ev.wants_gpus {
            self.gpus_requested = true;
        }
        if ev.offline {
            self.offline_open = !self.offline_open;
        }
        if ev.check_target {
            self.begin_check(ctx);
        }
        if ev.start {
            self.problems.clear();
            if let Some(env) = self.env(ctx) {
                match build_specs(&self.plan, &env) {
                    Ok(specs) => {
                        if self.plan.has(Component::Storage) {
                            self.begin_check(ctx);
                            self.awaiting_check = true;
                        } else {
                            self.pending_record = self.start_recording_too;
                            self.open_confirm(ctx, specs, &env);
                        }
                    }
                    Err(why) => self.problems = why,
                }
            }
        }
        if self.plan != before && self.plan.preset != PresetChoice::Custom && self.plan.preset == before.preset {
            self.plan.preset = PresetChoice::Custom;
        }
        if !ctx.services.tests.running().is_empty() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(path: &str, mode: StorageMode) -> TargetCheck {
        TargetCheck { path: path.to_string(), mode, result: Reading::new(TargetKind::Directory) }
    }

    #[test]
    fn a_target_check_counts_only_for_the_path_and_mode_it_was_made_for() {
        let mut v = StabilityView::default();
        v.plan.storage.mode = StorageMode::WriteTest;
        v.plan.storage.write_dir = "/var/tmp/a".into();
        let a = checked("/var/tmp/a", StorageMode::WriteTest);
        assert!(v.check_is_current(&a));
        // the path was changed to B after A was checked: A's answer says nothing about B
        v.plan.storage.write_dir = "/var/tmp/b".into();
        assert!(!v.check_is_current(&a), "a check of path A must not stand in for path B");
        assert!(v.check_is_current(&checked("/var/tmp/b", StorageMode::WriteTest)));
        // the same text in the other mode is another target
        v.plan.storage.mode = StorageMode::ReadVerify;
        v.plan.storage.read_path = "/var/tmp/b".into();
        assert!(!v.check_is_current(&checked("/var/tmp/b", StorageMode::WriteTest)));
        assert!(v.check_is_current(&checked("/var/tmp/b", StorageMode::ReadVerify)));
    }
}
