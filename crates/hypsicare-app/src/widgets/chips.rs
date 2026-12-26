//! Chips: verdicts, confidence, severity dots, statistics lines and evidence links.

use super::glyph::{Glyph, glyph};
use crate::nav::EvidenceTarget;
use crate::theme::{self, Theme};
use crate::units::{UnitPrefs, format_value};
use egui::text::{LayoutJob, TextWrapping};
use egui::{Color32, CornerRadius, FontId, Response, RichText, Role, Sense, Stroke, Ui, Vec2, WidgetInfo, vec2};
use hypsicare_core::{Confidence, Severity, Stats, Unit, Verdict};

/// `true` for characters that must never reach a label: controls and the invisible formatting characters
/// that reorder or hide text (bidi overrides and isolates, zero-width marks, the byte-order mark).
fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}')
}

/// One line of untrusted text (log and test text): control and text-reordering characters are removed, each run
/// of line breaks and tabs becomes one space, and the rest is shortened to `max` characters. A shortened text
/// ends in `\u{2026}`.
#[must_use]
pub fn sanitize_inline(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut len = 0;
    let mut broken = false;
    for c in s.chars() {
        if matches!(c, '\t'..='\r' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            broken = true;
            continue;
        }
        if is_unsafe_char(c) {
            continue;
        }
        let space = std::mem::take(&mut broken) && c != ' ' && !out.is_empty() && !out.ends_with(' ');
        if len + usize::from(space) >= max {
            out.push('\u{2026}');
            return out;
        }
        if space {
            out.push(' ');
        }
        out.push(c);
        len += 1 + usize::from(space);
    }
    out
}

/// `1 service`, `3 services`: a number with the word that fits it.
#[must_use]
pub fn count<N: std::fmt::Display + PartialEq + From<u8>>(n: N, one: &str, many: &str) -> String {
    let word = if n == N::from(1) { one } else { many };
    format!("{n} {word}")
}

/// Text size of chips and link chips.
const CHIP_TEXT: f32 = theme::SIZE_CAPTION + 0.5;
/// The height of a chip in every layout: lower than a button, because it cannot be clicked.
pub const CHIP_HEIGHT: f32 = 20.0;
/// What a chip is wider than its text.
pub const CHIP_EXTRA: f32 = 18.0;
/// What a link chip is wider than its text.
pub const LINK_EXTRA: f32 = 14.0;

/// `text` on one line for a box `extra` points wider than it. Where the layout wraps, a text wider than the
/// whole line ends in an ellipsis; `true` then.
fn one_line(ui: &Ui, text: &str, color: Color32, extra: f32) -> (std::sync::Arc<egui::Galley>, bool) {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(CHIP_TEXT), color);
    if ui.wrap_mode() != egui::TextWrapMode::Extend {
        job.wrap = TextWrapping::truncate_at_width((ui.available_width() - extra).max(CHIP_HEIGHT));
    }
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let cut = galley.elided;
    (galley, cut)
}

/// Takes exactly `size`, also in a justified layout, which would stretch the box over its whole width.
fn exact(ui: &mut Ui, size: Vec2, sense: Sense) -> Response {
    let (id, space) = ui.allocate_space(size);
    let rect = ui.layout().align_size_within_rect(size, space);
    ui.interact(rect, id, sense)
}

/// The baseline of the first line of `text`, below its top.
pub(super) fn baseline(text: &egui::Galley) -> f32 {
    text.rows.first().and_then(|r| r.glyphs.first().map(|g| r.pos.y + g.pos.y)).unwrap_or(text.size().y)
}

/// The height of a capital letter, as a share of the font size.
const CAP_HEIGHT: f32 = 0.69;

/// Paints the box of a chip and its text, the capitals in the middle of the height (a line of text has more room
/// above them than below).
fn paint_chip(
    ui: &Ui,
    rect: egui::Rect,
    radius: u8,
    fill: Color32,
    stroke: Stroke,
    text: std::sync::Arc<egui::Galley>,
) {
    let top = rect.center().y + CHIP_TEXT * CAP_HEIGHT / 2.0 - baseline(&text);
    let at = egui::pos2(rect.center().x - text.size().x / 2.0, top);
    ui.painter().rect(rect, CornerRadius::same(radius), fill, stroke, egui::StrokeKind::Inside);
    ui.painter().galley(at, text, Color32::PLACEHOLDER);
}

/// A rounded chip with `text` on one line. `outline` draws a quiet outline instead of a tinted fill. A text that is
/// too long for the line is cut, and the tooltip has the whole.
pub fn chip(ui: &mut Ui, text: &str, color: Color32, outline: bool) -> Response {
    let (galley, cut) = one_line(ui, text, color, CHIP_EXTRA);
    let resp = exact(ui, vec2(galley.size().x + CHIP_EXTRA, CHIP_HEIGHT), Sense::hover());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, enabled, text));
    if ui.is_rect_visible(resp.rect) {
        let (fill, line) =
            if outline { (Color32::TRANSPARENT, 150) } else { (Theme::alpha(color, theme::CHIP_ALPHA), 110) };
        paint_chip(ui, resp.rect, (CHIP_HEIGHT / 2.0) as u8, fill, Stroke::new(1.0, Theme::alpha(color, line)), galley);
    }
    if cut { resp.on_hover_text(text) } else { resp }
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

/// The verdict chip without its reason, for a place of one line; the tooltip has the whole.
pub fn verdict_chip_short(ui: &mut Ui, v: &Verdict) -> Response {
    let t = theme::current(ui.ctx());
    let (color, outline) = verdict_style(v, &t);
    let text = verdict_text(v);
    let head = match v {
        Verdict::Interrupted { .. } | Verdict::Failed { .. } | Verdict::Unsupported { .. } => {
            text.split(" \u{2014} ").next().unwrap_or(&text)
        }
        _ => &text,
    };
    chip(ui, head, color, outline).on_hover_text(format!("{text}\n{}", verdict_explanation(v)))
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
        // how sure a finding is says nothing about good or bad, so not a green
        Confidence::Verified => t.info,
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
    let label = sanitize_inline(label, 60);
    let (galley, cut) = one_line(ui, &label, t.accent_2, LINK_EXTRA);
    // it is an action, so it is as tall as the buttons beside it
    let resp = exact(ui, vec2(galley.size().x + LINK_EXTRA, theme::BUTTON_HEIGHT), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::labeled(Role::Link, enabled, format!("{label} (evidence link)")));
    if ui.is_rect_visible(resp.rect) {
        let (fill, line) = link_look(resp.hovered(), resp.is_pointer_button_down_on(), resp.has_focus(), &t);
        paint_chip(ui, resp.rect, 4, fill, line, galley);
    }
    let open = format!("Open {}", target.view().title());
    let tip = if cut { format!("{label}\n{open}") } else { open };
    let resp = resp.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand);
    resp.clicked().then(|| target.clone())
}

/// The fill and the outline of a link chip. The fills are as strong as its text allows (4.5:1 on every ground).
fn link_look(hovered: bool, pressed: bool, focused: bool, t: &theme::Tokens) -> (Color32, Stroke) {
    let fill = if hovered || pressed { t.bg_hover } else { Theme::alpha(t.accent_2, 28) };
    let line = if focused {
        Stroke::new(1.5, t.accent)
    } else if pressed {
        Stroke::new(2.0, t.accent_2)
    } else if hovered {
        Stroke::new(1.0, t.accent_2)
    } else {
        Stroke::new(1.0, Theme::alpha(t.accent_2, 100))
    };
    (fill, line)
}

/// A page title in the 20 px face.
pub fn page_title(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Label::new(RichText::new(text).heading().strong()))
}

/// A section heading in the 15 px face.
pub fn section_heading(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Label::new(RichText::new(text).text_style(theme::section_style()).strong()))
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
    fn line_breaks_become_one_space_and_other_controls_go() {
        assert_eq!(sanitize_inline("dumped core.\n\n\tModule libvulkan.so", 80), "dumped core. Module libvulkan.so");
        assert_eq!(sanitize_inline("a\r\nb \n c\x0bd", 80), "a b  c d");
        assert_eq!(sanitize_inline("\n one\u{1b}[31m\u{202e}line \n", 80), " one[31mline ");
        assert_eq!(sanitize_inline("four\n", 4), "four", "a line break at the end is not a longer text");
        assert_eq!(sanitize_inline("four\nfive", 4), "four\u{2026}");
        assert_eq!(sanitize_inline("four\nfive", 5), "four\u{2026}", "no space before the ellipsis");
        assert_eq!(sanitize_inline("four\nfive", 6), "four f\u{2026}");
    }

    #[test]
    fn numbers_agree_with_their_word() {
        assert_eq!(count(1_usize, "service", "services"), "1 service");
        assert_eq!(count(0_u32, "service", "services"), "0 services");
        assert_eq!(count(3_u64, "entry", "entries"), "3 entries");
    }

    #[test]
    fn a_chip_has_one_height_and_one_line_in_every_layout() {
        let long = "Interrupted \u{2014} the machine was switched off while the test was still running";
        let mut h = egui_kittest::Harness::builder().with_size(vec2(420.0, 300.0)).build_ui(move |ui| {
            Theme::dark().apply(ui.ctx());
            let c = Color32::WHITE;
            chip(ui, "plain", c, false);
            ui.horizontal(|ui| chip(ui, "row", c, true));
            ui.horizontal_wrapped(|ui| {
                ui.label("words before it");
                chip(ui, long, c, false);
            });
            ui.columns(2, |cols| {
                chip(&mut cols[0], "justified", c, true);
                evidence_link(&mut cols[1], "a link", &EvidenceTarget::View(crate::nav::ViewId::Events));
            });
        });
        h.run_steps(3);
        for name in ["plain", "row", long, "justified"] {
            let r = egui_kittest::kittest::Queryable::get_by_label(&h, name).rect();
            assert!((r.height() - CHIP_HEIGHT).abs() < 0.01 && r.max.x <= 420.5, "{name}: {r:?}");
        }
        let justified = egui_kittest::kittest::Queryable::get_by_label(&h, "justified").rect();
        let link = egui_kittest::kittest::Queryable::get_by_label(&h, "a link (evidence link)").rect();
        assert!(justified.width() < 100.0 && link.width() < 100.0, "as wide as the text: {justified:?} {link:?}");
        assert!((link.height() - theme::BUTTON_HEIGHT).abs() < 0.01);
    }

    #[test]
    fn a_link_stays_readable_in_every_state() {
        for kind in theme::ThemeKind::ALL {
            let t = Theme::of(kind).tokens;
            for ground in [t.bg_window, t.bg_panel, t.bg_raised] {
                assert!(theme::contrast(t.accent_2, theme::composite(t.accent_2, 28, ground)) >= 4.5, "{kind:?} idle");
            }
            assert!(theme::contrast(t.accent_2, t.bg_hover) >= 4.5, "{kind:?} under the pointer");
            let looks = [(false, false, false), (true, false, false), (true, true, false), (false, false, true)]
                .map(|(hovered, pressed, focused)| link_look(hovered, pressed, focused, &t));
            for (i, a) in looks.iter().enumerate() {
                assert!(looks[i + 1..].iter().all(|b| a != b), "{kind:?}: two states look the same");
            }
        }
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
