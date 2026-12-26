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
    ConfirmRequest, PasswordPrompt, StateHints, caption, card_grid, columns_for, confidence_chip, count,
    describe_missing, grid_card, mark_selected, page_header, primary_button_enabled, prose, reading_value,
    sanitize_inline, scroll_bar_room, section_heading, selectable_value, state_label, text_width, verdict_chip,
};
use egui::{Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui};
use hypsicare_core::{
    Missing, Reading, TestKind, TestResult, TestRunId, TestSpec, Unavailable, Unit, Verdict, says_limit_not_enforced,
};
use hypsicare_engines::cpu::KernelKind;
use hypsicare_engines::cpu::stress::WorkingSet;
use hypsicare_engines::ram::{OFFLINE_TESTING_GUIDANCE, PatternKind};
use hypsicare_engines::storage::write::WritePattern;
use hypsicare_gpu::compute::{ComputeMode, ComputeWorkload};
use model::{
    Component, CpuMode, Env, Plan, PresetChoice, RAM_PATTERNS, RamAmount, StorageMode, WRITE_PATTERNS, build_specs,
    estimate, estimate_line, memory_lines, preset_of_name,
};
use provider::{DemoProvider, GpuInfo, HostInfo, RealProvider, StabilityProvider, TargetKind};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long tests wait for a recorder that was asked to start recording.
const RECORDER_WAIT: Duration = Duration::from_secs(10);
/// Id of the confirmation the Start button opens.
const CONFIRM_ID: &str = "stability-start";
/// From this page width the setup column and the live run sit side by side.
const SIDE_BY_SIDE: f32 = 840.0;
/// Narrowest and widest setup column beside the live run.
const SETUP_MIN: f32 = 350.0;
const SETUP_MAX: f32 = 460.0;
/// From this page width the setup column is at least wide enough for the four presets on one row.
const SETUP_ROOMY: f32 = 1040.0;
const SETUP_ROOMY_MIN: f32 = 446.0;
/// Under this width a lane says its phase and time under its name.
const LANE_ONE_ROW: f32 = 460.0;
/// Height of a lane's progress bar, and of the words that stand in its place.
const LANE_BAR: f32 = 18.0;
/// Narrowest graph card and lane card when several sit beside each other.
const GRAPH_MIN: f32 = 290.0;
const LANE_MIN: f32 = 520.0;
/// The page's one-line explanation.
const SUBTITLE: &str = "Select components to run together. GPU compute offers verification or heat stress. A test that finds nothing says \"No errors detected\", never that the hardware is good.";
/// The graph sync group of the live panel.
const SYNC: &str = "stability-graphs";
/// Space between two cards, across and down.
const CARD_GAP: f32 = 3.0 * theme::SPACE;
/// The button that hands a finished run to Results.
const COMPARE: &str = "Compare in Results";
/// Marks the finished runs that the demo made up.
const DEMO_DATA: &str = "demo data";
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
    /// How many finished runs of this window were on the page last: a new one is scrolled into view.
    seen_finished: usize,
    offline_open: bool,
    started_total: usize,
    /// The test the Incident view suggested, shown above the checklist until dismissed.
    suggestion: Option<Suggestion>,
    /// A finished run whose "Compare in Results" button was pressed this frame.
    compare_run: Option<TestRunId>,
    /// Which half a narrow page shows.
    tab: Tab,
    /// Running tests last frame: a narrow page turns to the live run when the first one appears.
    last_running: usize,
}

/// The two halves of a narrow page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Setup,
    Live,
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
            seen_finished: 0,
            offline_open: false,
            started_total: 0,
            suggestion: None,
            compare_run: None,
            tab: Tab::Setup,
            last_running: 0,
        }
    }
}

impl std::fmt::Debug for StabilityView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StabilityView").field("plan", &self.plan).finish_non_exhaustive()
    }
}

/// The notes above the Start button (text, colour, whether it is a main line) and whether it may be pressed.
struct Readiness {
    lines: Vec<(String, egui::Color32, bool)>,
    ready: bool,
}

/// Read-only facts the setup column draws from.
struct LeftFacts<'a> {
    t: Tokens,
    /// One column: there is no live run beside the setup.
    narrow: bool,
    offline_open: bool,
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
        .inner_margin(Margin::same(theme::CARD_PADDING as i8))
        .show(ui, |ui| {
            grid_card(ui, |ui| {
                ui.set_width(ui.available_width());
                add(ui)
            })
        })
        .inner
}

/// [`card_grid`] with [`CARD_GAP`] between the cards.
fn cards(ui: &mut Ui, items: usize, min_width: f32, max_columns: usize, mut add: impl FnMut(&mut Ui, usize)) {
    ui.scope(|ui| {
        let inside = std::mem::replace(&mut ui.spacing_mut().item_spacing, egui::Vec2::splat(CARD_GAP));
        card_grid(ui, items, min_width, max_columns, |ui, i| {
            ui.spacing_mut().item_spacing = inside;
            add(ui, i);
        });
    });
}

/// Check boxes in columns of one width. `item` gives the label, the tooltip and the state of number `i`; the answer
/// is the one that was clicked.
fn check_grid(
    ui: &mut Ui,
    salt: &str,
    items: usize,
    item: impl Fn(usize) -> (String, String, bool),
) -> Option<(usize, bool)> {
    let s = ui.spacing();
    let (mark, gap) = (s.icon_width + s.icon_spacing, 2.0 * theme::SPACE);
    let widest = (0..items).map(|i| text_width(ui, &item(i).0, &egui::TextStyle::Body)).fold(0.0, f32::max);
    let width = (mark + widest).ceil();
    let columns = columns_for(ui.available_width(), width, items);
    let mut clicked = None;
    egui::Grid::new(salt).min_col_width(width).spacing(egui::vec2(gap, 0.0)).show(ui, |ui| {
        for i in 0..items {
            let (label, help, mut on) = item(i);
            if ui.checkbox(&mut on, label).on_hover_text(help).changed() {
                clicked = Some((i, on));
            }
            if (i + 1).is_multiple_of(columns) {
                ui.end_row();
            }
        }
    });
    clicked
}

/// A name and its value as one piece, so that a wrapping line never splits them.
fn fact(ui: &mut Ui, t: &Tokens, name: &str, value: &str, color: egui::Color32) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut job = egui::text::LayoutJob::default();
    job.append(name, 0.0, egui::TextFormat::simple(font.clone(), t.text_dim));
    job.append(&format!(" {value}"), 0.0, egui::TextFormat::simple(font, color));
    ui.add(egui::Label::new(job).extend());
}

/// A button that is one of a set: always framed, so that it reads as a button, and outlined when chosen.
fn choice(ui: &mut Ui, selected: bool, label: &str) -> egui::Response {
    let r = ui.add(egui::Button::selectable(selected, label).frame_when_inactive(true));
    if selected {
        mark_selected(ui, &r);
    }
    r
}

/// [`choice`] that sets `current` to `value` when clicked.
fn choice_value<V: PartialEq>(ui: &mut Ui, current: &mut V, value: V, label: &str) -> egui::Response {
    let r = choice(ui, *current == value, label);
    if r.clicked() {
        *current = value;
    }
    r
}

/// Whether two labelled combo boxes, with these labels and selected texts, fit one row of `ui`.
fn combos_fit(ui: &Ui, combos: [(&str, &str); 2]) -> bool {
    let s = ui.spacing();
    let body = |text: &str| text_width(ui, text, &egui::TextStyle::Body);
    let needed: f32 = combos
        .iter()
        .map(|(label, text)| {
            let combo = body(text) + s.icon_spacing + s.icon_width + 2.0 * s.button_padding.x;
            body(label) + s.item_spacing.x + combo.max(s.combo_width)
        })
        .sum::<f32>()
        + s.item_spacing.x;
    ui.available_width() >= needed
}

/// Whether the name, the time and the buttons of a finished run fit one row of `ui`.
fn finished_fits(ui: &Ui, name: &str, when: &str, details: &str, demo: bool) -> bool {
    let s = ui.spacing();
    let body = |text: &str| text_width(ui, text, &egui::TextStyle::Body);
    let small = |text: &str| text_width(ui, text, &egui::TextStyle::Small);
    let button = |text: &str| body(text) + 2.0 * s.button_padding.x + s.item_spacing.x;
    let rest = if demo { small(DEMO_DATA) + s.item_spacing.x } else { button(COMPARE) };
    // the last part keeps the name and the time apart
    ui.available_width() >= body(name) + small(when) + button(details) + rest + 4.0 * theme::SPACE
}

/// A drag value whose accessible name is the label drawn before it.
fn ldrag(ui: &mut Ui, label: &str, dv: egui::DragValue<'_>) -> egui::Response {
    let l = ui.label(label);
    ui.add(dv).labelled_by(l.id)
}

/// A combo box whose accessible name is the label drawn before it.
fn lcombo(ui: &mut Ui, salt: &str, label: &str, text: &str, help: &str, add: impl FnOnce(&mut Ui)) {
    let l = ui.label(label).on_hover_text(help);
    egui::ComboBox::from_id_salt(salt).selected_text(text.to_string()).show_ui(ui, add).response.labelled_by(l.id);
}

/// A colour dot and its series name as one piece, so that a wrapping legend never splits them.
fn legend(ui: &mut Ui, t: &Tokens, color: egui::Color32, label: &str) {
    let font = egui::FontId::proportional(theme::SIZE_CAPTION);
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font, t.text_dim));
    let size = egui::vec2(13.0 + galley.size().x, galley.size().y.max(9.0));
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, label));
    ui.painter().circle_filled(egui::pos2(rect.min.x + 4.5, rect.center().y), 4.0, color);
    let pos = egui::pos2(rect.min.x + 13.0, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, t.text_dim);
}

/// Short names for the engine's kernels; the results keep the engine's own.
fn kernel_label(k: KernelKind) -> &'static str {
    match k {
        KernelKind::MersenneLl => "Large primes",
        KernelKind::NttMul => "Integer transform",
        KernelKind::FpMatrix => "Matrix maths",
        KernelKind::FpFft => "FFT",
        KernelKind::Sha256 => "SHA-256",
        KernelKind::Crc => "CRC",
        KernelKind::IntMix => "Integer mix",
    }
}

/// Plain words for the engine's kernel names.
fn kernel_help(k: KernelKind) -> &'static str {
    match k {
        KernelKind::MersenneLl => {
            "Lucas-Lehmer test: squares very large whole numbers. The right answer is known in advance."
        }
        KernelKind::NttMul => "Exact multiplication of long polynomials in whole numbers. It checks its own answer.",
        KernelKind::FpMatrix => {
            "Floating-point matrix multiplication, using AVX2/FMA if the CPU has it. Compared with a reference."
        }
        KernelKind::FpFft => "Floating-point Fourier transform there and back. It must return its input.",
        KernelKind::Sha256 => "SHA-256 hashing of a buffer. Compared with a reference.",
        KernelKind::Crc => "CRC-32 and CRC-32C checksums of a buffer. Compared with a reference.",
        KernelKind::IntMix => "Integer multiply and rotate with scattered memory access. Compared with a reference.",
    }
}

const WORKING_SET_HELP: &str = "How much data each thread works on: inside the CPU's caches, or out in main memory";
const MODE_HELP: &str = "How the load is applied: all the time, in load and idle bursts, or one core at a time";

fn working_set_help(w: WorkingSet) -> &'static str {
    match w {
        WorkingSet::Small => "Fits in the L1 and L2 caches",
        WorkingSet::Medium => "Sized for the shared L3 cache",
        WorkingSet::Large => "Far beyond cache: loads the memory bus",
        WorkingSet::Blend => "Cycles through small, medium and large",
    }
}

fn pattern_help(p: PatternKind) -> &'static str {
    match p {
        PatternKind::Solid0 => "All bits 0",
        PatternKind::Solid1 => "All bits 1",
        PatternKind::Checkerboard => "Alternating 1 and 0 bits, then the opposite",
        PatternKind::WalkingOnes => "A single 1 bit moving through each word",
        PatternKind::WalkingZeros => "A single 0 bit moving through each word",
        PatternKind::AddressInAddress => "Each word holds its own address",
        PatternKind::InverseAddress => "Each word holds the complement of its own address",
        PatternKind::Random => "Pseudo-random data, generated again to check it",
        PatternKind::BlockMoves => "Fills blocks, moves them around and checks them at the new places",
        PatternKind::ModuloStride => "Writes every N-th word with the pattern and the rest with its complement",
        PatternKind::BitFade => "Writes, waits, then checks: finds cells that cannot hold their charge",
    }
}

fn write_pattern_help(p: WritePattern) -> &'static str {
    match p {
        WritePattern::Random => "Pseudo-random data, generated again to check it",
        WritePattern::Zeros => "All bits 0",
        WritePattern::Ones => "All bits 1",
        WritePattern::Alternating => "Blocks of 1010 and 0101 bits in turn",
    }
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
    if lane.stopping {
        "Stopping".to_string()
    } else {
        lanes::sentence(&sanitize_inline(&lane.phase.replace('_', " "), 60))
    }
}

/// A planned time without the zero that [`format_seconds`] ends round ones with: `5 min`, `1 h`.
fn planned_time(d: Duration) -> String {
    let s = format_seconds(d.as_secs_f64());
    s.strip_suffix(" 0 s").or_else(|| s.strip_suffix(" 0 min")).unwrap_or(&s).to_string()
}

/// What the start confirmation says about one test, in words: a line with its name, time and limits, then one for
/// the memory and the files it uses.
fn plan_lines(s: &TestSpec, env: &Env) -> Vec<String> {
    let mut facts = vec![s.duration_limit.map_or("until its work is done".to_string(), planned_time)];
    if let Some(w) = s.budget.workers.filter(|w| *w > 1) {
        facts.push(format!("{w} workers"));
    }
    if let Some(c) = s.stop.max_temp_c {
        facts.push(format!("stops at {c:.0} \u{b0}C"));
    }
    if s.stop.on_first_error {
        facts.push("stops on the first error".to_string());
    }
    if let Some(n) = s.stop.max_errors {
        facts.push(format!("stops after {}", count(n, "error", "errors")));
    }
    let mut lines = vec![format!("{}: {}", sanitize_inline(&s.name, 60), facts.join(", "))];
    lines.extend(memory_lines(s, env));
    if let Some(p) = s.params.get("dir").and_then(|v| v.as_str()) {
        let cap = s.budget.disk_bytes.map_or(String::new(), |d| format!(" of at most {}", format_bytes(d as f64)));
        lines.push(format!("  writes a temporary file{cap} in {}", sanitize_inline(p, 120)));
    }
    if let Some(p) = s.params.get("path").and_then(|v| v.as_str()) {
        lines.push(format!("  reads {} (read-only)", sanitize_inline(p, 120)));
    }
    lines
}

impl StabilityView {
    /// The plan being edited.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        ui.add_space(theme::SPACE);
        page_header(ui, t, "Stability", SUBTITLE, |_| {});
        ui.add_space(theme::SPACE);
        self.suggestion_card(ui, ctx);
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
        let lines: Vec<String> = specs.iter().flat_map(|s| plan_lines(s, env)).collect();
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
        match ctx.services.recorder.status() {
            RecorderStatus::NotRecording if self.pending_record => {
                summary.push_str("A recording starts too. ");
            }
            RecorderStatus::NotRecording => summary.push_str("These tests will not be recorded. "),
            RecorderStatus::Unreachable { .. } => {
                summary.push_str("The recorder is unreachable: these tests will not be recorded. ");
            }
            RecorderStatus::Recording { .. } => {}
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
        self.tab = Tab::Setup;
        self.last_running = ctx.services.tests.running().len();
    }

    fn suggestion_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let Some(s) = &self.suggestion else { return };
        let t = ctx.tokens();
        let mut dismiss = false;
        let mut open_moose = false;
        card(ui, &t, true, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("Suggested: {}", sanitize_inline(&s.handoff.spec.name, 100))).strong());
                if ui.button("Dismiss").on_hover_text("Removes this suggestion; your choices stay").clicked() {
                    dismiss = true;
                }
            });
            prose(ui, sanitize_inline(&s.handoff.rationale, 400));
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

    /// Turns a narrow page to the live run when tests appear. A start that fails leaves the setup in view.
    fn follow_runs(&mut self, ctx: &ViewCtx<'_>) {
        let running = ctx.services.tests.running().len();
        if running > self.last_running {
            self.tab = Tab::Live;
        }
        self.last_running = running;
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

    fn presets_row(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            for p in PresetChoice::ALL {
                if choice(ui, self.plan.preset == p, p.label()).on_hover_text(p.describe()).clicked() {
                    self.plan.apply_preset(p);
                }
            }
        });
    }

    fn checklist(&mut self, ui: &mut Ui, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        for c in Component::ALL {
            let on = self.plan.has(c);
            card(ui, &f.t, on, |ui| {
                let mut tick = on;
                // the blurb shares the checkbox's line when both fit, and saves a line per component
                let s = ui.spacing();
                let beside = s.icon_width + s.icon_spacing + 2.0 * s.item_spacing.x;
                let beside = beside
                    + text_width(ui, c.label(), &egui::TextStyle::Body)
                    + text_width(ui, c.blurb(), &egui::TextStyle::Small)
                    <= ui.available_width();
                let changed = ui
                    .horizontal(|ui| {
                        let r = ui.checkbox(&mut tick, RichText::new(c.label()).strong());
                        if beside {
                            caption(ui, c.blurb());
                        }
                        r.changed()
                    })
                    .inner;
                if !beside {
                    caption(ui, c.blurb());
                }
                if changed {
                    if tick {
                        self.plan.enabled.insert(c);
                        if matches!(c, Component::Gpu | Component::Vram) {
                            ev.wants_gpus = true;
                        }
                    } else {
                        self.plan.enabled.remove(&c);
                    }
                }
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
        let kernels = KernelKind::ALL;
        let clicked = check_grid(ui, "cpu-kernels", kernels.len(), |i| {
            let k = kernels[i];
            let help = format!("{}\nIn results: {}", kernel_help(k), k.name());
            (kernel_label(k).to_string(), help, o.kernels.contains(&k))
        });
        match clicked {
            Some((i, true)) => _ = o.kernels.insert(kernels[i]),
            Some((i, false)) => _ = o.kernels.remove(&kernels[i]),
            None => {}
        }
        let set_name = |w: WorkingSet| lanes::readable(w.name());
        let one_row = combos_fit(ui, [("Working set", &set_name(o.working_set)), ("Mode", o.mode.label())]);
        let working_set = |ui: &mut Ui, w: &mut WorkingSet| {
            lcombo(ui, "cpu-ws", "Working set", &set_name(*w), WORKING_SET_HELP, |ui| {
                for v in [WorkingSet::Small, WorkingSet::Medium, WorkingSet::Large, WorkingSet::Blend] {
                    selectable_value(ui, w, v, set_name(v)).on_hover_text(working_set_help(v));
                }
            });
        };
        let mode = |ui: &mut Ui, m: &mut CpuMode| {
            lcombo(ui, "cpu-mode", "Mode", m.label(), MODE_HELP, |ui| {
                for v in CpuMode::ALL {
                    selectable_value(ui, m, v, v.label());
                }
            });
        };
        if one_row {
            ui.horizontal(|ui| {
                working_set(ui, &mut o.working_set);
                mode(ui, &mut o.mode);
            });
        } else {
            ui.horizontal(|ui| working_set(ui, &mut o.working_set));
            ui.horizontal(|ui| mode(ui, &mut o.mode));
        }
        if o.mode == CpuMode::Burst {
            ui.horizontal(|ui| {
                ldrag(ui, "Load", egui::DragValue::new(&mut o.burst_load_s).range(1..=3600).suffix(" s"));
                ldrag(ui, "Idle", egui::DragValue::new(&mut o.burst_idle_s).range(1..=3600).suffix(" s"));
            });
        }
        ui.horizontal_wrapped(|ui| {
            let tl = ui.label("Threads").on_hover_text("How many threads the CPU test loads");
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
        ui.horizontal_wrapped(|ui| {
            let al = ui.label("Amount").on_hover_text("How much memory the test fills and checks");
            let mut percent = matches!(o.amount, RamAmount::PercentOfAvailable(_));
            let label = if percent { "% of available" } else { "GiB" };
            egui::ComboBox::from_id_salt("ram-amount-kind")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    if selectable_value(ui, &mut percent, true, "% of available").clicked() {
                        o.amount = RamAmount::PercentOfAvailable(25.0);
                    }
                    if selectable_value(ui, &mut percent, false, "GiB").clicked() {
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
                let clicked = check_grid(ui, "ram-pattern-grid", RAM_PATTERNS.len(), |i| {
                    let p = RAM_PATTERNS[i];
                    (lanes::readable(p.name()), pattern_help(p).to_string(), o.patterns.contains(&i))
                });
                match clicked {
                    Some((i, true)) => _ = o.patterns.insert(i),
                    Some((i, false)) => _ = o.patterns.remove(&i),
                    None => {}
                }
            });
        ui.horizontal_wrapped(|ui| {
            let mut limit = o.passes.is_some();
            let sa = ui
                .checkbox(&mut limit, "Stop after a number of passes")
                .on_hover_text("A pass writes and checks every chosen pattern once");
            if sa.changed() {
                o.passes = limit.then_some(1);
            }
            if let Some(p) = &mut o.passes {
                ui.add(egui::DragValue::new(p).range(1..=1000)).labelled_by(sa.id);
            }
        });
        ui.checkbox(&mut o.mlock, "Lock pages in RAM (mlock)")
            .on_hover_text("Stops the kernel from swapping the tested pages out. Needs a sufficient memlock limit; the test says if it could not lock.");
        ev.offline |= ui.link("When to use an offline memory test").clicked();
        // in one column the panel of the live run is out of sight: show the guidance here
        if f.narrow && f.offline_open {
            prose(ui, OFFLINE_TESTING_GUIDANCE);
        }
    }

    fn storage_options(&mut self, ui: &mut Ui, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        let default_dir = f.host.map(|h| h.default_write_dir.display().to_string());
        let o = &mut self.plan.storage;
        ui.horizontal_wrapped(|ui| {
            choice_value(ui, &mut o.mode, StorageMode::ReadVerify, "Read verify")
                .on_hover_text("Reads a file or device twice and compares. Nothing is written.");
            choice_value(ui, &mut o.mode, StorageMode::WriteTest, "Write test (bounded temporary file)")
                .on_hover_text("Writes a temporary file in a directory, reads it back, then deletes it.");
        });
        match o.mode {
            StorageMode::ReadVerify => {
                let l = ui.label("File or device");
                let w = ui.available_width().min(360.0);
                let r = ui
                    .add(
                        egui::TextEdit::singleline(&mut o.read_path)
                            .desired_width(w)
                            .hint_text("/path/to/file-or-device"),
                    )
                    .labelled_by(l.id);
                ev.check_target |= r.lost_focus() && !o.read_path.trim().is_empty();
                ui.horizontal_wrapped(|ui| {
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
                let l = ui.label("Directory");
                let w = ui.available_width().min(360.0);
                let r = ui
                    .add(egui::TextEdit::singleline(&mut o.write_dir).desired_width(w).hint_text("/var/tmp"))
                    .labelled_by(l.id);
                ev.check_target |= r.lost_focus() && !o.write_dir.trim().is_empty();
                ui.horizontal_wrapped(|ui| {
                    ldrag(ui, "Cap", egui::DragValue::new(&mut o.write_cap_mib).range(1..=65_536).suffix(" MiB"));
                    caption(ui, "the temporary file never grows beyond this");
                });
                let clicked = check_grid(ui, "write-patterns", WRITE_PATTERNS.len(), |i| {
                    let p = WRITE_PATTERNS[i];
                    (lanes::readable(p.name()), write_pattern_help(p).to_string(), o.write_patterns.contains(&i))
                });
                match clicked {
                    Some((i, true)) => _ = o.write_patterns.insert(i),
                    Some((i, false)) => _ = o.write_patterns.remove(&i),
                    None => {}
                }
                let patterns = o.write_patterns.len() as u64;
                caption(
                    ui,
                    format!(
                        "Writes {} in total ({} \u{d7} {patterns} pattern{}), then deletes the file. /tmp is often RAM: pick a directory on the disk to test.",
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
                        crate::widgets::spinner(ui);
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
            choice_value(ui, &mut o.mode, ComputeMode::Burst, "Burst")
                .on_hover_text("A short run: each chosen workload twice, with different input, every result checked");
            choice_value(ui, &mut o.mode, ComputeMode::Sustained, "Sustained")
                .on_hover_text("Checked runs repeated for the whole duration");
            choice_value(ui, &mut o.mode, ComputeMode::Heat, "Heat stress")
                .on_hover_text("Full load for heat; results are not checked");
        });
        if o.mode == ComputeMode::Heat {
            caption(
                ui,
                "Continuous floating-point load for the selected duration. This mode generates heat without checking calculations. VRAM tests share the GPU.",
            );
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let wl = ui.label("Workload").on_hover_text("The kind of calculation the GPU does and checks");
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
                        selectable_value(ui, &mut o.workload, w, name(w));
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
        ui.horizontal_wrapped(|ui| {
            let mut auto = o.mib.is_none();
            let ac = ui.checkbox(&mut auto, "Automatic amount").on_hover_text("How much video memory is tested");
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
            ldrag(ui, "Passes", egui::DragValue::new(&mut o.passes).range(1..=100))
                .on_hover_text("How many times the video memory is written and checked");
        });
    }

    fn globals(&mut self, ui: &mut Ui, f: &LeftFacts<'_>) {
        let g = &mut self.plan.globals;
        ui.horizontal_wrapped(|ui| {
            ldrag(ui, "Duration", egui::DragValue::new(&mut g.duration_min).range(1..=1440).suffix(" min"));
            caption(ui, "for tests without an end of their own");
        });
        ui.checkbox(&mut g.stop_on_first_error, "Stop on first error")
            .on_hover_text("Ends a test as soon as it finds one wrong result");
        ui.horizontal_wrapped(|ui| {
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
            ui.horizontal_wrapped(|ui| {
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
            let me = ui.checkbox(&mut on, "Max errors").on_hover_text("Ends a test after this many errors");
            if me.changed() {
                g.max_errors = on.then_some(10);
            }
            if let Some(n) = &mut g.max_errors {
                ui.add(egui::DragValue::new(n).range(1..=1_000_000)).labelled_by(me.id);
            }
        });
    }

    /// What the Start button would do now, and every reason it would not.
    fn readiness(&mut self, ctx: &ViewCtx<'_>, t: &Tokens) -> Readiness {
        let env = self.env(ctx);
        let specs = env.as_ref().map(|e| build_specs(&self.plan, e));
        let mut lines: Vec<(String, egui::Color32, bool)> = Vec::new();
        let mut blocked = false;
        match (&env, &specs) {
            (Some(e), Some(Ok(s))) => {
                let est = estimate(s, e);
                blocked = !est.blockers.is_empty();
                lines.push((estimate_line(&est, &e.host), t.text, true));
                if est.engine.threads > e.host.logical_cpus {
                    lines.push(("More threads than logical CPUs: the tests share cores.".into(), t.text_faint, false));
                }
                for b in &est.blockers {
                    lines.push((sanitize_inline(b, 160), t.crit, true));
                }
                for n in est.engine.notes.iter().filter(|n| !n.starts_with("would not run")).take(2) {
                    lines.push((lanes::sentence(&sanitize_inline(n, 160)), t.text_faint, false));
                }
            }
            (Some(_), Some(Err(why))) => {
                for w in why {
                    lines.push((w.clone(), t.warn, true));
                }
            }
            _ => lines.push(("Reading this machine's facts\u{2026}".into(), t.text_faint, false)),
        }
        for p in &self.problems {
            lines.push((sanitize_inline(p, 200), t.crit, true));
        }
        let ready = matches!(&specs, Some(Ok(_))) && !blocked && !self.awaiting_check && self.pending.is_none();
        Readiness { lines, ready }
    }

    fn readiness_lines(ui: &mut Ui, lines: &[(String, egui::Color32, bool)]) {
        for (text, color, main) in lines {
            let text = RichText::new(text).color(*color);
            ui.label(if *main { text.strong() } else { text.size(theme::SIZE_CAPTION) });
        }
    }

    fn record_option(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        match &ctx.services.recorder.status() {
            RecorderStatus::NotRecording => {
                ui.checkbox(&mut self.start_recording_too, "Start recording too").on_hover_text(
                    "Saves the sensors, events and these tests in a recording you can review later. The recording keeps going when you close this window; a shutdown ends it.",
                );
            }
            RecorderStatus::Unreachable { reason } => {
                ui.label(
                    RichText::new("Recorder unreachable: these tests will not be recorded.")
                        .size(theme::SIZE_CAPTION)
                        .color(t.info),
                )
                .on_hover_text(sanitize_inline(reason, 400));
            }
            RecorderStatus::Recording { .. } => {
                caption(ui, "Recording: the tests will appear on the timeline.");
            }
        }
    }

    /// `strong`: it is the main action of the page (not so beside tests that already run).
    fn start_button(&self, ui: &mut Ui, t: &Tokens, ready: bool, strong: bool, ev: &mut LeftEvents) {
        let n = self.plan.enabled.len();
        let label = if n == 0 {
            "Select a component to start".to_string()
        } else {
            format!("Start {n} test{}", if n == 1 { "" } else { "s" })
        };
        ui.vertical_centered_justified(|ui| {
            ui.spacing_mut().interact_size.y = theme::MAIN_BUTTON_HEIGHT;
            let r = if strong {
                primary_button_enabled(ui, t, ready, &label)
            } else {
                ui.add_enabled(ready, egui::Button::new(&label))
            };
            let r = r.on_hover_text("Shows exactly what will run and asks before anything starts");
            ev.start |= r.clicked();
        });
    }

    /// The foot under the setup column beside the live run: every note, the recording choice and Start.
    fn footer(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, ev: &mut LeftEvents, room: f32) {
        let r = self.readiness(ctx, t);
        ui.add_space(theme::SPACE);
        egui::ScrollArea::vertical().id_salt("stability-notes").max_height((room * 0.3).max(40.0)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::readiness_lines(ui, &r.lines);
            self.record_option(ui, ctx);
        });
        self.start_button(ui, t, r.ready, true, ev);
    }

    /// The foot of the one-column page: the most important line and Start, always on screen.
    fn start_bar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, ev: &mut LeftEvents) {
        let r = self.readiness(ctx, t);
        // a reason it cannot start comes before the estimate; beside the live run only a reason is shown
        let reason = r.lines.iter().find(|l| l.1 == t.crit || l.1 == t.warn);
        let main = reason.or_else(|| r.lines.first().filter(|_| self.tab == Tab::Setup));
        if let Some((text, color, _)) = main {
            let font = egui::FontId::proportional(theme::SIZE_CAPTION);
            let mut job = egui::text::LayoutJob::simple(text.clone(), font, *color, ui.available_width());
            job.wrap.max_rows = 2;
            ui.add(egui::Label::new(job).wrap()).on_hover_text(text);
        }
        let strong = self.tab == Tab::Setup || ctx.services.tests.running().is_empty();
        self.start_button(ui, t, r.ready, strong, ev);
    }

    /// Presets, the component checklist and the limits.
    fn setup(&mut self, ui: &mut Ui, f: &LeftFacts<'_>, ev: &mut LeftEvents) {
        self.presets_row(ui);
        ui.add_space(theme::SPACE * 2.0);
        self.checklist(ui, f, ev);
        section_heading(ui, "Limits");
        caption(ui, "When a test ends by itself.");
        ui.add_space(theme::SPACE);
        card(ui, &f.t, false, |ui| self.globals(ui, f));
        ui.add_space(theme::SPACE);
    }

    // ---- right column --------------------------------------------------------------------------------

    fn run_header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let n = ctx.services.tests.running().len();
        ui.horizontal(|ui| {
            section_heading(ui, "Live run");
            if n > 0 {
                caption(ui, format!("{n} running"));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(n > 0, egui::Button::new("Stop all"))
                    .on_hover_text("Stops every running test (Ctrl+.)")
                    .clicked()
                {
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
                let name = RichText::new(sanitize_inline(&lane.name, 60)).strong();
                let mut stop_button = |ui: &mut Ui| {
                    let b = egui::Button::new("Stop");
                    if ui.add_enabled(!lane.stopping, b).on_hover_text("Stops this test").clicked() {
                        stop.push(lane.run.clone());
                    }
                };
                let one_row = ui.available_width() >= LANE_ONE_ROW;
                let (phase, elapsed) = (phase_text(lane), lanes::elapsed_text(lane, now));
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        stop_button(ui);
                        if one_row {
                            caption(ui, &elapsed);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(name).truncate());
                            if one_row {
                                caption(ui, &phase);
                            }
                        });
                    });
                });
                if !one_row {
                    caption(ui, format!("{phase} \u{b7} {elapsed}"));
                }
                // not animated: that redraws the window at the screen's rate while the test runs
                if let Some(f) = lane.fraction {
                    let bar = egui::ProgressBar::new(f).desired_height(LANE_BAR).fill(t.progress_fill(t.accent_2));
                    ui.add(bar.show_percentage());
                } else {
                    // no bar: an empty one reads as 0 %
                    let size = egui::vec2(ui.available_width(), LANE_BAR);
                    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                        ui.set_min_height(LANE_BAR);
                        caption(ui, lanes::no_percentage(lane));
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0 * theme::SPACE, 0.0);
                    fact(ui, &t, "Errors", &lane.errors.to_string(), if lane.errors > 0 { t.crit } else { t.text });
                    match lanes::time_to_first_error(lane) {
                        Some(s) => fact(ui, &t, "Time to first error", &format_seconds(s as f64), t.crit),
                        None => fact(ui, &t, "Time to first error", "none so far", t.text),
                    }
                    for (k, v) in lanes::lane_rates(lane) {
                        fact(ui, &t, &k, &v, t.text);
                    }
                });
                if let Some(m) = &lane.last_mismatch {
                    ui.label(RichText::new(format!("Latest mismatch: {}", sanitize_inline(m, 100))).color(t.crit));
                }
                if lane.kind == TestKind::Ram {
                    match lanes::live_coverage_sentence(lane, &installed) {
                        Some(s) => {
                            ui.label(RichText::new(s).color(t.text));
                        }
                        None => {
                            ui.label(
                                RichText::new("Coverage: waiting for the first region to be tested; memory not accessible while Linux is running cannot be tested by this test")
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
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "When to use an offline memory test");
                if ui.button("Close").clicked() {
                    self.offline_open = false;
                }
            });
            prose(ui, OFFLINE_TESTING_GUIDANCE);
        });
        ui.add_space(theme::SPACE);
    }

    fn finished_row(&mut self, ui: &mut Ui, t: &Tokens, res: &TestResult, installed: &Reading<u64>, demo: bool) {
        let key = res.run.0.clone();
        let open = self.expanded.contains(&key);
        card(ui, t, false, |ui| {
            ui.push_id(&key, |ui| {
                let arrow = if open { "Hide" } else { "Details" };
                let name = RichText::new(sanitize_inline(&res.spec.name, 60)).strong();
                let dur = (res.ended.wall_ms - res.started.wall_ms).max(0) as f64 / 1000.0;
                let when = format!("{} UTC \u{b7} {}", format_utc_clock(res.ended.wall_ms), format_seconds(dur));
                let (mut toggle, mut compare) = (false, false);
                let mut details = |ui: &mut Ui| {
                    toggle |= ui.button(arrow).on_hover_text("Errors, scores and notes of this run").clicked();
                };
                let mut compare_button = |ui: &mut Ui| {
                    if !demo {
                        compare |= ui
                            .button(COMPARE)
                            .on_hover_text("Opens Results with this run picked; pick a second run to compare")
                            .clicked();
                    }
                };
                let one_row = finished_fits(ui, name.text(), &when, arrow, demo);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        details(ui);
                        if one_row {
                            compare_button(ui);
                            caption(ui, &when);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            if demo && one_row {
                                ui.label(name);
                                caption(ui, DEMO_DATA);
                            } else {
                                ui.add(egui::Label::new(name).truncate());
                            }
                        });
                    });
                });
                if !one_row {
                    ui.horizontal_wrapped(|ui| {
                        caption(ui, &when);
                        if demo {
                            caption(ui, DEMO_DATA);
                        }
                        compare_button(ui);
                    });
                }
                if compare {
                    self.compare_run = Some(res.run.clone());
                }
                if toggle {
                    if open {
                        self.expanded.remove(&key);
                    } else {
                        self.expanded.insert(key.clone());
                    }
                }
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
                ui.label(RichText::new(count(n, "error", "errors")).color(t.crit));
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
                    lanes::readable(&sanitize_inline(&s.name, 40)),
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
        // a temperature limit that did not guard the run is never one of the notes left out
        let (unguarded, other): (Vec<&String>, Vec<&String>) =
            res.notes.iter().partition(|n| says_limit_not_enforced(n));
        for n in unguarded {
            ui.label(RichText::new(sanitize_inline(n, 320)).color(t.warn));
        }
        for n in other.into_iter().take(4) {
            caption(ui, sanitize_inline(n, 200));
        }
        for f in res.findings.iter().take(3) {
            ui.horizontal_wrapped(|ui| {
                confidence_chip(ui, f.confidence);
                ui.label(sanitize_inline(&f.title, 100));
            });
            for e in f.evidence.iter().take(3) {
                caption(ui, format!("Evidence: {}", sanitize_inline(&e.description, 600)));
            }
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
        let mut groups: Vec<GraphCard> = Vec::new();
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
            groups.push((group, drawn, missing, gap));
        }
        // three across would leave the fourth card alone beside a hole
        let per_row = match columns_for(ui.available_width(), GRAPH_MIN, 4) {
            3 => 2,
            n => n,
        };
        cards(ui, groups.len(), GRAPH_MIN, per_row, |ui, i| {
            let (group, drawn, missing, gap) = &groups[i];
            card(ui, &t, false, |ui| {
                ui.horizontal_wrapped(|ui| {
                    // a legend that needs a second row keeps close to the first
                    ui.spacing_mut().item_spacing.y = 0.0;
                    section_heading(ui, group.title);
                    for s in drawn {
                        legend(ui, &t, s.color, &s.label);
                    }
                });
                if !drawn.is_empty() {
                    TimeGraph::new(("stab-graph", group.title), group.title, drawn, (from as f64, to as f64))
                        .height(96.0)
                        .y_axis(YAxis::Auto { zero_based: group.unit != Unit::Celsius && group.unit != Unit::Hertz })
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
        });
        ui.add_space(theme::SPACE);
    }

    fn right_column(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        self.run_header(ui, ctx);
        ui.add_space(theme::SPACE);
        let running: Vec<RunningTest> = ctx.services.tests.running().to_vec();
        let mut stop = Vec::new();
        if !running.is_empty() {
            cards(ui, running.len(), LANE_MIN, 2, |ui, i| {
                // `columns` justifies its content, which would stretch a wrapped sentence to both edges
                ui.vertical(|ui| self.lane(ui, ctx, &running[i], &mut stop));
            });
            ui.add_space(theme::SPACE);
        }
        for r in stop {
            ctx.services.tests.stop(&r);
        }
        let installed = self.installed_memory();
        let real: Vec<TestResult> = ctx.services.tests.finished().cloned().collect();
        if running.is_empty() && real.is_empty() && self.seed.is_empty() {
            card(ui, &t, false, |ui| {
                ui.label(RichText::new("No test is running.").strong());
                prose(
                    ui,
                    RichText::new("Choose a preset or tick components in the setup, then press Start. Results appear here as verdict rows and are kept in Results; with a recording running, the sensor readings around them are kept too.")
                        .color(t.text_dim),
                );
            });
            ui.add_space(theme::SPACE);
        }
        // What this window's tests found comes before the idle graphs: on a small window it would otherwise
        // be far below the fold.
        let results_first = running.is_empty() && !real.is_empty();
        let fresh = real.len() > self.seen_finished && results_first;
        self.seen_finished = real.len();
        if results_first {
            self.finished_list(ui, &t, &real, &installed, fresh);
        }
        self.offline_panel(ui, &t);
        self.graphs(ui, ctx);
        if !results_first {
            self.finished_list(ui, &t, &real, &installed, false);
        }
    }

    /// The verdict rows of the finished tests, newest first. `fresh`: a result just arrived, bring it into view.
    fn finished_list(&mut self, ui: &mut Ui, t: &Tokens, real: &[TestResult], installed: &Reading<u64>, fresh: bool) {
        let n_total = real.len() + self.seed.len();
        if n_total == 0 {
            return;
        }
        let heading = ui.horizontal(|ui| {
            section_heading(ui, "Finished");
            caption(ui, format!("{n_total} in this session"));
        });
        if fresh {
            heading.response.scroll_to_me(Some(egui::Align::TOP));
        }
        ui.add_space(theme::SPACE);
        let limit = if self.show_all_finished { usize::MAX } else { FINISHED_VISIBLE };
        let rows: Vec<(TestResult, bool)> =
            real.iter().rev().map(|r| (r.clone(), false)).chain(self.seed.iter().map(|r| (r.clone(), true))).collect();
        for (r, demo) in rows.iter().take(limit) {
            self.finished_row(ui, t, r, installed, *demo);
        }
        if rows.len() > FINISHED_VISIBLE
            && ui.button(if self.show_all_finished { "Show fewer" } else { "Show all" }).clicked()
        {
            self.show_all_finished = !self.show_all_finished;
        }
        ui.add_space(theme::SPACE);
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
        self.follow_runs(ctx);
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

        self.follow_runs(ctx);
        let running = self.last_running;

        let before = self.plan.clone();
        let t = ctx.tokens();
        let width = ui.available_width();
        let height = ui.available_height();
        let narrow = width < SIDE_BY_SIDE;

        let host = self.host.value().cloned();
        let gpus = self.gpus.value().cloned();
        let check = self.last_check.clone();
        let prefs = ctx.prefs();
        let gpus_loading = self.gpus.is_loading();
        let offline_open = self.offline_open;
        let mut ev = LeftEvents::default();
        let facts = LeftFacts {
            t,
            narrow,
            offline_open,
            host: host.as_ref(),
            gpus: gpus.as_ref(),
            gpus_loading,
            check: check.as_ref(),
            prefs,
        };
        // the panel draws the line above it; the text stands under that of the cards
        let foot = Frame::new().fill(t.bg_window).inner_margin(Margin::symmetric(theme::CARD_PADDING as i8, 8));

        if narrow {
            egui::Panel::bottom("stability-start-bar")
                .resizable(false)
                .frame(foot)
                .show(ui, |ui| self.start_bar(ui, ctx, &t, &mut ev));
            egui::CentralPanel::default().frame(Frame::new()).show(ui, |ui| {
                // each half keeps its own scroll position
                let salt = match self.tab {
                    Tab::Setup => "stability-setup-scroll",
                    Tab::Live => "stability-live-scroll",
                };
                scroll_bar_room(ui);
                egui::ScrollArea::vertical().id_salt(salt).auto_shrink([false, false]).show(ui, |ui| {
                    self.header(ui, ctx, &t);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().button_padding.x = 14.0;
                        if choice(ui, self.tab == Tab::Setup, "Set up").clicked() {
                            self.tab = Tab::Setup;
                        }
                        let live = match running {
                            0 => "Live run and results".to_string(),
                            n => format!("Live run ({n} running)"),
                        };
                        if choice(ui, self.tab == Tab::Live, &live).clicked() {
                            self.tab = Tab::Live;
                        }
                    });
                    ui.add_space(theme::SPACE);
                    match self.tab {
                        Tab::Setup => {
                            self.setup(ui, &facts, &mut ev);
                            let r = self.readiness(ctx, &t);
                            Self::readiness_lines(ui, &r.lines);
                            self.record_option(ui, ctx);
                        }
                        Tab::Live => self.right_column(ui, ctx),
                    }
                });
            });
        } else {
            self.header(ui, ctx, &t);
            let least = if width >= SETUP_ROOMY { SETUP_ROOMY_MIN } else { SETUP_MIN };
            let column = (width * 0.4).clamp(least, SETUP_MAX);
            egui::Panel::left("stability-left")
                .exact_size(column)
                .resizable(false)
                .show_separator_line(false)
                .frame(Frame::new())
                .show(ui, |ui| {
                    egui::Panel::bottom("stability-footer")
                        .resizable(false)
                        .frame(foot)
                        .show(ui, |ui| self.footer(ui, ctx, &t, &mut ev, height));
                    scroll_bar_room(ui);
                    egui::ScrollArea::vertical().id_salt("stability-left-scroll").auto_shrink([false, false]).show(
                        ui,
                        |ui| {
                            self.setup(ui, &facts, &mut ev);
                        },
                    );
                });
            egui::CentralPanel::default()
                .frame(Frame::new().inner_margin(Margin { left: 12, right: 0, top: 0, bottom: 0 }))
                .show(ui, |ui| {
                    scroll_bar_room(ui);
                    egui::ScrollArea::vertical().id_salt("stability-right-scroll").auto_shrink([false, false]).show(
                        ui,
                        |ui| {
                            self.right_column(ui, ctx);
                        },
                    );
                });
        }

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
