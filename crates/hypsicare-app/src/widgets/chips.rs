//! Chips: verdicts, confidence, severity dots, statistics lines and evidence links.

use super::glyph::{Glyph, glyph};
use crate::nav::EvidenceTarget;
use crate::theme::{self, Theme};
use crate::units::{UnitPrefs, format_value};
use egui::{Color32, CornerRadius, Frame, Margin, Response, RichText, Sense, Stroke, Ui, Vec2};
use hypsicare_core::{Confidence, Severity, Stats, Unit, Verdict};

/// `true` for characters that must never reach a label: controls and the invisible formatting characters
/// that reorder or hide text (bidi overrides and isolates, zero-width marks, the byte-order mark).
fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}')
}

/// Removes control and text-reordering characters and shortens to `max` characters (log and test text is
/// untrusted). A shortened text ends in `\u{2026}`.
#[must_use]
pub fn sanitize_inline(s: &str, max: usize) -> String {
    let mut chars = s.chars().filter(|c| !is_unsafe_char(*c));
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('\u{2026}');
    }
    out
}

/// A rounded chip with `text`. `outline` draws a coloured outline instead of a tinted fill.
pub fn chip(ui: &mut Ui, text: &str, color: Color32, outline: bool) -> Response {
    let fill = if outline { Color32::TRANSPARENT } else { Theme::alpha(color, theme::CHIP_ALPHA) };
    let stroke = if outline { Stroke::new(1.5, color) } else { Stroke::new(1.0, Theme::alpha(color, 110)) };
    Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| ui.label(RichText::new(text).color(color).size(theme::SIZE_CAPTION + 0.5)))
        .response
}

/// The text of the verdict chip: the exact vocabulary of UI_DESIGN section 3.
///
/// `No errors detected` (never "pass"), `Errors verified — N`, `Problems detected — N`,
/// `Interrupted — reason`, `Could not run — reason`, `Unsupported — reason`.
#[must_use]
pub fn verdict_text(v: &Verdict) -> String {
    let with_reason = |head: &str, reason: &str| {
        let r = sanitize_inline(reason, 80);
        if r.is_empty() { head.to_string() } else { format!("{head} \u{2014} {r}") }
    };
    match v {
        Verdict::CompletedNoErrors => "No errors detected".to_string(),
        Verdict::VerifiedErrors { count } => format!("Errors verified \u{2014} {count}"),
        Verdict::ProblemsDetected { count } => format!("Problems detected \u{2014} {count}"),
        Verdict::Interrupted { reason } => with_reason("Interrupted", reason),
        Verdict::Failed { reason } => with_reason("Could not run", reason),
        Verdict::Unsupported { reason } => with_reason("Unsupported", reason),
        Verdict::Unknown { .. } => "Unknown outcome \u{2014} written by a newer version".to_string(),
    }
}

/// The tooltip of a verdict chip: what the verdict does and does not say.
#[must_use]
pub fn verdict_explanation(v: &Verdict) -> String {
    match v {
        Verdict::CompletedNoErrors => {
            "The test ran to completion and detected no errors. This is not a certification of the hardware.".into()
        }
        Verdict::VerifiedErrors { .. } => {
            "The test compared results against a known answer and found mismatches.".into()
        }
        Verdict::ProblemsDetected { .. } => {
            "The test ran to completion and found problems that are not known-answer mismatches (for example packet loss). See the findings for evidence.".into()
        }
        Verdict::Interrupted { reason } => format!("The test stopped early: {}", sanitize_inline(reason, 200)),
        Verdict::Failed { reason } => {
            format!("The test itself could not run correctly: {}", sanitize_inline(reason, 200))
        }
        Verdict::Unsupported { reason } => format!("Prerequisites are missing: {}", sanitize_inline(reason, 200)),
        Verdict::Unknown { .. } => {
            "This result was written by a newer version of Hypsicare. It says nothing about the hardware.".into()
        }
    }
}

/// Colour and outline flag of a verdict chip.
#[must_use]
pub fn verdict_style(v: &Verdict, t: &Theme) -> (Color32, bool) {
    match v {
        Verdict::CompletedNoErrors => (t.tokens.ok, false),
        Verdict::VerifiedErrors { .. } => (t.tokens.crit, false),
        Verdict::ProblemsDetected { .. } | Verdict::Interrupted { .. } => (t.tokens.warn, false),
        Verdict::Failed { .. } => (t.tokens.crit, true),
        Verdict::Unsupported { .. } | Verdict::Unknown { .. } => (t.tokens.text_faint, false),
    }
}

/// The verdict chip.
pub fn verdict_chip(ui: &mut Ui, v: &Verdict) -> Response {
    let t = theme::current(ui.ctx());
    let (color, outline) = verdict_style(v, &t);
    chip(ui, &verdict_text(v), color, outline).on_hover_text(verdict_explanation(v))
}

/// The text of a confidence chip.
#[must_use]
pub fn confidence_text(c: Confidence) -> &'static str {
    match c {
        Confidence::Verified => "Verified",
        Confidence::Suspected => "Suspected",
        Confidence::Uncertain => "Uncertain",
        Confidence::Unknown => "Unknown confidence",
    }
}

/// The confidence chip of a finding.
pub fn confidence_chip(ui: &mut Ui, c: Confidence) -> Response {
    let t = theme::current(ui.ctx()).tokens;
    let color = match c {
        Confidence::Verified => t.accent_2,
        Confidence::Suspected => t.warn,
        Confidence::Uncertain | Confidence::Unknown => t.text_faint,
    };
    let tip = match c {
        Confidence::Verified => "Established by a deterministic check or an unambiguous record.",
        Confidence::Suspected => "The evidence points this way but alternatives remain.",
        Confidence::Uncertain => "Weak or conflicting evidence.",
        Confidence::Unknown => "A confidence level written by a newer version.",
    };
    chip(ui, confidence_text(c), color, false).on_hover_text(tip)
}

/// The colour of a severity dot.
#[must_use]
pub fn severity_color(s: Severity, t: &Theme) -> Color32 {
    match s {
        Severity::Emergency | Severity::Alert | Severity::Critical | Severity::Error => t.tokens.crit,
        Severity::Warning => t.tokens.warn,
        Severity::Notice => t.tokens.info,
        Severity::Info => t.tokens.text_dim,
        Severity::Debug => t.tokens.text_faint,
    }
}

/// A small coloured dot for a severity, with the severity name as tooltip.
pub fn severity_dot(ui: &mut Ui, s: Severity) -> Response {
    let t = theme::current(ui.ctx());
    glyph(ui, Glyph::Dot, severity_color(s, &t), 10.0).on_hover_text(s.name())
}

/// The `min / avg / max` text of a statistics line; never `0` when there are no samples.
#[must_use]
pub fn stat_text(stats: Option<&Stats>, unit: Unit, prefs: UnitPrefs) -> String {
    match stats {
        Some(s) => format!(
            "min {} \u{b7} avg {} \u{b7} max {}",
            format_value(unit, s.min, prefs),
            format_value(unit, s.avg, prefs),
            format_value(unit, s.max, prefs)
        ),
        None => "min / avg / max: no samples in range".to_string(),
    }
}

/// The hover text of a statistics line: the sample count and the number of missing samples.
#[must_use]
pub fn stat_hover(stats: Option<&Stats>) -> String {
    match stats {
        Some(s) => format!("n = {} samples \u{b7} {} missing (gaps are ignored by min, avg and max)", s.n, s.missing),
        None => "No sample with a value in this range.".to_string(),
    }
}

/// Statistics over a range: `min / avg / max`, with `n` and the missing count on hover.
pub fn stat_line(ui: &mut Ui, stats: Option<&Stats>, unit: Unit, prefs: UnitPrefs) -> Response {
    let t = theme::current(ui.ctx()).tokens;
    ui.label(RichText::new(stat_text(stats, unit, prefs)).size(theme::SIZE_CAPTION).color(t.text_dim))
        .on_hover_text(stat_hover(stats))
}

/// A link chip that opens the event or metric window it came from. Returns the target when clicked; pass
/// it to [`crate::views::ViewCtx::open`].
pub fn evidence_link(ui: &mut Ui, label: &str, target: &EvidenceTarget) -> Option<EvidenceTarget> {
    let t = theme::current(ui.ctx()).tokens;
    let galley_color = t.accent_2;
    let resp = Frame::new()
        .fill(Theme::alpha(galley_color, 28))
        .stroke(Stroke::new(1.0, Theme::alpha(galley_color, 100)))
        .corner_radius(CornerRadius::same(4))
        // it is an action, so the margin makes it as tall as the buttons beside it
        .inner_margin(Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(sanitize_inline(label, 60)).color(galley_color).size(theme::SIZE_CAPTION + 0.5),
                )
                .selectable(false),
            )
        })
        .response;
    let resp = ui.interact(resp.rect, resp.id.with("link"), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Link, true, format!("{} (evidence link)", sanitize_inline(label, 60)))
    });
    let resp =
        resp.on_hover_text(format!("Open {}", target.view().title())).on_hover_cursor(egui::CursorIcon::PointingHand);
    resp.clicked().then(|| target.clone())
}

/// A page title in the 20 px face.
pub fn page_title(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Label::new(RichText::new(text).heading()))
}

/// A section heading in the 15 px face.
pub fn section_heading(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Label::new(RichText::new(text).text_style(theme::section_style())))
}

/// A caption in the 11 px face and `text.faint`.
pub fn caption(ui: &mut Ui, text: impl Into<String>) -> Response {
    let t = theme::current(ui.ctx()).tokens;
    ui.label(RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_faint))
}

/// Space of `n` spacing units.
pub fn space(ui: &mut Ui, n: f32) {
    ui.add_space(n * theme::SPACE);
}

/// A vertical size helper for fixed-height rows.
#[must_use]
pub fn row_size(w: f32, h: f32) -> Vec2 {
    Vec2::new(w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_vocabulary_is_exact() {
        assert_eq!(verdict_text(&Verdict::CompletedNoErrors), "No errors detected");
        assert_eq!(verdict_text(&Verdict::VerifiedErrors { count: 3 }), "Errors verified \u{2014} 3");
        assert_eq!(verdict_text(&Verdict::ProblemsDetected { count: 2 }), "Problems detected \u{2014} 2");
        assert_eq!(
            verdict_text(&Verdict::Interrupted { reason: "stopped by user".into() }),
            "Interrupted \u{2014} stopped by user"
        );
        assert_eq!(
            verdict_text(&Verdict::Failed { reason: "worker panicked".into() }),
            "Could not run \u{2014} worker panicked"
        );
        assert_eq!(verdict_text(&Verdict::Unsupported { reason: "no root".into() }), "Unsupported \u{2014} no root");
        assert!(verdict_text(&Verdict::Unknown { raw: serde_json::json!({"X": 1}) }).starts_with("Unknown outcome"));
        for v in [Verdict::CompletedNoErrors, Verdict::VerifiedErrors { count: 1 }] {
            let t = verdict_text(&v).to_lowercase();
            assert!(!t.contains("pass") && !t.contains("healthy") && !t.contains("ok"), "{t}");
        }
    }

    #[test]
    fn verdict_reasons_are_sanitised() {
        let t = verdict_text(&Verdict::Interrupted { reason: "a\u{1b}[31mb\nc".into() });
        assert!(!t.chars().any(char::is_control));
        let long = verdict_text(&Verdict::Failed { reason: "x".repeat(500) });
        assert!(long.chars().count() < 120);
    }

    #[test]
    fn verdict_colours_follow_the_design() {
        let t = Theme::dark();
        assert_eq!(verdict_style(&Verdict::CompletedNoErrors, &t), (t.tokens.ok, false));
        assert_eq!(verdict_style(&Verdict::VerifiedErrors { count: 1 }, &t), (t.tokens.crit, false));
        assert_eq!(verdict_style(&Verdict::Interrupted { reason: String::new() }, &t), (t.tokens.warn, false));
        assert_eq!(verdict_style(&Verdict::Failed { reason: String::new() }, &t), (t.tokens.crit, true));
        assert_eq!(verdict_style(&Verdict::Unsupported { reason: String::new() }, &t), (t.tokens.text_faint, false));
    }

    #[test]
    fn stat_text_shows_range_or_says_there_is_none() {
        let s = Stats { current: 5.0, min: 1.0, max: 9.0, avg: 4.0, n: 10, missing: 2 };
        let p = UnitPrefs::default();
        assert_eq!(stat_text(Some(&s), Unit::Percent, p), "min 1.0 % \u{b7} avg 4.0 % \u{b7} max 9.0 %");
        assert!(stat_hover(Some(&s)).contains("n = 10"));
        assert!(stat_hover(Some(&s)).contains("2 missing"));
        let none = stat_text(None, Unit::Percent, p);
        assert!(none.contains("no samples"));
        assert!(!none.contains("0.0"));
    }

    #[test]
    fn confidence_words() {
        assert_eq!(confidence_text(Confidence::Verified), "Verified");
        assert_eq!(confidence_text(Confidence::Suspected), "Suspected");
        assert_eq!(confidence_text(Confidence::Uncertain), "Uncertain");
    }
}
