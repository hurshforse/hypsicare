//! The window frame around the views: top bar, left rail, previous-run banner and bottom status bar
//! (UI_DESIGN section 3).
//!
//! Everything here is drawn from [`AppState`] and [`Services`]; nothing blocks. The text of the recorder
//! pill and the status bar is produced by plain functions ([`recorder_pill`], [`status_text`]) so tests can
//! check the wording without drawing.

use crate::nav::{Badge, RailGroup, ViewId};
use crate::services::Services;
use crate::services::recorder::{RecorderOverhead, RecorderStatus};
use crate::state::{AppAction, AppState, RANGE_PRESETS_SECS, RangeSel, range_name};
use crate::theme::{self, Theme, ThemeKind};
use crate::units::{format_age_ms, format_bytes, format_clock, format_utc_clock};
use crate::widgets::{Glyph, chip, glyph, sanitize_inline};
use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui, Vec2};
use hypsicare_core::Reading;

/// Width of the left rail in points.
pub const RAIL_WIDTH: f32 = 196.0;

/// Id of the global search box (Ctrl+F focuses it).
pub const SEARCH_ID: &str = "hypsicare-global-search";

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

/// Decimal megabytes the way the design shows them (`12.4 MB`).
fn format_mb(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB", b / 1e3)
    } else {
        format!("{bytes} B")
    }
}

/// The wording and kind of the recorder pill for `status` at `now_ms`, as UI_DESIGN section 3 words it:
/// `Not recording`, `Recording 01:23:45 \u{b7} 12.4 MB \u{b7} saved 3 s ago`, `Recorder unreachable`.
#[must_use]
pub fn recorder_pill(status: &RecorderStatus, now_ms: i64) -> (String, PillKind) {
    match status {
        RecorderStatus::Recording { started_ms, bytes, last_saved_ms, .. } => {
            let secs = u64::try_from((now_ms - started_ms).max(0) / 1000).unwrap_or(0);
            let saved = last_saved_ms
                .map_or_else(|| "not saved yet".to_string(), |ms| format!("saved {}", format_age_ms(now_ms - ms)));
            let size = bytes.value().map_or_else(|| "size unknown".to_string(), |b| format_mb(*b));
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
    /// Measured UI frame rate, once known.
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

/// The status bar line: `sampling 1 s · UI 30 fps · dropped 0 · recorder overhead 0.4 % CPU, 3 kB/s · no root`.
#[must_use]
pub fn status_text(f: &StatusFacts) -> String {
    let interval = if f.interval_ms.is_multiple_of(1000) {
        format!("{} s", f.interval_ms / 1000)
    } else {
        format!("{} ms", f.interval_ms)
    };
    let fps = f.fps.map_or_else(|| "UI measuring".to_string(), |v| format!("UI {v:.0} fps"));
    let overhead = f.overhead.map_or_else(
        || "recorder overhead unavailable".to_string(),
        |o| format!("recorder overhead {:.1} % CPU, {}/s", o.cpu_percent, format_bytes(o.bytes_per_sec)),
    );
    let root = if f.is_root { "running as root" } else { "no root" };
    let mut s =
        format!("sampling {interval} \u{b7} {fps} \u{b7} dropped {} \u{b7} {overhead} \u{b7} {root}", f.dropped);
    if f.synthetic {
        s.push_str(" \u{b7} demo data");
    }
    s
}

/// What the top bar needs besides the shared state.
pub struct TopBarInfo<'a> {
    /// The logo, if it decoded.
    pub logo: Option<&'a egui::TextureHandle>,
    /// Show the search box (the view on screen has a text filter it can drive).
    pub search: bool,
    /// `Ctrl+F` focuses the box (otherwise the view's own search field takes it).
    pub search_takes_focus: bool,
}

fn pill_color(kind: PillKind, t: &theme::Tokens) -> Color32 {
    match kind {
        PillKind::Recording => t.accent,
        PillKind::Idle => t.text_dim,
        PillKind::Unreachable => t.warn,
    }
}

/// The top bar: logo and name, recorder pill, running tests, search, range.
pub fn top_bar(ui: &mut Ui, state: &mut AppState, services: &mut Services, info: &TopBarInfo<'_>) {
    let t = state.theme.tokens;
    Frame::new().fill(t.bg_panel).inner_margin(Margin::symmetric(12, 6)).show(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some(logo) = info.logo {
                ui.add(egui::Image::new((logo.id(), Vec2::splat(24.0))));
            }
            ui.label(RichText::new("Hypsicare").strong().size(theme::SIZE_SECTION));
            ui.add_space(12.0);
            recorder_pill_ui(ui, state, services);
            tests_chip(ui, state, services);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                range_selector(ui, state);
                if info.search {
                    search_box(ui, state, info.search_takes_focus);
                }
            });
        });
    });
}

fn recorder_pill_ui(ui: &mut Ui, state: &mut AppState, services: &mut Services) {
    let t = state.theme.tokens;
    let status = services.recorder.status();
    let (text, kind) = recorder_pill(&status, services.now_ms());
    let color = pill_color(kind, &t);
    glyph(ui, kind.glyph(), color, 10.0);
    let resp = ui.menu_button(RichText::new(text).color(color), |ui| {
        match &status {
            RecorderStatus::Recording { session, bytes, last_saved_ms, .. } => {
                ui.label(format!("Session {}", sanitize_inline(&session.to_string(), 48)));
                match bytes {
                    Reading::Value(b) => ui.label(format!("{} written", format_bytes(*b as f64))),
                    Reading::Unavailable(why) => {
                        ui.label(format!("Size unknown: {}", sanitize_inline(&why.to_string(), 120)))
                    }
                };
                if let Some(ms) = last_saved_ms {
                    ui.label(format!("Last saved {} UTC", format_utc_clock(*ms)));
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
                ui.label(RichText::new("The recorder cannot be reached.").color(t.warn));
                ui.label(RichText::new(sanitize_inline(reason, 160)).color(t.text_dim).size(theme::SIZE_CAPTION));
                ui.label("Live monitoring still works; nothing is being saved.");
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
        ui.label(
            RichText::new(crate::wording::RECORDING_CONTINUITY_SHORT).color(t.text_faint).size(theme::SIZE_CAPTION),
        );
        if ui.button("Recorder settings").clicked() {
            state.navigate(ViewId::Settings);
            ui.close();
        }
    });
    resp.response.on_hover_text(match &status {
        RecorderStatus::Unreachable { reason } => format!(
            "Recorder unreachable: {}\nNothing is being saved. Ctrl+R tries again.",
            sanitize_inline(reason, 160)
        ),
        RecorderStatus::Recording { bytes: Reading::Unavailable(why), .. } => format!(
            "Recorder status (Ctrl+R starts or stops recording)\nSession size unknown: {}",
            sanitize_inline(&why.to_string(), 160)
        ),
        _ => "Recorder status (Ctrl+R starts or stops recording)".to_string(),
    });
    if status == RecorderStatus::NotRecording && ui.small_button("Start recording").clicked() {
        state.request(AppAction::StartRecording);
    }
}

fn tests_chip(ui: &mut Ui, state: &mut AppState, services: &mut Services) {
    let t = state.theme.tokens;
    let running: Vec<_> = services.tests.running().to_vec();
    if running.is_empty() && !services.tests.starting() {
        return;
    }
    let label = match running.len() {
        0 => "starting tests\u{2026}".to_string(),
        1 => "1 test running".to_string(),
        n => format!("{n} tests running"),
    };
    ui.menu_button(RichText::new(label).color(t.accent_2), |ui| {
        for r in &running {
            ui.horizontal(|ui| {
                ui.label(sanitize_inline(&r.name, 40));
                let pct = r.fraction.map_or_else(|| r.phase.clone(), |f| format!("{:.0} %", f * 100.0));
                ui.label(RichText::new(sanitize_inline(&pct, 30)).color(t.text_dim));
                if r.stopping {
                    ui.label(RichText::new("stopping\u{2026}").color(t.warn));
                } else if ui.small_button("Stop").clicked() {
                    state.request(AppAction::StopTest(r.run.clone()));
                    ui.close();
                }
            });
        }
        ui.separator();
        if ui.button("Stop all (Ctrl+.)").clicked() {
            state.request(AppAction::StopAllTests);
            ui.close();
        }
    });
    if ui.small_button("Stop all").clicked() {
        state.request(AppAction::StopAllTests);
    }
}

fn search_box(ui: &mut Ui, state: &mut AppState, takes_focus: bool) {
    let r = ui.add(
        egui::TextEdit::singleline(&mut state.search)
            .id_salt(SEARCH_ID)
            .hint_text("Search (Ctrl+F)")
            .desired_width(200.0),
    );
    // the hint is not an accessible name; say what the box is for
    ui.ctx().accesskit_node_builder(r.id, |node| node.set_label("Search (Ctrl+F)"));
    if takes_focus && state.focus_search {
        r.request_focus();
        state.focus_search = false;
    }
    if state.search.chars().count() > 200 {
        state.search = state.search.chars().take(200).collect();
    }
}

fn range_selector(ui: &mut Ui, state: &mut AppState) {
    let cur = match state.range {
        RangeSel::Live { secs } => secs,
        RangeSel::Fixed(_) => 0,
    };
    let text = format!("range: {}", state.range.label());
    let name = text.clone();
    let r = egui::ComboBox::from_id_salt("global-range").selected_text(text).show_ui(ui, |ui| {
        for s in RANGE_PRESETS_SECS {
            if ui.selectable_label(cur == s, range_name(s)).clicked() {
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
    let modal = egui::Modal::new(egui::Id::unique("hypsicare-note")).show(ctx, |ui| {
        ui.set_max_width(460.0);
        ui.label(RichText::new("Add a note to the timeline").text_style(theme::section_style()));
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
            if ui.add_enabled(ok, egui::Button::new(RichText::new("Add note").color(t.accent))).clicked() {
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

/// The left rail: the groups of views with badges, Settings pinned below a separator. Returns the view the
/// user clicked.
pub fn rail(ui: &mut Ui, state: &AppState) -> Option<ViewId> {
    let t = state.theme.tokens;
    let mut clicked = None;
    // Settings sits in its own bottom panel so it stays reachable however short the window is.
    egui::Panel::bottom("rail-settings").frame(Frame::new().inner_margin(Margin::symmetric(0, 4))).show(ui, |ui| {
        for v in RailGroup::Settings.items() {
            if rail_item(ui, state, *v).clicked() {
                clicked = Some(*v);
            }
        }
    });
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.add_space(4.0);
        for g in RailGroup::ALL.into_iter().filter(|g| *g != RailGroup::Settings) {
            ui.add_space(5.0);
            ui.label(RichText::new(g.heading().to_uppercase()).color(t.text_faint).size(theme::SIZE_CAPTION).strong());
            ui.add_space(1.0);
            for v in g.items() {
                if rail_item(ui, state, *v).clicked() {
                    clicked = Some(*v);
                }
            }
        }
    });
    clicked
}

fn rail_item(ui: &mut Ui, state: &AppState, v: ViewId) -> egui::Response {
    let t = state.theme.tokens;
    let selected = state.current == v;
    let width = ui.available_width();
    let btn = egui::Button::new(RichText::new(v.title()).color(if selected { t.text } else { t.text_dim }))
        .selected(selected)
        .fill(if selected { t.bg_hover } else { Color32::TRANSPARENT })
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(width, 24.0))
        .corner_radius(CornerRadius::same(4));
    let group = v.group();
    let tip = match RailGroup::ALL.iter().position(|g| *g == group) {
        // the first item of a group is where Ctrl+<n> goes
        Some(n) if group.items().first() == Some(&v) => format!("{}\nCtrl+{}", v.summary(), n + 1),
        _ => v.summary().to_string(),
    };
    let resp = ui.add(btn).on_hover_text(tip);
    let rect = resp.rect;
    let p = ui.painter();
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

/// The previous-run banner slot. Returns what the user chose.
pub fn previous_run_banner(ui: &mut Ui, state: &mut AppState) {
    if !state.previous_run.visible() {
        return;
    }
    let t = state.theme.tokens;
    let Some(n) = state.previous_run.notice.clone() else { return };
    let mut open = false;
    let mut dismiss = false;
    Frame::new()
        .fill(Theme::alpha(t.warn, 28))
        .stroke(Stroke::new(1.0, Theme::alpha(t.warn, 120)))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                glyph(ui, Glyph::Warning, t.warn, 14.0);
                let when = n.last_sample_ms.map_or_else(
                    || "no samples were saved".to_string(),
                    |ms| format!("last sample at {} UTC", format_utc_clock(ms)),
                );
                ui.label(format!(
                    "The previous recording ({}) did not end cleanly: {when}.",
                    sanitize_inline(&n.session.to_string(), 40)
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Dismiss").clicked() {
                        dismiss = true;
                    }
                    if ui.button("Review previous run").clicked() {
                        open = true;
                    }
                });
            });
        });
    if open {
        state.navigate(ViewId::PreviousRun);
    }
    if dismiss {
        state.previous_run.dismissed = true;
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
    let t = state.theme.tokens;
    Frame::new()
        .fill(Theme::alpha(t.crit, 24))
        .stroke(Stroke::new(1.0, Theme::alpha(t.crit, 120)))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                glyph(ui, Glyph::Warning, t.crit, 14.0);
                ui.label(stalled_text(age));
            });
        });
}

/// The bottom status bar. Returns the theme the user toggled to, if any.
pub fn status_bar(ui: &mut Ui, state: &AppState, facts: &StatusFacts) -> Option<ThemeKind> {
    let t = state.theme.tokens;
    let mut toggled = None;
    Frame::new().fill(t.bg_panel).inner_margin(Margin::symmetric(12, 3)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(status_text(facts)).color(t.text_dim).size(theme::SIZE_CAPTION));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (label, next) = match state.theme.kind {
                    ThemeKind::Dark => ("Light theme", ThemeKind::Light),
                    ThemeKind::Light => ("Dark theme", ThemeKind::Dark),
                };
                if ui.small_button(label).clicked() {
                    toggled = Some(next);
                }
                if facts.synthetic {
                    chip(ui, "demo data", t.info, true);
                }
            });
        });
    });
    toggled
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
        assert_eq!(t, "Recording 01:02:05 \u{b7} 12.4 MB \u{b7} saved 3 s ago");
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
            s.starts_with("sampling 250 ms \u{b7} UI measuring \u{b7} dropped 3 \u{b7} recorder overhead 0.4 % CPU"),
            "{s}"
        );
        assert!(s.contains("running as root") && s.ends_with("demo data"), "{s}");
    }
}
