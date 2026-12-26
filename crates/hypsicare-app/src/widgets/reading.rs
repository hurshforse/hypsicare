//! The data-state vocabulary (`docs/UI_DESIGN.md` section 3), identical wording everywhere.
//!
//! A number on screen is a measured number. Everything else is drawn as a *state*: a glyph (painted, not
//! a font symbol), a short word, a colour and a tooltip that says why. This module is the one place that
//! knows the wording; views call [`reading_label`] / [`reading_value`] and never write "n/a" or "0".
//!
//! | state | words | colour |
//! |---|---|---|
//! | value | the value | `text` |
//! | [`Unavailable::NotPresent`] | `not present` | `text.faint` |
//! | [`Unavailable::Unsupported`] | `unsupported` | `text.faint` |
//! | [`Unavailable::PermissionDenied`] | `needs permission` | `warn` |
//! | [`Unavailable::ServiceAbsent`] | `<tool> not available` | `info` |
//! | [`Unavailable::NotSampled`] | `waiting` | `text.faint` |
//! | gap in a recording ([`DataState::Gap`]) | `gap` | `text.faint` |
//! | [`Unavailable::Asleep`] | `asleep` | `text.faint` |
//! | [`Unavailable::Error`] | `read failed` | `crit` |
//! | unknown reason from a newer version | `unavailable` | `text.faint` |
//!
//! `asleep` and `unavailable` have no row in the design document; they follow its pattern.

use super::glyph::{Glyph, glyph};
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_utc_datetime, format_value};
use egui::{Color32, Response, RichText, Ui};
use hypsicare_core::{Missing, Reading, Unavailable, Unit};

/// A data state that is not a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataState {
    /// The machine has no such thing.
    NotPresent,
    /// It exists but the driver/kernel exposes nothing.
    Unsupported,
    /// Root-only.
    PermissionDenied,
    /// A tool or service is missing.
    ServiceAbsent,
    /// No sample yet.
    Waiting,
    /// No data was recorded for a stretch of time.
    Gap,
    /// Deliberately not read to avoid waking the device.
    Asleep,
    /// The read failed.
    ReadFailed,
    /// Reason written by a newer version.
    Unknown,
}

impl DataState {
    /// Maps a core reason to the display state.
    #[must_use]
    pub fn from_unavailable(u: Unavailable) -> Self {
        match u {
            Unavailable::NotPresent => Self::NotPresent,
            Unavailable::Unsupported => Self::Unsupported,
            Unavailable::PermissionDenied => Self::PermissionDenied,
            Unavailable::ServiceAbsent => Self::ServiceAbsent,
            Unavailable::NotSampled => Self::Waiting,
            Unavailable::Asleep => Self::Asleep,
            Unavailable::Error => Self::ReadFailed,
            Unavailable::Unknown => Self::Unknown,
        }
    }

    /// The glyph of the state.
    #[must_use]
    pub fn glyph(self) -> Glyph {
        match self {
            Self::NotPresent => Glyph::Dash,
            Self::Unsupported => Glyph::Slashed,
            Self::PermissionDenied => Glyph::Lock,
            Self::ServiceAbsent => Glyph::Power,
            Self::Waiting => Glyph::Dots,
            Self::Gap => Glyph::DoubleDots,
            Self::Asleep => Glyph::Moon,
            Self::ReadFailed => Glyph::Bang,
            Self::Unknown => Glyph::Unknown,
        }
    }

    /// The colour of the state in a theme.
    #[must_use]
    pub fn color(self, t: &Tokens) -> Color32 {
        match self {
            Self::PermissionDenied => t.warn,
            Self::ServiceAbsent => t.info,
            Self::ReadFailed => t.crit,
            _ => t.text_faint,
        }
    }
}

/// Context that turns a generic reason into the specific tooltip of the design (`This machine has no ⟨thing⟩.`).
#[derive(Debug, Clone, Default)]
pub struct StateHints<'a> {
    /// What the reading is, for example `GPU fan`.
    pub thing: Option<&'a str>,
    /// For `service absent`: the tool or service name shown in `⟨tool⟩ not available`.
    pub tool: Option<&'a str>,
    /// For `service absent`: the package to install.
    pub package: Option<&'a str>,
    /// For `permission denied`: the exact helper command the unlock action runs.
    pub unlock_command: Option<&'a str>,
    /// For a value: where it came from (a sysfs path or API).
    pub source: Option<&'a str>,
    /// For a gap: the start and end (unix ms) of the missing stretch.
    pub gap: Option<(i64, i64)>,
}

impl<'a> StateHints<'a> {
    /// Hints that only name the thing.
    #[must_use]
    pub fn thing(thing: &'a str) -> Self {
        Self { thing: Some(thing), ..Self::default() }
    }
}

/// The words, colour and tooltip of one state.
#[derive(Debug, Clone, PartialEq)]
pub struct StateText {
    /// Which state.
    pub state: DataState,
    /// The words next to the glyph, for example `not present`.
    pub words: String,
    /// Tooltip text.
    pub tooltip: String,
}

fn clean(s: &str, max: usize) -> String {
    let mut out: String = s.chars().filter(|c| !c.is_control()).take(max).collect();
    if s.chars().count() > max {
        out.push('\u{2026}');
    }
    out
}

/// A short tool name taken from a free-text detail when it plausibly is one (`smartctl`, `nvidia-smi`).
fn tool_from_detail(detail: &str) -> Option<String> {
    let first = detail.split([':', ',', '(', ';']).next()?.trim();
    let ok = !first.is_empty()
        && first.chars().count() <= 24
        && first.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then(|| first.to_string())
}

/// Describes a missing reading in the vocabulary of the design.
#[must_use]
pub fn describe_missing(m: &Missing, hints: &StateHints<'_>) -> StateText {
    let state = DataState::from_unavailable(m.kind);
    describe_state(state, Some(&m.detail), hints)
}

/// Describes a state (with the free-text `detail` of the underlying reason, if any).
#[must_use]
pub fn describe_state(state: DataState, detail: Option<&str>, hints: &StateHints<'_>) -> StateText {
    let detail = detail.map(|d| clean(d, 240)).filter(|d| !d.is_empty());
    let thing = hints.thing.unwrap_or("such device or sensor");
    let (words, mut tip) = match state {
        DataState::NotPresent => ("not present".to_string(), format!("This machine has no {thing}.")),
        DataState::Unsupported => ("unsupported".to_string(), format!("The driver or kernel does not expose {thing}.")),
        DataState::PermissionDenied => {
            let tip = match hints.unlock_command {
                Some(cmd) => format!("Readable only by root. Unlock\u{2026} runs: {cmd}"),
                None => "Readable only by root.".to_string(),
            };
            ("needs permission".to_string(), tip)
        }
        DataState::ServiceAbsent => {
            let tool = hints
                .tool
                .map(str::to_string)
                .or_else(|| detail.as_deref().and_then(tool_from_detail))
                .unwrap_or_else(|| "tool".to_string());
            let tip = match hints.package {
                Some(p) => format!("Install {p} or start {tool} to see this."),
                None => format!("Install {tool} or start the service to see this."),
            };
            (format!("{tool} not available"), tip)
        }
        DataState::Waiting => ("waiting".to_string(), "No sample yet".to_string()),
        DataState::Gap => {
            let tip = match hints.gap {
                Some((a, b)) => format!(
                    "No data recorded from {} to {} ({}).",
                    format_utc_datetime(a),
                    format_utc_datetime(b),
                    detail.as_deref().unwrap_or("reason unknown")
                ),
                None => format!("No data recorded here ({}).", detail.as_deref().unwrap_or("reason unknown")),
            };
            ("gap".to_string(), tip)
        }
        DataState::Asleep => (
            "asleep".to_string(),
            "The device is in a low-power state. Hypsicare does not wake it just to read it.".to_string(),
        ),
        DataState::ReadFailed => {
            ("read failed".to_string(), detail.clone().unwrap_or_else(|| "The read failed unexpectedly.".to_string()))
        }
        DataState::Unknown => {
            ("unavailable".to_string(), "Unavailable for a reason this version of Hypsicare does not know.".to_string())
        }
    };
    if let Some(d) = &detail
        && !matches!(state, DataState::ReadFailed | DataState::Gap)
    {
        tip.push('\n');
        tip.push_str(d);
    }
    StateText { state, words, tooltip: tip }
}

/// Draws a data state: glyph, words, colour, tooltip.
///
/// It takes the room of its own text and no more, and the sign comes first in a right-aligned cell too: so it
/// stands on the line of the values around it.
pub fn state_label(ui: &mut Ui, st: &StateText) -> Response {
    const SIGN: f32 = 12.0;
    const GAP: f32 = 4.0;
    let tokens = theme::current(ui.ctx()).tokens;
    let color = st.state.color(&tokens);
    let words = RichText::new(&st.words).color(color);
    let font = egui::FontSelection::Default.resolve(ui.style());
    let text = ui.fonts_mut(|f| f.layout_no_wrap(st.words.clone(), font, color).size());
    let width = (SIGN + GAP + text.x).ceil().min(ui.available_width());
    let size = egui::vec2(width, text.y.max(SIGN));
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        let g = glyph(ui, st.state.glyph(), color, SIGN).on_hover_text(&st.tooltip);
        let l = ui.label(words).on_hover_text(&st.tooltip);
        g.union(l)
    })
    .inner
}

/// Draws a reading: the formatted value in the monospace face, or the matching data state.
pub fn reading_label<T>(
    ui: &mut Ui,
    r: &Reading<T>,
    hints: &StateHints<'_>,
    fmt: impl FnOnce(&T) -> String,
) -> Response {
    match r {
        Reading::Value(v) => {
            let tokens = theme::current(ui.ctx()).tokens;
            let resp = ui.label(RichText::new(fmt(v)).monospace().color(tokens.text));
            match hints.source {
                Some(s) => resp.on_hover_text(format!("Source: {s}")),
                None => resp,
            }
        }
        Reading::Unavailable(m) => state_label(ui, &describe_missing(m, hints)),
    }
}

/// Draws a numeric reading with its unit.
pub fn reading_value(ui: &mut Ui, r: &Reading<f64>, unit: Unit, prefs: UnitPrefs, hints: &StateHints<'_>) -> Response {
    reading_label(ui, r, hints, |v| format_value(unit, *v, prefs))
}

/// The text a reading would show without drawing it (for tooltips, tables and tests).
#[must_use]
pub fn reading_text(r: &Reading<f64>, unit: Unit, prefs: UnitPrefs, hints: &StateHints<'_>) -> String {
    match r {
        Reading::Value(v) => format_value(unit, *v, prefs),
        Reading::Unavailable(m) => describe_missing(m, hints).words,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(u: Unavailable, detail: &str) -> String {
        describe_missing(&Missing::with_detail(u, detail), &StateHints::default()).words
    }

    #[test]
    fn exact_wording_of_every_state() {
        assert_eq!(words(Unavailable::NotPresent, ""), "not present");
        assert_eq!(words(Unavailable::Unsupported, ""), "unsupported");
        assert_eq!(words(Unavailable::PermissionDenied, ""), "needs permission");
        assert_eq!(words(Unavailable::ServiceAbsent, "smartctl"), "smartctl not available");
        assert_eq!(words(Unavailable::ServiceAbsent, ""), "tool not available");
        assert_eq!(words(Unavailable::NotSampled, ""), "waiting");
        assert_eq!(words(Unavailable::Asleep, ""), "asleep");
        assert_eq!(words(Unavailable::Error, "EIO"), "read failed");
        assert_eq!(words(Unavailable::Unknown, ""), "unavailable");
        let gap = describe_state(DataState::Gap, Some("recorder stopped"), &StateHints::default());
        assert_eq!(gap.words, "gap");
    }

    #[test]
    fn long_or_odd_details_never_become_the_tool_name() {
        assert_eq!(
            words(Unavailable::ServiceAbsent, "the nvidia management library could not be loaded"),
            "tool not available"
        );
        assert_eq!(
            words(Unavailable::ServiceAbsent, "libnvidia-ml.so.1: not found"),
            "libnvidia-ml.so.1 not available"
        );
        assert_eq!(words(Unavailable::ServiceAbsent, &"x".repeat(60)), "tool not available");
    }

    #[test]
    fn tooltips_follow_the_patterns_of_the_design() {
        let h = StateHints {
            thing: Some("GPU fan"),
            unlock_command: Some("hypsicare-helper smart-read /dev/sda"),
            ..Default::default()
        };
        let t = |u| describe_missing(&Missing::new(u), &h).tooltip;
        assert_eq!(t(Unavailable::NotPresent), "This machine has no GPU fan.");
        assert_eq!(t(Unavailable::Unsupported), "The driver or kernel does not expose GPU fan.");
        assert_eq!(
            t(Unavailable::PermissionDenied),
            "Readable only by root. Unlock\u{2026} runs: hypsicare-helper smart-read /dev/sda"
        );
        assert_eq!(t(Unavailable::NotSampled), "No sample yet");
        let g = describe_state(
            DataState::Gap,
            Some("recorder stopped"),
            &StateHints { gap: Some((0, 60_000)), ..Default::default() },
        );
        assert_eq!(g.tooltip, "No data recorded from 1970-01-01 00:00:00 to 1970-01-01 00:01:00 (recorder stopped).");
    }

    #[test]
    fn a_state_is_one_line_of_text_with_its_sign_first_whichever_way_the_cell_runs() {
        use egui_kittest::kittest::Queryable;
        for layout in [
            egui::Layout::left_to_right(egui::Align::Center),
            egui::Layout::right_to_left(egui::Align::Center),
            egui::Layout::top_down(egui::Align::Min),
        ] {
            let mut whole = egui::Rect::NOTHING;
            let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(300.0, 60.0)).build_ui(|ui| {
                crate::theme::Theme::dark().apply(ui.ctx());
                ui.set_style(ui.ctx().global_style());
                let st = describe_state(DataState::Unsupported, None, &StateHints::default());
                ui.with_layout(layout, |ui| whole = state_label(ui, &st).rect);
            });
            h.run_steps(3);
            let words = h.get_by_label("unsupported").rect();
            drop(h);
            assert!(whole.min.x + 12.0 < words.min.x, "{layout:?}: the sign at {whole:?}, the words at {words:?}");
            assert!(whole.height() < 18.0, "{layout:?}: {} points tall", whole.height());
        }
    }

    #[test]
    fn control_characters_in_details_are_stripped() {
        let m = Missing::with_detail(Unavailable::Error, "bad\u{1b}[31m\nnews");
        let s = describe_missing(&m, &StateHints::default());
        assert!(!s.tooltip.chars().any(char::is_control));
    }

    #[test]
    fn reading_text_never_formats_a_missing_value() {
        let r: Reading<f64> = Reading::missing(Unavailable::PermissionDenied);
        let t = reading_text(&r, Unit::Watts, UnitPrefs::default(), &StateHints::default());
        assert_eq!(t, "needs permission");
        assert!(!t.contains('0'));
        let v = reading_text(&Reading::Value(0.0), Unit::Watts, UnitPrefs::default(), &StateHints::default());
        assert_eq!(v, "0.0 W");
    }
}
