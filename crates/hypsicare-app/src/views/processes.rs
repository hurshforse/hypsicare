//! The Processes view: a searchable, sortable tree or flat table of every process with CPU, memory, GPU,
//! VRAM, disk and network columns, and a side panel with the command line, the systemd unit, a link to the
//! Services view and the events that mention the process. Read-only: there is no kill button in 0.1.
//!
//! The table is virtualised (only the visible rows are laid out), so thousands of processes stay at
//! interactive frame rates. The process table is read by a [`provider::ProcessProvider`] in a background
//! job about every two seconds while the view is visible; the UI thread only indexes the finished snapshot.
//!
//! In tree mode a sort orders siblings (every child stays under its parent); in flat mode it orders the
//! whole list. Rows whose value is not available sort last in both directions, never as zero.

#[path = "processes/model.rs"]
mod model;
#[path = "processes/provider.rs"]
mod provider;

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_bytes, format_utc_clock, format_value};
use crate::widgets::reading::describe_state;
use crate::widgets::{
    DataState, MasterDetail, Pane, StateHints, caption, chip, describe_missing, glyph, master_detail, page_header,
    page_scroll, reading_label, row_keys, sanitize_inline, section_heading, severity_dot, state_label,
};
use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Sense, Shape, Stroke, Ui, pos2, vec2};
use egui_extras::{Column as XColumn, TableBuilder};
use hypsicare_collect::process::ProcessInfo;
use hypsicare_core::{Event, Missing, Reading, SysRoot, Unavailable, Unit};
use model::{Col, ProcModel, Query, Row, Sort, disk_bps, gpu_percent};
use provider::{DemoProcessProvider, LiveProcessProvider, ProcessFeed, ProcessProvider};
use std::collections::HashSet;
use std::sync::Arc;

/// Seconds between two reads of the process table while the view is visible.
const REFRESH_SECS: f64 = 2.0;
/// How long a refresh runs before the header says so.
const SPINNER_AFTER_SECS: f64 = 0.8;
/// Height of a table row.
const ROW_HEIGHT: f32 = 22.0;
/// The room at the right end of the search field for the sign that empties it.
const CLEAR_ROOM: f32 = 22.0;
/// The process the demo selects on first load (`demo-indexer`, which has a failed-unit event).
const DEMO_SHOWCASE_PID: u32 = 2211;
/// How many recent events are searched for ones that mention the selected process.
const EVENT_LOOKBACK: usize = 500;

/// Width of the details panel beside the table.
const PANEL_WIDTH: f32 = 330.0;
/// The narrowest the table may get beside the panel; under this the details take the whole width.
const MIN_LIST_WIDTH: f32 = 500.0;
/// Under this height the whole page scrolls, so that the table is not squeezed away.
const PAGE_MIN_HEIGHT: f32 = 500.0;

/// The Processes view.
pub struct ProcessesView {
    provider: Option<Arc<dyn ProcessProvider>>,
    feed: Async<ProcessFeed>,
    next_refresh: f64,
    paused: bool,
    auto_select: Option<u32>,
    force_refresh: bool,
    last_error: Option<Missing>,
    model: Option<ProcModel>,
    model_version: u64,
    notes: Option<FeedNotes>,
    text: String,
    /// Focus the search field when it is next drawn (Ctrl+F pressed over the details of a narrow window).
    focus_pending: bool,
    tree: bool,
    hide_kernel: bool,
    gpu_only: bool,
    sort: Option<Sort>,
    collapsed: HashSet<u32>,
    collapse_version: u64,
    rows: Vec<Row>,
    rows_key: Option<(u64, u64, Query)>,
    selected: Option<(u32, u64)>,
    selected_info: Option<ProcessInfo>,
    selected_gone: bool,
    events: Async<Reading<Vec<Event>>>,
    events_for: Option<(u32, u64)>,
    rendered_rows: usize,
    /// How the table was last laid out (columns, name width, details shown), to keep the selection in view.
    layout: Option<(usize, u32, bool)>,
    refreshes: u64,
}

/// What the last feed said about the columns that depend on the machine.
struct FeedNotes {
    gpu: Reading<()>,
    network: Missing,
    origin: &'static str,
    taken_ms: i64,
    threads: u64,
    skipped: u32,
}

impl Default for ProcessesView {
    fn default() -> Self {
        Self {
            provider: None,
            feed: Async::default(),
            next_refresh: 0.0,
            paused: false,
            auto_select: None,
            force_refresh: false,
            last_error: None,
            model: None,
            model_version: 0,
            notes: None,
            text: String::new(),
            focus_pending: false,
            tree: true,
            hide_kernel: true,
            gpu_only: false,
            sort: Some((Col::Cpu, false)),
            collapsed: HashSet::new(),
            collapse_version: 0,
            rows: Vec::new(),
            rows_key: None,
            selected: None,
            selected_info: None,
            selected_gone: false,
            events: Async::default(),
            events_for: None,
            rendered_rows: 0,
            layout: None,
            refreshes: 0,
        }
    }
}

impl std::fmt::Debug for ProcessesView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessesView")
            .field("tree", &self.tree)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}

impl ProcessesView {
    fn with_provider(p: Arc<dyn ProcessProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    /// A view fed by the synthetic demo table (about 120 processes), whatever the application's data source is.
    #[must_use]
    pub fn demo() -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::new()))
    }

    /// A demo view with `extra` additional filler processes, to exercise virtualisation.
    #[must_use]
    pub fn demo_with_extra(extra: usize) -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::new().with_extra(extra)))
    }

    /// A demo view on a machine that has no GPU data source.
    #[must_use]
    pub fn demo_without_gpu(why: Missing) -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::new().without_gpu(why)))
    }

    /// A view whose every read of the process table fails with `why`.
    #[must_use]
    pub fn failing(why: Missing) -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::failing(why)))
    }

    /// A view whose reads work `n` times and then fail with `why` (the table keeps the last snapshot).
    #[must_use]
    pub fn failing_after(n: u64, why: Missing) -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::failing_after(n, why)))
    }

    /// A demo view in which process `pid` is gone from the `after`-th read on (it exited).
    #[must_use]
    pub fn where_process_exits(pid: u32, after: u64) -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::vanishing(pid, after)))
    }

    /// The error of the last read when no table could be shown at all.
    #[must_use]
    pub fn read_error(&self) -> Option<&Missing> {
        if self.model.is_none() { self.last_error.as_ref() } else { None }
    }

    /// Stops (or resumes) the automatic refresh. The Pause box of the view does the same.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Reads the table again at the next frame, even while paused.
    pub fn refresh_now(&mut self) {
        self.next_refresh = 0.0;
        self.force_refresh = true;
    }

    /// A view whose process table is empty.
    #[must_use]
    pub fn empty() -> Self {
        Self::with_provider(Arc::new(DemoProcessProvider::empty()))
    }

    /// A view that reads the process table of `root` (a fixture tree or the real `/proc`) without any GPU
    /// source. The real application uses the same provider with the real root and the GPU join.
    #[must_use]
    pub fn reading(root: SysRoot) -> Self {
        Self::with_provider(Arc::new(LiveProcessProvider::with_root(root, false)))
    }

    /// How many rows were laid out in the last frame (far fewer than [`ProcessesView::row_count`] when the
    /// table is long).
    #[must_use]
    pub fn rendered_rows(&self) -> usize {
        self.rendered_rows
    }

    /// How many rows the table has after search and filters.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// How many processes the last snapshot held.
    #[must_use]
    pub fn process_count(&self) -> usize {
        self.model.as_ref().map_or(0, |m| m.procs().len())
    }

    /// The selected process id.
    #[must_use]
    pub fn selected_pid(&self) -> Option<u32> {
        self.selected.map(|(p, _)| p)
    }

    /// `true` in tree mode.
    #[must_use]
    pub fn is_tree(&self) -> bool {
        self.tree
    }

    /// How many snapshots were read so far.
    #[must_use]
    pub fn refreshes(&self) -> u64 {
        self.refreshes
    }

    fn ensure_provider(&mut self, ctx: &ViewCtx<'_>) {
        if self.provider.is_none() {
            self.provider = Some(if ctx.state.synthetic {
                // In demo mode one process is selected on first load, so that a screenshot shows the side panel.
                self.auto_select = Some(DEMO_SHOWCASE_PID);
                Arc::new(DemoProcessProvider::new())
            } else {
                Arc::new(LiveProcessProvider::new())
            });
        }
    }

    fn start_refresh(&mut self, ctx: &ViewCtx<'_>) {
        let Some(p) = self.provider.clone() else { return };
        self.feed.start(&ctx.services.jobs, "process-table", move |cancel| p.snapshot(cancel));
    }

    /// Moves a finished snapshot into the model and re-finds the selection in it.
    fn absorb(&mut self, ctx: &mut ViewCtx<'_>) {
        if !self.feed.poll() {
            return;
        }
        let Some(feed) = self.feed.take_value() else {
            self.last_error = self.feed.error().cloned();
            return;
        };
        self.last_error = None;
        self.refreshes += 1;
        let m = ProcModel::new(Arc::clone(&feed.snapshot));
        self.notes = Some(FeedNotes {
            gpu: feed.gpu.clone(),
            network: feed.network.clone(),
            origin: feed.origin,
            taken_ms: feed.snapshot.ts.wall_ms,
            threads: feed.snapshot.processes.iter().map(|p| p.num_threads).sum(),
            skipped: feed.snapshot.skipped,
        });
        self.model_version += 1;
        // a column that is left out cannot stay the order
        let gone = self.absent_columns();
        if self.sort.is_some_and(|(c, _)| gone.contains(&c)) {
            self.sort = Some((Col::Cpu, false));
        }
        if let Some((pid, start)) = self.selected {
            match m.find(pid, start) {
                Some(i) => {
                    self.selected_info = Some(m.procs()[i].clone());
                    self.selected_gone = false;
                }
                // Keep the last known facts and say the process ended; never silently switch to another one.
                None => self.selected_gone = true,
            }
        }
        if let Some(pid) = self.auto_select.take()
            && self.selected.is_none()
            && let Some(i) = m.index_of(pid)
        {
            self.model = Some(m);
            self.select(i, ctx);
            return;
        }
        self.model = Some(m);
        self.load_events(ctx);
    }

    /// The columns that are left out because this machine has no source for any of their values. A source that
    /// only needs permission, or failed, keeps its columns: their signs say why.
    fn absent_columns(&self) -> Vec<Col> {
        let gone = |m: &Missing| matches!(m.kind, Unavailable::Unsupported | Unavailable::NotPresent);
        let mut cols = Vec::new();
        if let Some(n) = &self.notes {
            if n.gpu.missing_reason().is_some_and(gone) {
                cols.extend([Col::Gpu, Col::Vram]);
            }
            if gone(&n.network) {
                cols.push(Col::Network);
            }
        }
        cols
    }

    fn select(&mut self, idx: usize, ctx: &mut ViewCtx<'_>) {
        let Some(m) = &self.model else { return };
        let p = &m.procs()[idx];
        self.selected = Some((p.pid, p.start_ticks));
        self.selected_info = Some(p.clone());
        self.selected_gone = false;
        self.load_events(ctx);
    }

    fn load_events(&mut self, ctx: &mut ViewCtx<'_>) {
        let (Some(key), Some(p)) = (self.selected, self.selected_info.clone()) else { return };
        if self.events_for == Some(key) && (self.events.is_loading() || self.events.value().is_some()) {
            return;
        }
        self.events_for = Some(key);
        let src = Arc::clone(&ctx.services.events);
        self.events.start(&ctx.services.slow_jobs, "process-events", move |cancel| {
            Ok(src.recent(EVENT_LOOKBACK, cancel).map(|all| {
                all.into_iter()
                    .filter(|e| {
                        e.pid == Some(p.pid)
                            || (p.unit().is_some() && e.unit.as_deref() == p.unit())
                            || e.process.as_deref() == Some(p.name.as_str())
                    })
                    .collect()
            }))
        });
    }

    fn query(&self) -> Query {
        let text = self.text.trim().to_string();
        Query { text, tree: self.tree, hide_kernel: self.hide_kernel, gpu_only: self.gpu_only, sort: self.sort }
    }

    fn rebuild_rows(&mut self, q: &Query) {
        let key = (self.model_version, self.collapse_version, q.clone());
        if self.rows_key.as_ref() == Some(&key) {
            return;
        }
        self.rows = self.model.as_ref().map_or_else(Vec::new, |m| m.rows(q, &self.collapsed));
        self.rows_key = Some(key);
    }

    // ---- header and controls -------------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let summary = match (&self.model, &self.notes) {
            (Some(m), Some(n)) => format!(
                "{} processes \u{b7} {} threads \u{b7} snapshot {} UTC",
                m.procs().len(),
                n.threads,
                format_utc_clock(n.taken_ms)
            ),
            _ => "What is running now, and what it uses".to_string(),
        };
        let notes = self.notes.as_ref().map(|n| (n.origin, n.skipped));
        // only a read that takes long shows its spinner: it would flash at every refresh, and redraw to turn
        let started = self.next_refresh - REFRESH_SECS;
        let loading =
            self.feed.is_loading() && self.model.is_some() && ui.input(|i| i.time) - started > SPINNER_AFTER_SECS;
        page_header(ui, &t, "Processes", &summary, |ui| {
            // the spinner's room is kept, so that the header does not move each time the table is read
            if loading {
                ui.add(crate::widgets::spinner_sized(12.0));
            } else {
                ui.allocate_space(vec2(12.0, 12.0));
            }
            if let Some((origin, skipped)) = notes {
                if origin == "demo" {
                    chip(ui, "demo data", t.info, false);
                }
                if skipped > 0 {
                    caption(ui, format!("{skipped} ended during the scan"))
                        .on_hover_text("Processes that exited between listing /proc and reading them.");
                }
            }
        });
    }

    fn controls(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let width = ui.available_width().min(300.0);
            // room for the clear sign is kept at the right end, so that typing moves nothing
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.text)
                    .id_salt("processes-search")
                    .hint_text("Search name, PID, user, unit, command line")
                    .margin(Margin { left: 6, right: CLEAR_ROOM as i8, top: 2, bottom: 2 })
                    .align(egui::Align2::LEFT_CENTER)
                    .desired_width(width - CLEAR_ROOM),
            );
            if std::mem::take(&mut self.focus_pending) || ctx.state.focus_search {
                r.request_focus();
            }
            if self.text.chars().count() > 200 {
                self.text = self.text.chars().take(200).collect();
            }
            if !self.text.is_empty() && clear_sign(ui, &t, r.rect) {
                self.text.clear();
                r.request_focus();
            }
            if crate::widgets::selectable_label(ui, self.tree, "Tree")
                .on_hover_text("Children are listed under the process that started them.")
                .clicked()
            {
                self.tree = true;
            }
            if crate::widgets::selectable_label(ui, !self.tree, "Flat")
                .on_hover_text("One list, sorted as a whole.")
                .clicked()
            {
                self.tree = false;
            }
            ui.checkbox(&mut self.hide_kernel, "Hide kernel threads")
                .on_hover_text("Kernel threads are the kernel's own workers. They have no command line.");
            ui.checkbox(&mut self.paused, "Pause").on_hover_text("Stop refreshing so that the table holds still.");
            let gpu_known = self.notes.as_ref().is_none_or(|n| n.gpu.is_value());
            // added directly, not in a disabled child `Ui`, which would not move to the next line
            ui.add_enabled(gpu_known, egui::Checkbox::new(&mut self.gpu_only, "GPU users only"))
                .on_hover_text("Show only processes the GPU driver reports as using the GPU.")
                .on_disabled_hover_text("This machine reports no per-process GPU use.");
            // one group of known width: the pair wraps as a whole and never runs past the edge
            let style = egui::TextStyle::Button;
            let pair = crate::widgets::text_width(ui, "Expand allCollapse all", &style)
                + 4.0 * ui.spacing().button_padding.x
                + ui.spacing().item_spacing.x;
            ui.allocate_ui(vec2(pair, ui.spacing().interact_size.y), |ui| {
                ui.horizontal(|ui| {
                    // kept in the flat list too, so that the toolbar does not change with the mode
                    let flat = "The flat list has no branches. Choose Tree to open or close them.";
                    if ui.add_enabled(self.tree, egui::Button::new("Expand all")).on_disabled_hover_text(flat).clicked()
                    {
                        self.collapsed.clear();
                        self.collapse_version += 1;
                    }
                    if ui
                        .add_enabled(self.tree, egui::Button::new("Collapse all"))
                        .on_disabled_hover_text(flat)
                        .clicked()
                    {
                        if let Some(m) = &self.model {
                            self.collapsed =
                                m.parents().filter(|&i| m.parent_of(i).is_some()).map(|i| m.procs()[i].pid).collect();
                        }
                        self.collapse_version += 1;
                    }
                });
            });
        });
        let width = ui.available_width();
        if let Some(m) = self.model.as_ref().filter(|m| !m.procs().is_empty()) {
            let total = m.procs().len();
            let gone = self.absent_columns();
            let shown = visible_columns(table_width(width), &gone).0;
            let hidden: Vec<&str> =
                Col::ALL.iter().filter(|c| !shown.contains(c) && !gone.contains(c)).map(|c| c.title()).collect();
            let order_note = "Sorting keeps children under their parent.";
            let mut note = String::new();
            if !hidden.is_empty() {
                let them = if hidden.len() == 1 { "it" } else { "them" };
                note = format!("Hidden at this width: {}. Select a process to see {them}.", hidden.join(", "));
                if let Some((c, _)) = self.sort.filter(|(c, _)| !shown.contains(c)) {
                    note = format!("{note} Still sorted by {}.", c.title());
                }
            }
            for (col, what) in [(Col::Gpu, "GPU use"), (Col::Network, "Network")] {
                if gone.contains(&col) {
                    let line = format!("{what} per process is not available on this system.");
                    note = if note.is_empty() { line } else { format!("{note} {line}") };
                }
            }
            let count = format!("Showing {} of {} processes.", self.rows.len(), total);
            let small = |text: &str| RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_faint);
            // beside the table's columns one line holds it all, so that the table does not move when the details
            // open and more columns are hidden
            if width >= 600.0 {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(count).color(t.text));
                    if self.tree {
                        note = format!("{order_note} {note}");
                    }
                    ui.add(egui::Label::new(small(&note)).truncate());
                });
            } else {
                let r = ui.label(RichText::new(count).color(t.text));
                if self.tree {
                    r.on_hover_text(order_note);
                }
                if !note.is_empty() {
                    ui.add(egui::Label::new(small(&note)).wrap());
                }
            }
        }
    }

    // ---- states and the table ------------------------------------------------------------------------

    fn waiting(&self, ui: &mut Ui) {
        ui.add_space(16.0);
        crate::widgets::loading(ui, "Reading the process table\u{2026}");
    }

    fn failure(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, m: &Missing) {
        let t = ctx.tokens();
        ui.add_space(8.0);
        Frame::new()
            .stroke(Stroke::new(1.0, t.crit))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(ui, "Could not read the process table");
                state_label(ui, &describe_missing(m, &StateHints::thing("process table")));
                if !m.detail.is_empty() {
                    caption(ui, sanitize_inline(&m.detail, 200));
                }
                ui.add_space(4.0);
                if ui.button("Try again").clicked() {
                    self.start_refresh(ctx);
                }
            });
    }

    /// Draws the table; `true` when the user chose a row.
    fn table(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        let (Some(model), Some(notes)) = (&self.model, &self.notes) else { return false };
        let t = ctx.tokens();
        if model.procs().is_empty() {
            ui.add_space(16.0);
            ui.label("The system reported no processes.");
            caption(ui, "The process table was read, but it is empty.");
            return false;
        }
        if self.rows.is_empty() {
            ui.add_space(16.0);
            let q = self.query();
            if q.text.is_empty() {
                ui.label("No processes match the current filters.");
            } else {
                ui.label(format!("No processes match \"{}\".", sanitize_inline(&q.text, 60)));
            }
            if ui.button("Clear search and filters").clicked() {
                self.text.clear();
                self.gpu_only = false;
                self.hide_kernel = false;
            }
            return false;
        }
        let (cols, name_width) = visible_columns(table_width(ui.available_width()), &self.absent_columns());
        let env = CellEnv { t, gpu: &notes.gpu, network: &notes.network, tree: self.tree, name_width };
        let selected_idx = self.selected.and_then(|(p, s)| model.find(p, s));
        // Up, Down and Enter move through the rows when no control has the keyboard.
        let free = ui.memory(|m| m.focused().is_none() && m.top_modal_layer().is_none())
            && !egui::Popup::is_any_open(ui.ctx());
        let (up, down, enter) = if free {
            ui.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                )
            })
        } else {
            (false, false, false)
        };
        let at = selected_idx.and_then(|s| self.rows.iter().position(|r| r.idx == s));
        let step = if up {
            Some(at.map_or(0, |a| a.saturating_sub(1)))
        } else if down {
            Some(at.map_or(0, |a| (a + 1).min(self.rows.len() - 1)))
        } else {
            None
        };
        // choosing a row may open the details and narrow the table: its scroll position starts again then
        let layout = (cols.len(), (name_width / 24.0) as u32, self.selected.is_some());
        let reveal = at.filter(|_| self.layout != Some(layout));
        self.layout = Some(layout);
        let out = draw_table(ui, model, &self.rows, &cols, &env, self.sort, selected_idx, step.or(reveal));
        let key_pick = step.map(|i| self.rows[i].idx);
        let opened = out.clicked.is_some() || (enter && at.is_some());
        self.rendered_rows = out.rendered;
        if let Some(col) = out.sort_click {
            self.sort = next_sort(self.sort, col);
        }
        if let Some(pid) = out.toggled {
            if !self.collapsed.remove(&pid) {
                self.collapsed.insert(pid);
            }
            self.collapse_version += 1;
        }
        if let Some(idx) = out.clicked.or(key_pick) {
            self.select(idx, ctx);
        }
        opened
    }

    // ---- the details ---------------------------------------------------------------------------------

    /// Draws the details of the selected process; `true` when the user closed them.
    fn details(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, narrow: bool) -> bool {
        let Some(p) = self.selected_info.clone() else { return false };
        let t = ctx.tokens();
        let prefs = ctx.prefs();
        let gone = self.selected_gone;
        let notes_gpu = self.notes.as_ref().map(|n| n.gpu.clone());
        let notes_net = self.notes.as_ref().map(|n| n.network.clone());
        let parent = self.model.as_ref().and_then(|m| {
            let i = m.index_of(p.ppid).filter(|_| p.ppid != p.pid)?;
            Some((i, m.procs()[i].clone()))
        });
        let child_count =
            self.model.as_ref().map_or(0, |m| m.find(p.pid, p.start_ticks).map_or(0, |i| m.children_of(i).len()));
        let mut close = false;
        let mut select_parent = None;
        let mut open_unit: Option<String> = None;
        // beside the table the panel has its own frame already
        let frame = if narrow {
            Frame::new()
                .fill(t.bg_panel)
                .stroke(Stroke::new(1.0, t.line))
                .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
                .inner_margin(Margin::same(theme::CARD_PADDING as i8))
        } else {
            Frame::new()
        };
        frame.show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt("processes-details").auto_shrink([false, false]).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    section_heading(ui, &sanitize_inline(&p.display_name(), 36));
                    chip(ui, &format!("PID {}", p.pid), t.accent_2, false);
                    if ui.button("Close").on_hover_text("Clears the selection.").clicked() {
                        close = true;
                    }
                });
                if gone {
                    chip(ui, "process ended \u{2014} last known values", t.warn, true);
                }
                ui.add_space(6.0);

                subheading(ui, &t, "Command line");
                match &p.cmdline {
                    Reading::Value(args) if args.is_empty() => {
                        caption(
                            ui,
                            if p.is_kernel_thread() {
                                "Kernel thread: it has no command line."
                            } else {
                                "Empty command line (the process may be a zombie or has rewritten its title)."
                            },
                        );
                    }
                    Reading::Value(args) => {
                        let joined: String = args.iter().map(|a| sanitize_inline(a, 400)).collect::<Vec<_>>().join(" ");
                        Frame::new().fill(t.bg_raised).corner_radius(4).inner_margin(Margin::same(6)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(RichText::new(&joined).monospace().size(11.5)).wrap());
                        });
                        if ui.button("Copy command line").clicked() {
                            ui.ctx().copy_text(joined);
                        }
                    }
                    Reading::Unavailable(m) => {
                        state_label(ui, &describe_missing(m, &StateHints::thing("command line")));
                    }
                }

                subheading(ui, &t, "Service / unit");
                match p.cgroup.value() {
                    Some(c) => {
                        match &c.unit {
                            Some(u) => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(sanitize_inline(u, 60)).monospace());
                                });
                                if u.ends_with(".service") {
                                    if ui.button("Open unit in Services").clicked() {
                                        open_unit = Some(u.clone());
                                    }
                                } else {
                                    caption(ui, "This is a scope, not a service; Services lists services only.");
                                }
                            }
                            None => {
                                caption(ui, "Not part of a systemd service or scope.");
                            }
                        }
                        if let Some(s) = &c.slice {
                            caption(ui, format!("Slice: {}", sanitize_inline(s, 60)));
                        }
                        caption(ui, format!("Cgroup: {}", sanitize_inline(&c.path, 120)));
                    }
                    None => {
                        if let Some(m) = p.cgroup.missing_reason() {
                            state_label(ui, &describe_missing(m, &StateHints::thing("cgroup")));
                        }
                    }
                }

                subheading(ui, &t, "Details");
                egui::Grid::new("processes-facts").num_columns(2).spacing([14.0, 4.0]).show(ui, |ui| {
                    fact(ui, &t, "State");
                    ui.label(format!("{} ({})", p.state, state_word(p.state)));
                    ui.end_row();
                    fact(ui, &t, "User");
                    reading_label(ui, &p.user, &StateHints::thing("process owner"), |u| sanitize_inline(u, 30));
                    ui.end_row();
                    fact(ui, &t, "Parent");
                    match &parent {
                        Some((i, pp)) => {
                            if ui.link(format!("{} ({})", sanitize_inline(&pp.display_name(), 24), pp.pid)).clicked() {
                                select_parent = Some(*i);
                            }
                        }
                        None => {
                            ui.label(format!("{} (not in this snapshot)", p.ppid));
                        }
                    }
                    ui.end_row();
                    fact(ui, &t, "Children");
                    ui.label(RichText::new(child_count.to_string()).monospace());
                    ui.end_row();
                    fact(ui, &t, "Threads");
                    ui.label(RichText::new(p.num_threads.to_string()).monospace());
                    ui.end_row();
                    fact(ui, &t, "CPU");
                    reading_label(ui, &p.cpu_percent, &StateHints::thing("CPU use"), |v| {
                        format_value(Unit::Percent, *v, prefs)
                    });
                    ui.end_row();
                    fact(ui, &t, "CPU time");
                    ui.label(RichText::new(crate::units::format_seconds(p.cpu_seconds)).monospace());
                    ui.end_row();
                    fact(ui, &t, "Memory (resident)");
                    ui.label(RichText::new(format_bytes(p.rss_bytes as f64)).monospace());
                    ui.end_row();
                    fact(ui, &t, "Memory (virtual)");
                    ui.label(RichText::new(format_bytes(p.vsize_bytes as f64)).monospace());
                    ui.end_row();
                    fact(ui, &t, "Disk read");
                    reading_label(ui, &p.io_read_bps, &StateHints::thing("disk read rate"), |v| {
                        format_value(Unit::BytesPerSec, *v, prefs)
                    });
                    ui.end_row();
                    fact(ui, &t, "Disk write");
                    reading_label(ui, &p.io_write_bps, &StateHints::thing("disk write rate"), |v| {
                        format_value(Unit::BytesPerSec, *v, prefs)
                    });
                    ui.end_row();
                    fact(ui, &t, "Network");
                    if let Some(n) = &notes_net {
                        state_label(ui, &describe_missing(n, &StateHints::thing("per-process network bandwidth")));
                    }
                    ui.end_row();
                    if p.gpu.is_empty() {
                        fact(ui, &t, "GPU");
                        match &notes_gpu {
                            Some(Reading::Unavailable(m)) => {
                                state_label(ui, &describe_missing(m, &StateHints::thing("per-process GPU use")));
                            }
                            _ => {
                                ui.label(RichText::new("not reported as a GPU user").color(t.text_faint));
                            }
                        }
                        ui.end_row();
                    }
                    for g in &p.gpu {
                        fact(ui, &t, &format!("GPU {} memory", g.gpu_index));
                        reading_label(ui, &g.vram_bytes, &StateHints::thing("GPU memory"), |v| format_bytes(*v as f64));
                        ui.end_row();
                        fact(ui, &t, &format!("GPU {} engine", g.gpu_index));
                        reading_label(ui, &g.gpu_percent, &StateHints::thing("GPU engine use"), |v| {
                            format_value(Unit::Percent, *v, prefs)
                        });
                        ui.end_row();
                    }
                });

                subheading(ui, &t, "Related events");
                match self.events.value() {
                    Some(Reading::Value(list)) if list.is_empty() => {
                        caption(ui, "No warnings or errors found for this process or its unit.");
                        if let Some(c) = ctx.services.events.origin().caption() {
                            caption(ui, c);
                        }
                    }
                    Some(Reading::Value(list)) => {
                        for e in list.iter().take(6) {
                            ui.horizontal_wrapped(|ui| {
                                severity_dot(ui, e.severity);
                                let at = format!("{} UTC", format_utc_clock(e.ts.wall_ms));
                                ui.label(RichText::new(at).monospace().color(t.text_dim));
                                ui.label(sanitize_inline(&e.message, 110));
                                ctx.evidence_link(ui, "Open", &EvidenceTarget::Event(e.origin.clone()));
                            });
                        }
                        if let Some(c) = ctx.services.events.origin().caption() {
                            caption(ui, c);
                        }
                    }
                    Some(Reading::Unavailable(m)) => {
                        state_label(ui, &describe_missing(m, &StateHints::thing("event log")));
                        if !m.detail.is_empty() {
                            caption(ui, sanitize_inline(&m.detail, 160));
                        }
                    }
                    None => {
                        if let Some(e) = self.events.error() {
                            state_label(ui, &describe_missing(e, &StateHints::thing("event log")));
                        } else {
                            state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::default()));
                        }
                    }
                }
            });
        });
        let closed = close;
        if close {
            self.selected = None;
            self.selected_info = None;
            self.selected_gone = false;
        }
        if let Some(i) = select_parent {
            self.select(i, ctx);
        }
        if let Some(u) = open_unit {
            ctx.state.open_unit(u);
        }
        closed
    }
}

impl View for ProcessesView {
    fn id(&self) -> ViewId {
        ViewId::Processes
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.ensure_provider(ctx);
        self.next_refresh = 0.0;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.feed.cancel();
        self.events.cancel();
        self.events_for = None;
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.ensure_provider(ctx);
        let now = ui.input(|i| i.time);
        let before = self.refreshes;
        self.absorb(ctx);
        // the next read is due a while after this one arrived, so that a slow read is not followed at once
        if self.refreshes != before && self.next_refresh > 0.0 {
            self.next_refresh = now + REFRESH_SECS;
        }
        self.events.poll();
        if !self.feed.is_loading() && (self.force_refresh || (!self.paused && now >= self.next_refresh)) {
            self.force_refresh = false;
            self.start_refresh(ctx);
            self.next_refresh = now + REFRESH_SECS;
        }
        // a finished read wakes the window by itself
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
        let q = self.query();
        self.rebuild_rows(&q);

        page_scroll(ui, "processes-page", PAGE_MIN_HEIGHT, |ui| {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx);
            ui.add_space(theme::SPACE);
            let t = ctx.tokens();
            let name = self.selected_info.as_ref().map(|p| sanitize_inline(&p.display_name(), 48));
            let spec =
                MasterDetail::new("processes", name.as_deref()).panel_width(PANEL_WIDTH).min_list_width(MIN_LIST_WIDTH);
            // nothing selected: the table has the whole width, with no empty panel beside it
            if name.is_none() && spec.side_by_side(ui.available_width()) {
                self.list(ui, ctx);
            } else {
                master_detail(ui, &t, spec, |ui, pane, ctl| match pane {
                    Pane::List => {
                        if self.list(ui, ctx) {
                            ctl.open();
                        }
                    }
                    Pane::Details => {
                        // Ctrl+F needs the list and its search field back
                        if ctl.is_narrow() && ctx.state.focus_search {
                            ctl.close();
                            self.focus_pending = true;
                            ui.ctx().request_repaint();
                        }
                        if self.details(ui, ctx, ctl.is_narrow()) {
                            ctl.close();
                        }
                    }
                });
            }
        });
    }
}

impl ProcessesView {
    /// The controls and the table; `true` when the user chose a row.
    fn list(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        self.controls(ui, ctx);
        ui.add_space(theme::SPACE);
        let stale_error = self.last_error.clone();
        match (self.model.is_some(), stale_error) {
            (false, Some(e)) => self.failure(ui, ctx, &e),
            (false, None) => self.waiting(ui),
            (true, err) => {
                if let Some(e) = err {
                    let t = ctx.tokens();
                    let when = self.notes.as_ref().map_or(0, |n| n.taken_ms);
                    ui.horizontal_wrapped(|ui| {
                        chip(ui, "refresh failed", t.crit, true);
                        caption(
                            ui,
                            format!(
                                "{} \u{2014} showing the snapshot from {} UTC",
                                sanitize_inline(&e.to_string(), 120),
                                format_utc_clock(when)
                            ),
                        );
                    });
                }
                return self.table(ui, ctx);
            }
        }
        false
    }
}

// ---- the table ----------------------------------------------------------------------------------------

/// The width the columns share: the free width less the scroll bar, the row inset and a little slack.
fn table_width(available: f32) -> f32 {
    available - 24.0
}

/// The narrowest the name column is before another column is hidden instead.
const NAME_KEEP_WIDTH: f32 = 150.0;
/// The narrowest the name column ever gets.
const NAME_MIN_WIDTH: f32 = 100.0;

/// The columns in the order they are hidden when the table is narrow. Name, CPU and memory are never hidden.
const HIDE_ORDER: [Col; 8] =
    [Col::Cgroup, Col::Unit, Col::Network, Col::Vram, Col::Gpu, Col::Disk, Col::User, Col::Pid];

/// Which columns fit `width` (in display order), and the width of the name column. Those in `gone` have no
/// source on this machine and are never shown.
fn visible_columns(width: f32, gone: &[Col]) -> (Vec<Col>, f32) {
    let others = |cols: &[Col]| cols.iter().filter(|&&c| c != Col::Name).map(|&c| col_width(c) + COL_GAP).sum::<f32>();
    let mut cols = Col::ALL.to_vec();
    cols.retain(|c| !gone.contains(c));
    for drop in HIDE_ORDER {
        let name = if cols.contains(&Col::Cgroup) { col_width(Col::Name) } else { NAME_KEEP_WIDTH };
        if name + others(&cols) <= width {
            break;
        }
        cols.retain(|&c| c != drop);
    }
    let room = width - others(&cols);
    // with every column shown the last one takes what is left; otherwise the name does
    let max = if cols.contains(&Col::Cgroup) { 300.0 } else { f32::INFINITY };
    (cols, room.min(max).max(NAME_MIN_WIDTH))
}

/// Space between two table columns (the default item spacing of the theme).
const COL_GAP: f32 = 10.0;

fn col_width(c: Col) -> f32 {
    match c {
        Col::Name => 190.0,
        Col::Pid => 50.0,
        Col::User => 78.0,
        Col::Cpu => 64.0,
        Col::Memory => 76.0,
        Col::Gpu => 58.0,
        Col::Vram => 68.0,
        Col::Disk => 82.0,
        Col::Network => 36.0,
        Col::Unit => 160.0,
        Col::Cgroup => 150.0,
    }
}

/// The sort after a click on `col`: first click on a number column sorts biggest first.
fn next_sort(cur: Option<Sort>, col: Col) -> Option<Sort> {
    if !col.sortable() {
        return cur;
    }
    match cur {
        Some((c, asc)) if c == col => {
            let first_asc = !col.first_click_descending();
            if asc == first_asc { Some((col, !asc)) } else { None }
        }
        _ => Some((col, !col.first_click_descending())),
    }
}

struct CellEnv<'a> {
    t: Tokens,
    gpu: &'a Reading<()>,
    network: &'a Missing,
    tree: bool,
    name_width: f32,
}

struct TableOut {
    sort_click: Option<Col>,
    toggled: Option<u32>,
    clicked: Option<usize>,
    rendered: usize,
}

// one flat call from `table`, which owns every argument
#[allow(clippy::too_many_arguments)]
fn draw_table(
    ui: &mut Ui,
    model: &ProcModel,
    rows: &[Row],
    cols: &[Col],
    env: &CellEnv<'_>,
    sort: Option<Sort>,
    selected: Option<usize>,
    scroll_to: Option<usize>,
) -> TableOut {
    let t = env.t;
    let mut out = TableOut { sort_click: None, toggled: None, clicked: None, rendered: 0 };
    // Selectable labels would swallow the click that selects the row.
    ui.style_mut().interaction.selectable_labels = false;
    // one Tab stop for the whole table: see [`crate::widgets::row_keys`]
    let salt = ("processes-table", cols.len(), (env.name_width / 24.0) as u32);
    row_keys::skip_resize_handles(ui, ui.scope_id().with(egui::IdSalt::new(salt)), cols.len());
    let area = row_keys::table_rect(ui, rows.len(), ROW_HEIGHT);
    let procs = model.procs();
    let stop = row_keys::row_stop(
        ui,
        egui::Id::unique("processes-rows"),
        area,
        rows.len(),
        ROW_HEIGHT,
        selected.and_then(|s| rows.iter().position(|r| r.idx == s)),
        |i| row_keys::row_key((procs[rows[i].idx].pid, procs[rows[i].idx].start_ticks)),
        |i| sanitize_inline(&procs[rows[i].idx].display_name(), 60),
    );
    out.clicked = stop.enter.map(|i| rows[i].idx);
    if let Some((i, open)) = stop.side
        && env.tree
        && rows[i].has_children
        && rows[i].expanded != open
    {
        out.toggled = Some(procs[rows[i].idx].pid);
    }
    let mut outline = None;
    let mut builder = TableBuilder::new(ui)
        // column widths the user dragged are kept until the set of columns or the window width changes
        .id_salt(salt)
        .striped(true)
        .resizable(true)
        .sense(Sense::CLICK)
        .auto_shrink([false, false])
        .min_scrolled_height(0.0)
        .cell_layout(Layout::left_to_right(Align::Center));
    if let Some(row) = stop.scroll_to.or(scroll_to) {
        builder = builder.scroll_to_row(row, None);
    }
    for (i, c) in cols.iter().enumerate() {
        let w = if *c == Col::Name { env.name_width } else { col_width(*c) };
        builder = if i + 1 == cols.len() {
            builder.column(XColumn::remainder().at_least(w.min(col_width(*c))).clip(true))
        } else {
            builder.column(XColumn::initial(w).at_least(28.0).clip(true))
        };
    }
    let body = builder
        .header(ROW_HEIGHT + 4.0, |mut header| {
            for c in cols {
                header.col(|ui| {
                    let active = sort.filter(|(sc, _)| sc == c);
                    let layout = if c.numeric() { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) };
                    ui.with_layout(layout, |ui| {
                        let text = RichText::new(c.title()).strong().color(if active.is_some() { t.text } else { t.text_dim });
                        let r = if c.sortable() {
                            let r = ui.add(egui::Button::new(text).frame(false));
                            if r.has_focus() {
                                row_keys::outline(ui, r.rect.expand(2.0), ui.clip_rect());
                            }
                            r
                        } else if *c == Col::Network {
                            ui.label(text).on_hover_text("Per-process network bandwidth is not available: the kernel keeps no per-process network counters.")
                        } else {
                            ui.label(text)
                        };
                        if c.sortable() && r.clicked() {
                            out.sort_click = Some(*c);
                        }
                        if let Some((_, asc)) = active {
                            sort_arrow(ui, asc, t.accent);
                        }
                    });
                });
            }
        })
        .body(|body| {
            body.rows(ROW_HEIGHT, rows.len(), |mut trow| {
                let at = trow.index();
                let row = rows[at];
                out.rendered += 1;
                let p = &model.procs()[row.idx];
                trow.set_selected(selected == Some(row.idx));
                for c in cols {
                    trow.col(|ui| {
                        if Some(*c) == cols.first().copied() && selected == Some(row.idx) {
                            crate::widgets::selected_row_mark(ui);
                        }
                        if *c == Col::Name {
                            if name_cell(ui, env, &row, p) {
                                out.toggled = Some(p.pid);
                            }
                        } else if c.numeric() {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| value_cell(ui, env, *c, p));
                        } else {
                            value_cell(ui, env, *c, p);
                        }
                    });
                }
                let response = trow.response();
                if response.clicked() {
                    out.clicked = Some(row.idx);
                }
                if stop.outline == Some(at) {
                    outline = Some(response.rect);
                }
            });
        });
    row_keys::follow_row(ui, &stop, &body);
    if let Some(row) = outline {
        row_keys::cursor_outline(ui, row, body.inner_rect.intersect(ui.clip_rect()));
    }
    out
}

fn sort_arrow(ui: &mut Ui, asc: bool, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
    let c = rect.center();
    let pts = if asc {
        vec![pos2(c.x - 4.0, c.y + 3.0), pos2(c.x + 4.0, c.y + 3.0), pos2(c.x, c.y - 3.5)]
    } else {
        vec![pos2(c.x - 4.0, c.y - 3.0), pos2(c.x + 4.0, c.y - 3.0), pos2(c.x, c.y + 3.5)]
    };
    ui.painter().add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Draws the name cell; returns `true` when the chevron was clicked.
fn name_cell(ui: &mut Ui, env: &CellEnv<'_>, row: &Row, p: &ProcessInfo) -> bool {
    let t = env.t;
    let mut toggled = false;
    if env.tree {
        // a narrow name column indents less, so that deep names stay readable
        let indent = if env.name_width < 200.0 { 7.0 } else { 14.0 };
        // indentation stops where it would take more than half of the name column
        let deepest = ((env.name_width * 0.5 / indent) as u16).max(8);
        ui.add_space(f32::from(row.depth).min(f32::from(deepest)) * indent);
        // no Tab stop per row: by keyboard the table's Left and Right arrows close and open a branch
        let sense = if row.has_children { Sense::CLICK } else { Sense::hover() };
        let (rect, resp) = ui.allocate_exact_size(vec2(14.0, ROW_HEIGHT - 4.0), sense);
        if row.has_children {
            let c = rect.center();
            let color = if resp.hovered() { t.text } else { t.text_dim };
            let pts = if row.expanded {
                vec![pos2(c.x - 4.0, c.y - 2.5), pos2(c.x + 4.0, c.y - 2.5), pos2(c.x, c.y + 3.0)]
            } else {
                vec![pos2(c.x - 2.5, c.y - 4.0), pos2(c.x - 2.5, c.y + 4.0), pos2(c.x + 3.0, c.y)]
            };
            ui.painter().add(Shape::convex_polygon(pts, color, Stroke::NONE));
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    true,
                    if row.expanded { "Collapse children" } else { "Expand children" },
                )
            });
            toggled = resp.clicked();
        }
    }
    let name = sanitize_inline(&p.display_name(), 48);
    let color = if row.dim || p.is_kernel_thread() { t.text_faint } else { t.text };
    let tip = match &p.cmdline {
        Reading::Value(a) if !a.is_empty() => {
            format!("PID {}\n{}", p.pid, sanitize_inline(&a.join(" "), 300))
        }
        _ => format!("PID {}", p.pid),
    };
    ui.add(egui::Label::new(RichText::new(name).color(color)).truncate()).on_hover_text(tip);
    toggled
}

fn value_cell(ui: &mut Ui, env: &CellEnv<'_>, c: Col, p: &ProcessInfo) {
    let t = env.t;
    let prefs = UnitPrefs::default();
    let mono = |s: String| RichText::new(s).monospace().size(12.0).color(t.text);
    match c {
        Col::Name => {}
        Col::Pid => {
            ui.label(mono(p.pid.to_string()));
        }
        Col::User => {
            reading_label(ui, &p.user, &StateHints::thing("process owner"), |u| sanitize_inline(u, 20));
        }
        Col::Cpu => match &p.cpu_percent {
            Reading::Value(v) => {
                ui.label(mono(format_value(Unit::Percent, *v, prefs)));
            }
            Reading::Unavailable(m) => compact_state(ui, &t, m, "CPU use"),
        },
        Col::Memory => {
            ui.label(mono(format_bytes(p.rss_bytes as f64)));
        }
        Col::Gpu => match env.gpu {
            Reading::Unavailable(m) => compact_state(ui, &t, m, "per-process GPU use"),
            Reading::Value(()) => {
                if p.gpu.is_empty() {
                    none_dot(ui, &t, "Not reported by the GPU driver as a GPU user.");
                } else if let Some(v) = gpu_percent(p) {
                    ui.label(mono(format_value(Unit::Percent, v, prefs)));
                } else if let Some(m) = p.gpu.iter().find_map(|g| g.gpu_percent.missing_reason()) {
                    compact_state(ui, &t, m, "GPU engine use");
                }
            }
        },
        Col::Vram => match env.gpu {
            Reading::Unavailable(m) => compact_state(ui, &t, m, "per-process video memory"),
            Reading::Value(()) => {
                if p.gpu.is_empty() {
                    none_dot(ui, &t, "Not reported by the GPU driver as a GPU user.");
                } else if let Some(v) = p.vram_bytes() {
                    ui.label(mono(format_bytes(v as f64)));
                } else if let Some(m) = p.gpu.iter().find_map(|g| g.vram_bytes.missing_reason()) {
                    compact_state(ui, &t, m, "video memory");
                }
            }
        },
        Col::Disk => match disk_bps(p) {
            Some(v) => {
                let tip = format!(
                    "read {} \u{b7} write {}",
                    p.io_read_bps.value().map_or_else(String::new, |r| format_value(Unit::BytesPerSec, *r, prefs)),
                    p.io_write_bps.value().map_or_else(String::new, |w| format_value(Unit::BytesPerSec, *w, prefs))
                );
                ui.label(mono(format_value(Unit::BytesPerSec, v, prefs))).on_hover_text(tip);
            }
            None => {
                let m = p.io_read_bps.missing_reason().or_else(|| p.io_write_bps.missing_reason());
                if let Some(m) = m {
                    compact_state(ui, &t, m, "disk I/O");
                }
            }
        },
        Col::Network => compact_state(ui, &t, env.network, "per-process network bandwidth"),
        Col::Unit => match &p.cgroup {
            Reading::Value(cg) => match &cg.unit {
                Some(u) => {
                    ui.add(egui::Label::new(RichText::new(sanitize_inline(u, 60)).color(t.text_dim)).truncate())
                        .on_hover_text(u.clone());
                }
                None => none_dot(ui, &t, "Not part of a systemd service or scope."),
            },
            Reading::Unavailable(m) => compact_state(ui, &t, m, "cgroup"),
        },
        Col::Cgroup => match &p.cgroup {
            Reading::Value(cg) => {
                ui.add(egui::Label::new(RichText::new(sanitize_inline(&cg.path, 120)).color(t.text_faint)).truncate())
                    .on_hover_text(cg.path.clone());
            }
            Reading::Unavailable(m) => compact_state(ui, &t, m, "cgroup"),
        },
    }
}

/// A glyph-only data state for a narrow table cell; the words and the explanation are in the tooltip.
fn compact_state(ui: &mut Ui, t: &Tokens, m: &Missing, thing: &str) {
    let st = describe_missing(m, &StateHints::thing(thing));
    let r = glyph(ui, st.state.glyph(), st.state.color(t), 13.0).on_hover_text(format!("{}\n{}", st.words, st.tooltip));
    let words = st.words;
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, words.clone()));
}

/// A dash for "measured, and the process is not in this list".
fn none_dot(ui: &mut Ui, t: &Tokens, why: &str) {
    ui.label(RichText::new("\u{2013}").color(t.text_dim)).on_hover_text(why);
}

/// The sign that empties the search field, inside its right end. Returns whether it was chosen.
fn clear_sign(ui: &mut Ui, t: &Tokens, field: egui::Rect) -> bool {
    let rect = egui::Rect::from_min_max(pos2(field.right() - CLEAR_ROOM, field.top()), field.max);
    let r = ui.interact(rect, ui.make_persistent_id("processes-clear"), Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Clear search"));
    let color = if r.hovered() || r.has_focus() { t.text } else { t.text_dim };
    let c = rect.center();
    let stroke = Stroke::new(1.5, color);
    ui.painter().line_segment([c + vec2(-3.5, -3.5), c + vec2(3.5, 3.5)], stroke);
    ui.painter().line_segment([c + vec2(-3.5, 3.5), c + vec2(3.5, -3.5)], stroke);
    if r.has_focus() {
        row_keys::outline(ui, rect.shrink(2.0), ui.clip_rect());
    }
    r.on_hover_text("Clear the search").clicked()
}

fn subheading(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(text).strong().color(t.text_dim));
    ui.add_space(2.0);
}

fn fact(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).color(t.text_faint));
}

fn state_word(c: char) -> &'static str {
    match c {
        'R' => "running",
        'S' => "sleeping",
        'D' => "waiting on I/O",
        'Z' => "zombie",
        'T' | 't' => "stopped",
        'I' => "idle",
        'X' | 'x' => "dead",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_tables_hide_columns_by_priority_and_keep_name_cpu_and_memory() {
        assert_eq!(visible_columns(5000.0, &[]).0.len(), 11);
        for width in [320.0, 460.0, 720.0, 1000.0, 1100.0] {
            let (cols, name) = visible_columns(width, &[]);
            let used: f32 =
                cols.iter().map(|&c| if c == Col::Name { name } else { col_width(c) } + COL_GAP).sum::<f32>();
            assert!(used - COL_GAP <= width, "{width}: {used}");
        }
        assert_eq!(visible_columns(100.0, &[]).0, [Col::Name, Col::Cpu, Col::Memory]);
        assert_eq!(visible_columns(400.0, &[]).0, [Col::Name, Col::Pid, Col::Cpu, Col::Memory]);
        assert!(visible_columns(700.0, &[]).0.contains(&Col::User));
        assert!(!visible_columns(700.0, &[]).0.contains(&Col::Cgroup));
        assert!(!visible_columns(5000.0, &[Col::Network]).0.contains(&Col::Network), "no source, no column");
    }

    #[test]
    fn clicking_a_header_cycles_big_first_then_small_first_then_off() {
        let s = next_sort(None, Col::Cpu);
        assert_eq!(s, Some((Col::Cpu, false)));
        let s = next_sort(s, Col::Cpu);
        assert_eq!(s, Some((Col::Cpu, true)));
        assert_eq!(next_sort(s, Col::Cpu), None);
        assert_eq!(next_sort(None, Col::Name), Some((Col::Name, true)));
        assert_eq!(next_sort(Some((Col::Name, true)), Col::Name), Some((Col::Name, false)));
        assert_eq!(next_sort(Some((Col::Cpu, true)), Col::Network), Some((Col::Cpu, true)));
    }
}
