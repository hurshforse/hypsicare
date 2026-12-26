//! The Results view: every stored test result of every recording in one table (date, test, preset, verdict,
//! score, duration, session), a filter, and a comparison of any two of them (score deltas, settings diff,
//! errors, driver and system changes, side-by-side graphs, the baseline tag). See `docs/UI_DESIGN.md`
//! section 5.
//!
//! The view reads recordings only through a [`provider::ResultsProvider`], always in a job: the real one
//! queries the store with `hypsicare-analyze`, the demo one runs the same code over a synthetic store.
//! Marking a recording as a baseline adds a note to the recording that is running now; it asks first.

#[path = "results/demo.rs"]
mod demo;
#[path = "results/model.rs"]
pub(crate) mod model;
#[path = "results/provider.rs"]
mod provider;

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_bytes, format_seconds, format_utc_datetime, format_value};
use crate::widgets::graph::{GraphSeries, TimeGraph, XLabels, YAxis};
use crate::widgets::{
    Column, ConfirmRequest, MasterDetail, Pane, PasswordPrompt, StateHints, TableState, VirtualTable, caption, card,
    card_grid, chips, columns_for, count, describe_missing, master_detail, open_details, page_header, page_scroll,
    prose, sanitize_inline, section_heading, selected_row_mark, state_label, text_width, verdict_chip, verdict_text,
};
use demo::DemoProvider;
use egui::{Align, Layout, RichText, TextStyle, Ui, vec2};
use hypsicare_analyze::compare::{OverclockVerdict, ScoreDelta};
use hypsicare_core::{Reading, TestKind, TestRunId, Unit};
use model::{
    Filters, Picks, ResultRow, ResultsData, Role, RunKey, VIEW_MOVED_REASON, VerdictFilter, by_date, by_duration,
    by_score, by_verdict, kind_label,
};
use provider::{Comparison, GraphPair, PairSeries, RealProvider, ResultsProvider};
use std::sync::Arc;

/// Id of the confirmation the baseline button opens.
const CONFIRM_ID: &str = "results-mark-baseline";
/// Seconds after a test finishes before the table reads the saved results again.
const RELOAD_AFTER_FINISH: f64 = 1.5;
/// Narrowest and widest the comparison gets beside the table.
const PANEL_MIN: f32 = 520.0;
const PANEL_MAX: f32 = 1100.0;
/// The graph sync group of the comparison.
const SYNC: &str = "results-compare";
/// Rows of the other inventory differences shown before the user asks for all.
const OTHER_CHANGES_SHOWN: usize = 12;
/// Longest baseline label.
const LABEL_MAX: usize = 40;
/// Narrowest a run's name gets on the line of the picks before that line may wrap.
const PICK_NAME_MIN: f32 = 120.0;
/// Narrowest a column of the comparison's tables gets before its rows become blocks.
const FACT_MIN: f32 = 72.0;

/// Kinds offered in the kind filter, in menu order.
const KIND_CHOICES: [TestKind; 13] = [
    TestKind::CpuBench,
    TestKind::CpuStress,
    TestKind::Ram,
    TestKind::GpuMooseBench,
    TestKind::GpuStress,
    TestKind::GpuCompute,
    TestKind::Vram,
    TestKind::StorageRead,
    TestKind::StorageIo,
    TestKind::StorageWrite,
    TestKind::NetGuided,
    TestKind::NetThroughput,
    TestKind::OsResponsiveness,
];

/// The Results view.
pub struct ResultsView {
    provider: Option<Arc<dyn ResultsProvider>>,
    data: Async<ResultsData>,
    /// Everything that was loaded; the table shows the filtered part.
    rows: Vec<ResultRow>,
    table: VirtualTable<ResultRow>,
    tstate: TableState,
    filters: Filters,
    picks: Picks,
    compare: Async<Comparison>,
    /// The pair the running or finished comparison belongs to.
    comparing: Option<(RunKey, RunKey)>,
    mark_label: String,
    /// The run and label of the mark that was confirmed and is being written, or was written last.
    mark_sent: Option<(TestRunId, String)>,
    /// The result the open confirmation is about (the run and its start time).
    mark_target: Option<(RunKey, Option<i64>)>,
    /// The run whose mark is being written.
    marked_key: Option<RunKey>,
    marking: Async<()>,
    /// When the table is read again after a test finished (the save of its result is under way).
    reload_at: Option<f64>,
    notes: Vec<String>,
    sessions: usize,
    loaded: bool,
    show_all_changes: bool,
    /// A run an evidence link asked for ([`EvidenceTarget::TestRun`]): picked once the list is loaded.
    want_run: Option<TestRunId>,
    /// What to say about the run the user came from or clicked; it stays across reloads.
    run_note: Option<String>,
    /// The unrecorded run that [`Self::run_note`] is about, so that the note goes once a recording holds it.
    note_about: Option<TestRunId>,
    /// The user came from "Compare to…": the single pick waits for an earlier run.
    awaiting_earlier: bool,
    /// Focus the filter field when it is next drawn (Ctrl+F pressed over a comparison that hides it).
    focus_pending: bool,
    /// Runs finished in this window that no recording holds, and how many finished runs they came from.
    unrecorded: Vec<ResultRow>,
    finished_seen: usize,
    copy: super::scope::CopyMarkdown,
}

impl Default for ResultsView {
    fn default() -> Self {
        Self {
            provider: None,
            data: Async::default(),
            rows: Vec::new(),
            table: new_table(),
            tstate: TableState::default(),
            filters: Filters::default(),
            picks: Picks::default(),
            compare: Async::default(),
            comparing: None,
            mark_label: "stock".to_string(),
            mark_sent: None,
            mark_target: None,
            marked_key: None,
            marking: Async::default(),
            reload_at: None,
            notes: Vec::new(),
            sessions: 0,
            loaded: false,
            show_all_changes: false,
            want_run: None,
            run_note: None,
            note_about: None,
            awaiting_earlier: false,
            focus_pending: false,
            unrecorded: Vec::new(),
            finished_seen: 0,
            copy: super::scope::CopyMarkdown::default(),
        }
    }
}

impl std::fmt::Debug for ResultsView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResultsView")
            .field("rows", &self.rows.len())
            .field("picks", &self.picks)
            .finish_non_exhaustive()
    }
}

fn tokens_of(ui: &Ui) -> Tokens {
    theme::current(ui.ctx()).tokens
}

/// A table cell's text: cut with an ellipsis rather than widening the table. The caller gives the tooltip. The
/// colour is the usual one in a marked row too: the bar marks it, and a number in the accent reads as a warning.
fn cell(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.visuals_mut().override_text_color = Some(tokens_of(ui).text);
    ui.add(egui::Label::new(text).truncate().show_tooltip_when_elided(false))
}

/// The verdict chip of a row, with one tooltip: a chip that is cut short shows its whole text itself.
fn verdict_cell(ui: &mut Ui, v: &hypsicare_core::Verdict) {
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
    let (color, outline) = chips::verdict_style(v, &theme::current(ui.ctx()));
    let text = verdict_text(v);
    let chip = chips::chip(ui, &text, color, outline);
    let font = egui::FontId::proportional(theme::SIZE_CAPTION + 0.5);
    let whole = ui.fonts_mut(|f| f.layout_no_wrap(text, font, color).size().x) + chips::CHIP_EXTRA;
    if chip.rect.width() > whole - 1.0 {
        chip.on_hover_text(chips::verdict_explanation(v));
    }
}

/// Everything a row says, for the tooltip: columns may be hidden or cut short.
fn row_text(r: &ResultRow) -> String {
    let verdict = if r.provisional { "still running, not final".to_string() } else { verdict_text(&r.verdict) };
    let mut s = format!(
        "{}\nVerdict: {verdict}\nScore: {}\nDuration: {}\nSession: {}",
        r.name(),
        r.score.as_deref().unwrap_or("\u{2014}"),
        r.duration_text(),
        r.session
    );
    if let Some(tag) = &r.tag {
        s.push('\n');
        s.push_str(tag);
    }
    s
}

fn new_table() -> VirtualTable<ResultRow> {
    let columns = vec![
        Column {
            title: "Date (UTC)",
            width: 134.0,
            cmp: Some(by_date),
            cell: |ui: &mut Ui, r: &ResultRow| {
                // the table marks the candidate only; both runs of a comparison carry the bar
                if r.role != Role::None {
                    selected_row_mark(ui);
                }
                cell(ui, &r.date).on_hover_text(row_text(r));
            },
            right: false,
        },
        Column {
            title: "Test",
            width: 190.0,
            cmp: Some(|a: &ResultRow, b: &ResultRow| a.test.cmp(&b.test)),
            cell: |ui: &mut Ui, r: &ResultRow| {
                if r.role != Role::None {
                    ui.label(RichText::new(r.role.word()).strong().color(tokens_of(ui).accent));
                }
                let name = text_width(ui, &r.test, &TextStyle::Body);
                let room = ui.available_width() - name - ui.spacing().item_spacing.x;
                // the whole row too: the name is often cut beside the comparison
                let row = row_text(r);
                cell(ui, RichText::new(&r.test).strong()).on_hover_text(match r.kind {
                    Some(k) => format!("{} ({})\n{row}", kind_label(k), k.name()),
                    None => row,
                });
                // whole, or left to the tooltip; only a long label is cut
                if let Some(tag) =
                    r.tag.as_ref().filter(|tag| room >= text_width(ui, tag, &TextStyle::Small).min(120.0))
                {
                    let tag = RichText::new(tag).small().strong().color(tokens_of(ui).accent_2);
                    cell(ui, tag).on_hover_text(row_text(r));
                }
            },
            right: false,
        },
        Column {
            title: "Preset",
            width: 88.0,
            cmp: Some(|a: &ResultRow, b: &ResultRow| a.preset.cmp(&b.preset)),
            cell: |ui: &mut Ui, r: &ResultRow| {
                cell(ui, RichText::new(&r.preset).color(tokens_of(ui).text_dim)).on_hover_text(&r.preset);
            },
            right: false,
        },
        Column {
            title: "Verdict",
            width: 206.0,
            cmp: Some(by_verdict),
            cell: |ui: &mut Ui, r: &ResultRow| {
                if r.provisional {
                    cell(ui, RichText::new("still running, not final").color(tokens_of(ui).text_dim))
                        .on_hover_text("The recording is still open and no result has been written for this run yet.");
                } else {
                    verdict_cell(ui, &r.verdict);
                }
            },
            right: false,
        },
        Column {
            title: "Score",
            // as the last column it gets three quarters of this: still a whole score of five digits
            width: 132.0,
            cmp: Some(by_score),
            cell: |ui: &mut Ui, r: &ResultRow| match &r.score {
                Some(s) => {
                    // the heading says what the number is; the tooltip has the unit
                    cell(ui, s.strip_suffix(" points").unwrap_or(s)).on_hover_text(&r.score_hover);
                }
                None => {
                    cell(ui, RichText::new("\u{2014}").color(tokens_of(ui).text_dim))
                        .on_hover_text("This test does not produce a score.");
                }
            },
            right: false,
        },
        Column {
            title: "Duration",
            width: 80.0,
            cmp: Some(by_duration),
            cell: |ui: &mut Ui, r: &ResultRow| {
                cell(ui, r.duration_text()).on_hover_text(row_text(r));
            },
            right: true,
        },
        Column {
            title: "Session",
            width: 170.0,
            cmp: Some(|a: &ResultRow, b: &ResultRow| a.session.cmp(&b.session)),
            cell: |ui: &mut Ui, r: &ResultRow| {
                let text = RichText::new(&r.session).monospace().small().color(tokens_of(ui).text_dim);
                cell(ui, text).on_hover_text(&r.session);
            },
            right: false,
        },
    ];
    VirtualTable::new(columns, ResultRow::search_text)
        .with_row_name(|r: &ResultRow| format!("{} {}", r.test, r.date))
        .with_row_height(24.0)
        // three rows: the page is short of room long before the default 200 points fit under the pick lines
        .with_min_body_height(84.0)
        .with_priorities(&[u8::MAX, u8::MAX, 3, u8::MAX, 4, 2, 1])
        // the date and the score stay whole when the columns are squeezed beside the comparison
        .with_min_widths(&[122.0, 0.0, 0.0, 0.0, 118.0])
        .with_max_widths(&[164.0, 260.0, 180.0, 480.0, 320.0, 120.0, 260.0])
}

/// `+870`, `-23.5`, `0`: a change with its sign, never a bare number.
fn signed(v: f64) -> String {
    if !v.is_finite() {
        return "\u{2014}".to_string();
    }
    let body = if v.abs() >= 100.0 {
        format!("{:.0}", v.abs())
    } else if v.abs() >= 10.0 {
        format!("{:.1}", v.abs())
    } else {
        format!("{:.2}", v.abs())
    };
    if v > 0.0 {
        format!("+{body}")
    } else if v < 0.0 {
        format!("\u{2212}{body}")
    } else {
        "0".to_string()
    }
}

fn percent(p: Option<f64>) -> String {
    match p {
        Some(p) if p.is_finite() => format!("{} %", signed(p)),
        Some(_) => "\u{2014}".to_string(),
        None => "n/a (baseline is 0)".to_string(),
    }
}

fn score_value(v: f64) -> String {
    if !v.is_finite() {
        "\u{2014}".to_string()
    } else if v.abs() >= 1000.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

fn class_word(c: hypsicare_analyze::inventory::ChangeClass) -> &'static str {
    use hypsicare_analyze::inventory::ChangeClass as C;
    match c {
        C::Bios => "BIOS",
        C::Microcode => "Microcode",
        C::Kernel => "Kernel",
        C::GpuDriver => "GPU driver",
        C::MemoryModules => "Memory",
        C::PciLink => "PCI link",
        C::DriveFirmware => "Drive firmware",
        C::Firmware => "Firmware",
        C::HardwareSet => "Hardware",
        _ => "Other",
    }
}

fn kind_word(k: hypsicare_analyze::inventory::ChangeKind) -> &'static str {
    use hypsicare_analyze::inventory::ChangeKind as K;
    match k {
        K::Added => "added",
        K::Removed => "removed",
        _ => "changed",
    }
}

/// The words for an entry of the hardware and software inventory, by its path without the `[item]` parts.
const ITEM_WORDS: [(&str, &str); 47] = [
    ("bios.date", "BIOS date"),
    ("bios.firmware_mode", "Boot mode"),
    ("bios.release", "BIOS release"),
    ("bios.secure_boot", "Secure Boot"),
    ("bios.setup_mode", "Secure Boot setup mode"),
    ("bios.vendor", "BIOS vendor"),
    ("bios.version", "BIOS version"),
    ("cpu.microcode", "CPU microcode"),
    ("drives", "Drive"),
    ("drives.firmware_rev", "Drive firmware"),
    ("firmware", "Device with firmware"),
    ("firmware.version", "Device firmware"),
    ("gpus", "Graphics card"),
    ("gpus.driver.candidate_version", "Driver version on offer"),
    ("gpus.driver.cmdline_params", "Driver boot options"),
    ("gpus.driver.firmware_files", "GPU firmware files"),
    ("gpus.driver.kernel_driver", "Kernel driver in use"),
    ("gpus.driver.mesa_version", "Mesa version"),
    ("gpus.driver.module_srcversion", "Driver module build"),
    ("gpus.driver.module_version", "Driver module version"),
    ("gpus.driver.nvidia_driver_version", "NVIDIA driver version"),
    ("gpus.driver.nvidia_flavor", "NVIDIA module type"),
    ("gpus.driver.nvml_driver_version", "NVML driver version"),
    ("gpus.driver.opengl_renderer", "OpenGL renderer"),
    ("gpus.driver.package", "Driver package"),
    ("gpus.driver.package_version", "Driver package version"),
    ("gpus.driver.update_available", "Driver update on offer"),
    ("gpus.driver.vulkan.api_version", "Vulkan version"),
    ("gpus.driver.vulkan.driver_info", "Vulkan driver build"),
    ("gpus.driver.vulkan.driver_name", "Vulkan driver"),
    ("gpus.vbios_version", "Video BIOS version"),
    ("kernel.cmdline", "Kernel command line"),
    ("kernel.lockdown", "Kernel lockdown"),
    ("kernel.release", "Kernel version"),
    ("kernel.taint_mask", "Kernel taint"),
    ("kernel.version", "Kernel build"),
    ("memory.modules", "Memory module"),
    ("memory.modules.configured_speed_mts", "Memory speed in use"),
    ("memory.modules.size_bytes", "Memory module size"),
    ("memory.modules.speed_mts", "Memory speed rating"),
    ("memory.slots_total", "Memory slots"),
    ("memory.total_bytes", "Memory size"),
    ("network", "Network adapter"),
    ("pci_devices", "PCI device"),
    ("pci_devices.link.current_width", "PCI link width"),
    ("pci_devices.link.max_speed_mts", "PCI link speed limit"),
    ("pci_devices.link.max_width", "PCI link width limit"),
];

/// What the inventory entry at `path` is called: its words, with the card, drive or slot it is about, or the path
/// itself where it has no words.
fn item_name(path: &str) -> String {
    let (mut plain, mut item) = (String::new(), None);
    let mut rest = path;
    while let Some((head, tail)) = rest.split_once('[') {
        let (key, after) = tail.split_once(']').unwrap_or((tail, ""));
        plain.push_str(head);
        item = Some(key);
        rest = after;
    }
    plain.push_str(rest);
    match (ITEM_WORDS.iter().find(|(p, _)| *p == plain), item) {
        (Some((_, words)), Some(item)) => format!("{words} ({})", sanitize_inline(item, 70)),
        (Some((_, words)), None) => (*words).to_string(),
        (None, _) => sanitize_inline(path, 70),
    }
}

/// A JSON value as the text a person reads: strings without their quotes.
fn shown(v: &Option<String>) -> String {
    v.as_deref().map_or_else(|| "(not set)".to_string(), |s| sanitize_inline(s.trim_matches('"'), 80))
}

/// The value of the inventory entry at `path`, with the unit that the end of the path stands for.
fn shown_with_unit(path: &str, v: &Option<String>) -> String {
    match v.as_deref().and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if path.ends_with("_bytes") => format_bytes(n as f64),
        Some(n) if path.ends_with("_mts") => format!("{n} MT/s"),
        _ => shown(v),
    }
}

fn all_rows<'a>(rows: &'a [ResultRow], unrecorded: &'a [ResultRow]) -> impl Iterator<Item = &'a ResultRow> {
    rows.iter().chain(unrecorded.iter().filter(|u| !rows.iter().any(|r| r.key.run == u.key.run)))
}

fn find<'a>(rows: &'a [ResultRow], unrecorded: &'a [ResultRow], key: &RunKey) -> Option<&'a ResultRow> {
    all_rows(rows, unrecorded).find(|r| r.key == *key)
}

/// Whether the window is too short to spend rows on explanations above the table.
fn is_short(ui: &Ui) -> bool {
    ui.ctx().content_rect().height() < 500.0
}

impl ResultsView {
    fn start_load(&mut self, ctx: &mut ViewCtx<'_>) {
        if let Some(p) = self.provider.clone() {
            self.data.start(&ctx.services.jobs, "results-load", move |cancel| p.load(cancel));
        }
    }

    /// Keeps the rows of runs finished in this window that no recording holds (see
    /// [`ResultRow::from_unrecorded`]) in step with the shared finished list.
    fn sync_unrecorded(&mut self, ctx: &ViewCtx<'_>, ui_time: f64) {
        let n = ctx.services.tests.finished().count();
        if n == self.finished_seen {
            return;
        }
        self.finished_seen = n;
        // the result is saved in the background: read the table again shortly, when the save has landed
        self.reload_at = Some(ui_time + RELOAD_AFTER_FINISH);
        self.unrecorded = ctx.services.tests.finished().map(ResultRow::from_unrecorded).collect();
        self.refilter();
    }

    /// Adopts a finished load.
    fn adopt(&mut self) {
        if let Some(d) = self.data.take_value() {
            self.adopt_data(d);
        }
    }

    fn adopt_data(&mut self, d: model::ResultsData) {
        self.rows = d.rows;
        self.notes = d.notes;
        self.sessions = d.sessions;
        self.loaded = true;
        let (rows, unrecorded) = (&self.rows, &self.unrecorded);
        self.picks.retain(|k| find(rows, unrecorded, k).is_some());
        if let Some(run) = &self.note_about
            && self.rows.iter().any(|r| r.key.run == *run)
        {
            self.note_about = None;
            self.run_note = None;
        }
        if let Some(run) = self.want_run.clone() {
            match self.rows.iter().find(|r| r.key.run == run).map(|r| (r.key.clone(), r.kind)) {
                Some((key, kind)) => {
                    self.want_run = None;
                    self.run_note = None;
                    self.filters = Filters { kind, ..Filters::default() };
                    self.tstate.filter.clear();
                    self.picks.pick_candidate(key);
                    self.awaiting_earlier = true;
                }
                // a save is still on its way: look again after the reload that follows it
                None if self.reload_at.is_some() => {
                    self.run_note = Some("Waiting for the run you came from to be saved\u{2026}".to_string());
                }
                None => {
                    self.want_run = None;
                    self.run_note = Some(format!(
                        "The run {} is not in any recording (it was not recorded, or the recorder has not stored it), so it cannot be compared.",
                        sanitize_inline(&run.0, 60)
                    ));
                }
            }
        }
        self.refilter();
    }

    /// Every row there is: the stored ones and, after them, the runs of this window that no recording holds.
    fn all_rows(&self) -> impl Iterator<Item = &ResultRow> {
        all_rows(&self.rows, &self.unrecorded)
    }

    /// Rebuilds the table rows from the loaded rows, the filters and the picks, newest first.
    fn refilter(&mut self) {
        let (stored, unrecorded) = (&self.rows, &self.unrecorded);
        self.picks.arrange(|k| find(stored, unrecorded, k).map(|r| (r.started_ms, r.tag.is_some())));
        let mut rows: Vec<ResultRow> = all_rows(&self.rows, &self.unrecorded)
            .filter(|r| self.filters.accepts(r))
            .map(|r| ResultRow { role: self.picks.role(&r.key), ..r.clone() })
            .collect();
        // stable: stored runs that started together keep their order
        rows.sort_by_key(|r| std::cmp::Reverse(r.started_ms));
        self.tstate.selected = rows
            .iter()
            .position(|r| r.role == Role::Candidate)
            .or_else(|| rows.iter().position(|r| r.role != Role::None));
        self.table.set_rows(rows);
    }

    fn pair_changed(&mut self, ctx: &mut ViewCtx<'_>) {
        let pair = self.picks.pair();
        if pair == self.comparing {
            return;
        }
        self.compare.cancel();
        self.compare.clear();
        self.comparing = pair.clone();
        if let (Some((b, c)), Some(p)) = (pair, self.provider.clone()) {
            self.compare.start(&ctx.services.jobs, "results-compare", move |cancel| p.compare(&b, &c, cancel));
        }
    }

    fn row_of(&self, key: &RunKey) -> Option<&ResultRow> {
        find(&self.rows, &self.unrecorded, key)
    }

    fn pick_text(&self, key: Option<&RunKey>) -> String {
        key.and_then(|k| self.row_of(k)).map_or_else(|| "\u{2014}".to_string(), ResultRow::name)
    }

    /// The name of a picked run in at most `width` points; the tooltip says everything about it.
    fn pick_name(&self, ui: &mut Ui, key: Option<&RunKey>, width: f32) {
        let name = self.pick_text(key);
        let width = text_width(ui, &name, &TextStyle::Body).ceil().min(width);
        let size = vec2(width, ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
            let label = cell(ui, name);
            if let Some(r) = key.and_then(|k| self.row_of(k)) {
                label.on_hover_text(row_text(r));
            }
        });
    }

    /// No result is stored, none is being read for the first time and the filters are not the reason: there is
    /// nothing to filter, pick or mark.
    fn nothing_stored(&self) -> bool {
        self.all_rows().next().is_none() && (self.loaded || self.data.error().is_some())
    }

    // ---- top bars -----------------------------------------------------------------------------------------

    fn filter_bar(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let focus_search = std::mem::take(&mut self.focus_pending) || ctx.state.focus_search;
        let mut changed = false;
        let found = self.count_text();
        ui.horizontal_wrapped(|ui| {
            // a label and its control stay together on one row
            let keep = |ui: &mut Ui, width: f32| {
                if ui.available_size_before_wrap().x < width {
                    ui.end_row();
                    // as tall as the control, so that the label is centred on it
                    ui.set_row_height(ui.spacing().interact_size.y);
                }
            };
            keep(ui, 200.0);
            let l = ui.label("Filter");
            let before = self.tstate.filter.clone();
            let field = ui
                .add(
                    egui::TextEdit::singleline(&mut self.tstate.filter)
                        .hint_text("date, test, verdict, session...")
                        .desired_width(ui.available_size_before_wrap().x.min(240.0)),
                )
                .labelled_by(l.id);
            if focus_search {
                field.request_focus();
            }
            changed |= before != self.tstate.filter;
            keep(ui, 220.0);
            let l = ui.label("Verdict");
            egui::ComboBox::from_id_salt("results-verdict")
                .selected_text(self.filters.verdict.label())
                .show_ui(ui, |ui| {
                    for v in VerdictFilter::ALL {
                        changed |=
                            crate::widgets::selectable_value(ui, &mut self.filters.verdict, v, v.label()).changed();
                    }
                })
                .response
                .labelled_by(l.id);
            keep(ui, 170.0);
            let l = ui.label("Test");
            let kind_text = self.filters.kind.map_or("All tests", kind_label);
            egui::ComboBox::from_id_salt("results-kind")
                .selected_text(kind_text)
                .show_ui(ui, |ui| {
                    changed |=
                        crate::widgets::selectable_value(ui, &mut self.filters.kind, None, "All tests").changed();
                    for k in KIND_CHOICES {
                        changed |= crate::widgets::selectable_value(ui, &mut self.filters.kind, Some(k), kind_label(k))
                            .changed();
                    }
                })
                .response
                .labelled_by(l.id);
            if (!self.filters.is_default() || !self.tstate.filter.is_empty()) && ui.button("Clear filters").clicked() {
                self.tstate.filter.clear();
                self.filters = Filters::default();
                changed = true;
            }
            // at the right end where the row has room for it, else on the next line
            let room = ui.available_size_before_wrap().x - text_width(ui, &found, &TextStyle::Body).ceil() - 1.0;
            if !found.is_empty() {
                if room >= 0.0 {
                    ui.add_space(room);
                } else {
                    ui.end_row();
                }
                ui.label(found);
            }
        });
        if changed {
            self.refilter();
            // the table applies the filter after this row was drawn: the count follows in the next frame
            ui.ctx().request_repaint();
        }
    }

    fn count_text(&self) -> String {
        let shown = self.table.visible_len();
        let total = self.all_rows().count();
        // before the first read ends the counts are not the answer yet
        if !self.loaded && total == 0 {
            return String::new();
        }
        if !self.loaded {
            return format!("{shown} of {total} results so far: still reading");
        }
        let results = |n: usize, what: &str| count(n as u64, &format!("{what}result"), &format!("{what}results"));
        let recordings = count(self.sessions as u64, "recording", "recordings");
        let mut s = format!("{shown} of {} from {recordings}", results(total, ""));
        let saved = self.rows.iter().filter(|r| r.session == provider::SAVED_RESULT).count();
        if saved > 0 {
            s.push_str(&format!(" and {} without a recording", results(saved, "saved ")));
        }
        let unrecorded = total - self.rows.len();
        if unrecorded > 0 {
            s.push_str(&format!(" and {unrecorded} not recorded"));
        }
        if shown != total {
            s.push_str(" (filtered)");
        }
        s
    }

    /// The picks with their buttons, and below them the baseline label. Where the comparison opens beside the
    /// table both are one line each with no pick, one and two, so that the rows stay under the pointer.
    fn selection_bar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, one_line: bool) {
        let (mut clear, mut swap, mut copy) = (false, false, false);
        let gap = ui.spacing().item_spacing.x;
        let word = |ui: &Ui, s: &str| text_width(ui, s, &TextStyle::Body) + gap;
        let button = |ui: &Ui, s: &str| text_width(ui, s, &TextStyle::Button) + 2.0 * theme::CONTROL_PADDING.x + gap;
        let copy_tip = "Copies the picked runs with identifiers replaced";
        if let [key] = self.picks.keys() {
            // a single pick has no pair yet: it is shown by role
            let waiting = self.awaiting_earlier && self.picks.role(key) == Role::Candidate;
            let (role, next) = if waiting {
                ("Candidate:", "Pick the earlier run to compare with.")
            } else {
                ("Picked:", "Pick a second result to compare.")
            };
            let mut line = |ui: &mut Ui, name: f32, say_next: bool| {
                ui.label(RichText::new(role).strong()).on_hover_text(next);
                self.pick_name(ui, Some(key), name);
                if say_next {
                    caption(ui, next);
                }
                clear = ui.button("Clear").clicked();
                copy = ui.button("Copy as Markdown").on_hover_text(copy_tip).clicked();
            };
            let room = ui.available_width() - word(ui, role) - button(ui, "Clear") - button(ui, "Copy as Markdown");
            let beside_next = room - word(ui, next);
            if room >= PICK_NAME_MIN {
                let say_next = beside_next >= word(ui, &self.pick_text(Some(key)));
                ui.horizontal(|ui| line(ui, if say_next { beside_next } else { room }, say_next));
            } else {
                ui.horizontal_wrapped(|ui| line(ui, ui.available_width(), true));
            }
        } else if self.picks.len() == 2 {
            let mut line = |ui: &mut Ui, first: f32, both: f32| {
                ui.label(RichText::new("Baseline:").strong());
                self.pick_name(ui, self.picks.baseline(), first);
                // the word stays with its run
                let candidate = word(ui, "Candidate:") + word(ui, &self.pick_text(self.picks.candidate()));
                if !one_line && ui.available_size_before_wrap().x < candidate {
                    ui.end_row();
                    // the height of the buttons after it, so that the word is centred on them
                    ui.set_row_height(theme::BUTTON_HEIGHT);
                }
                ui.label(RichText::new("Candidate:").strong());
                self.pick_name(ui, self.picks.candidate(), both - first);
                swap = ui.button("Swap").on_hover_text("Exchange baseline and candidate").clicked();
                clear = ui.button("Clear").clicked();
                copy = ui.button("Copy as Markdown").on_hover_text(copy_tip).clicked();
            };
            if one_line {
                let words = word(ui, "Baseline:") + word(ui, "Candidate:") + 2.0 * gap;
                let buttons = button(ui, "Swap") + button(ui, "Clear") + button(ui, "Copy as Markdown");
                let both = (ui.available_width() - words - buttons).max(0.0);
                // a short name leaves its room to the other
                let first = word(ui, &self.pick_text(self.picks.baseline()));
                let second = word(ui, &self.pick_text(self.picks.candidate()));
                let first = first.min((both - second).max(both / 2.0));
                ui.horizontal(|ui| line(ui, first, both));
            } else {
                let whole = ui.available_width();
                ui.horizontal_wrapped(|ui| line(ui, whole, 2.0 * whole));
            }
        } else {
            ui.horizontal(|ui| {
                caption(ui, "Click two rows to compare them.").on_hover_text("The older run is the baseline and the newer one the candidate, unless one is marked as a baseline; Swap exchanges them. A third click replaces your earlier pick; click a picked row to unpick it.");
            });
        }
        self.baseline_row(ui, ctx);
        if let (true, false, Some(p)) = (copy, self.copy.is_busy(), self.provider.clone()) {
            let keys = self.picks.ordered();
            self.copy.start(ctx, move |redactor, cancel| p.markdown(&keys, redactor, cancel));
        }
        if swap {
            self.picks.swap();
            self.refilter();
            self.pair_changed(ctx);
        }
        if clear {
            self.picks.clear();
            self.refilter();
            self.pair_changed(ctx);
        }
    }

    /// "Mark as baseline": a note in the saved copy of the picked result. No recording has to be running.
    fn baseline_row(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let target = self.picks.keys().last().cloned();
        let target_row = target.as_ref().and_then(|k| find(&self.rows, &self.unrecorded, k));
        let label = sanitize_inline(self.mark_label.trim(), LABEL_MAX);
        let mut open = false;
        let moved = target_row.is_some_and(|r| r.view_moved);
        ui.horizontal_wrapped(|ui| {
            let l = ui.label("Baseline label");
            ui.add(egui::TextEdit::singleline(&mut self.mark_label).desired_width(120.0)).labelled_by(l.id);
            let ready = target_row.is_some() && !moved && !label.is_empty() && !self.marking.is_loading();
            let b = ui.add_enabled(ready, egui::Button::new("Mark picked result as baseline"));
            // only a mark that was written is reported as made
            let (note, hint) = if moved {
                (format!("Cannot be a baseline. {VIEW_MOVED_REASON}"), false)
            } else if self.marking.is_loading() {
                ("Saving the mark\u{2026}".to_string(), false)
            } else if let Some((_, m)) =
                self.mark_sent.as_ref().filter(|(run, _)| target.as_ref().is_some_and(|k| k.run == *run))
            {
                (format!("Marked as \"baseline: {m}\"."), false)
            } else if target_row.is_none() {
                ("Pick a result first.".to_string(), true)
            } else if label.eq_ignore_ascii_case("stock") {
                ("\"stock\" declares the settings of that result to be your restored stock settings.".to_string(), true)
            } else {
                (String::new(), true)
            };
            let b = b.on_hover_text(
                "Adds the note \"baseline: <label>\" to the saved copy of the result you picked last. No recording needs to be running.",
            );
            let b = if ready || note.is_empty() { b } else { b.on_disabled_hover_text(&note) };
            open = b.clicked();
            // one line: a hint without room for it is the tooltip of the button only
            let room = ui.available_size_before_wrap().x;
            let text = RichText::new(note).size(theme::SIZE_CAPTION).color(tokens_of(ui).text_faint);
            let label = egui::Label::new(text).truncate();
            if room >= PICK_NAME_MIN {
                ui.allocate_ui_with_layout(vec2(room, theme::BUTTON_HEIGHT), Layout::left_to_right(Align::Center), |ui| {
                    ui.add(label);
                });
            } else if !hint {
                ui.end_row();
                ui.add(label);
            }
        });
        if open && let Some(row) = target_row {
            self.mark_target = Some((row.key.clone(), row.started_ms));
            ctx.confirm(ConfirmRequest {
                id: CONFIRM_ID.into(),
                title: "Mark this result as a baseline?".into(),
                summary: format!(
                    "This adds the note \"baseline: {label}\" to the saved copy of {}. It changes no setting and starts nothing. \
                     Later comparisons show the result as a baseline. The label \"stock\" declares that the settings of that run are your restored stock settings. \
                     No password prompt follows.",
                    row.name()
                ),
                command: Some(format!("annotate: baseline: {label}")),
                password: PasswordPrompt::None,
                confirm_label: "Add note".into(),
                destructive: false,
            });
        }
    }

    // ---- page -----------------------------------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let mut reload = false;
        // the first read is shown where the table will be
        let loading = self.data.is_loading() && self.all_rows().next().is_some();
        page_header(ui, &t, "Results", "Stored test results. Pick two to compare them.", |ui| {
            // before the button, so that it does not move while the recordings are read
            if loading {
                crate::widgets::spinner(ui);
            }
            if ui.button("Refresh").on_hover_text("Read the recordings again").clicked() {
                reload = true;
            }
        });
        if reload {
            self.start_load(ctx);
        }
        // a short window needs the height for the rows, so the sentence is left out there
        let about = "Every saved test result and every result inside a recording. A verdict says what the test verified, never that the hardware is good.";
        if !is_short(ui) {
            prose(ui, RichText::new(about).size(theme::SIZE_CAPTION).color(t.text_faint));
        }
        if ctx.state.synthetic {
            let text = "Demo data: these recordings and results are synthetic; none of them come from this machine.";
            prose(ui, RichText::new(text).size(theme::SIZE_CAPTION).color(t.info));
        }
    }

    /// What was left out of the list or is said about the run the user came from.
    fn notes(&self, ui: &mut Ui, t: &Tokens) {
        for n in self.run_note.iter().chain(&self.notes) {
            prose(ui, RichText::new(sanitize_inline(n, 300)).color(t.warn));
        }
    }

    /// Filters, the count and the picks: what belongs above the table. `beside`: the comparison opens beside it.
    fn top(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, beside: bool) {
        self.filter_bar(ui, ctx);
        self.notes(ui, &ctx.tokens());
        if self.loaded {
            self.selection_bar(ui, ctx, beside);
        }
    }

    /// The table. Returns `true` when a click completed a pair.
    fn list(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        if self.table.visible_len() == 0 && (self.table.is_empty() || !self.loaded || self.data.error().is_some()) {
            self.empty_state(ui, ctx);
            return false;
        }
        // The table is drawn under different parents with fewer and with two picks: an id of its own keeps its
        // scroll position and column widths across that change.
        let scope = egui::UiBuilder::new().scope_id(egui::Id::unique("results-table-scope"));
        let resp = ui.scope_builder(scope, |ui| self.table.show(ui, "results-table", &mut self.tstate)).inner;
        if self.table.visible_len() == 0 {
            self.empty_state(ui, ctx);
        }
        let clicked = resp.clicked.and_then(|i| self.table.row(i).map(|r| (i, r.key.clone(), r.session.clone())));
        if clicked.is_some() {
            self.note_about = None;
        }
        if let Some((_, key, session)) = &clicked
            && session == model::NOT_RECORDED
        {
            self.note_about = Some(key.run.clone());
            self.run_note = Some(
                "That run is in no recording, so it cannot be compared: there is nothing to read its graphs from."
                    .to_string(),
            );
            self.refilter();
        } else if let Some((i, key, _)) = clicked {
            self.run_note = None;
            self.picks.toggle(key);
            self.refilter();
            // the pick lines and the comparison take room from the table: the clicked row stays in view
            self.table.reveal(i);
            return self.picks.len() == 2;
        }
        false
    }

    // ---- states ---------------------------------------------------------------------------------------------

    fn empty_state(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        card(ui, &t, |ui| {
            if self.data.is_loading() && !self.loaded {
                crate::widgets::loading(ui, "Reading the stored results\u{2026}");
            } else if let Some(m) = self.data.error() {
                ui.label(RichText::new("The stored results could not be read.").strong().color(t.crit));
                state_label(ui, &describe_missing(m, &StateHints::thing("the recordings")));
                if ui.button("Try again").clicked() {
                    self.start_load(ctx);
                }
            } else if self.rows.is_empty() {
                ui.label(RichText::new("No stored test results yet.").strong());
                ui.label(
                    RichText::new("Every test that finishes is saved here, with its verdict and score; with a recording running, the sensor readings around it are kept too. Start one in Stability.")
                        .color(t.text_dim),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open Stability").clicked() {
                        ctx.state.navigate(ViewId::Stability);
                    }
                    if ui.button("Open Hypsi Bench").clicked() {
                        ctx.state.navigate(ViewId::MooseBench);
                    }
                });
            } else {
                ui.label(RichText::new("No result matches the filter.").strong());
                if ui.button("Clear the filters").clicked() {
                    self.tstate.filter.clear();
                    self.filters = Filters::default();
                    self.refilter();
                }
            }
        });
    }

    // ---- comparison --------------------------------------------------------------------------------------------

    fn compare_panel(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let prefs = ctx.prefs();
        ui.add_space(4.0);
        section_heading(ui, "Comparison");
        if self.compare.is_loading() {
            ui.horizontal(|ui| {
                crate::widgets::spinner(ui);
                ui.label("Comparing the two runs\u{2026}");
            });
            return;
        }
        if let Some(m) = self.compare.error() {
            card(ui, &t, |ui| {
                ui.label(RichText::new("These two runs could not be compared.").strong());
                state_label(ui, &describe_missing(m, &StateHints::thing("the recordings")));
            });
            return;
        }
        let Some(c) = self.compare.value().cloned() else { return };
        // the answer first: what was measured, then which runs and under what conditions
        self.scores_section(ui, &t, &c);
        self.summary_cards(ui, &t, &c);
        ui.add_space(theme::SPACE);
        self.warnings(ui, &t, &c);
        self.errors_section(ui, &t, &c);
        self.settings_section(ui, &t, &c);
        self.system_section(ui, &t, &c);
        self.graphs_section(ui, &t, &c, prefs);
        self.metrics_section(ui, &t, &c, prefs);
        self.overclock_section(ui, &t, &c);
        self.caveats(ui, &t, &c);
    }

    fn summary_cards(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        let sides = [
            ("Baseline", &c.baseline, &c.report.baseline, c.report.baseline_mark.as_ref()),
            ("Candidate", &c.candidate, &c.report.candidate, None),
        ];
        card_grid(ui, 2, 210.0, 2, |ui, i| {
            let (title, key, sum, mark) = sides[i];
            plain_card(ui, t, |ui| {
                // one line each, so that the two cards line up
                ui.label(RichText::new(title).strong().color(t.accent));
                ui.add(egui::Label::new(RichText::new(sanitize_inline(&sum.label, 80)).strong()).truncate());
                if let Some(v) = &sum.verdict {
                    ui.horizontal_wrapped(|ui| {
                        verdict_chip(ui, v);
                    });
                }
                caption(
                    ui,
                    format!(
                        "{} UTC \u{b7} {}",
                        format_utc_datetime(sum.span.start_ms),
                        format_seconds(sum.span.end_ms.saturating_sub(sum.span.start_ms) as f64 / 1000.0)
                    ),
                );
                caption(
                    ui,
                    match &c.versions[i] {
                        Some(v) => format!("recorded by Hypsicare {v}"),
                        None => "Hypsicare version not recorded".to_string(),
                    },
                );
                caption(ui, key.session.to_string()).on_hover_text("The recording this run is in");
                if let Some(m) = mark {
                    let stock = if m.stock { " (stock settings restored by the user)" } else { "" };
                    ui.label(
                        RichText::new(format!("Baseline tag: {}{stock}", sanitize_inline(&m.label, 60)))
                            .strong()
                            .color(t.accent_2),
                    );
                }
            });
        });
        if let Some(s) = &c.stock {
            caption(
                ui,
                format!(
                    "The newest recording marked as stock settings before the candidate is {} (marked {} UTC).",
                    s.session,
                    format_utc_datetime(s.marked_ms)
                ),
            );
        }
    }

    fn warnings(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        if let [Some(a), Some(b)] = &c.versions
            && a != b
        {
            let text = format!(
                "Recorded by different Hypsicare versions ({a} and {b}). Tests can change between versions, the Hypsi Bench scene included, so compare scores with care."
            );
            ui.label(RichText::new(text).color(t.warn));
        }
        for w in &c.report.not_like_for_like {
            ui.label(RichText::new(format!("Not like for like: {}", sanitize_inline(w, 240))).color(t.warn));
        }
        for m in &c.report.missing {
            ui.label(RichText::new(format!("Left out: {}", sanitize_inline(m, 240))).color(t.text_dim));
        }
        if !c.report.not_like_for_like.is_empty() || !c.report.missing.is_empty() {
            ui.add_space(theme::SPACE);
        }
    }

    fn scores_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        section_heading(ui, "Scores");
        if c.report.scores.is_empty() {
            caption(
                ui,
                "No score exists on both sides: scores are compared only between two runs of the same benchmark.",
            );
            ui.add_space(theme::SPACE);
            return;
        }
        let rows: Vec<Vec<Fact>> =
            c.report.scores.iter().map(|s| score_row(t, s).into_iter().map(Fact::from).collect()).collect();
        facts(ui, t, "results-scores", &["Score", "Baseline", "Candidate", "Change", "Reading"], &rows);
        ui.add_space(theme::SPACE);
    }

    fn errors_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        let e = &c.report.errors;
        section_heading(ui, "Errors");
        let count = |v: Option<u64>| v.map_or("not checked".to_string(), |n| n.to_string());
        let first = |v: Option<u64>| v.map_or("none recorded".to_string(), |ms| format_seconds(ms as f64 / 1000.0));
        let rows = [
            vec!["Verified errors".into(), count(e.baseline_errors).into(), count(e.candidate_errors).into()],
            vec![
                "Time to first error".into(),
                first(e.baseline_first_error_ms).into(),
                first(e.candidate_first_error_ms).into(),
            ],
        ];
        facts(ui, t, "results-errors", &["", "Baseline", "Candidate"], &rows);
        ui.add_space(theme::SPACE);
    }

    fn settings_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        section_heading(ui, "Settings");
        if c.report.params.is_empty() {
            caption(ui, "No test setting differs between the two runs.");
            ui.add_space(theme::SPACE);
            return;
        }
        let rows: Vec<Vec<Fact>> = c
            .report
            .params
            .iter()
            .map(|p| {
                vec![
                    RichText::new(sanitize_inline(&p.path, 60)).monospace().into(),
                    shown(&p.baseline).into(),
                    shown(&p.candidate).into(),
                ]
            })
            .collect();
        facts(ui, t, "results-params", &["Setting", "Baseline", "Candidate"], &rows);
        ui.add_space(theme::SPACE);
    }

    fn system_section(&mut self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        section_heading(ui, "Drivers and system");
        let Some(changes) = c.report.inventory.as_ref().filter(|_| c.inventory_recorded == (true, true)) else {
            let which = match c.inventory_recorded {
                (false, false) => "either recording",
                (false, true) => "the baseline's recording",
                _ => "the candidate's recording",
            };
            caption(
                ui,
                format!(
                    "No hardware and software inventory was recorded in {which}, so driver and firmware versions cannot be compared."
                ),
            );
            ui.add_space(theme::SPACE);
            return;
        };
        if changes.is_empty() {
            caption(ui, "The recordings' inventories are identical: same kernel, drivers, firmware and hardware.");
            ui.add_space(theme::SPACE);
            return;
        }
        let (notable, other): (Vec<_>, Vec<_>) = changes.iter().partition(|ch| ch.notable);
        if notable.is_empty() {
            caption(ui, "No driver, kernel or firmware version differs.");
        }
        let rows: Vec<Vec<Fact>> = notable
            .iter()
            .map(|ch| {
                let value = |v: &Option<String>| shown_with_unit(&ch.path, v);
                vec![
                    RichText::new(class_word(ch.class)).strong().into(),
                    Fact { text: item_name(&ch.path).into(), tip: Some(sanitize_inline(&ch.path, 200)) },
                    value(&ch.old).into(),
                    if matches!(ch.kind, hypsicare_analyze::inventory::ChangeKind::Changed) {
                        value(&ch.new).into()
                    } else {
                        format!("{}: {}", kind_word(ch.kind), value(&ch.new)).into()
                    },
                ]
            })
            .collect();
        if !rows.is_empty() {
            facts(ui, t, "results-notable", &["Kind", "Item", "Baseline", "Candidate"], &rows);
        }
        if !other.is_empty() {
            let label = format!(
                "{} other difference{} in the inventories",
                other.len(),
                if other.len() == 1 { "" } else { "s" }
            );
            egui::CollapsingHeader::new(RichText::new(label).color(t.text_dim)).id_salt("results-other-changes").show(
                ui,
                |ui| {
                    for ch in other.iter().take(if self.show_all_changes { usize::MAX } else { OTHER_CHANGES_SHOWN }) {
                        caption(
                            ui,
                            format!(
                                "{}: {} {} to {}",
                                class_word(ch.class),
                                sanitize_inline(&ch.path, 70),
                                shown(&ch.old),
                                shown(&ch.new)
                            ),
                        );
                    }
                    if other.len() > OTHER_CHANGES_SHOWN && !self.show_all_changes && ui.button("Show all").clicked() {
                        self.show_all_changes = true;
                    }
                },
            );
        }
        ui.add_space(theme::SPACE);
    }

    fn graphs_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison, prefs: UnitPrefs) {
        section_heading(ui, "Side by side");
        caption(ui, "Time since the start of each run. Both sides share one value axis.");
        for g in &c.graphs {
            self.graph_pair(ui, t, c, g, prefs);
            ui.add_space(theme::SPACE);
        }
    }

    fn graph_pair(&self, ui: &mut Ui, t: &Tokens, c: &Comparison, g: &GraphPair, prefs: UnitPrefs) {
        let th = theme::current(ui.ctx());
        let side = |pick: fn(&PairSeries) -> &Reading<Vec<crate::widgets::graph::GraphPoint>>| -> (Vec<GraphSeries>, Vec<(&'static str, hypsicare_core::Missing)>) {
            let mut drawn = Vec::new();
            let mut missing = Vec::new();
            for s in &g.series {
                match pick(s) {
                    Reading::Value(points) => drawn.push(GraphSeries::new(s.label, th.series_color(s.kind), g.unit, points.clone())),
                    Reading::Unavailable(m) => missing.push((s.label, m.clone())),
                }
            }
            (drawn, missing)
        };
        let (b_drawn, b_missing) = side(|s| &s.baseline);
        let (c_drawn, c_missing) = side(|s| &s.candidate);
        let (lo, hi) = value_range(b_drawn.iter().chain(c_drawn.iter()), g.unit);
        card(ui, t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, g.title);
                for s in &g.series {
                    legend_dot(ui, th.series_color(s.kind));
                    caption(ui, s.label);
                }
            });
            let n = columns_for(ui.available_width(), 300.0, 2);
            ui.columns(n, |cols| {
                for (col, title, drawn, missing, len) in [
                    (0usize, "Baseline", &b_drawn, &b_missing, c.baseline_len_ms),
                    (1usize, "Candidate", &c_drawn, &c_missing, c.candidate_len_ms),
                ] {
                    let ui = &mut cols[col.min(n - 1)];
                    ui.label(RichText::new(title).color(t.text_dim));
                    if drawn.is_empty() {
                        for (label, m) in missing {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("{label}:")).color(t.text_dim));
                                state_label(ui, &describe_missing(m, &StateHints::thing(&label.to_lowercase())));
                            });
                        }
                        continue;
                    }
                    let len = len.max(1) as f64;
                    TimeGraph::new(("results-graph", g.title, title), g.title, drawn, (0.0, len))
                        .height(92.0)
                        .y_axis(YAxis::Fixed(lo, hi))
                        .gap_threshold_ms(g.gap_ms)
                        .sync_group(SYNC)
                        .x_labels(XLabels::SinceStart)
                        .prefs(prefs)
                        .show(ui);
                    for (label, m) in missing {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{label}:")).color(t.text_dim));
                            state_label(ui, &describe_missing(m, &StateHints::thing(&label.to_lowercase())));
                        });
                    }
                }
            });
        });
    }

    fn metrics_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison, prefs: UnitPrefs) {
        section_heading(ui, "Sensor levels");
        if c.report.metrics.is_empty() {
            caption(ui, "No sensor was recorded on both sides while the runs were going.");
            ui.add_space(theme::SPACE);
            return;
        }
        let rows: Vec<Vec<Fact>> = c
            .report
            .metrics
            .iter()
            .take(10)
            .map(|m| {
                vec![
                    RichText::new(sanitize_inline(&m.metric.0, 60)).monospace().small().into(),
                    format_value(m.unit, m.baseline.avg, prefs).into(),
                    format_value(m.unit, m.candidate.avg, prefs).into(),
                    percent(m.mean_percent).into(),
                    format_value(m.unit, m.candidate.max, prefs).into(),
                ]
            })
            .collect();
        let headers = ["Sensor", "Baseline mean", "Candidate mean", "Change", "Candidate max"];
        facts(ui, t, "results-metrics", &headers, &rows);
        ui.add_space(theme::SPACE);
    }

    fn overclock_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        let o = &c.report.overclock;
        section_heading(ui, "Failure indicators");
        let (word, color) = match o.verdict {
            OverclockVerdict::MoreInstabilitySignals => ("More failure indicators than the baseline", t.crit),
            OverclockVerdict::NoNewInstabilitySignals => {
                ("No new failure indicators (this does not prove stability)", t.text)
            }
            OverclockVerdict::NotComparable => ("Not comparable like for like", t.warn),
        };
        ui.label(RichText::new(word).strong().color(color));
        caption(ui, sanitize_inline(&o.statement, 300));
        for s in &o.instability_signals {
            ui.label(format!(
                "\u{2022} {}: baseline {}, candidate {}",
                sanitize_inline(&s.text, 120),
                s.baseline_count,
                s.candidate_count
            ));
        }
        for obs in o.observations.iter().take(8) {
            caption(ui, format!("\u{2022} {}", sanitize_inline(&obs.text, 200)));
        }
        ui.add_space(theme::SPACE);
    }

    fn caveats(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        if c.report.caveats.is_empty() {
            return;
        }
        section_heading(ui, "What this comparison cannot tell");
        for s in &c.report.caveats {
            ui.label(RichText::new(format!("\u{2022} {}", sanitize_inline(s, 300))).color(t.text_dim));
        }
    }
}

fn score_row(t: &Tokens, s: &ScoreDelta) -> Vec<RichText> {
    let unit = sanitize_inline(&s.unit, 20);
    let (word, color) = match s.improved {
        _ if s.not_comparable => ("not comparable", t.warn),
        Some(true) => ("better", t.ok),
        Some(false) => ("worse", t.warn),
        None => ("unchanged", t.text_dim),
    };
    vec![
        sanitize_inline(&s.name, 40).into(),
        format!("{} {unit}", score_value(s.baseline)).into(),
        format!("{} {unit}", score_value(s.candidate)).into(),
        // no change figure between different workloads
        if s.not_comparable {
            "\u{2014}".into()
        } else {
            format!("{} {unit} ({})", signed(s.delta), percent(s.percent)).into()
        },
        // the direction is part of the reading: an unchanged score still says which way is good
        RichText::new(format!("{word} ({} is better)", if s.higher_is_better { "higher" } else { "lower" }))
            .color(color),
    ]
}

/// A card in a [`card_grid`], whose cells would stretch the words of a wrapped line over the whole width.
fn plain_card(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui)) {
    card(ui, t, |ui| ui.with_layout(Layout::top_down(Align::Min), add));
}

/// A cell of [`facts`]: its text and what it says when pointed at.
struct Fact {
    text: RichText,
    tip: Option<String>,
}

impl<T: Into<RichText>> From<T> for Fact {
    fn from(text: T) -> Self {
        Self { text: text.into(), tip: None }
    }
}

impl Fact {
    fn show(&self, ui: &mut Ui) {
        let label = ui.add(egui::Label::new(self.text.clone()).wrap());
        if let Some(tip) = &self.tip {
            label.on_hover_text(tip);
        }
    }
}

/// The widths of columns whose widest cells are `natural` points wide, over `room` points: what is spare is
/// shared equally, and where they do not fit the widest give way first. `None` when a column would get
/// narrower than [`FACT_MIN`].
fn column_widths(natural: &[f32], room: f32) -> Option<Vec<f32>> {
    let mut sorted = natural.to_vec();
    sorted.sort_by(f32::total_cmp);
    let mut left = room;
    for (i, w) in sorted.iter().enumerate() {
        let share = left / (sorted.len() - i) as f32;
        if *w > share {
            return (share >= FACT_MIN).then(|| natural.iter().map(|w| w.min(share)).collect());
        }
        left -= w;
    }
    let spare = left.max(0.0) / natural.len().max(1) as f32;
    Some(natural.iter().map(|w| w + spare).collect())
}

/// A table of the comparison: a grid where the columns have room, and one block of "column: value" lines per
/// row where they do not. The first cell of a row names it.
fn facts(ui: &mut Ui, t: &Tokens, id: &str, headers: &[&str], rows: &[Vec<Fact>]) {
    let gap = 12.0;
    let heads: Vec<Fact> = headers.iter().map(|h| RichText::new(*h).strong().color(t.text_dim).into()).collect();
    let wide = |c: Option<&Fact>| {
        c.map_or(0.0, |c| {
            let text = egui::WidgetText::from(c.text.clone());
            text.into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, TextStyle::Body).size().x.ceil()
        })
    };
    let natural: Vec<f32> =
        (0..headers.len()).map(|i| rows.iter().map(|r| wide(r.get(i))).fold(wide(heads.get(i)), f32::max)).collect();
    let room = ui.available_width() - gap * (headers.len() as f32 - 1.0);
    if let Some(widths) = column_widths(&natural, room) {
        let widest = widths.iter().copied().fold(0.0, f32::max);
        let grid = egui::Grid::new(id).striped(true).num_columns(headers.len()).spacing([gap, 4.0]);
        grid.max_col_width(widest).show(ui, |ui| {
            for row in std::iter::once(&heads).chain(rows) {
                for (fact, width) in row.iter().zip(&widths) {
                    let size = vec2(*width, ui.spacing().interact_size.y);
                    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                        ui.set_width(*width);
                        fact.show(ui);
                    });
                }
                ui.end_row();
            }
        });
        return;
    }
    for (index, row) in rows.iter().enumerate() {
        let mut cells = row.iter().zip(headers);
        if let Some((name, _)) = cells.next() {
            ui.label(name.text.clone().strong());
        }
        ui.indent((id, index), |ui| {
            for (value, header) in cells {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("{header}:")).color(t.text_dim));
                    value.show(ui);
                });
            }
        });
    }
}

fn legend_dot(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

/// The value axis both sides of a graph share, with a little room around the data.
fn value_range<'a>(series: impl Iterator<Item = &'a GraphSeries>, unit: Unit) -> (f64, f64) {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for s in series {
        for p in &s.points {
            if let Some(v) = p.v.filter(|v| v.is_finite()) {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
    }
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, 1.0);
    }
    let pad = ((hi - lo) * 0.08).max(if hi.abs() > 1.0 { hi.abs() * 0.01 } else { 0.1 });
    if unit == Unit::Count {
        // whole numbers: no axis of tenths of an event
        return (0.0, (hi + pad).max(4.0));
    }
    let zero = unit == Unit::Watts;
    (if zero { 0.0_f64.min(lo) } else { lo - pad }, hi + pad)
}

impl View for ResultsView {
    fn id(&self) -> ViewId {
        ViewId::Results
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        if matches!(ctx.state.focus, Some(EvidenceTarget::TestRun(_)))
            && let Some(EvidenceTarget::TestRun(run)) = ctx.state.focus.take()
        {
            self.want_run = Some(run);
            self.run_note = None;
        }
        if self.provider.is_none() {
            self.provider = Some(if ctx.state.synthetic {
                Arc::new(DemoProvider::default()) as Arc<dyn ResultsProvider>
            } else {
                Arc::new(RealProvider::new(ctx.state.paths.clone()))
            });
        }
        self.start_load(ctx);
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.data.cancel();
        self.compare.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.copy.poll(ui, ctx);
        if self.provider.is_none() {
            self.on_show(ctx);
        }
        // first, so that a load that arrives now knows whether another one follows
        self.sync_unrecorded(ctx, ui.input(|i| i.time));
        if self.data.poll() {
            self.adopt();
        }
        if let Some(t) = self.reload_at
            && ui.input(|i| i.time) >= t
            && !self.data.is_loading()
        {
            self.reload_at = None;
            self.start_load(ctx);
        } else if self.reload_at.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
        }
        if self.marking.poll() {
            let marked = self.marked_key.take();
            match self.marking.error() {
                Some(e) => {
                    self.mark_sent = None;
                    ctx.toast_error(format!("The baseline mark was not saved: {}", sanitize_inline(&e.detail, 160)))
                }
                None => {
                    if let Some(k) = marked {
                        self.picks.note_marked(&k);
                    }
                    self.reload_at = Some(0.0);
                }
            }
        }
        self.compare.poll();
        if ctx.confirmed(CONFIRM_ID) == Some(true) {
            let label = sanitize_inline(self.mark_label.trim(), LABEL_MAX);
            if let (false, Some((key, started)), Some(p)) =
                (label.is_empty(), self.mark_target.take(), self.provider.clone())
            {
                let l = label.clone();
                self.mark_sent = Some((key.run.clone(), label));
                self.marked_key = Some(key.clone());
                self.marking.start(&ctx.services.jobs, "results-mark-baseline", move |cancel| {
                    p.mark_baseline(&key, started, &l, cancel)
                });
            }
        }

        // the comparison sits beside the table where both have room, and takes its place where they do not
        let width = ui.available_width();
        let panel = (width * 0.5).clamp(PANEL_MIN, PANEL_MAX);
        let beside = MasterDetail::new("results", None).panel_width(panel).side_by_side(width);
        let min_height = if beside { 420.0 } else { 560.0 };
        page_scroll(ui, "results-page", min_height, |ui| {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx);
            if self.nothing_stored() {
                self.notes(ui, &ctx.tokens());
                self.empty_state(ui, ctx);
                return;
            }
            if self.picks.len() < 2 {
                self.top(ui, ctx, beside);
                // a click that completes the pair opens the comparison where it takes the page
                if self.list(ui, ctx) {
                    open_details(ui.ctx(), "results");
                }
                return;
            }
            if beside {
                self.top(ui, ctx, beside);
            }
            let name = format!("comparison with {}", self.pick_text(self.picks.candidate()));
            let t = ctx.tokens();
            let spec = MasterDetail::new("results", Some(&name)).panel_width(panel);
            master_detail(ui, &t, spec, |ui, pane, ctl| match pane {
                Pane::List => {
                    if !beside {
                        self.top(ui, ctx, beside);
                    }
                    if self.list(ui, ctx) {
                        ctl.open();
                    }
                }
                Pane::Details => {
                    // Ctrl+F needs the list and its filter field back
                    if ctl.is_narrow() && ctx.state.focus_search {
                        ctl.close();
                        self.focus_pending = true;
                        ui.ctx().request_repaint();
                    }
                    if ctl.is_narrow() && ui.button("Swap baseline and candidate").clicked() {
                        self.picks.swap();
                        self.refilter();
                        self.pair_changed(ctx);
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("results-compare-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.compare_panel(ui, ctx));
                }
            });
        });
        self.pair_changed(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::CancelToken;

    fn demo() -> (DemoProvider, model::ResultsData) {
        let p = DemoProvider::default();
        let d = p.load(&CancelToken::new()).expect("loads");
        (p, d)
    }

    #[test]
    fn a_score_between_different_scenes_reads_not_comparable_with_no_change_figure() {
        let t = crate::theme::Theme::dark().tokens;
        let mut s = ScoreDelta {
            name: "Average FPS".into(),
            unit: "fps".into(),
            baseline: 100.0,
            candidate: 130.0,
            delta: 30.0,
            percent: None,
            higher_is_better: true,
            improved: None,
            not_comparable: true,
        };
        let text = |s: &ScoreDelta| score_row(&t, s).iter().map(|c| c.text().to_string()).collect::<Vec<_>>();
        let row = text(&s);
        assert_eq!(row[3], "\u{2014}");
        assert_eq!(row[4], "not comparable (higher is better)");
        s.not_comparable = false;
        assert_eq!(text(&s)[4], "unchanged (higher is better)");
    }

    #[test]
    fn columns_share_spare_room_and_the_widest_give_way_first() {
        assert_eq!(column_widths(&[50.0, 100.0], 170.0), Some(vec![60.0, 110.0]));
        // five columns in the 450 points of the panel at 1280: the short ones stay whole
        let w = column_widths(&[62.0, 80.0, 80.0, 135.0, 150.0], 402.0).expect("a grid");
        assert_eq!(w, [62.0, 80.0, 80.0, 90.0, 90.0]);
        assert_eq!(column_widths(&[62.0, 80.0, 80.0, 135.0, 150.0], 320.0), None);
        assert_eq!(column_widths(&[], 100.0), Some(vec![]));
    }

    #[test]
    fn inventory_entries_have_words_and_name_the_item_they_are_about() {
        for (path, name) in [
            ("kernel.release", "Kernel version"),
            ("bios.new_field", "bios.new_field"),
            ("gpus[0000:01:00.0].driver.nvidia_driver_version", "NVIDIA driver version (0000:01:00.0)"),
            ("pci_devices[0000:01:00.0].link.current_width", "PCI link width (0000:01:00.0)"),
            ("memory.modules[DIMM 1]", "Memory module (DIMM 1)"),
            // two drives of one model differ at the end only
            (
                "drives[Samsung SSD 990 PRO with Heatsink 2TB S7HENJ0W123456].firmware_rev",
                "Drive firmware (Samsung SSD 990 PRO with Heatsink 2TB S7HENJ0W123456)",
            ),
        ] {
            assert_eq!(item_name(path), name);
        }
        assert!(ITEM_WORDS.is_sorted(), "in order, so that an entry is easy to find");
    }

    #[test]
    fn inventory_values_carry_their_unit() {
        let value = |path: &str, v: &str| shown_with_unit(path, &Some(v.to_string()));
        assert_eq!(value("memory.modules[A2].configured_speed_mts", "4800"), "4800 MT/s");
        assert_eq!(value("memory.modules[A2].size_bytes", "17179869184"), "16.0 GiB");
        assert_eq!(value("pci_devices[0000:01:00.0].link.current_width", "8"), "8");
        // a state stays a state
        assert_eq!(value("memory.modules[A2].speed_mts", "<unavailable: Error>"), "<unavailable: Error>");
        assert_eq!(shown_with_unit("memory.modules[A2].size_bytes", &None), "(not set)");
    }

    #[test]
    fn coming_from_compare_to_the_newer_run_is_judged_against_the_earlier_one() {
        let (p, d) = demo();
        let benches: Vec<RunKey> = d.rows.iter().filter(|r| r.test == "CPU benchmark").map(|r| r.key.clone()).collect();
        let (newer, older) = (benches[0].clone(), benches[1].clone());
        let mut v = ResultsView { want_run: Some(newer.run.clone()), ..ResultsView::default() };
        v.adopt_data(d);
        assert_eq!(v.picks.role(&newer), Role::Candidate);
        assert_eq!(v.filters.kind, Some(hypsicare_core::TestKind::CpuBench), "only runs of the same kind");
        v.picks.toggle(older.clone());
        v.refilter();
        let (b, c) = v.picks.pair().expect("a pair");
        assert_eq!((&b, &c), (&older, &newer));
        let report = p.compare(&b, &c, &CancelToken::new()).expect("compares").report;
        let multi = report.scores.iter().find(|s| s.name == "Multi-core").expect("multi-core");
        assert_eq!(multi.improved, Some(true), "a faster machine reads better");
    }

    #[test]
    fn an_unrecorded_run_is_counted_listed_first_and_found() {
        let (_, d) = demo();
        let stored = d.rows.len();
        let mut new = d.rows[0].clone();
        new.key.run = hypsicare_core::TestRunId("just-finished".into());
        new.session = model::NOT_RECORDED.to_string();
        new.started_ms = new.started_ms.map(|t| t + 3_600_000);
        let mut v = ResultsView { want_run: Some(new.key.run.clone()), ..ResultsView::default() };
        v.unrecorded = vec![new.clone()];
        // a save is still on its way: the wait is kept across this load
        v.reload_at = Some(1.0);
        v.adopt_data(d.clone());
        assert!(v.want_run.is_some() && v.run_note.is_some());
        assert_eq!(v.all_rows().count(), stored + 1);
        assert_eq!(v.table.row(0).map(|r| &r.key), Some(&new.key), "newest first");
        assert_eq!(v.row_of(&new.key).map(|r| &r.key), Some(&new.key));
        // the reload after the save does not have it either: said, and it stays said
        v.reload_at = None;
        v.adopt_data(d.clone());
        assert!(v.want_run.is_none());
        v.adopt_data(d);
        assert!(v.run_note.as_deref().is_some_and(|n| n.contains("cannot be compared")));
    }

    #[test]
    fn the_note_about_an_unrecorded_run_goes_once_a_recording_holds_it() {
        let (_, d) = demo();
        let mut v = ResultsView {
            note_about: Some(d.rows[0].key.run.clone()),
            run_note: Some("That run is in no recording".into()),
            ..ResultsView::default()
        };
        let mut without = d.clone();
        without.rows.remove(0);
        v.adopt_data(without);
        assert!(v.run_note.is_some(), "still in no recording");
        v.adopt_data(d);
        assert!(v.run_note.is_none());
    }
}
