//! The window frame around the views: top bar, side rail (a drawer on narrow windows), banners and the bottom
//! status bar with the appearance controls (UI_DESIGN section 4).
//!
//! The frame never clips or overlaps: the top bar degrades in steps ([`top_bar_plan`]), banners put their
//! buttons on their own row and the status bar drops its least important parts ([`fit_status`]).
//! Everything here is drawn from [`AppState`] and [`Services`]; nothing blocks. The text of the recorder
//! pill and the status bar is produced by plain functions ([`recorder_pill`], [`status_text`]) so tests can
//! check the wording without drawing.

use crate::nav::{Badge, RailGroup, ViewId};
use crate::services::Services;
use crate::services::recorder::{RecorderOverhead, RecorderStatus};
use crate::state::{AppAction, AppState, RANGE_PRESETS_SECS, RangeSel, range_name};
use crate::theme::{self, SCALE_STEPS, Theme, ThemePreference, UiScale};
use crate::units::{format_age_ms, format_bytes, format_clock, format_utc_clock};
use crate::widgets::{
    Glyph, WidthClass, chip, confirm, glyph, icon_button, primary_button_enabled, sanitize_inline, selectable_label,
    text_width,
};
use egui::containers::menu::MenuButton;
use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui, Vec2};
use hypsicare_core::Reading;

/// Width of the left rail in points.
pub const RAIL_WIDTH: f32 = 196.0;

/// Window width in points from which the rail is docked; below it, it is a drawer.
pub const RAIL_FROM_WIDTH: f32 = 960.0;

/// Height of the controls at the right of the status bar and in the drawer's foot.
const CONTROL: f32 = 22.0;

/// Space between the parts of one of those controls.
const CONTROL_GAP: f32 = 2.0;

/// The width of [`theme_switch`].
const THEME_SWITCH_WIDTH: f32 = 4.0 * CONTROL + 3.0 * CONTROL_GAP;

/// How the recorder pill looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillKind {
    /// Recording: accent colour.
    Recording,
    /// Reachable but idle: dim.
    Idle,
    /// Not reachable: amber, because recording was probably expected.
    Unreachable,
}

impl PillKind {
    /// The glyph in front of the pill text: `●` recording, `○` idle, `◐` unreachable (UI_DESIGN section 3).
    #[must_use]
    pub fn glyph(self) -> Glyph {
        match self {
            Self::Recording => Glyph::Dot,
            Self::Idle => Glyph::Ring,
            Self::Unreachable => Glyph::HalfDot,
        }
    }
}

/// The wording and kind of the recorder pill for `status` at `now_ms`, as UI_DESIGN section 3 words it:
/// `Not recording`, `Recording 01:23:45 \u{b7} 11.8 MiB \u{b7} saved 3 s ago`, `Recorder unreachable`.
#[must_use]
pub fn recorder_pill(status: &RecorderStatus, now_ms: i64) -> (String, PillKind) {
    match status {
        RecorderStatus::Recording { started_ms, bytes, last_saved_ms, .. } => {
            let secs = u64::try_from((now_ms - started_ms).max(0) / 1000).unwrap_or(0);
            let saved = last_saved_ms
                .map_or_else(|| "not saved yet".to_string(), |ms| format!("saved {}", format_age_ms(now_ms - ms)));
            let size = bytes.value().map_or_else(|| "size unknown".to_string(), |b| format_bytes(*b as f64));
            (format!("Recording {} \u{b7} {size} \u{b7} {saved}", format_clock(secs)), PillKind::Recording)
        }
        RecorderStatus::NotRecording => ("Not recording".to_string(), PillKind::Idle),
        RecorderStatus::Unreachable { .. } => ("Recorder unreachable".to_string(), PillKind::Unreachable),
    }
}

/// Facts the status bar shows.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusFacts {
    /// Sampling interval in milliseconds.
    pub interval_ms: u64,
    /// Measured UI frame rate; `None` while the window is only refreshed now and then.
    pub fps: Option<f32>,
    /// Batches the UI failed to take in time.
    pub dropped: u64,
    /// Recorder overhead, when the recorder reports it.
    pub overhead: Option<RecorderOverhead>,
    /// Running as root.
    pub is_root: bool,
    /// Synthetic data in use.
    pub synthetic: bool,
}

/// Explains the "UI" part of the status line in its tooltip.
const UI_RATE_NOTE: &str = "UI: how often this window is redrawn. That happens only when there is something new, so \
                            \"idle\" is normal and keeps the load on the system low.";

/// The parts of the status line with their importance (the lowest is dropped first).
fn status_parts(f: &StatusFacts) -> Vec<(u8, String)> {
    let interval = if f.interval_ms.is_multiple_of(1000) {
        format!("{} s", f.interval_ms / 1000)
    } else {
        format!("{} ms", f.interval_ms)
    };
    let fps = f.fps.map_or_else(|| "UI idle".to_string(), |v| format!("UI {v:.0} fps"));
    let overhead = f.overhead.map_or_else(
        || "recorder overhead unavailable".to_string(),
        |o| format!("recorder overhead {:.1} % CPU, {}/s", o.cpu_percent, format_bytes(o.bytes_per_sec)),
    );
    let root = if f.is_root { "running as root" } else { "no root" };
    let mut parts = vec![
        (3, format!("sampling {interval}")),
        (0, fps),
        (4, format!("dropped {}", f.dropped)),
        (1, overhead),
        (if f.is_root { 5 } else { 2 }, root.to_string()),
    ];
    if f.synthetic {
        parts.push((6, "demo data".to_string()));
    }
    parts
}

fn join_status<'a>(parts: impl Iterator<Item = &'a (u8, String)>) -> String {
    parts.map(|p| p.1.as_str()).collect::<Vec<_>>().join(" \u{b7} ")
}

/// The status bar line: `sampling 1 s \u{b7} UI 30 fps \u{b7} dropped 0 \u{b7} recorder overhead 0.4 % CPU, 3 kB/s \u{b7} no root`.
#[must_use]
pub fn status_text(f: &StatusFacts) -> String {
    join_status(status_parts(f).iter())
}

/// The status line shortened to `available` points: whole parts are dropped, least important first, until
/// `measure` says the rest fits. The full line belongs in a tooltip.
#[must_use]
pub fn fit_status(f: &StatusFacts, available: f32, mut measure: impl FnMut(&str) -> f32) -> String {
    let mut parts = status_parts(f);
    // "demo data" is a chip beside the line
    parts.retain(|p| p.0 != 6);
    loop {
        let line = join_status(parts.iter());
        if measure(&line) <= available {
            return line;
        }
        let Some(i) = (0..parts.len()).min_by_key(|i| parts[*i].0) else { return String::new() };
        parts.remove(i);
    }
}

/// What the top bar needs besides the shared state.
pub struct TopBarInfo<'a> {
    /// The logo, if it decoded.
    pub logo: Option<&'a egui::TextureHandle>,
    /// Show the range selector (the view on screen follows it).
    pub range: bool,
}

fn pill_color(kind: PillKind, t: &theme::Tokens) -> Color32 {
    match kind {
        PillKind::Recording => t.accent,
        PillKind::Idle => t.text_dim,
        PillKind::Unreachable => t.warn,
    }
}

/// How much of the recorder pill's text is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillText {
    /// `Recording 01:23:45 \u{b7} 11.8 MiB \u{b7} saved 3 s ago`.
    Full,
    /// `Recording 01:23:45`.
    Short,
    /// `01:23:45`.
    Clock,
    /// No text: the state's glyph alone (the text is in the menu, the tooltip and the accessible name).
    Glyph,
}

/// The pill's text at `level`, for the pill's `full` text of kind `kind`.
#[must_use]
pub fn pill_text(full: &str, kind: PillKind, level: PillText) -> String {
    let short = full.split(" \u{b7} ").next().unwrap_or(full);
    match (level, kind) {
        (PillText::Full, _) => full.to_string(),
        (PillText::Glyph, _) => String::new(),
        (PillText::Short, _) => short.to_string(),
        (PillText::Clock, PillKind::Recording) => short.trim_start_matches("Recording ").to_string(),
        (PillText::Clock, PillKind::Unreachable) => "Unreachable".to_string(),
        (PillText::Clock, PillKind::Idle) => short.to_string(),
    }
}

/// The texts the pill makes room for while a recording goes on, so that what stands beside it stays in place:
/// `text` with every digit a `0`, and with both wordings of the seconds since the last save.
fn pill_reserve(text: &str) -> [String; 2] {
    let zeros: String = text.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
    match zeros.split_once("saved ") {
        Some((head, age)) if age == "just now" || age.ends_with(" s ago") => {
            ["00 s ago", "just now"].map(|age| format!("{head}saved {age}"))
        }
        _ => [zeros.clone(), zeros],
    }
}

/// The width of the pill's button with `text` in it.
fn pill_width(ui: &Ui, text: &str) -> f32 {
    let width = |s: &str| text_width(ui, s, &egui::TextStyle::Button);
    let text = pill_reserve(text).iter().fold(width(text), |w, s| w.max(width(s)));
    text + 2.0 * ui.spacing().button_padding.x
}

/// Measured widths of the top bar's pieces, in points (0 for a piece that is not there).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TopBarWidths {
    /// The menu button.
    pub menu: f32,
    /// The logo.
    pub logo: f32,
    /// The word mark.
    pub wordmark: f32,
    /// The recorder pill at [`PillText::Full`], [`PillText::Short`], [`PillText::Clock`] and
    /// [`PillText::Glyph`].
    pub pill: [f32; 4],
    /// The "Start recording" button beside the pill.
    pub start: f32,
    /// The tests chip, long and short.
    pub tests: [f32; 2],
    /// "Stop all".
    pub stop_all: f32,
    /// The range selector.
    pub range: f32,
}

/// What the top bar shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopBarPlan {
    /// The logo.
    pub logo: bool,
    /// The word mark.
    pub wordmark: bool,
    /// The pill's text.
    pub pill: PillText,
    /// The "Start recording" button (also in the pill's menu).
    pub start: bool,
    /// The short form of the tests chip.
    pub tests_short: bool,
    /// The range selector on a second row.
    pub second_row: bool,
    /// The tests chip (its actions are also in "Stop all" and the Stability view).
    pub tests: bool,
    /// Even the barest bar is too wide: "Stop all" is drawn right after the menu button.
    pub overflow: bool,
}

const GAP: f32 = 8.0;

/// Picks the fullest top bar that fits `available` points. Outside compact width one row is tried first: the
/// word mark goes, then the pill shortens to the clock. If that is not enough, the range moves to a second row
/// and the first row starts again from the full bar, so a wider window never shows less. A compact window keeps
/// the range on the first row when shorter texts make room for it. The "Stop all" button is in every plan.
#[must_use]
pub fn top_bar_plan(available: f32, compact: bool, w: &TopBarWidths) -> TopBarPlan {
    let full = TopBarPlan {
        logo: true,
        wordmark: true,
        pill: PillText::Full,
        start: true,
        tests_short: false,
        second_row: false,
        tests: true,
        overflow: false,
    };
    let width = |p: &TopBarPlan| {
        let pill = w.pill[match p.pill {
            PillText::Full => 0,
            PillText::Short => 1,
            PillText::Clock => 2,
            PillText::Glyph => 3,
        }];
        let mut items = vec![w.menu, pill, w.stop_all];
        items.extend(
            [
                (p.logo, w.logo),
                (p.wordmark, w.wordmark),
                (p.start, w.start),
                (p.tests, w.tests[usize::from(p.tests_short)]),
            ]
            .iter()
            .filter(|i| i.0)
            .map(|i| i.1),
        );
        if !p.second_row {
            items.push(w.range);
        }
        items.iter().filter(|i| **i > 0.0).map(|i| i + GAP).sum::<f32>()
    };
    type Step = fn(&mut TopBarPlan);
    let shorten: [Step; 3] = [|p| p.wordmark = false, |p| p.pill = PillText::Short, |p| p.pill = PillText::Clock];
    let strip: [Step; 5] = [
        |p| p.tests_short = true,
        |p| p.logo = false,
        |p| p.start = false,
        |p| p.pill = PillText::Glyph,
        |p| p.tests = false,
    ];
    if !compact {
        let mut plan = full;
        for step in std::iter::once(None).chain(shorten.into_iter().map(Some)) {
            if let Some(step) = step {
                step(&mut plan);
            }
            if width(&plan) <= available {
                return plan;
            }
        }
    }
    // a compact window has little height: the range stays on the first row if shorter texts make room
    if compact {
        let mut plan = full;
        let tighten: [Step; 4] = [shorten[0], shorten[1], strip[0], shorten[2]];
        for step in std::iter::once(None).chain(tighten.into_iter().map(Some)) {
            if let Some(step) = step {
                step(&mut plan);
            }
            if width(&plan) <= available {
                return plan;
            }
        }
    }
    let mut plan = TopBarPlan { second_row: true, ..full };
    for step in shorten.into_iter().chain(strip) {
        if width(&plan) <= available {
            return plan;
        }
        step(&mut plan);
    }
    plan.overflow = width(&plan) > available;
    plan
}

/// The top bar: menu button, logo and name, recorder pill, running tests, range.
pub fn top_bar(ui: &mut Ui, state: &mut AppState, services: &mut Services, info: &TopBarInfo<'_>) {
    let t = state.theme.tokens;
    let window = ui.ctx().content_rect().width();
    let compact = WidthClass::of(window).is_compact();
    let margin = if compact { 8 } else { 12 };
    Frame::new().fill(t.bg_panel).inner_margin(Margin::symmetric(margin, 6)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = GAP;
        let status = services.recorder.status();
        let (full, kind) = recorder_pill(&status, services.now_ms());
        let running = services.tests.running().len();
        let tests = running > 0 || services.tests.starting();
        let button = |ui: &Ui, s: &str| text_width(ui, s, &egui::TextStyle::Button) + 2.0 * GAP;
        let [long, short] = tests_labels(running);
        let widths = TopBarWidths {
            menu: 28.0,
            logo: if info.logo.is_some() { 24.0 } else { 0.0 },
            wordmark: text_width(ui, "Hypsicare", &theme::section_style()) + GAP,
            // the dot in front of the text; without text it is inside the button
            pill: [PillText::Full, PillText::Short, PillText::Clock, PillText::Glyph].map(|l| {
                if l == PillText::Glyph { 28.0 } else { 10.0 + GAP + pill_width(ui, &pill_text(&full, kind, l)) }
            }),
            start: if status == RecorderStatus::NotRecording { button(ui, "Start recording") } else { 0.0 },
            tests: [&long, &short].map(|s| if tests { button(ui, s) } else { 0.0 }),
            stop_all: if tests { button(ui, "Stop all") } else { 0.0 },
            range: if info.range { button(ui, &range_text(state)) + 20.0 } else { 0.0 },
        };
        let plan = top_bar_plan(ui.available_width(), compact, &widths);
        ui.horizontal(|ui| {
            menu_button(ui, state, window);
            if plan.overflow && tests {
                stop_all_button(ui, state);
            }
            if plan.logo
                && let Some(logo) = info.logo
            {
                ui.add(egui::Image::new((logo.id(), Vec2::splat(24.0))));
            }
            if plan.wordmark {
                ui.label(RichText::new("Hypsicare").strong().size(theme::SIZE_SECTION));
                ui.add_space(4.0);
            }
            recorder_pill_ui(ui, state, services, plan);
            if plan.tests {
                tests_chip(ui, state, services, plan.tests_short);
            }
            if !plan.overflow && tests {
                stop_all_button(ui, state);
            }
            if !plan.second_row && info.range {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| range_selector(ui, state));
            }
        });
        if plan.second_row && info.range {
            ui.horizontal(|ui| range_selector(ui, state));
        }
    });
}

/// The button that opens the drawer (narrow windows) or shows and hides the rail (wide ones).
fn menu_button(ui: &mut Ui, state: &mut AppState, window: f32) {
    let wide = window >= RAIL_FROM_WIDTH;
    let resp = icon_button(ui, Glyph::MenuBars, "Menu", false, 28.0);
    if resp.clicked() {
        if wide {
            let hidden = state.settings.rail_hidden;
            state.set_rail_hidden(!hidden);
        } else {
            state.drawer_open = !state.drawer_open;
        }
    }
}

/// Gives the entries of a menu the padding of other buttons. egui's menu style leaves them 2 points from the edge
/// and from the mark of a selected entry.
fn menu_spacing(ui: &mut Ui) {
    ui.spacing_mut().button_padding = MENU_PADDING;
}

const MENU_PADDING: Vec2 = Vec2::new(8.0, 4.0);

/// A line of text in a menu, in line with the text of the entries.
fn menu_text(ui: &mut Ui, text: impl Into<egui::WidgetText>) {
    Frame::new().inner_margin(Margin::symmetric(MENU_PADDING.x as i8, 0)).show(ui, |ui| ui.label(text));
}

fn recorder_pill_ui(ui: &mut Ui, state: &mut AppState, services: &mut Services, plan: TopBarPlan) {
    let t = state.theme.tokens;
    let status = services.recorder.status();
    let (full, kind) = recorder_pill(&status, services.now_ms());
    let text = pill_text(&full, kind, plan.pill);
    let color = pill_color(kind, &t);
    let bare = plan.pill == PillText::Glyph;
    if !bare {
        glyph(ui, kind.glyph(), color, 10.0);
    }
    // without text the button holds the glyph, painted over blank space
    let face = RichText::new(if bare { "   " } else { text.as_str() }).color(color);
    let width = if bare { 0.0 } else { pill_width(ui, &text) };
    let pill = egui::Button::new((face, egui::Atom::grow())).gap(0.0).min_size(Vec2::new(width, 0.0));
    let (resp, _) = MenuButton::from_button(pill).ui(ui, |ui| {
        menu_spacing(ui);
        if text != full {
            menu_text(ui, RichText::new(&full).color(color));
        }
        match &status {
            RecorderStatus::Recording { session, bytes, last_saved_ms, .. } => {
                menu_text(ui, format!("Session {}", sanitize_inline(&session.to_string(), 48)));
                match bytes {
                    Reading::Value(b) => menu_text(ui, format!("{} written", format_bytes(*b as f64))),
                    Reading::Unavailable(why) => {
                        menu_text(ui, format!("Size unknown: {}", sanitize_inline(&why.to_string(), 120)));
                    }
                }
                if let Some(ms) = last_saved_ms {
                    menu_text(ui, format!("Last saved {} UTC", format_utc_clock(*ms)));
                }
                ui.separator();
                if ui.button("Stop recording").clicked() {
                    state.request(AppAction::StopRecording);
                    ui.close();
                }
                if ui.button("Add note\u{2026}").clicked() {
                    state.note_draft = Some(String::new());
                    ui.close();
                }
            }
            RecorderStatus::NotRecording => {
                if ui.button("Start recording").clicked() {
                    state.request(AppAction::StartRecording);
                    ui.close();
                }
            }
            RecorderStatus::Unreachable { reason } => {
                menu_text(ui, RichText::new("The recorder cannot be reached.").color(t.warn));
                let reason = RichText::new(sanitize_inline(reason, 160)).color(t.text_dim).size(theme::SIZE_CAPTION);
                menu_text(ui, reason);
                menu_text(ui, "Live monitoring still works; nothing is being saved.");
                ui.separator();
                if ui.button("Try again").on_hover_text("Ask the recorder for its status now").clicked() {
                    state.request(AppAction::RetryRecorder);
                    ui.close();
                }
                if ui
                    .button("Start recording")
                    .on_hover_text("Ask the recorder to start; a refusal is reported")
                    .clicked()
                {
                    state.request(AppAction::StartRecording);
                    ui.close();
                }
            }
        }
        ui.separator();
        let continuity = RichText::new(crate::wording::RECORDING_CONTINUITY_SHORT);
        menu_text(ui, continuity.color(t.text_faint).size(theme::SIZE_CAPTION));
        if ui.button("Recorder settings").clicked() {
            state.navigate(ViewId::Settings);
            ui.close();
        }
    });
    let tip = match &status {
        RecorderStatus::Unreachable { reason } => format!(
            "Recorder unreachable: {}\nNothing is being saved. Ctrl+R tries again.",
            sanitize_inline(reason, 160)
        ),
        RecorderStatus::Recording { bytes: Reading::Unavailable(why), .. } => format!(
            "Recorder status (Ctrl+R starts or stops recording)\nSession size unknown: {}",
            sanitize_inline(&why.to_string(), 160)
        ),
        _ => "Recorder status (Ctrl+R starts or stops recording)".to_string(),
    };
    if bare {
        let r = resp.rect;
        let icon = egui::Rect::from_center_size(r.center(), Vec2::splat(10.0));
        crate::widgets::paint_glyph(ui.painter(), icon, kind.glyph(), color);
        let name = full.clone();
        resp.widget_info(move || egui::WidgetInfo::labeled(egui::Role::Button, true, name.clone()));
    }
    resp.on_hover_text(if text == full { tip } else { format!("{full}\n{tip}") });
    if plan.start && status == RecorderStatus::NotRecording && ui.button("Start recording").clicked() {
        state.request(AppAction::StartRecording);
    }
}

/// The tests chip's label for `running` tests, long and short.
fn tests_labels(running: usize) -> [String; 2] {
    match running {
        0 => ["starting tests\u{2026}".to_string(), "starting\u{2026}".to_string()],
        1 => ["1 test running".to_string(), "1 test".to_string()],
        n => [format!("{n} tests running"), format!("{n} tests")],
    }
}

fn tests_chip(ui: &mut Ui, state: &mut AppState, services: &mut Services, short: bool) {
    let t = state.theme.tokens;
    let running: Vec<_> = services.tests.running().to_vec();
    if running.is_empty() && !services.tests.starting() {
        return;
    }
    let [long, brief] = tests_labels(running.len());
    let label = if short { brief } else { long };
    ui.menu_button(RichText::new(label).color(t.accent_2), |ui| {
        menu_spacing(ui);
        Frame::new().inner_margin(Margin::symmetric(MENU_PADDING.x as i8, 2)).show(ui, |ui| {
            // "Stop" is a button like any other here, not an entry of the menu
            ui.visuals_mut().widgets = ui.ctx().global_style().visuals.widgets.clone();
            egui::Grid::new("running-tests").num_columns(3).spacing(Vec2::new(16.0, 6.0)).show(ui, |ui| {
                for r in &running {
                    ui.label(sanitize_inline(&r.name, 40));
                    let progress = match r.fraction {
                        Some(f) => RichText::new(format!("{:>3.0} %", f * 100.0)).monospace(),
                        None => RichText::new(sanitize_inline(&r.phase, 30)),
                    };
                    ui.label(progress.color(t.text_dim));
                    if r.stopping {
                        ui.label(RichText::new("stopping\u{2026}").color(t.warn));
                    } else if ui.button("Stop").clicked() {
                        state.request(AppAction::StopTest(r.run.clone()));
                        ui.close();
                    }
                    ui.end_row();
                }
            });
        });
        ui.separator();
        if ui.button("Stop all (Ctrl+.)").clicked() {
            state.request(AppAction::StopAllTests);
            ui.close();
        }
    });
}

fn stop_all_button(ui: &mut Ui, state: &mut AppState) {
    if ui.button("Stop all").on_hover_text("Stop every running test (Ctrl+.)").clicked() {
        state.request(AppAction::StopAllTests);
    }
}

fn range_text(state: &AppState) -> String {
    format!("range: {}", state.range.label())
}

fn range_selector(ui: &mut Ui, state: &mut AppState) {
    let cur = match state.range {
        RangeSel::Live { secs } => secs,
        RangeSel::Fixed(_) => 0,
    };
    let text = range_text(state);
    let name = text.clone();
    let r = egui::ComboBox::from_id_salt("global-range").selected_text(text).truncate().show_ui(ui, |ui| {
        for s in RANGE_PRESETS_SECS {
            if selectable_label(ui, cur == s, range_name(s)).clicked() {
                state.set_range_secs(s);
            }
        }
    });
    // The visible text is the accessible name (there is no separate caption label).
    r.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, name.clone()));
}

/// The longest note the dialog accepts, in characters.
pub const NOTE_MAX_CHARS: usize = 280;

/// A typed note as it is sent to the recorder: control and text-reordering characters removed, line breaks
/// turned into spaces, runs of spaces collapsed, at most [`NOTE_MAX_CHARS`] characters. `None` when nothing
/// is left, so an empty note is never posted.
#[must_use]
pub fn clean_note(text: &str) -> Option<String> {
    let flat: String = text.chars().map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c }).collect();
    let safe = sanitize_inline(&flat, usize::MAX);
    let collapsed = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    let limited: String = collapsed.chars().take(NOTE_MAX_CHARS).collect();
    let limited = limited.trim_end().to_string();
    (!limited.is_empty()).then_some(limited)
}

/// The "Add note" dialog of the recorder pill: a small text entry that posts the note to the timeline.
/// Nothing is sent until the user confirms; Esc and Cancel discard the text.
pub fn note_dialog(ctx: &egui::Context, state: &mut AppState) {
    let Some(mut draft) = state.note_draft.take() else { return };
    let t = state.theme.tokens;
    let mut decision: Option<bool> = None;
    let frame = confirm::dialog_frame(&t);
    let modal = egui::Modal::new(egui::Id::unique("hypsicare-note")).frame(frame).show(ctx, |ui| {
        ui.set_max_width(confirm::dialog_width(ui.ctx()));
        ui.label(RichText::new("Add a note to the timeline").text_style(theme::section_style()).strong());
        ui.add_space(theme::SPACE);
        ui.label(
            RichText::new("The note is saved in the recording, next to the samples, at the current time.")
                .color(t.text_dim),
        );
        let r = ui.add(
            egui::TextEdit::multiline(&mut draft)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .char_limit(NOTE_MAX_CHARS)
                .hint_text("What happened?"),
        );
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Note text"));
        if ui.memory(|m| m.focused().is_none()) {
            r.request_focus();
        }
        let ok = clean_note(&draft).is_some();
        ui.label(
            RichText::new(format!("{}/{NOTE_MAX_CHARS}", draft.chars().count()))
                .color(t.text_faint)
                .size(theme::SIZE_CAPTION),
        );
        ui.add_space(theme::SPACE);
        ui.horizontal(|ui| {
            if primary_button_enabled(ui, &t, ok, "Add note").clicked() {
                decision = Some(true);
            }
            if ui.button("Cancel").clicked() {
                decision = Some(false);
            }
        });
    });
    if decision.is_none() && modal.should_close() {
        decision = Some(false);
    }
    match decision {
        Some(true) => {
            if let Some(note) = clean_note(&draft) {
                state.request(AppAction::Annotate(note));
            }
        }
        Some(false) => {}
        None => state.note_draft = Some(draft),
    }
}

/// The rail's groups (without Settings), in a scroll area that keeps the selected item in view.
fn rail_groups(ui: &mut Ui, state: &AppState, focus_selected: bool) -> Option<ViewId> {
    let t = state.theme.tokens;
    let mut clicked = None;
    // a bar that stays in sight while the menu is cut off: a floating one only shows under the pointer, and a
    // menu that ends at a group heading gives no other sign that it goes on
    let mut bar = egui::style::ScrollStyle::thin();
    bar.floating_width = 5.0;
    bar.foreground_color = true;
    bar.dormant_handle_opacity = 0.6;
    bar.dormant_background_opacity = 0.5;
    ui.spacing_mut().scroll = bar;
    egui::ScrollArea::vertical().id_salt("rail-scroll").auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.add_space(4.0);
        for g in RailGroup::ALL.into_iter().filter(|g| *g != RailGroup::Settings) {
            ui.add_space(5.0);
            ui.label(RichText::new(g.heading().to_uppercase()).color(t.text_faint).size(theme::SIZE_CAPTION).strong());
            ui.add_space(1.0);
            for v in g.items() {
                let r = rail_item(ui, state, *v);
                if state.current == *v {
                    scroll_to_new_selection(ui, *v, &r);
                    if focus_selected {
                        r.request_focus();
                    }
                }
                if r.clicked() {
                    clicked = Some(*v);
                }
            }
        }
    });
    clicked
}

/// Scrolls the rail to the selected item once: when the selection changes or the rail reappears.
fn scroll_to_new_selection(ui: &Ui, v: ViewId, r: &egui::Response) {
    let id = egui::Id::unique("hypsicare-rail-selection");
    let pass = ui.ctx().cumulative_pass_nr();
    let last: Option<(ViewId, u64)> = ui.data(|d| d.get_temp(id));
    if last.is_none_or(|(view, at)| view != v || pass > at + 2) {
        r.scroll_to_me(None);
    }
    ui.data_mut(|d| d.insert_temp(id, (v, pass)));
}

/// The left rail: the groups of views with badges, Settings pinned below a separator. Returns the view the
/// user clicked.
pub fn rail(ui: &mut Ui, state: &AppState) -> Option<ViewId> {
    let mut clicked = None;
    // Settings sits in its own bottom panel so it stays reachable however short the window is.
    egui::Panel::bottom("rail-settings").frame(Frame::new().inner_margin(Margin::symmetric(0, 4))).show(ui, |ui| {
        for v in RailGroup::Settings.items() {
            if rail_item(ui, state, *v).clicked() {
                clicked = Some(*v);
            }
        }
    });
    rail_groups(ui, state, false).or(clicked)
}

/// The rail of narrow windows: an overlay over the left edge that closes on a choice, `Esc` or a click
/// outside. In compact width its foot holds the scale and theme controls. Returns the view the user clicked.
pub fn drawer(ctx: &egui::Context, state: &mut AppState, tests: bool) -> Option<ViewId> {
    let t = state.theme.tokens;
    let screen = ctx.content_rect();
    let width = (RAIL_WIDTH + 24.0).min(screen.width() - 56.0);
    let compact = WidthClass::of(screen.width()).is_compact();
    let id = egui::Id::unique("hypsicare-drawer");
    let pass = ctx.cumulative_pass_nr();
    let just_opened = ctx.data(|d| d.get_temp::<u64>(id)).is_none_or(|at| pass > at + 2);
    ctx.data_mut(|d| d.insert_temp(id, pass));
    let mut clicked = None;
    let mut close = false;
    let area = egui::Modal::default_area(id).anchor(egui::Align2::LEFT_TOP, Vec2::ZERO);
    let frame = Frame::new().fill(t.bg_panel).stroke(Stroke::new(1.0, t.line));
    let modal = egui::Modal::new(id).area(area).frame(frame).show(ctx, |ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, screen.height() - 2.0), egui::Sense::hover());
        let inner = rect.shrink2(Vec2::new(8.0, 4.0));
        // in a compact window the size control is here, so what limits it is said here and not only on hover
        let limit = state.ui_limited_from.filter(|_| compact).map(|from| {
            let text = limit_text(from, state.ui_percent);
            let font = egui::FontId::proportional(theme::SIZE_CAPTION);
            let height = ui.fonts_mut(|f| f.layout(text.clone(), font, t.warn, inner.width()).size().y);
            (text, height + ui.spacing().item_spacing.y)
        });
        let foot_h = if compact { 30.0 + 2.0 * (CONTROL + 6.0) } else { 34.0 } + limit.as_ref().map_or(0.0, |l| l.1);
        let head = egui::Rect::from_min_size(inner.min, Vec2::new(inner.width(), 28.0));
        let foot = egui::Rect::from_min_max(egui::pos2(inner.min.x, inner.max.y - foot_h), inner.max);
        let body = egui::Rect::from_min_max(egui::pos2(inner.min.x, head.max.y), egui::pos2(inner.max.x, foot.min.y));
        ui.scope_builder(egui::UiBuilder::new().max_rect(head), |ui| {
            ui.horizontal(|ui| {
                if icon_button(ui, Glyph::ChevronLeft, "Close menu", false, 26.0).clicked() {
                    close = true;
                }
                ui.label(RichText::new("Hypsicare").strong().size(theme::SIZE_SECTION));
                // the top bar's button is behind the drawer; one here keeps stopping at one click
                if tests {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| stop_all_button(ui, state));
                }
            });
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
            ui.shrink_clip_rect(body);
            clicked = rail_groups(ui, state, just_opened);
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(foot), |ui| {
            ui.painter().hline(foot.x_range(), foot.min.y, Stroke::new(1.0, t.line));
            ui.add_space(3.0);
            for v in RailGroup::Settings.items() {
                let r = rail_item(ui, state, *v);
                if just_opened && state.current == *v {
                    r.request_focus();
                }
                if r.clicked() {
                    clicked = Some(*v);
                }
            }
            if compact {
                if let Some((text, _)) = &limit {
                    let text = RichText::new(text).size(theme::SIZE_CAPTION).color(t.warn);
                    ui.add(egui::Label::new(text).wrap());
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Size").color(t.text_dim));
                    scale_control(ui, state);
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Theme").color(t.text_dim));
                    theme_switch(ui, state);
                });
            }
        });
    });
    if close || clicked.is_some() || modal.should_close() {
        state.drawer_open = false;
        ctx.request_repaint();
    }
    clicked
}

/// What is said when the window is too small for the size asked for.
#[must_use]
pub fn limit_text(asked: u16, drawn: u16) -> String {
    format!("This window is too small for {asked} %; it is drawn at {drawn} %. Your choice is kept.")
}

/// The font of the value in [`scale_control`].
fn scale_font() -> egui::FontId {
    egui::FontId::proportional(theme::SIZE_CAPTION + 0.5)
}

/// The width of the value's button in [`scale_control`]: the same for every percentage.
fn scale_value_width(ui: &Ui) -> f32 {
    let text = ui.fonts_mut(|f| f.layout_no_wrap("300 %".to_owned(), scale_font(), Color32::PLACEHOLDER).size().x);
    text + 2.0 * ui.spacing().button_padding.x
}

/// The width of [`scale_control`].
fn scale_width(ui: &Ui) -> f32 {
    scale_value_width(ui) + 2.0 * (CONTROL + CONTROL_GAP)
}

/// The `- 125 % +` control: the value opens a menu with the steps and Automatic.
pub fn scale_control(ui: &mut Ui, state: &mut AppState) {
    let size = Vec2::new(scale_width(ui), CONTROL);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = CONTROL_GAP;
        ui.spacing_mut().interact_size.y = CONTROL;
        ui.spacing_mut().button_padding.y = 4.0;
        if icon_button(ui, Glyph::Minus, "Smaller interface", false, CONTROL).clicked() {
            state.step_ui_scale(false);
        }
        let asked = state.ui_scale();
        let auto = asked == UiScale::Auto;
        let limit = state.ui_limited_from.map(|from| limit_text(from, state.ui_percent));
        let percent = state.ui_percent;
        let name = format!("UI scale: {percent} %{}", if auto { " (automatic)" } else { "" });
        let value = RichText::new(format!("{percent} %")).font(scale_font());
        let value = egui::Button::new((egui::Atom::grow(), value, egui::Atom::grow()))
            .gap(0.0)
            .min_size(Vec2::new(scale_value_width(ui), CONTROL));
        let (r, _) = MenuButton::from_button(value).ui(ui, |ui| {
            menu_spacing(ui);
            ui.set_min_width(112.0);
            if selectable_label(ui, auto, "Automatic").clicked() {
                state.request(AppAction::SetUiScale(UiScale::Auto));
                ui.close();
            }
            for s in SCALE_STEPS {
                if selectable_label(ui, asked == UiScale::Percent(s), format!("{s} %")).clicked() {
                    state.request(AppAction::SetUiScale(UiScale::Percent(s)));
                    ui.close();
                }
            }
        });
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &name));
        let tip = if auto {
            "Interface size: automatic. Ctrl+ and Ctrl- change it."
        } else {
            "Interface size. Ctrl+0 returns to automatic."
        };
        r.on_hover_text(limit.map_or_else(|| tip.to_string(), |l| format!("{l}\n{tip}")));
        if icon_button(ui, Glyph::Plus, "Larger interface", false, CONTROL).clicked() {
            state.step_ui_scale(true);
        }
    });
}

/// The System / Light / Dark / Black switch with painted glyphs.
pub fn theme_switch(ui: &mut Ui, state: &mut AppState) {
    let size = Vec2::new(THEME_SWITCH_WIDTH, CONTROL);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = CONTROL_GAP;
        for p in ThemePreference::ALL {
            let (g, name) = match p {
                ThemePreference::System => (Glyph::HalfDisc, "Theme: system"),
                ThemePreference::Light => (Glyph::Sun, "Theme: light"),
                ThemePreference::Dark => (Glyph::MoonFilled, "Theme: dark"),
                ThemePreference::Black => (Glyph::NewMoon, "Theme: black"),
            };
            if icon_button(ui, g, name, state.theme_preference() == p, CONTROL).clicked() {
                state.request(AppAction::SetTheme(p));
            }
        }
    });
}

const RAIL_RADIUS: CornerRadius = CornerRadius::same(4);

fn rail_item(ui: &mut Ui, state: &AppState, v: ViewId) -> egui::Response {
    let t = state.theme.tokens;
    let selected = state.current == v;
    let width = ui.available_width();
    let btn = egui::Button::new(RichText::new(v.title()).color(if selected { t.text } else { t.text_dim }))
        .selected(selected)
        .fill(if selected { t.bg_hover } else { Color32::TRANSPARENT })
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(width, 24.0))
        .corner_radius(RAIL_RADIUS);
    let group = v.group();
    let tip = match RailGroup::ALL.iter().position(|g| *g == group) {
        // the first item of a group is where Ctrl+<n> goes
        Some(n) if group.items().first() == Some(&v) => format!("{}\nCtrl+{}", v.summary(), n + 1),
        _ => v.summary().to_string(),
    };
    let ground = ui.painter().add(egui::Shape::Noop);
    let resp = ui.add(btn).on_hover_text(tip);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, v.title()));
    let rect = resp.rect;
    let p = ui.painter();
    if resp.hovered() && !selected {
        p.set(ground, egui::Shape::rect_filled(rect, RAIL_RADIUS, Theme::alpha(t.bg_hover, 140)));
    }
    if resp.has_focus() {
        p.rect_stroke(rect, RAIL_RADIUS, Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
    }
    if selected {
        p.rect_filled(
            egui::Rect::from_min_size(rect.left_top() + Vec2::new(0.0, 4.0), Vec2::new(3.0, rect.height() - 8.0)),
            CornerRadius::same(2),
            t.accent,
        );
    }
    if let Some(b) = state.badges.get(&v) {
        let c = rect.right_center() - Vec2::new(14.0, 0.0);
        match b {
            Badge::Errors => {
                p.circle_filled(c, 4.5, t.crit);
            }
            Badge::Suspected => {
                p.circle_filled(c, 4.5, t.warn);
            }
            Badge::Count(n) => {
                let text = if *n > 99 { "99+".to_string() } else { n.to_string() };
                p.text(c, egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(theme::SIZE_CAPTION), t.crit);
            }
        }
    }
    resp
}

/// Lays `add` out left to right in `width` points at the right edge of a right-to-left row. `Tab` walks controls in
/// the order they are added, so adding them from the right would walk them backwards.
fn in_reading_order(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    let size = Vec2::new(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), add);
}

/// The width of a row of buttons with these labels.
fn buttons_width(ui: &Ui, labels: &[&str]) -> f32 {
    let words: f32 = labels.iter().map(|l| text_width(ui, l, &egui::TextStyle::Button)).sum();
    let gaps = labels.len().saturating_sub(1) as f32 * ui.spacing().item_spacing.x;
    words + gaps + labels.len() as f32 * 2.0 * ui.spacing().button_padding.x
}

/// Banner widths under this put the buttons on their own row.
const BANNER_STACK_BELOW: f32 = 640.0;

/// A tinted banner: warning glyph, wrapped text and buttons (given left to right). The buttons are laid out
/// first and the text wraps in what is left, or above them when the banner is narrow. Returns the button
/// clicked.
fn banner(ui: &mut Ui, color: Color32, text: &str, buttons: &[&str]) -> Option<usize> {
    let mut clicked = None;
    Frame::new()
        .fill(Theme::alpha(color, 28))
        .stroke(Stroke::new(1.0, Theme::alpha(color, 120)))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = GAP;
            ui.set_width(ui.available_width());
            let mut row = |ui: &mut Ui, i: usize| {
                if ui.button(buttons[i]).clicked() {
                    clicked = Some(i);
                }
            };
            let words = |ui: &mut Ui| {
                glyph(ui, Glyph::Warning, color, 14.0);
                ui.add(egui::Label::new(text).wrap());
            };
            if buttons.is_empty() || ui.available_width() < BANNER_STACK_BELOW {
                ui.horizontal(words);
                if !buttons.is_empty() {
                    ui.horizontal_wrapped(|ui| (0..buttons.len()).for_each(|i| row(ui, i)));
                }
            } else {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        in_reading_order(ui, buttons_width(ui, buttons), |ui| {
                            (0..buttons.len()).for_each(|i| row(ui, i));
                        });
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), words);
                    });
                });
            }
        });
    clicked
}

/// Window heights under this get the one-line previous-run notice.
const SHORT_WINDOW: f32 = 500.0;

/// [`banner`] for a compact window: `short` on one line with its buttons, the whole `text` in the tooltip.
fn banner_line(ui: &mut Ui, color: Color32, short: &str, text: &str, buttons: &[&str]) -> Option<usize> {
    let mut clicked = None;
    Frame::new()
        .fill(Theme::alpha(color, 28))
        .stroke(Stroke::new(1.0, Theme::alpha(color, 120)))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    in_reading_order(ui, buttons_width(ui, buttons), |ui| {
                        for (i, label) in buttons.iter().enumerate() {
                            if ui.button(*label).clicked() {
                                clicked = Some(i);
                            }
                        }
                    });
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        glyph(ui, Glyph::Warning, color, 14.0);
                        ui.add(egui::Label::new(short).truncate()).on_hover_text(text);
                    });
                });
            });
        });
    clicked
}

/// The previous-run banner slot.
pub fn previous_run_banner(ui: &mut Ui, state: &mut AppState) {
    // on the Previous run page the notice would only point at the page itself
    if !state.previous_run.visible() || state.current == ViewId::PreviousRun {
        return;
    }
    let t = state.theme.tokens;
    let Some(n) = state.previous_run.notice.clone() else { return };
    let when = n.last_sample_ms.map_or_else(
        || "no samples were saved".to_string(),
        |ms| format!("last sample at {} UTC", format_utc_clock(ms)),
    );
    let text = format!(
        "The previous recording ({}) did not end cleanly: {when}.",
        sanitize_inline(&n.session.to_string(), 40)
    );
    let window = ui.ctx().content_rect();
    let narrow = window.width() < 400.0;
    let buttons = [if narrow { "Review" } else { "Review previous run" }, "Dismiss"];
    // where the long text would take two or three lines: below the wide width, or in a low window (a large
    // interface size)
    let clicked = if WidthClass::of(window.width()) != WidthClass::Wide || window.height() < SHORT_WINDOW {
        banner_line(
            ui,
            t.warn,
            if narrow { "Unclean stop" } else { "Previous run did not end cleanly" },
            &text,
            &buttons,
        )
    } else {
        banner(ui, t.warn, &text, &buttons)
    };
    match clicked {
        Some(0) => state.navigate(ViewId::PreviousRun),
        Some(_) => state.previous_run.dismissed = true,
        None => {}
    }
}

/// The text of the sampler-stalled banner for a newest sample `age_ms` old.
#[must_use]
pub fn stalled_text(age_ms: i64) -> String {
    format!(
        "No new samples for {} s. The sampler may have stalled; readings show \"waiting\" until data arrives again.",
        age_ms.max(0) / 1000
    )
}

/// The banner shown while the sampler claims to run but no sample arrives (see
/// [`crate::services::Services::sampler_stalled_ms`]).
pub fn stalled_banner(ui: &mut Ui, state: &AppState, stalled_ms: Option<i64>) {
    let Some(age) = stalled_ms else { return };
    banner(ui, state.theme.tokens.crit, &stalled_text(age), &[]);
}

/// The bottom status bar: the status line, and (unless the window is compact, where the drawer has them) the
/// scale and theme controls at the right.
pub fn status_bar(ui: &mut Ui, state: &mut AppState, facts: &StatusFacts) {
    let t = state.theme.tokens;
    let compact = WidthClass::of(ui.ctx().content_rect().width()).is_compact();
    let margin = if compact { 8 } else { 12 };
    Frame::new().fill(t.bg_panel).inner_margin(Margin::symmetric(margin, 3)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.set_min_height(CONTROL);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !compact {
                    let gap = 2.0 * GAP;
                    in_reading_order(ui, scale_width(ui) + gap + THEME_SWITCH_WIDTH, |ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        scale_control(ui, state);
                        theme_switch(ui, state);
                    });
                }
                if facts.synthetic {
                    chip(ui, "demo data", t.info, true);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let room = ui.available_width() - 4.0;
                    let line = fit_status(facts, room, |s| text_width(ui, s, &egui::TextStyle::Small));
                    ui.add(egui::Label::new(RichText::new(line).color(t.text_dim).size(theme::SIZE_CAPTION)).extend())
                        .on_hover_text(format!("{}\n{UI_RATE_NOTE}", status_text(facts)));
                });
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::SessionId;

    #[test]
    fn pill_wording_for_each_status() {
        let (t, k) = recorder_pill(&RecorderStatus::NotRecording, 0);
        assert_eq!((t.as_str(), k), ("Not recording", PillKind::Idle));
        let (t, k) = recorder_pill(&RecorderStatus::Unreachable { reason: "x".into() }, 0);
        assert_eq!((t.as_str(), k), ("Recorder unreachable", PillKind::Unreachable));
        assert_eq!(k.glyph(), Glyph::HalfDot);
        assert_eq!(PillKind::Idle.glyph(), Glyph::Ring);
        assert_eq!(PillKind::Recording.glyph(), Glyph::Dot);
        let rec = RecorderStatus::Recording {
            session: SessionId::new(1_700_000_000_000, 1),
            started_ms: 1_000,
            bytes: Reading::Value(12_400_000),
            last_saved_ms: Some(1_000 + 3_722_000),
        };
        let (t, k) = recorder_pill(&rec, 1_000 + 3_725_000);
        assert_eq!(k, PillKind::Recording);
        assert_eq!(t, "Recording 01:02:05 \u{b7} 11.8 MiB \u{b7} saved 3 s ago");
        // A clock that went backwards never shows a negative duration.
        assert!(recorder_pill(&rec, 0).0.starts_with("Recording 00:00:00"));
        let unsaved = RecorderStatus::Recording {
            session: SessionId::new(1_700_000_000_000, 1),
            started_ms: 0,
            bytes: Reading::Value(0),
            last_saved_ms: None,
        };
        assert!(recorder_pill(&unsaved, 5000).0.ends_with("0 B \u{b7} not saved yet"));
        // an unavailable size is never shown as "0 B"
        let unknown = RecorderStatus::Recording {
            session: SessionId::new(1_700_000_000_000, 1),
            started_ms: 0,
            bytes: Reading::not_sampled(),
            last_saved_ms: Some(1),
        };
        let (text, _) = recorder_pill(&unknown, 12_000);
        assert!(text.contains("size unknown") && !text.contains(" B "), "{text}");
    }

    #[test]
    fn a_typed_note_is_cleaned_and_an_empty_one_is_refused() {
        assert_eq!(clean_note("  fan\n\nramped \t up  ").as_deref(), Some("fan ramped up"));
        assert_eq!(clean_note("a\u{1b}[31mb\u{202e}c").as_deref(), Some("a[31mbc"), "controls and bidi marks go");
        assert_eq!(clean_note(" \n\t "), None);
        assert_eq!(clean_note("\u{1b}\u{7}"), None);
        let long = "x".repeat(NOTE_MAX_CHARS * 3);
        assert_eq!(clean_note(&long).map(|n| n.chars().count()), Some(NOTE_MAX_CHARS));
    }

    #[test]
    fn the_top_bar_degrades_in_order_and_keeps_stop_all() {
        let w = TopBarWidths {
            menu: 28.0,
            logo: 24.0,
            wordmark: 80.0,
            pill: [300.0, 140.0, 80.0, 28.0],
            start: 0.0,
            tests: [110.0, 60.0],
            stop_all: 60.0,
            range: 140.0,
        };
        let p = top_bar_plan(1200.0, false, &w);
        assert!(p.wordmark && p.pill == PillText::Full && !p.second_row);
        let p = top_bar_plan(752.0, false, &w);
        assert!(!p.wordmark && p.pill == PillText::Full && !p.second_row, "{p:?}");
        let p = top_bar_plan(632.0, false, &w);
        assert!(p.pill == PillText::Short && !p.second_row, "{p:?}");
        // the range moves down, and the first row is fitted again from the full bar
        let p = top_bar_plan(480.0, false, &w);
        assert!(p.pill == PillText::Short && !p.wordmark && p.second_row, "{p:?}");
        let p = top_bar_plan(464.0, true, &w);
        assert!(!p.second_row && p.tests && p.tests_short, "the range shares the first row where it fits: {p:?}");
        let p = top_bar_plan(320.0, true, &w);
        assert!(p.second_row && p.tests_short && p.pill != PillText::Full && !p.overflow, "{p:?}");
        let p = top_bar_plan(100.0, true, &w);
        assert!(!p.logo && !p.start && !p.tests && p.pill == PillText::Glyph && p.overflow, "{p:?}");
        // within one row layout a wider bar never shows a shorter pill
        let rank = |p: PillText| {
            [PillText::Glyph, PillText::Clock, PillText::Short, PillText::Full].iter().position(|x| *x == p)
        };
        for compact in [false, true] {
            let mut last: Option<TopBarPlan> = None;
            for width in (100..1500).step_by(2) {
                let p = top_bar_plan(width as f32, compact, &w);
                if let Some(q) = last
                    && q.second_row == p.second_row
                {
                    assert!(rank(p.pill) >= rank(q.pill), "{width}: {q:?} then {p:?}");
                }
                last = Some(p);
            }
        }
    }

    #[test]
    fn pill_text_shortens_in_two_steps() {
        let full = "Recording 01:02:05 \u{b7} 11.8 MiB \u{b7} saved 3 s ago";
        assert_eq!(pill_text(full, PillKind::Recording, PillText::Full), full);
        assert_eq!(pill_text(full, PillKind::Recording, PillText::Short), "Recording 01:02:05");
        assert_eq!(pill_text(full, PillKind::Recording, PillText::Clock), "01:02:05");
        assert_eq!(pill_text("Not recording", PillKind::Idle, PillText::Clock), "Not recording");
        assert_eq!(pill_text(full, PillKind::Recording, PillText::Glyph), "");
    }

    #[test]
    fn the_pill_makes_room_for_the_next_save() {
        let widest = pill_reserve("Recording 01:23:45 \u{b7} 11.8 MiB \u{b7} saved 3 s ago");
        assert_eq!(widest[0], "Recording 00:00:00 \u{b7} 00.0 MiB \u{b7} saved 00 s ago");
        assert_eq!(pill_reserve("Recording 01:23:59 \u{b7} 11.8 MiB \u{b7} saved just now"), widest);
        assert_eq!(pill_reserve("Not recording")[0], "Not recording");
    }

    #[test]
    fn the_status_line_drops_its_least_important_parts_first() {
        let f = StatusFacts {
            interval_ms: 1000,
            fps: Some(30.0),
            dropped: 2,
            overhead: None,
            is_root: false,
            synthetic: true,
        };
        let len = |s: &str| s.chars().count() as f32;
        assert_eq!(fit_status(&f, 200.0, len), status_text(&f).replace(" \u{b7} demo data", ""));
        let short = fit_status(&f, 50.0, len);
        assert!(!short.contains("fps") && !short.contains("overhead") && short.contains("dropped 2"), "{short}");
        assert_eq!(fit_status(&f, 12.0, len), "dropped 2");
        assert_eq!(fit_status(&f, 0.0, len), "");
    }

    #[test]
    fn status_line_has_every_field_and_says_when_unknown() {
        let f = StatusFacts {
            interval_ms: 1000,
            fps: Some(30.0),
            dropped: 0,
            overhead: None,
            is_root: false,
            synthetic: false,
        };
        assert_eq!(
            status_text(&f),
            "sampling 1 s \u{b7} UI 30 fps \u{b7} dropped 0 \u{b7} recorder overhead unavailable \u{b7} no root"
        );
        let f = StatusFacts {
            interval_ms: 250,
            fps: None,
            dropped: 3,
            overhead: Some(RecorderOverhead { cpu_percent: 0.4, bytes_per_sec: 2048.0 }),
            is_root: true,
            synthetic: true,
        };
        let s = status_text(&f);
        assert!(
            s.starts_with("sampling 250 ms \u{b7} UI idle \u{b7} dropped 3 \u{b7} recorder overhead 0.4 % CPU"),
            "{s}"
        );
        assert!(s.contains("running as root") && s.ends_with("demo data"), "{s}");
    }
}
