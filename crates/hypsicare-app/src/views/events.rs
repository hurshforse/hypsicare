//! The Events view: one searchable list of kernel, journal, service and recorder events for the live boot, the
//! previous boot and every recorded session (`docs/UI_DESIGN.md` section 5).
//!
//! Data comes through [`EventsProvider`]: the real one reads recorded sessions through `hypsicare-analyze`
//! and the live journal through `hypsicare-sysmgmt`; the demo one is a synthetic stream of 120 000 events.
//! The table is virtualised and loads further pages when the end comes near; the strip above it shows how the
//! events that match are spread over time. Nothing here reads a file or runs a program on the UI thread.

pub(in crate::views) mod demo;
pub(crate) mod provider;

use super::services::ui::{card, count_word, kv, kv_text, notice, severity_color, tag, toggle_chip};
use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::state::ExportEntry;
use crate::theme::{self, Tokens};
use crate::units::{format_seconds, format_utc_clock, format_utc_datetime};
use crate::widgets::{
    MasterDetail, Pane, StateHints, WidthClass, caption, describe_missing, master_detail, open_details, page_header,
    page_scroll, sanitize_inline, section_heading, severity_dot, state_label, text_width,
};
use egui::{Align, RichText, Sense, Ui, vec2};
use egui_extras::{Column, TableBuilder};
use hypsicare_core::{Event, EventFilter, EventOrigin, EventSource, EventTag, Missing, Reading, Severity, TimeRange};
use hypsicare_store::Order;
use provider::{BootChoice, Density, EventsProvider, Page, PageRequest, RealEvents};
use std::sync::Arc;
use std::time::Duration;

/// Events asked for per page.
const PAGE_SIZE: usize = 500;
/// The next page is requested when the table shows a row this close to the end of what is loaded.
const LOAD_AHEAD: usize = 60;
/// Row height of the table.
const ROW_H: f32 = 20.0;
/// From this table width every column is shown.
const ALL_COLUMNS_FROM: f32 = 830.0;
/// Height of the density strip.
const STRIP_H: f32 = 46.0;
/// Under this width the filters take rows of their own and the search field comes first.
const FILTERS_STACK_BELOW: f32 = 900.0;
/// From this table width the hidden columns are named on the row of the order button.
const NOTE_BESIDE_FROM: f32 = 600.0;
/// Width of the range box where there is room: a time picked on the strip fits it.
const RANGE_WIDTH: f32 = 185.0;
/// Width of the boot box where there is room.
const BOOT_WIDTH: f32 = 190.0;
/// How far a box grows with its text where there is room: the name of a recorded session fits it.
const NAME_MOST: f32 = 270.0;
/// The boot and the range box share a row when it has this much for the two of them.
const BOOT_AND_RANGE_FROM: f32 = 270.0;
/// From this width the search field stands beside the boot and the range.
const FILTERS_TWO_ROWS_FROM: f32 = 700.0;

const SOURCES: [(EventSource, &str); 8] = [
    (EventSource::Kernel, "Kernel"),
    (EventSource::Journal, "Journal"),
    (EventSource::Service, "Services"),
    (EventSource::Network, "Network"),
    (EventSource::Hardware, "Hardware"),
    (EventSource::File, "Log files"),
    (EventSource::Recorder, "Recorder"),
    (EventSource::Test, "Tests"),
];

const TAGS: [(EventTag, &str); 16] = [
    (EventTag::Oom, "Out of memory"),
    (EventTag::GpuReset, "GPU reset"),
    (EventTag::StorageTimeout, "Storage timeout"),
    (EventTag::Thermal, "Thermal"),
    (EventTag::Mce, "Machine check"),
    (EventTag::PcieAer, "PCIe error"),
    (EventTag::Edac, "Memory error (EDAC)"),
    (EventTag::Lockup, "Lockup"),
    (EventTag::KernelWarn, "Kernel warning"),
    (EventTag::Crash, "Crash"),
    (EventTag::UnitFailed, "Unit failed"),
    (EventTag::NetLinkDown, "Link down"),
    (EventTag::DriverReset, "Driver reset"),
    (EventTag::Panic, "Panic"),
    (EventTag::FilesystemError, "Filesystem error"),
    (EventTag::Watchdog, "Watchdog"),
];

const SEVERITIES: [(Option<Severity>, &str); 6] = [
    (None, "Any severity"),
    (Some(Severity::Info), "Info or worse"),
    (Some(Severity::Notice), "Notice or worse"),
    (Some(Severity::Warning), "Warning or worse"),
    (Some(Severity::Error), "Error or worse"),
    (Some(Severity::Critical), "Critical or worse"),
];

fn source_label(s: EventSource) -> &'static str {
    SOURCES.iter().find(|(x, _)| *x == s).map_or("Other", |(_, l)| l)
}

fn tag_label(t: EventTag) -> &'static str {
    TAGS.iter().find(|(x, _)| *x == t).map_or("Other", |(_, l)| l)
}

/// The time window the list is limited to.
#[derive(Debug, Clone, Default, PartialEq)]
enum RangeChoice {
    /// No limit.
    #[default]
    All,
    /// The last `n` minutes.
    Last(i64),
    /// The selection brushed on the Timeline.
    Timeline,
    /// A fixed window with a name (around a focused event, a bucket of the strip).
    Window(TimeRange, String),
}

impl RangeChoice {
    fn label(&self) -> String {
        match self {
            RangeChoice::All => "All time".into(),
            RangeChoice::Last(15) => "Last 15 minutes".into(),
            RangeChoice::Last(60) => "Last hour".into(),
            RangeChoice::Last(m) if m % 60 == 0 => format!("Last {} hours", m / 60),
            RangeChoice::Last(m) => format!("Last {m} minutes"),
            RangeChoice::Timeline => "Timeline selection".into(),
            RangeChoice::Window(_, name) => name.clone(),
        }
    }
}

/// The filters as edited (text fields) and as applied.
#[derive(Debug, Clone, Default, PartialEq)]
struct Filters {
    min_severity: Option<Severity>,
    sources: Vec<EventSource>,
    tags: Vec<EventTag>,
    component: String,
    process: String,
    unit: String,
    text: String,
}

impl Filters {
    fn is_empty(&self) -> bool {
        *self == Filters::default()
    }
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Where a request to show one particular event stands.
#[derive(Debug, Clone, Default, PartialEq)]
enum Focus {
    #[default]
    Idle,
    /// Waiting for the first page, to look for the event in it.
    Searching(EventOrigin),
    /// Asked the source where the event is.
    Locating(EventOrigin),
    /// The window around the event is loading.
    Narrowed(EventOrigin),
}

/// The Events view.
#[derive(Default)]
pub struct EventsView {
    provider: Option<Arc<dyn EventsProvider>>,
    choices: Async<(Vec<BootChoice>, Vec<String>)>,
    choice_notes: Vec<String>,
    choice_idx: usize,
    started: bool,
    range: RangeChoice,
    draft: Filters,
    applied: Filters,
    oldest_first: bool,
    first: Async<Page>,
    more: Async<Page>,
    density: Async<Density>,
    locate: Async<Reading<Event>>,
    rows: Vec<Event>,
    next: Option<String>,
    total: Option<u64>,
    total_lower_bound: bool,
    notes: Vec<String>,
    limit: Option<String>,
    /// How tall the last count sentence was; what stands in its place is as tall, so the filters do not move.
    answer_height: f32,
    /// The columns the table left out, for the row above it.
    hidden_columns: String,
    error: Option<Missing>,
    more_error: Option<Missing>,
    loaded_once: bool,
    selected: Option<usize>,
    selected_origin: Option<EventOrigin>,
    scroll_to: Option<usize>,
    focus: Focus,
    focus_note: Option<String>,
    /// Whether the rarely used filters are shown; `None` until the user chooses (shown when there is room).
    more_filters: Option<bool>,
    /// An evidence link asked for an event: show its details once it is selected.
    want_details: bool,
    /// Whether the rarely used filters were drawn last frame.
    filters_open: bool,
    /// Whether the narrow layout showed an event's details last frame.
    showing_details: bool,
}

impl std::fmt::Debug for EventsView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventsView").finish_non_exhaustive()
    }
}

impl EventsView {
    fn with_provider(p: Arc<dyn EventsProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    /// A view on the synthetic demo stream (what `--demo` shows).
    #[must_use]
    pub fn demo() -> Self {
        Self::with_provider(Arc::new(demo::DemoEvents::new(hypsicare_core::Timestamp::now().wall_ms)))
    }

    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn EventsProvider> {
        if let Some(p) = &self.provider {
            return Arc::clone(p);
        }
        let p: Arc<dyn EventsProvider> = if ctx.state.synthetic {
            Arc::new(demo::DemoEvents::new(ctx.now_ms()))
        } else {
            Arc::new(RealEvents::new(ctx.state.paths.clone()))
        };
        self.provider = Some(Arc::clone(&p));
        p
    }

    fn choice(&self) -> Option<BootChoice> {
        self.choices.value().and_then(|(v, _)| v.get(self.choice_idx).cloned())
    }

    fn resolve_range(&self, ctx: &ViewCtx<'_>) -> Option<TimeRange> {
        match &self.range {
            RangeChoice::All => None,
            RangeChoice::Last(m) => Some(TimeRange::new(ctx.now_ms() - m * 60_000, ctx.now_ms() + 60_000)),
            RangeChoice::Timeline => ctx.state.time_selection,
            RangeChoice::Window(r, _) => Some(*r),
        }
    }

    fn filter(&self, ctx: &ViewCtx<'_>) -> EventFilter {
        let f = &self.applied;
        EventFilter {
            boot: None,
            range: self.resolve_range(ctx),
            min_severity: f.min_severity,
            sources: f.sources.clone(),
            component: non_empty(&f.component),
            process: non_empty(&f.process),
            unit: non_empty(&f.unit),
            text: non_empty(&f.text),
            tags: f.tags.clone(),
        }
    }

    fn request(&self, ctx: &ViewCtx<'_>, cursor: Option<String>) -> Option<PageRequest> {
        Some(PageRequest {
            choice: self.choice()?,
            filter: self.filter(ctx),
            order: if self.oldest_first { Order::Oldest } else { Order::Newest },
            cursor,
            limit: PAGE_SIZE,
            fresh: false,
        })
    }

    /// Shows the first page of what the filters select (and, after it arrived, the strip).
    fn reload(&mut self, ctx: &mut ViewCtx<'_>) {
        self.read_first_page(ctx, false);
    }

    /// `fresh` reads the source again; otherwise what was read before may answer.
    fn read_first_page(&mut self, ctx: &mut ViewCtx<'_>, fresh: bool) {
        let Some(req) = self.request(ctx, None) else { return };
        let req = PageRequest { fresh, ..req };
        let p = self.provider(ctx);
        self.more.clear();
        self.more_error = None;
        // counts of what was shown before must not stand under the name of what is being read now
        self.density.clear();
        self.first.start(&ctx.services.jobs, "events-page", move |c| p.page(&req, c));
    }

    fn load_more(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.first.is_loading() || self.more.is_loading() || self.more_error.is_some() {
            return;
        }
        let Some(next) = self.next.clone() else { return };
        let Some(req) = self.request(ctx, Some(next)) else { return };
        let p = self.provider(ctx);
        self.more.start(&ctx.services.jobs, "events-more", move |c| p.page(&req, c));
    }

    fn start(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        self.started = true;
        self.choices.start(&ctx.services.jobs, "events-sources", move |c| Ok(p.choices(c)));
    }

    fn take_focus(&mut self, ctx: &mut ViewCtx<'_>) {
        if matches!(ctx.state.focus, Some(EvidenceTarget::Event(_)))
            && let Some(EvidenceTarget::Event(o)) = ctx.state.focus.take()
        {
            self.focus_note = None;
            self.focus = Focus::Searching(o);
            self.want_details = true;
            // the details wait for the linked event, not for whatever was selected before
            self.selected = None;
            self.selected_origin = None;
            if self.started && self.choice().is_some() {
                self.range = RangeChoice::All;
                self.reload(ctx);
            }
        }
    }

    fn select_origin(&mut self, origin: &EventOrigin) -> bool {
        match self.rows.iter().position(|e| &e.origin == origin) {
            Some(i) => {
                self.selected = Some(i);
                self.selected_origin = Some(origin.clone());
                self.scroll_to = Some(i);
                true
            }
            None => false,
        }
    }

    fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.choices.poll() {
            match self.choices.value() {
                Some((_, notes)) => {
                    self.choice_notes.clone_from(notes);
                    self.choice_idx = 0;
                    self.error = None;
                    self.reload(ctx);
                }
                None => {
                    self.error = self.choices.error().cloned();
                    self.loaded_once = true;
                }
            }
        }
        if self.first.poll() {
            self.loaded_once = true;
            match self.first.take_value() {
                Some(p) => {
                    self.rows = p.events;
                    self.next = p.next;
                    self.total = p.total;
                    self.total_lower_bound = p.total_is_lower_bound;
                    self.notes = p.notes;
                    self.limit = p.limit;
                    self.error = None;
                    self.selected = None;
                    if let Some(o) = self.selected_origin.clone() {
                        self.select_origin(&o);
                    }
                    self.after_first_page(ctx);
                    self.density.clear();
                    if let Some(req) = self.request(ctx, None) {
                        let prov = self.provider(ctx);
                        self.density.start(&ctx.services.jobs, "events-density", move |c| prov.density(&req, c));
                    }
                }
                None => {
                    self.error = self.first.error().cloned();
                    self.rows.clear();
                    self.next = None;
                    self.total = None;
                    self.limit = None;
                    self.selected = None;
                    self.density.clear();
                    if !matches!(self.focus, Focus::Idle) {
                        self.focus_note = Some(
                            "The event to show could not be looked up because the source could not be read.".into(),
                        );
                        self.focus = Focus::Idle;
                    }
                }
            }
        }
        if self.more.poll() {
            match self.more.take_value() {
                Some(p) => {
                    self.rows.extend(p.events);
                    self.next = p.next;
                    if p.total.is_some() {
                        self.total = p.total;
                        self.total_lower_bound = p.total_is_lower_bound;
                    }
                }
                None => self.more_error = self.more.error().cloned(),
            }
        }
        self.density.poll();
        if self.locate.poll()
            && let Focus::Locating(o) = self.focus.clone()
        {
            match self.locate.take_value() {
                Some(Reading::Value(e)) => {
                    let ts = e.ts.wall_ms;
                    self.range =
                        RangeChoice::Window(TimeRange::new(ts - 120_000, ts + 120_000), "Around the event".into());
                    self.focus = Focus::Narrowed(o);
                    self.reload(ctx);
                }
                Some(Reading::Unavailable(m)) => {
                    self.focus_note = Some(format!(
                        "The event is not among the loaded events: {}",
                        describe_missing(&m, &StateHints::thing("event")).words
                    ));
                    self.focus = Focus::Idle;
                }
                None => {
                    self.focus_note = Some("The event could not be looked up.".into());
                    self.focus = Focus::Idle;
                }
            }
        }
    }

    fn after_first_page(&mut self, ctx: &mut ViewCtx<'_>) {
        match self.focus.clone() {
            Focus::Idle | Focus::Locating(_) => {}
            Focus::Searching(o) => {
                if self.select_origin(&o) {
                    self.focus = Focus::Idle;
                } else {
                    let p = self.provider(ctx);
                    let origin = o.clone();
                    self.locate.start(&ctx.services.jobs, "events-locate", move |c| Ok(p.locate(&origin, c)));
                    self.focus = Focus::Locating(o);
                }
            }
            Focus::Narrowed(o) => {
                if !self.select_origin(&o) {
                    self.focus_note = Some(
                        "The event could not be found again in this source. It may have been rotated out of the log."
                            .into(),
                    );
                }
                self.focus = Focus::Idle;
            }
        }
    }

    fn apply_draft(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.draft != self.applied {
            self.applied = self.draft.clone();
            self.reload(ctx);
        }
    }

    fn description(&self, ctx: &ViewCtx<'_>) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(c) = self.choice() {
            parts.push(c.label);
        }
        if self.range != RangeChoice::All {
            parts.push(self.range.label());
        }
        let f = &self.applied;
        if let Some(s) = f.min_severity {
            parts.push(format!("{} or worse", s.name()));
        }
        if !f.sources.is_empty() {
            parts.push(f.sources.iter().map(|s| source_label(*s)).collect::<Vec<_>>().join(", "));
        }
        for (k, v) in [("component", &f.component), ("process", &f.process), ("unit", &f.unit), ("text", &f.text)] {
            if let Some(v) = non_empty(v) {
                parts.push(format!("{k} {}", sanitize_inline(&v, 60)));
            }
        }
        if !f.tags.is_empty() {
            parts.push(f.tags.iter().map(|t| tag_label(*t)).collect::<Vec<_>>().join(", "));
        }
        let _ = ctx;
        format!("Events: {}", parts.join("; "))
    }

    // ---- drawing ------------------------------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let loaded = self.rows.len();
        let count = (loaded > 0 || self.total.is_some()).then(|| {
            let of = match self.total {
                Some(n) if self.total_lower_bound => format!(" of at least {}", group(n)),
                Some(n) => format!(" of {}", group(n)),
                None => String::new(),
            };
            format!("{} loaded{of}", group(loaded as u64))
        });
        let subtitle = "Kernel, system log, service and recorder messages in one list.";
        page_header(ui, &t, "Events", subtitle, |ui| {
            if let Some(c) = count {
                ui.label(RichText::new(c).color(t.text_faint).size(theme::SIZE_CAPTION));
            }
            if self.first.is_loading() || self.more.is_loading() || self.choices.is_loading() {
                crate::widgets::spinner(ui);
            }
            if ui.button("Refresh").on_hover_text("Reads the events again").clicked() {
                self.read_first_page(ctx, true);
            }
        });
    }

    /// The plain answer at the top: how many errors and warnings the current selection holds.
    fn answer(&mut self, ui: &mut Ui) {
        // the card below says why nothing could be read
        if self.error.is_some() {
            return;
        }
        // it stays while nothing matches, so that the filters do not move while one types
        if self.nothing_to_show() {
            let none = if self.applied.is_empty() && self.range == RangeChoice::All {
                "This source holds no events."
            } else {
                "No events match these filters."
            };
            self.stand_in(ui, none);
            return;
        }
        let ready = !self.first.is_loading() && !self.density.is_loading();
        let failed = ready && self.density.error().is_some();
        let text = match (self.density.value(), self.choice()) {
            (_, Some(c)) if failed => format!(
                "{}: errors and warnings could not be counted. Press Refresh to try again.",
                sanitize_inline(&c.label, 60)
            ),
            (Some(d), Some(c)) if ready => {
                let mut scope = sanitize_inline(&c.label, 60);
                if self.range != RangeChoice::All {
                    scope = format!("{scope}, {}", self.range.label());
                }
                if !self.applied.is_empty() {
                    scope.push_str(", with these filters");
                }
                let incomplete = !self.choice_notes.is_empty() || !self.notes.is_empty();
                answer_text(d, self.applied.min_severity, &scope, incomplete)
            }
            _ => return self.stand_in(ui, "Counting errors and warnings\u{2026}"),
        };
        let color = ui.visuals().text_color();
        let r = crate::widgets::prose(ui, RichText::new(text).color(color));
        self.answer_height = r.rect.height();
        if self.density.value().is_some_and(|d| d.sampled.is_some())
            && let Some(limit) = &self.limit
        {
            r.on_hover_text(sanitize_inline(limit, 300));
        }
    }

    /// A short line where the count sentence goes, as tall as that was.
    fn stand_in(&self, ui: &mut Ui, text: &str) {
        let color = ui.visuals().text_color();
        let r = crate::widgets::prose(ui, RichText::new(text).color(color));
        let short = self.answer_height - r.rect.height();
        if short > 0.0 {
            ui.add_space(short);
        }
    }

    /// Whether the source was read and nothing in it matches.
    fn nothing_to_show(&self) -> bool {
        self.loaded_once && self.rows.is_empty() && !self.first.is_loading()
    }

    /// How many of the filters behind the "Filters" button are set.
    fn hidden_filter_count(&self) -> usize {
        let f = &self.draft;
        f.sources.len()
            + f.tags.len()
            + [&f.component, &f.process, &f.unit].iter().filter(|v| non_empty(v).is_some()).count()
    }

    /// The search field. Returns whether it was committed.
    fn search_field(&mut self, ui: &mut Ui, width: f32, focus: bool) -> bool {
        let r = ui
            .add(egui::TextEdit::singleline(&mut self.draft.text).hint_text("Search the message").desired_width(width));
        if focus {
            r.request_focus();
        }
        r.on_hover_text("Press Enter to apply").lost_focus()
    }

    /// Boot and range: on one row, or on two where one leaves too little of both.
    fn boot_and_range(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>, reload: &mut bool) {
        let t = ctx.tokens();
        if let Some((boot, range)) = boot_and_range_widths(ui) {
            ui.horizontal(|ui| {
                self.boot_filter(ui, &t, boot, reload);
                self.range_filter(ui, ctx, range, reload);
            });
        } else {
            let room = ui.available_width();
            let left = |ui: &Ui, name: &str| room - caption_width(ui, name);
            ui.horizontal(|ui| self.boot_filter(ui, &t, left(ui, "Boot").min(NAME_MOST), reload));
            ui.horizontal(|ui| self.range_filter(ui, ctx, left(ui, "Range").min(NAME_MOST), reload));
        }
    }

    /// The boot box, never wider than `most`.
    fn boot_filter(&mut self, ui: &mut Ui, t: &Tokens, most: f32, reload: &mut bool) {
        let labels: Vec<String> =
            self.choices.value().map(|(v, _)| v.iter().map(|c| c.label.clone()).collect()).unwrap_or_default();
        let current = labels.get(self.choice_idx).cloned().unwrap_or_else(|| "Loading sources".into());
        let cap = ui.label(RichText::new("Boot").color(t.text_faint));
        let boot = combo(ui, "events-boot", BOOT_WIDTH, most, sanitize_inline(&current, 40), |ui| {
            for (i, l) in labels.iter().enumerate() {
                if crate::widgets::selectable_label(ui, i == self.choice_idx, l).clicked() && i != self.choice_idx {
                    self.choice_idx = i;
                    self.selected = None;
                    self.selected_origin = None;
                    *reload = true;
                }
            }
        });
        boot.labelled_by(cap.id).on_hover_text(format!("Which start of the computer: {current}"));
    }

    /// The range box, never wider than `most`. With other filters behind it on the row that is at most
    /// [`RANGE_WIDTH`], so that a picked time does not push them aside.
    fn range_filter(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>, most: f32, reload: &mut bool) {
        let t = ctx.tokens();
        let timeline = ctx.state.time_selection.is_some();
        let cap = ui.label(RichText::new("Range").color(t.text_faint));
        let current = self.range.label();
        let range = combo(ui, "events-range", RANGE_WIDTH, most, current.clone(), |ui| {
            let mut options = vec![
                RangeChoice::All,
                RangeChoice::Last(15),
                RangeChoice::Last(60),
                RangeChoice::Last(360),
                RangeChoice::Last(1440),
            ];
            if timeline {
                options.push(RangeChoice::Timeline);
            }
            for o in options {
                if crate::widgets::selectable_label(ui, self.range == o, o.label()).clicked() && self.range != o {
                    self.range = o;
                    *reload = true;
                }
            }
            if !timeline {
                ui.add_enabled(false, egui::Button::selectable(false, "Timeline selection (none brushed)"));
            }
            if let RangeChoice::Window(..) = self.range {
                let _ = crate::widgets::selectable_label(ui, true, self.range.label());
            }
        });
        range.labelled_by(cap.id).on_hover_text(format!("Which time the list covers: {current}"));
    }

    fn severity_filter(&mut self, ui: &mut Ui, t: &Tokens, width: f32, changed: &mut bool) {
        let sev_text =
            SEVERITIES.iter().find(|(s, _)| *s == self.draft.min_severity).map_or("Any severity", |(_, l)| l);
        let cap = ui.label(RichText::new("Severity").color(t.text_faint));
        let sev = egui::ComboBox::from_id_salt("events-severity")
            .selected_text(sev_text)
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for (s, l) in SEVERITIES {
                    if crate::widgets::selectable_label(ui, self.draft.min_severity == s, l).clicked() {
                        self.draft.min_severity = s;
                        *changed = true;
                    }
                }
            });
        sev.response.labelled_by(cap.id);
    }

    /// The "Filters" button (with the number of hidden filters that are set) and "Clear filters".
    fn filter_buttons(&mut self, ui: &mut Ui, open: bool, all_hidden: bool, changed: &mut bool, reload: &mut bool) {
        let mut n = self.hidden_filter_count();
        if all_hidden {
            n += usize::from(self.draft.min_severity.is_some())
                + usize::from(self.range != RangeChoice::All)
                + usize::from(self.choice_idx != 0);
        }
        let text = if n == 0 { "Filters".to_string() } else { format!("Filters ({n})") };
        let r = ui.add(egui::Button::new(text).selected(open));
        if open {
            crate::widgets::mark_selected(ui, &r);
        }
        let tip = if all_hidden {
            "Boot, range, severity, source, tags, component, process and unit"
        } else {
            "Source, tags, component, process and unit"
        };
        if r.on_hover_text(tip).clicked() {
            self.more_filters = Some(!open);
        }
        // a boot chosen behind the button counts as a filter there, so clearing puts it back as well
        let boot_hidden = all_hidden && self.choice_idx != 0;
        let clear_enabled = !self.draft.is_empty() || self.range != RangeChoice::All || boot_hidden;
        if ui.add_enabled(clear_enabled, egui::Button::new("Clear filters")).clicked() {
            self.draft = Filters::default();
            self.range = RangeChoice::All;
            if boot_hidden {
                self.choice_idx = 0;
                self.selected = None;
                self.selected_origin = None;
            }
            *changed = true;
            *reload = true;
        }
    }

    /// Source, tags and the three text filters.
    fn hidden_filters(&mut self, ui: &mut Ui, t: &Tokens, changed: &mut bool) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            ui.label(RichText::new("Source").color(t.text_faint));
            for (s, l) in SOURCES {
                let on = self.draft.sources.contains(&s);
                if toggle_chip(ui, t, l, on, None).clicked() {
                    if on {
                        self.draft.sources.retain(|x| *x != s);
                    } else {
                        self.draft.sources.push(s);
                    }
                    *changed = true;
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            let n = self.draft.tags.len();
            let tags_text = if n == 0 { "Tags".to_string() } else { format!("Tags ({n})") };
            ui.menu_button(tags_text, |ui| {
                crate::widgets::menu_controls_style(ui);
                egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                    for (tg, l) in TAGS {
                        let mut on = self.draft.tags.contains(&tg);
                        if ui.checkbox(&mut on, l).changed() {
                            if on {
                                self.draft.tags.push(tg);
                            } else {
                                self.draft.tags.retain(|x| *x != tg);
                            }
                            *changed = true;
                        }
                    }
                });
            })
            .response
            .on_hover_text("Kinds of problem recognised in the message");
            let room = ui.max_rect().width();
            let field = |ui: &mut Ui, value: &mut String, hint: &str, w: f32, tip: &str| {
                let r = ui.add(egui::TextEdit::singleline(value).hint_text(hint).desired_width(w.min(room - 12.0)));
                r.on_hover_text(format!("{tip}. Press Enter to apply")).lost_focus()
            };
            let mut commit = false;
            commit |= field(ui, &mut self.draft.component, "Component", 110.0, "The subsystem or driver");
            commit |= field(ui, &mut self.draft.process, "Process", 110.0, "The program that wrote the message");
            commit |= field(ui, &mut self.draft.unit, "Unit", 150.0, "The systemd unit (service)");
            if commit {
                *changed = true;
            }
        });
    }

    fn filter_bar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let focus_search = ctx.state.focus_search;
        let mut changed = false;
        let mut reload = false;
        let room = ui.available_width();
        let tall = ui.ctx().content_rect().height() >= 700.0;
        let short = short_window(ui) && room < FILTERS_STACK_BELOW;
        let open = self.more_filters.unwrap_or(room >= FILTERS_STACK_BELOW && tall);
        if short {
            // one row, so that rows of the list are on screen; everything else waits behind "Filters"
            let w = ((room - 120.0) / 2.0).clamp(80.0, 190.0);
            ui.horizontal_wrapped(|ui| {
                if self.search_field(ui, (room - 230.0).clamp(120.0, 300.0), focus_search) {
                    changed = true;
                }
                self.filter_buttons(ui, open, true, &mut changed, &mut reload);
            });
            if open {
                self.boot_and_range(ui, ctx, &mut reload);
                ui.horizontal(|ui| self.severity_filter(ui, &t, w, &mut changed));
            }
        } else if room < FILTERS_STACK_BELOW {
            let w = ((room - 120.0) / 2.0).clamp(80.0, 190.0);
            if room >= FILTERS_TWO_ROWS_FROM {
                ui.horizontal(|ui| {
                    if self.search_field(ui, 200.0, focus_search) {
                        changed = true;
                    }
                    self.boot_and_range(ui, ctx, &mut reload);
                });
            } else {
                if self.search_field(ui, (room - 12.0).min(420.0), focus_search) {
                    changed = true;
                }
                self.boot_and_range(ui, ctx, &mut reload);
            }
            ui.horizontal_wrapped(|ui| {
                self.severity_filter(ui, &t, w, &mut changed);
                self.filter_buttons(ui, open, false, &mut changed, &mut reload);
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                if self.search_field(ui, 220.0, focus_search) {
                    changed = true;
                }
                self.boot_filter(ui, &t, NAME_MOST, &mut reload);
                self.range_filter(ui, ctx, RANGE_WIDTH, &mut reload);
                self.severity_filter(ui, &t, 130.0, &mut changed);
                self.filter_buttons(ui, open, false, &mut changed, &mut reload);
            });
        }
        self.filters_open = open;
        if open {
            self.hidden_filters(ui, &t, &mut changed);
        }
        if changed || reload {
            if changed && !reload {
                self.apply_draft(ctx);
            } else {
                self.applied = self.draft.clone();
                self.reload(ctx);
            }
        }
    }

    fn density_strip(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let strip_h = if ui.ctx().content_rect().height() < 700.0 { 32.0 } else { STRIP_H };
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), strip_h), Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Image, true, "Event density over time, coloured by severity")
        });
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, t.bg_raised);
        painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.0, t.line), egui::StrokeKind::Inside);
        let Some(d) = self.density.value().filter(|d| !d.buckets.is_empty()).cloned() else {
            let text = if self.density.is_loading() || self.first.is_loading() {
                "Counting events over time"
            } else if self.density.error().is_some() {
                "The events over time could not be counted"
            } else {
                "Nothing to chart"
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(12.0),
                t.text_faint,
            );
            // the row of time labels below a drawn strip keeps its place, so nothing below moves when it arrives
            ui.allocate_space(vec2(0.0, ui.spacing().interact_size.y));
            return;
        };
        let n = d.buckets.len();
        let bw = rect.width() / n as f32;
        let max = d.max_total().max(1) as f32;
        let inner = rect.shrink2(vec2(0.0, 3.0));
        for (i, b) in d.buckets.iter().enumerate() {
            let total: u32 = b.iter().sum();
            if total == 0 {
                continue;
            }
            let h = inner.height() * (total as f32 / max).powf(0.55);
            let x0 = rect.left() + i as f32 * bw;
            let mut y = inner.bottom();
            for (class, color) in [
                (0, severity_color(Severity::Error, &t)),
                (1, severity_color(Severity::Warning, &t)),
                (2, theme::Theme::alpha(t.info, 120)),
                (3, theme::Theme::alpha(t.text_faint, 110)),
            ] {
                if b[class] == 0 {
                    continue;
                }
                let seg = h * b[class] as f32 / total as f32;
                painter.rect_filled(
                    egui::Rect::from_min_max(egui::pos2(x0 + 0.5, y - seg), egui::pos2(x0 + bw - 0.5, y)),
                    0.0,
                    color,
                );
                y -= seg;
            }
        }
        if let Some(pos) = resp.hover_pos() {
            let i = (((pos.x - rect.left()) / bw) as usize).min(n - 1);
            let r = d.bucket_range(i);
            let b = d.buckets[i];
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(rect.left() + i as f32 * bw, rect.top()),
                    egui::pos2(rect.left() + (i + 1) as f32 * bw, rect.bottom()),
                ),
                0.0,
                theme::Theme::alpha(t.accent, 40),
            );
            let mut tip = format!(
                "{} to {} UTC\n{} errors or worse, {} warnings, {} notices and info, {} debug\nClick to show only this part.",
                format_utc_datetime(r.start_ms),
                format_utc_datetime(r.end_ms),
                b[0],
                b[1],
                b[2],
                b[3]
            );
            if let Some(n) = d.sampled {
                tip.push_str(&format!("\nThe strip is built from the newest {} events only.", group(n as u64)));
            }
            resp.clone().on_hover_text_at_pointer(tip);
            if resp.clicked() {
                self.range = RangeChoice::Window(r, window_label(r, ctx.now_ms()));
                self.reload(ctx);
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format_utc_datetime(d.start_ms)).color(t.text_faint).size(theme::SIZE_CAPTION));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let end = format!("{} UTC", format_utc_datetime(d.end_ms));
                ui.label(RichText::new(end).color(t.text_faint).size(theme::SIZE_CAPTION));
            });
        });
    }

    fn status(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let mut reload = false;
        // a read limit is said by the count above; here only when that line does not. While the events are read and
        // counted it is not known yet which of the two it will be, and a line that comes and goes moves the list.
        let counted = !self.rows.is_empty() && self.density.value().is_some_and(|d| d.sampled.is_some());
        let settled = !self.first.is_loading() && !self.density.is_loading();
        if let Some(l) = self.limit.as_ref().filter(|_| settled && !counted) {
            ui.add(
                egui::Label::new(RichText::new(sanitize_inline(l, 300)).color(t.text_dim).size(theme::SIZE_CAPTION))
                    .wrap(),
            );
        }
        for n in self.choice_notes.iter().chain(self.notes.iter()) {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Incomplete: {}", sanitize_inline(n, 300)))
                        .color(t.warn)
                        .size(theme::SIZE_CAPTION),
                )
                .wrap(),
            );
        }
        if let Some(n) = &self.focus_note {
            notice(ui, t.warn, |ui| {
                ui.add(egui::Label::new(RichText::new(sanitize_inline(n, 400)).color(t.text)).wrap());
            });
            ui.add_space(4.0);
        }
        // What the table leaves out and what a row offers stands beside the order button, on one line that is
        // always there: a line of its own above the table would come and go and move the rows. A narrow page has
        // no panel that narrows the table, and no room beside the buttons.
        let beside = ui.available_width() >= NOTE_BESIDE_FROM;
        let hint = if self.rows.is_empty() {
            String::new()
        } else {
            match (self.hidden_columns.as_str(), self.selected.is_some()) {
                ("", false) => "Select a row for details.".to_owned(),
                ("", true) => String::new(),
                (names, false) => format!("Select a row for details. Hidden at this width: {names}."),
                (names, true) => format!("Hidden at this width: {names} (shown in the details)."),
            }
        };
        let hint = RichText::new(hint).color(t.text_dim).size(theme::SIZE_CAPTION);
        ui.horizontal(|ui| {
            let (label, tip) = if self.oldest_first {
                ("Order: Oldest first", "Show the newest events first")
            } else {
                ("Order: Newest first", "Show the oldest events first")
            };
            if ui.button(label).on_hover_text(tip).clicked() {
                self.oldest_first = !self.oldest_first;
                reload = true;
            }
            if self.next.is_some() {
                let busy = self.more.is_loading();
                let b = ui.add_enabled(!busy, egui::Button::new("Load more"));
                if b.on_hover_text("Reads the next page; scrolling to the end does the same").clicked() {
                    self.more_error = None;
                    self.load_more(ctx);
                }
                if busy {
                    caption(ui, "Loading more\u{2026}");
                }
            }
            if let Some(e) = &self.more_error {
                state_label(ui, &describe_missing(e, &StateHints::thing("the next events")));
            }
            if beside {
                ui.add(egui::Label::new(hint.clone()).truncate());
            }
        });
        if !beside {
            ui.add(egui::Label::new(hint).wrap());
        }
        if reload {
            self.reload(ctx);
        }
    }

    fn empty_or_error(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        let t = ctx.tokens();
        if let Some(m) = self.error.clone()
            && !self.first.is_loading()
        {
            card(ui, &t, |ui| {
                section_heading(ui, "These events could not be read");
                state_label(ui, &describe_missing(&m, &StateHints::thing("events")));
                caption(ui, "Pick another boot or session above, or try again.");
                if ui.button("Try again").clicked() {
                    if self.choice().is_some() {
                        self.reload(ctx);
                    } else {
                        self.started = false;
                    }
                }
            });
            return true;
        }
        if self.rows.is_empty() && self.loaded_once && !self.first.is_loading() {
            let mut clear = false;
            card(ui, &t, |ui| {
                if self.applied.is_empty() && self.range == RangeChoice::All {
                    section_heading(ui, "No events in this source");
                    caption(ui, "The source was read and holds no events.");
                } else {
                    section_heading(ui, "No events match these filters");
                    caption(ui, "Widen the time range or remove a filter.");
                    clear = ui.button("Clear filters").clicked();
                }
            });
            if clear {
                self.draft = Filters::default();
                self.applied = Filters::default();
                self.range = RangeChoice::All;
                self.reload(ctx);
            }
            return true;
        }
        false
    }

    /// Draws the table; `true` when the user clicked a row.
    fn table(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        let t = ctx.tokens();
        if self.empty_or_error(ui, ctx) {
            return false;
        }
        if !self.loaded_once {
            crate::widgets::loading(ui, "Reading the events\u{2026}");
            return false;
        }
        // the least useful columns go first; the details of a selected event hold all of them
        let width = ui.available_width();
        let short_time = width < 520.0;
        let (show_unit, show_source, show_process) = (width >= 640.0, width >= 740.0, width >= ALL_COLUMNS_FROM);
        let hidden: Vec<&str> = [(show_source, "Source"), (show_unit, "Unit / component"), (show_process, "Process")]
            .iter()
            .filter(|(shown, _)| !shown)
            .map(|(_, name)| *name)
            .collect();
        let hidden = hidden.join(", ");
        if hidden != self.hidden_columns {
            // the row above was drawn already
            self.hidden_columns = hidden;
            ui.ctx().request_repaint();
        }
        // the names grow with the free width, out of the message's share
        let unit_width = (124.0 + (width - 900.0) * 0.2).clamp(124.0, 260.0);
        let process_width = (84.0 + (width - 900.0) * 0.12).clamp(84.0, 160.0);
        let n = self.rows.len();
        let mut want_more = false;
        let mut clicked: Option<usize> = None;
        let scroll_to = self.scroll_to.take();
        let selected = self.selected;
        let rows = &self.rows;
        ui.scope(|ui| {
            ui.style_mut().interaction.selectable_labels = false;
            // one Tab stop for the whole table: see [`crate::widgets::row_keys`]
            let area = crate::widgets::row_keys::table_rect(ui, n, ROW_H);
            let stop = crate::widgets::row_keys::row_stop(
                ui,
                egui::Id::unique("events-rows"),
                area,
                n,
                ROW_H,
                selected,
                |i| crate::widgets::row_keys::row_key((rows[i].ts.wall_ms, &rows[i].message)),
                |i| sanitize_inline(&rows[i].message, 120),
            );
            clicked = stop.enter;
            let mut outline = None;
            let mut tb = TableBuilder::new(ui)
                .striped(true)
                .resizable(false)
                .sense(Sense::CLICK)
                .auto_shrink([false, false])
                // egui_extras keeps 200 points by default, which reaches under the window edge in a low window
                .min_scrolled_height(72.0)
                .cell_layout(egui::Layout::left_to_right(Align::Center))
                .column(Column::exact(if short_time { 66.0 } else { 160.0 }))
                .column(Column::exact(if short_time { 68.0 } else { 74.0 }));
            for (shown, w) in [(show_source, 66.0), (show_unit, unit_width), (show_process, process_width)] {
                if shown {
                    tb = tb.column(Column::exact(w));
                }
            }
            tb = tb.column(Column::remainder().clip(true));
            if let Some(r) = stop.scroll_to {
                tb = tb.scroll_to_row(r, None);
            }
            if let Some(r) = scroll_to {
                tb = tb.scroll_to_row(r, Some(Align::Center));
            }
            let body = tb
                .header(22.0, |mut h| {
                    for (shown, title) in [
                        (true, "Time (UTC)"),
                        (true, "Severity"),
                        (show_source, "Source"),
                        (show_unit, "Unit / component"),
                        (show_process, "Process"),
                        (true, "Message"),
                    ] {
                        if !shown {
                            continue;
                        }
                        h.col(|ui| {
                            ui.label(RichText::new(title).color(t.text_faint).size(theme::SIZE_CAPTION));
                        });
                    }
                })
                .body(|body| {
                    body.rows(ROW_H, n, |mut row| {
                        let i = row.index();
                        let e = &rows[i];
                        if i + LOAD_AHEAD >= n {
                            want_more = true;
                        }
                        row.set_selected(selected == Some(i));
                        row.col(|ui| {
                            if selected == Some(i) {
                                crate::widgets::selected_row_mark(ui);
                            }
                            let at = if short_time {
                                format_utc_clock(e.ts.wall_ms)
                            } else {
                                format_utc_datetime(e.ts.wall_ms)
                            };
                            let r =
                                ui.add(egui::Label::new(RichText::new(at).monospace().color(t.text_dim)).truncate());
                            if short_time {
                                r.on_hover_text(format!("{} UTC", format_utc_datetime(e.ts.wall_ms)));
                            }
                        });
                        row.col(|ui| {
                            severity_dot(ui, e.severity);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(e.severity.name()).color(severity_color(e.severity, &t)),
                                )
                                .truncate(),
                            );
                        });
                        if show_source {
                            row.col(|ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(source_label(e.source)).color(t.text_dim))
                                        .truncate(),
                                );
                            });
                        }
                        if show_unit {
                            row.col(|ui| {
                                let name = e.unit.as_deref().or(e.component.as_deref()).unwrap_or("");
                                ui.add(
                                    egui::Label::new(RichText::new(sanitize_inline(name, 60)).color(t.text_dim))
                                        .truncate(),
                                );
                            });
                        }
                        if show_process {
                            row.col(|ui| {
                                let p = e.process.as_deref().unwrap_or("");
                                ui.add(
                                    egui::Label::new(RichText::new(sanitize_inline(p, 40)).color(t.text_dim))
                                        .truncate(),
                                );
                            });
                        }
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(RichText::new(sanitize_inline(&e.message, 300)).color(t.text))
                                    .truncate(),
                            );
                        });
                        let response = row.response();
                        if response.clicked() {
                            clicked = Some(i);
                        }
                        if stop.outline == Some(i) {
                            outline = Some(response.rect);
                        }
                    });
                });
            crate::widgets::row_keys::follow_row(ui, &stop, &body);
            if let Some(row) = outline {
                crate::widgets::row_keys::cursor_outline(ui, row, body.inner_rect.intersect(ui.clip_rect()));
            }
        });
        if let Some(i) = clicked {
            self.selected = Some(i);
            self.selected_origin = self.rows.get(i).map(|e| e.origin.clone());
        }
        if want_more && self.next.is_some() {
            self.load_more(ctx);
        }
        clicked.is_some()
    }

    /// Up and Down move the selection while no field or menu has the keyboard.
    fn arrow_keys(&mut self, ui: &Ui) {
        let Some(i) = self.selected else { return };
        if ui.ctx().memory(|m| m.focused().is_some() || m.top_modal_layer().is_some())
            || egui::Popup::is_any_open(ui.ctx())
        {
            return;
        }
        let (up, down) = ui.input_mut(|k| {
            (
                k.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                k.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
            )
        });
        let next = if up {
            i.saturating_sub(1)
        } else if down {
            (i + 1).min(self.rows.len().saturating_sub(1))
        } else {
            return;
        };
        if let Some(e) = self.rows.get(next) {
            self.selected = Some(next);
            self.selected_origin = Some(e.origin.clone());
            self.scroll_to = Some(next);
        }
    }

    /// The details of the selected event; `true` when the user closed them.
    fn drawer(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        let t = ctx.tokens();
        let Some(e) = self.selected.and_then(|i| self.rows.get(i)).cloned() else { return false };
        let mut close = false;
        egui::ScrollArea::vertical().id_salt("events-drawer").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                section_heading(ui, "Event details");
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    close = ui.button("Close").on_hover_text("Hide the details").clicked();
                });
            });
            ui.horizontal_wrapped(|ui| {
                severity_dot(ui, e.severity);
                ui.label(RichText::new(e.severity.name()).strong().color(severity_color(e.severity, &t)));
                tag(ui, source_label(e.source), t.accent, "Source of the event");
            });
            ui.add(
                egui::Label::new(RichText::new(sanitize_inline(&e.message, 4000)).color(t.text))
                    .wrap()
                    .selectable(true),
            );
            if ui.button("Copy message").clicked() {
                ui.ctx().copy_text(sanitize_inline(&e.message, 4000));
            }
            ui.add_space(theme::SPACE);
            ui.horizontal_wrapped(|ui| {
                let entry = ExportEntry::Event(e.origin.clone());
                let in_export = ctx.export().entries.contains(&entry);
                let text = if in_export { "In the export selection" } else { "Add to export selection" };
                if ui.add_enabled(!in_export, egui::Button::new(text)).clicked() {
                    let desc = self.description(ctx);
                    let mut applied = self.filter(ctx);
                    applied.range = None;
                    let sel = ctx.export();
                    if sel.add(entry) {
                        sel.event_filter = Some(applied);
                        if !sel.filters.contains(&desc) {
                            sel.filters.push(desc);
                        }
                        let n = sel.entries.len();
                        ctx.toast_ok(format!("Added to the export selection ({})", count_word(n, "entry", "entries")));
                    } else {
                        ctx.toast_info("Already in the export selection");
                    }
                }
                if ui
                    .button("Show on timeline")
                    .on_hover_text("Opens the Timeline two minutes around this event")
                    .clicked()
                {
                    let range = TimeRange::new(e.ts.wall_ms - 60_000, e.ts.wall_ms + 60_000);
                    ctx.state.open_timeline(None, range, Some(e.origin.clone()));
                }
            });
            ui.add_space(theme::SPACE);
            kv_text(ui, &t, "Time (UTC)", &format_utc_datetime(e.ts.wall_ms), 40);
            kv(ui, &t, "Since boot", |ui| {
                if e.ts.boot_ns > 0 {
                    ui.label(RichText::new(format_seconds(e.ts.boot_ns as f64 / 1e9)).color(t.text));
                } else {
                    state_label(
                        ui,
                        &describe_missing(&Missing::not_present("not recorded"), &StateHints::thing("time since boot")),
                    );
                }
            });
            let field = |ui: &mut Ui, key: &str, v: &Option<String>| {
                kv(ui, &t, key, |ui| match v {
                    Some(s) => {
                        ui.add(egui::Label::new(RichText::new(sanitize_inline(s, 120)).color(t.text)).wrap());
                    }
                    None => {
                        state_label(ui, &describe_missing(&Missing::not_present("not set"), &StateHints::thing(key)));
                    }
                });
            };
            field(ui, "Component", &e.component);
            field(ui, "Unit", &e.unit);
            field(
                ui,
                "Process",
                &e.process.as_ref().map(|p| match e.pid {
                    Some(pid) => format!("{p} (pid {pid})"),
                    None => p.clone(),
                }),
            );
            field(ui, "Boot", &e.boot_id.as_ref().map(|b| sanitize_inline(&b.0, 13)));
            kv(ui, &t, "Tags", |ui| {
                if e.tags.is_empty() {
                    ui.label(RichText::new("none").color(t.text_dim));
                }
                for tg in &e.tags {
                    tag(ui, tag_label(*tg), t.warn, "Set by the classifier");
                }
            });
            ui.add_space(theme::SPACE);
            section_heading(ui, "Where it came from");
            kv_text(ui, &t, "Origin", &e.origin.kind, 40);
            ui.add(
                egui::Label::new(RichText::new(sanitize_inline(&e.origin.locator, 200)).monospace().color(t.text_dim))
                    .wrap(),
            );
            if ui.button("Copy locator").clicked() {
                ui.ctx().copy_text(sanitize_inline(&e.origin.locator, 200));
            }
        });
        if close {
            self.selected = None;
            self.selected_origin = None;
        }
        close
    }
}

/// The answer line for the counts in `d`, which already respect the severity filter `min`.
fn answer_text(d: &Density, min: Option<Severity>, scope: &str, incomplete: bool) -> String {
    let (errors, warnings) =
        d.buckets.iter().fold((0_u64, 0_u64), |(e, w), b| (e + u64::from(b[0]), w + u64::from(b[1])));
    let s = |n: u64| if n == 1 { "" } else { "s" };
    let mut text = match min {
        Some(m) if m.as_syslog() < Severity::Warning.as_syslog() => {
            format!("{scope}: {} event{} at {} or worse.", group(errors), s(errors), m.name())
        }
        _ if errors == 0 && warnings == 0 => format!("{scope}: no errors or warnings."),
        _ => format!(
            "{scope}: {} error{} or worse and {} warning{}.",
            group(errors),
            s(errors),
            group(warnings),
            s(warnings)
        ),
    };
    if let Some(n) = d.sampled {
        text.push_str(&format!(" Counted among the newest {} events only.", group(n as u64)));
    }
    if incomplete {
        text.push_str(" Not everything could be included (see \"Incomplete\" below), so there may be more.");
    }
    text
}

/// A combo box at least `width` and at most `most` wide: on its own one takes the rest of the row for a long text.
fn combo(ui: &mut Ui, id: &str, width: f32, most: f32, selected: String, add: impl FnOnce(&mut Ui)) -> egui::Response {
    let size = vec2(most, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(Align::Center), |ui| {
        let b = egui::ComboBox::from_id_salt(id).selected_text(selected).width(width.min(most)).truncate();
        b.show_ui(ui, add).response
    })
    .inner
}

/// What the caption `name` takes of a row, with the gap to its box.
fn caption_width(ui: &Ui, name: &str) -> f32 {
    text_width(ui, name, &egui::TextStyle::Body) + ui.spacing().item_spacing.x
}

/// The most the boot and the range box can take of what is left of a row, `None` where that is too little for both.
fn boot_and_range_widths(ui: &Ui) -> Option<(f32, f32)> {
    let gap = ui.spacing().item_spacing.x;
    let boxes = ui.available_width() - caption_width(ui, "Boot") - gap - caption_width(ui, "Range");
    let range = (boxes / 2.0).min(RANGE_WIDTH);
    (boxes >= BOOT_AND_RANGE_FROM).then(|| ((boxes - range).min(NAME_MOST), range))
}

/// Whether the window is too short for every control above the list.
fn short_window(ui: &Ui) -> bool {
    ui.ctx().content_rect().height() < 600.0
}

/// A window picked on the strip as the range box names it: its times, with the day when that is not today and with
/// both days when it is a day or longer.
fn window_label(r: TimeRange, now_ms: i64) -> String {
    const DAY_MS: i64 = 86_400_000;
    // to the minute, unless the window is shorter than that says
    let short = r.end_ms - r.start_ms < 120_000;
    let clock = |ms: i64| format_utc_clock(ms).chars().take(if short { 8 } else { 5 }).collect::<String>();
    // `2026-01-02 03:04:05` -> `01-02 `
    let day = |ms: i64| format_utc_datetime(ms).chars().skip(5).take(6).collect::<String>();
    if r.end_ms - r.start_ms >= DAY_MS {
        return format!("{}{} to {}{} UTC", day(r.start_ms), clock(r.start_ms), day(r.end_ms), clock(r.end_ms));
    }
    if r.start_ms.div_euclid(DAY_MS) == now_ms.div_euclid(DAY_MS) {
        return format!("{} to {} UTC", clock(r.start_ms), clock(r.end_ms));
    }
    let day = day(r.start_ms);
    if short {
        // two times with seconds and the day do not fit the box: the start names the window
        format!("{day}{} UTC", clock(r.start_ms))
    } else {
        format!("{day}{} to {} UTC", clock(r.start_ms), clock(r.end_ms))
    }
}

/// `120000` as `120,000`.
fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl View for EventsView {
    fn id(&self) -> ViewId {
        ViewId::Events
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        if !self.started {
            self.start(ctx);
        }
        self.take_focus(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if !self.started {
            self.start(ctx);
        }
        self.take_focus(ctx);
        self.poll(ctx);
        if self.first.is_loading()
            || self.more.is_loading()
            || self.choices.is_loading()
            || self.density.is_loading()
            || self.locate.is_loading()
        {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        if std::mem::take(&mut self.want_details) {
            open_details(ui.ctx(), "events");
        }
        self.arrow_keys(ui);
        let height = if WidthClass::of_ui(ui).is_compact() { 560.0 } else { 440.0 };
        let height = height + if self.filters_open { 140.0 } else { 0.0 };
        // open details scroll by themselves and need no room for a list
        let height = if self.showing_details { 300.0 } else { height };
        page_scroll(ui, "events-page", height, |ui| self.page(ui, ctx));
    }
}

impl EventsView {
    fn page(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        ui.add_space(theme::SPACE);
        self.header(ui, ctx);
        // where the details replace the list they get the room; the list's controls return with the list
        let mut hide = std::mem::take(&mut self.showing_details);
        if hide && ctx.state.focus_search {
            // searching needs the list and its search field back
            self.selected = None;
            self.selected_origin = None;
            hide = false;
        }
        if !hide {
            self.answer(ui);
            self.filter_bar(ui, ctx);
            ui.add_space(4.0);
            // on a very short window the strip waits behind "Filters", so that the list has rows
            if ui.ctx().content_rect().height() >= 500.0 || self.filters_open {
                self.density_strip(ui, ctx);
                ui.add_space(4.0);
            }
            self.status(ui, ctx);
        }
        let t: Tokens = ctx.tokens();
        let width = ui.available_width();
        let panel = if width >= 1600.0 { 520.0 } else { 340.0 };
        let name = self.selected.and_then(|i| self.rows.get(i)).map(|e| sanitize_inline(&e.message, 80));
        let spec = MasterDetail::new("events", name.as_deref()).panel_width(panel).min_list_width(520.0);
        // side by side, the whole width is the table's until something is selected
        if name.is_none() && spec.side_by_side(width) {
            if self.table(ui, ctx) {
                // the split that follows is a new table: bring the clicked row back into view
                self.scroll_to = self.selected;
                ui.ctx().request_repaint();
            }
            return;
        }
        master_detail(ui, &t, spec, |ui, pane, ctl| match pane {
            Pane::List => {
                if self.table(ui, ctx) {
                    ctl.open();
                }
            }
            Pane::Details => {
                self.showing_details = ctl.is_narrow();
                if self.drawer(ui, ctx) {
                    ctl.close();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;
