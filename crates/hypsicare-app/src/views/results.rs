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
mod model;
#[path = "results/provider.rs"]
mod provider;

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_seconds, format_utc_datetime, format_value};
use crate::widgets::graph::{GraphSeries, TimeGraph, XLabels, YAxis};
use crate::widgets::{
    Column, ConfirmRequest, PasswordPrompt, StateHints, TableState, VirtualTable, caption, describe_missing,
    page_title, sanitize_inline, section_heading, state_label, verdict_chip,
};
use demo::DemoProvider;
use egui::{CornerRadius, Frame, Margin, RichText, Stroke, Ui};
use hypsicare_analyze::compare::{OverclockVerdict, ScoreDelta};
use hypsicare_core::{Reading, TestKind, TestRunId, Unit};
use model::{
    Filters, Picks, ResultRow, ResultsData, Role, RunKey, VerdictFilter, by_date, by_duration, by_score, by_verdict,
    kind_label,
};
use provider::{Comparison, GraphPair, PairSeries, RealProvider, ResultsProvider};
use std::sync::Arc;

/// Id of the confirmation the baseline button opens.
const CONFIRM_ID: &str = "results-mark-baseline";
/// Seconds after a test finishes before the table reads the saved results again.
const RELOAD_AFTER_FINISH: f64 = 1.5;
/// The graph sync group of the comparison.
const SYNC: &str = "results-compare";
/// Rows of the other inventory differences shown before the user asks for all.
const OTHER_CHANGES_SHOWN: usize = 12;
/// Longest baseline label.
const LABEL_MAX: usize = 40;

/// Kinds offered in the kind filter, in menu order.
const KIND_CHOICES: [TestKind; 10] = [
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
    /// The mark that was confirmed and is being written, or was written last.
    mark_sent: Option<String>,
    /// The result the open confirmation is about (the run and its start time).
    mark_target: Option<(RunKey, Option<i64>)>,
    marking: Async<()>,
    /// When the table is read again after a test finished (the save of its result is under way).
    reload_at: Option<f64>,
    notes: Vec<String>,
    sessions: usize,
    loaded: bool,
    show_all_changes: bool,
    /// A run an evidence link asked for ([`EvidenceTarget::TestRun`]): picked once the list is loaded.
    want_run: Option<TestRunId>,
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
            marking: Async::default(),
            reload_at: None,
            notes: Vec::new(),
            sessions: 0,
            loaded: false,
            show_all_changes: false,
            want_run: None,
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

fn new_table() -> VirtualTable<ResultRow> {
    let columns = vec![
        Column {
            title: "Pick",
            width: 62.0,
            cmp: None,
            cell: |ui: &mut Ui, r: &ResultRow| {
                if r.role != Role::None {
                    ui.label(RichText::new(r.role.word()).strong().color(tokens_of(ui).accent));
                }
            },
            right: false,
        },
        Column {
            title: "Date",
            width: 128.0,
            cmp: Some(by_date),
            cell: |ui: &mut Ui, r: &ResultRow| {
                ui.label(&r.date);
            },
            right: false,
        },
        Column {
            title: "Test",
            width: 112.0,
            cmp: Some(|a: &ResultRow, b: &ResultRow| a.test.cmp(&b.test)),
            cell: |ui: &mut Ui, r: &ResultRow| {
                let l = ui.label(RichText::new(&r.test).strong());
                if let Some(k) = r.kind {
                    l.on_hover_text(format!("{} ({})", kind_label(k), k.name()));
                }
            },
            right: false,
        },
        Column {
            title: "Preset",
            width: 106.0,
            cmp: Some(|a: &ResultRow, b: &ResultRow| a.preset.cmp(&b.preset)),
            cell: |ui: &mut Ui, r: &ResultRow| {
                ui.label(RichText::new(&r.preset).color(tokens_of(ui).text_dim));
            },
            right: false,
        },
        Column {
            title: "Verdict",
            width: 236.0,
            cmp: Some(by_verdict),
            cell: |ui: &mut Ui, r: &ResultRow| {
                if r.provisional {
                    ui.label(RichText::new("still running, not final").color(tokens_of(ui).text_dim))
                        .on_hover_text("The recording is still open and no result has been written for this run yet.");
                } else {
                    verdict_chip(ui, &r.verdict);
                }
            },
            right: false,
        },
        Column {
            title: "Score",
            width: 150.0,
            cmp: Some(by_score),
            cell: |ui: &mut Ui, r: &ResultRow| match &r.score {
                Some(s) => {
                    ui.label(s).on_hover_text(&r.score_hover);
                }
                None => {
                    ui.label(RichText::new("\u{2014}").color(tokens_of(ui).text_dim))
                        .on_hover_text("This test does not produce a score.");
                }
            },
            right: false,
        },
        Column {
            title: "Duration",
            width: 84.0,
            cmp: Some(by_duration),
            cell: |ui: &mut Ui, r: &ResultRow| {
                ui.label(r.duration_text());
            },
            right: true,
        },
        Column {
            title: "Session",
            width: 200.0,
            cmp: Some(|a: &ResultRow, b: &ResultRow| a.session.cmp(&b.session)),
            cell: |ui: &mut Ui, r: &ResultRow| {
                let t = tokens_of(ui);
                ui.label(RichText::new(&r.session).monospace().small().color(t.text_dim));
                if let Some(tag) = &r.tag {
                    ui.label(RichText::new(tag).small().strong().color(t.accent_2));
                }
            },
            right: false,
        },
    ];
    VirtualTable::new(columns, ResultRow::search_text).with_row_height(24.0)
}

fn card<R>(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(t.bg_raised)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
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

/// A JSON value as the text a person reads: strings without their quotes.
fn shown(v: &Option<String>) -> String {
    v.as_deref().map_or_else(|| "(not set)".to_string(), |s| sanitize_inline(s.trim_matches('"'), 80))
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
        let Some(d) = self.data.take_value() else { return };
        self.rows = d.rows;
        self.notes = d.notes;
        self.sessions = d.sessions;
        self.loaded = true;
        self.picks.retain_in(&self.rows);
        if let Some(run) = self.want_run.take() {
            match self.rows.iter().find(|r| r.key.run == run).map(|r| r.key.clone()) {
                Some(key) => {
                    self.filters = Filters::default();
                    self.tstate.filter.clear();
                    self.picks.clear();
                    self.picks.toggle(key);
                }
                None => self.notes.push(format!(
                    "The run {} is not in any recording yet (it was not recorded, or the recorder has not stored it).",
                    sanitize_inline(&run.0, 60)
                )),
            }
        }
        self.refilter();
    }

    /// Rebuilds the table rows from the loaded rows, the filters and the picks.
    fn refilter(&mut self) {
        let rows: Vec<ResultRow> = self
            .rows
            .iter()
            .chain(self.unrecorded.iter().filter(|u| !self.rows.iter().any(|r| r.key.run == u.key.run)))
            .filter(|r| self.filters.accepts(r))
            .map(|r| ResultRow { role: self.picks.role(&r.key), ..r.clone() })
            .collect();
        self.tstate.selected = rows
            .iter()
            .position(|r| r.role == Role::Candidate)
            .or_else(|| rows.iter().position(|r| r.role == Role::Baseline));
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
        self.rows.iter().find(|r| r.key == *key)
    }

    fn pick_text(&self, key: Option<&RunKey>) -> String {
        match key.and_then(|k| self.row_of(k)) {
            Some(r) => format!("{} \u{b7} {} \u{b7} {}", r.test, r.preset, r.date),
            None => "\u{2014}".to_string(),
        }
    }

    // ---- top bars -----------------------------------------------------------------------------------------

    fn filter_bar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let focus_search = ctx.state.focus_search;
        let mut changed = false;
        let mut reload = false;
        ui.horizontal_wrapped(|ui| {
            let l = ui.label("Filter");
            let before = self.tstate.filter.clone();
            let field = ui
                .add(
                    egui::TextEdit::singleline(&mut self.tstate.filter)
                        .hint_text("date, test, verdict, session...")
                        .desired_width(240.0),
                )
                .labelled_by(l.id);
            if focus_search {
                field.request_focus();
            }
            changed |= before != self.tstate.filter;
            let l = ui.label("Verdict");
            egui::ComboBox::from_id_salt("results-verdict")
                .selected_text(self.filters.verdict.label())
                .show_ui(ui, |ui| {
                    for v in VerdictFilter::ALL {
                        changed |= ui.selectable_value(&mut self.filters.verdict, v, v.label()).changed();
                    }
                })
                .response
                .labelled_by(l.id);
            let l = ui.label("Test");
            let kind_text = self.filters.kind.map_or("All tests", kind_label);
            egui::ComboBox::from_id_salt("results-kind")
                .selected_text(kind_text)
                .show_ui(ui, |ui| {
                    changed |= ui.selectable_value(&mut self.filters.kind, None, "All tests").changed();
                    for k in KIND_CHOICES {
                        changed |= ui.selectable_value(&mut self.filters.kind, Some(k), kind_label(k)).changed();
                    }
                })
                .response
                .labelled_by(l.id);
            if (!self.filters.is_default() || !self.tstate.filter.is_empty()) && ui.button("Clear filters").clicked() {
                self.tstate.filter.clear();
                self.filters = Filters::default();
                changed = true;
            }
            if ui.button("Refresh").on_hover_text("Read the recordings again").clicked() {
                reload = true;
            }
            if self.data.is_loading() {
                ui.spinner();
            }
        });
        if changed {
            self.refilter();
        }
        if reload {
            self.start_load(ctx);
        }
    }

    fn count_line(&self, ui: &mut Ui) {
        let shown = self.table.visible_len();
        let total = self.rows.len();
        let mut s = format!(
            "{shown} of {total} result{} from {} recording{}",
            if total == 1 { "" } else { "s" },
            self.sessions,
            if self.sessions == 1 { "" } else { "s" }
        );
        let saved = self.rows.iter().filter(|r| r.session == provider::SAVED_RESULT).count();
        if saved > 0 {
            s.push_str(&format!(" and {saved} saved result{} without a recording", if saved == 1 { "" } else { "s" }));
        }
        if shown != total {
            s.push_str(" (filtered)");
        }
        caption(ui, s);
    }

    fn selection_bar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let mut clear = false;
        let mut swap = false;
        let mut copy = false;
        {
            if self.picks.is_empty() {
                caption(
                    ui,
                    "Click a row to pick it as the baseline, then another as the candidate to compare them. A third click replaces the older pick; click a picked row to unpick it.",
                );
            }
            if self.picks.len() == 1 {
                // a single pick has no pair yet: show it by role
                if let Some(r) = self.rows.iter().find(|r| self.picks.role(&r.key) == Role::Baseline) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Baseline:").strong());
                        ui.label(format!("{} \u{b7} {} \u{b7} {}", r.test, r.preset, r.date));
                        caption(ui, "Pick a second result to compare.");
                        clear = ui.button("Clear").clicked();
                        copy = ui.button("Copy as Markdown").clicked();
                    });
                }
            }
            if self.picks.len() == 2 {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Baseline:").strong());
                    ui.label(self.pick_text(self.picks.baseline()));
                    ui.label(RichText::new("Candidate:").strong());
                    ui.label(self.pick_text(self.picks.candidate()));
                    swap = ui.button("Swap").on_hover_text("Exchange baseline and candidate").clicked();
                    clear = ui.button("Clear").clicked();
                    copy = ui
                        .button("Copy as Markdown")
                        .on_hover_text("Copies both picked runs, identifiers replaced")
                        .clicked();
                });
            }
            self.baseline_row(ui, ctx);
        }
        if let (true, false, Some(p)) = (copy, self.copy.is_busy(), self.provider.clone()) {
            let keys = self.picks.keys().to_vec();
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
        let target_row = target.as_ref().and_then(|k| self.rows.iter().find(|r| &r.key == k));
        let label = sanitize_inline(self.mark_label.trim(), LABEL_MAX);
        let mut open = false;
        ui.horizontal_wrapped(|ui| {
            let l = ui.label("Baseline label");
            ui.add(egui::TextEdit::singleline(&mut self.mark_label).desired_width(120.0)).labelled_by(l.id);
            let ready = target_row.is_some() && !label.is_empty() && !self.marking.is_loading();
            let b = ui.add_enabled(ready, egui::Button::new("Mark picked result as baseline"));
            let b = b.on_hover_text(
                "Adds the note \"baseline: <label>\" to the saved copy of the result you picked last. No recording needs to be running.",
            );
            open = b.clicked();
            if target_row.is_none() {
                caption(ui, "Pick a result first.");
            } else if label.eq_ignore_ascii_case("stock") {
                caption(ui, "\"stock\" declares the settings of that result to be your restored stock settings.");
            }
            if let Some(m) = &self.mark_sent {
                caption(ui, format!("Marked as \"baseline: {m}\"."));
            }
        });
        if open && let Some(row) = target_row {
            self.mark_target = Some((row.key.clone(), row.started_ms));
            ctx.confirm(ConfirmRequest {
                id: CONFIRM_ID.into(),
                title: "Mark this result as a baseline?".into(),
                summary: format!(
                    "This adds the note \"baseline: {label}\" to the saved copy of {} ({}). It changes no setting and starts nothing. \
                     Later comparisons show the result as a baseline. The label \"stock\" declares that the settings of that run are your restored stock settings. \
                     No password prompt follows.",
                    row.test, row.date
                ),
                command: Some(format!("annotate: baseline: {label}")),
                password: PasswordPrompt::None,
                confirm_label: "Add note".into(),
                destructive: false,
            });
        }
    }

    // ---- states ---------------------------------------------------------------------------------------------

    fn empty_state(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        card(ui, &t, |ui| {
            if self.data.is_loading() && !self.loaded {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the stored results...");
                });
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
                ui.spinner();
                ui.label("Comparing the two runs...");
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
        self.summary_cards(ui, &t, &c);
        ui.add_space(theme::SPACE);
        self.warnings(ui, &t, &c);
        self.scores_section(ui, &t, &c);
        self.errors_section(ui, &t, &c);
        self.settings_section(ui, &t, &c);
        self.system_section(ui, &t, &c);
        self.graphs_section(ui, &t, &c, prefs);
        self.metrics_section(ui, &t, &c, prefs);
        self.overclock_section(ui, &t, &c);
        self.caveats(ui, &t, &c);
    }

    fn summary_cards(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        ui.columns(2, |cols| {
            for (col, (title, key, sum, mark)) in cols.iter_mut().zip([
                ("Baseline", &c.baseline, &c.report.baseline, c.report.baseline_mark.as_ref()),
                ("Candidate", &c.candidate, &c.report.candidate, None),
            ]) {
                card(col, t, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(title).strong().color(t.accent));
                        ui.label(RichText::new(sanitize_inline(&sum.label, 80)).strong());
                    });
                    if let Some(v) = &sum.verdict {
                        ui.horizontal(|ui| {
                            verdict_chip(ui, v);
                        });
                    }
                    caption(
                        ui,
                        format!(
                            "{} \u{b7} {}",
                            format_utc_datetime(sum.span.start_ms),
                            format_seconds(sum.span.end_ms.saturating_sub(sum.span.start_ms) as f64 / 1000.0)
                        ),
                    );
                    caption(ui, format!("recording {}", key.session));
                    if let Some(m) = mark {
                        let stock = if m.stock { " (stock settings restored by the user)" } else { "" };
                        ui.label(
                            RichText::new(format!("Baseline tag: {}{stock}", sanitize_inline(&m.label, 60)))
                                .strong()
                                .color(t.accent_2),
                        );
                    }
                });
            }
        });
        if let Some(s) = &c.stock {
            caption(
                ui,
                format!(
                    "The newest recording marked as stock settings before the candidate is {} (marked {}).",
                    s.session,
                    format_utc_datetime(s.marked_ms)
                ),
            );
        }
    }

    fn warnings(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        for w in &c.report.not_like_for_like {
            ui.label(RichText::new(format!("Not like for like: {}", sanitize_inline(w, 240))).color(t.warn));
        }
        for m in &c.report.missing {
            ui.label(RichText::new(format!("Could not compare: {}", sanitize_inline(m, 240))).color(t.text_dim));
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
        egui::Grid::new("results-scores").striped(true).num_columns(5).spacing([18.0, 4.0]).show(ui, |ui| {
            for h in ["Score", "Baseline", "Candidate", "Change", "Reading"] {
                ui.label(RichText::new(h).strong().color(t.text_dim));
            }
            ui.end_row();
            for s in &c.report.scores {
                self.score_row(ui, t, s);
            }
        });
        ui.add_space(theme::SPACE);
    }

    fn score_row(&self, ui: &mut Ui, t: &Tokens, s: &ScoreDelta) {
        let unit = sanitize_inline(&s.unit, 20);
        ui.label(sanitize_inline(&s.name, 40));
        ui.label(format!("{} {unit}", score_value(s.baseline)));
        ui.label(format!("{} {unit}", score_value(s.candidate)));
        ui.label(format!("{} {unit} ({})", signed(s.delta), percent(s.percent)));
        let (word, color) = match s.improved {
            Some(true) => ("better", t.ok),
            Some(false) => ("worse", t.warn),
            None => ("unchanged", t.text_dim),
        };
        ui.label(RichText::new(word).color(color)).on_hover_text(if s.higher_is_better {
            "Higher is better for this score."
        } else {
            "Lower is better for this score."
        });
        ui.end_row();
    }

    fn errors_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        let e = &c.report.errors;
        section_heading(ui, "Errors");
        let count = |v: Option<u64>| v.map_or("not checked".to_string(), |n| n.to_string());
        let first = |v: Option<u64>| v.map_or("none recorded".to_string(), |ms| format_seconds(ms as f64 / 1000.0));
        egui::Grid::new("results-errors").striped(true).num_columns(3).spacing([18.0, 4.0]).show(ui, |ui| {
            ui.label("");
            ui.label(RichText::new("Baseline").strong().color(t.text_dim));
            ui.label(RichText::new("Candidate").strong().color(t.text_dim));
            ui.end_row();
            ui.label("Verified errors");
            ui.label(count(e.baseline_errors));
            ui.label(count(e.candidate_errors));
            ui.end_row();
            ui.label("Time to first error");
            ui.label(first(e.baseline_first_error_ms));
            ui.label(first(e.candidate_first_error_ms));
            ui.end_row();
        });
        ui.add_space(theme::SPACE);
    }

    fn settings_section(&self, ui: &mut Ui, t: &Tokens, c: &Comparison) {
        section_heading(ui, "Settings");
        if c.report.params.is_empty() {
            caption(ui, "No test setting differs between the two runs.");
            ui.add_space(theme::SPACE);
            return;
        }
        egui::Grid::new("results-params").striped(true).num_columns(3).spacing([18.0, 4.0]).show(ui, |ui| {
            for h in ["Setting", "Baseline", "Candidate"] {
                ui.label(RichText::new(h).strong().color(t.text_dim));
            }
            ui.end_row();
            for p in &c.report.params {
                ui.label(RichText::new(sanitize_inline(&p.path, 60)).monospace());
                ui.label(shown(&p.baseline));
                ui.label(shown(&p.candidate));
                ui.end_row();
            }
        });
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
        egui::Grid::new("results-notable").striped(true).num_columns(4).spacing([18.0, 4.0]).show(ui, |ui| {
            for ch in &notable {
                ui.label(RichText::new(class_word(ch.class)).strong());
                ui.label(RichText::new(sanitize_inline(&ch.path, 70)).monospace().small());
                ui.label(shown(&ch.old));
                ui.label(if matches!(ch.kind, hypsicare_analyze::inventory::ChangeKind::Changed) {
                    shown(&ch.new)
                } else {
                    format!("{}: {}", kind_word(ch.kind), shown(&ch.new))
                });
                ui.end_row();
            }
        });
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
        caption(
            ui,
            "Each graph starts at the beginning of its run; the time axis counts back from the end of the run. Both sides share one value axis.",
        );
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
            ui.columns(2, |cols| {
                for (col, title, drawn, missing, len) in [
                    (0usize, "Baseline", &b_drawn, &b_missing, c.baseline_len_ms),
                    (1usize, "Candidate", &c_drawn, &c_missing, c.candidate_len_ms),
                ] {
                    let ui = &mut cols[col];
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
                        .gap_threshold_ms((len / 48.0 * 2.5).max(5000.0))
                        .sync_group(SYNC)
                        .x_labels(XLabels::RelativeToNow(len))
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
        egui::Grid::new("results-metrics").striped(true).num_columns(5).spacing([18.0, 4.0]).show(ui, |ui| {
            for h in ["Sensor", "Baseline mean", "Candidate mean", "Change", "Candidate max"] {
                ui.label(RichText::new(h).strong().color(t.text_dim));
            }
            ui.end_row();
            for m in c.report.metrics.iter().take(10) {
                ui.label(RichText::new(sanitize_inline(&m.metric.0, 60)).monospace().small());
                ui.label(format_value(m.unit, m.baseline.avg, prefs));
                ui.label(format_value(m.unit, m.candidate.avg, prefs));
                ui.label(percent(m.mean_percent));
                ui.label(format_value(m.unit, m.candidate.max, prefs));
                ui.end_row();
            }
        });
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
    let zero = matches!(unit, Unit::Watts | Unit::Count);
    (if zero { 0.0_f64.min(lo) } else { lo - pad }, hi + pad)
}

impl View for ResultsView {
    fn id(&self) -> ViewId {
        ViewId::Results
    }

    fn accepts_global_search(&self) -> bool {
        true
    }

    fn set_global_search(&mut self, query: &str, _ctx: &mut ViewCtx<'_>) {
        self.tstate.filter = query.chars().take(200).collect();
        self.refilter();
    }

    fn global_search_text(&self) -> Option<String> {
        Some(self.tstate.filter.clone())
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        if matches!(ctx.state.focus, Some(EvidenceTarget::TestRun(_)))
            && let Some(EvidenceTarget::TestRun(run)) = ctx.state.focus.take()
        {
            self.want_run = Some(run);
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
        if self.data.poll() {
            self.adopt();
        }
        self.sync_unrecorded(ctx, ui.input(|i| i.time));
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
            match self.marking.error() {
                Some(e) => {
                    ctx.toast_error(format!("The baseline mark was not saved: {}", sanitize_inline(&e.detail, 160)))
                }
                None => {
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
                self.marking.start(&ctx.services.jobs, "results-mark-baseline", move |cancel| {
                    p.mark_baseline(&key, started, &l, cancel)
                });
                self.mark_sent = Some(label);
            }
        }

        let t = ctx.tokens();
        page_title(ui, "Results");
        caption(
            ui,
            "Every saved test result and every result inside a recording. A verdict says what the test verified, never that the hardware is good.",
        );
        if ctx.state.synthetic {
            ui.label(RichText::new("Demo data: these recordings and results are synthetic, written for this window. None of them come from this machine.").color(t.warn));
        }
        ui.add_space(theme::SPACE / 2.0);
        self.filter_bar(ui, ctx);
        for n in &self.notes {
            ui.label(RichText::new(sanitize_inline(n, 300)).color(t.warn));
        }
        self.count_line(ui);
        ui.add_space(theme::SPACE / 2.0);
        self.selection_bar(ui, ctx);
        ui.add_space(theme::SPACE / 2.0);

        if self.picks.len() == 2 {
            let half = (ui.available_height() * 0.55).clamp(200.0, 1800.0);
            egui::Panel::bottom("results-compare-panel")
                .resizable(true)
                .default_size(half)
                .min_size(120.0)
                .frame(
                    Frame::new()
                        .fill(t.bg_window)
                        .stroke(Stroke::new(1.0, t.line))
                        .inner_margin(Margin::symmetric(0, 6)),
                )
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().id_salt("results-compare-scroll").auto_shrink([false, false]).show(
                        ui,
                        |ui| {
                            self.compare_panel(ui, ctx);
                        },
                    );
                });
        }
        egui::CentralPanel::default().frame(Frame::new()).show(ui, |ui| {
            if self.table.visible_len() == 0 && (self.table.is_empty() || !self.loaded || self.data.error().is_some()) {
                self.empty_state(ui, ctx);
                return;
            }
            let resp = self.table.show(ui, "results-table", &mut self.tstate);
            if self.table.visible_len() == 0 {
                self.empty_state(ui, ctx);
            }
            if let Some(i) = resp.clicked
                && let Some(key) = self.table.row(i).map(|r| r.key.clone())
            {
                self.picks.toggle(key);
                self.refilter();
            }
        });
        self.pair_changed(ctx);
    }
}
