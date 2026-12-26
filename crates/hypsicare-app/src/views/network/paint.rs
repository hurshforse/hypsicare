//! Drawing helpers of the Network view: cards, readings with a colour, the outage timeline strip and the
//! stacked connection-stage bar. Everything that shows a measurement goes through the shared reading
//! widgets, so a missing value is drawn as its data state and never as a number.

use crate::theme::{self, SeriesKind, Theme, Tokens};
use crate::units::format_value;
use crate::widgets::{DataState, Glyph, StateHints, caption, describe_missing, glyph, sanitize_inline, state_label};
use egui::{Color32, Pos2, Rect, RichText, Role, Sense, Stroke, Ui, WidgetInfo, vec2};
use hypsicare_core::{Reading, Unit};
use hypsicare_net::stages::{Stage, StageReport, StageStatus};
use hypsicare_net::stats::{Outage, ProbeSample};

/// A card. The cells of a [`crate::widgets::card_grid`] would stretch the words of a wrapped line over the whole
/// width, so the content is laid out from the left.
pub(super) fn card<R>(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui) -> R) -> R {
    crate::widgets::card(ui, t, |ui| ui.with_layout(egui::Layout::top_down(egui::Align::Min), add).inner)
}

/// A small caption-sized label in the dim text colour.
pub(super) fn key(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_dim));
}

/// Draws a numeric reading in monospace with `color`, or its data state. `fmt` only ever sees a value.
pub(super) fn value_or_state(
    ui: &mut Ui,
    r: &Reading<f64>,
    color: Color32,
    hints: &StateHints<'_>,
    fmt: impl FnOnce(f64) -> String,
) {
    match r {
        Reading::Value(v) => {
            let l = ui.label(RichText::new(fmt(*v)).monospace().color(color));
            if let Some(s) = hints.source {
                l.on_hover_text(format!("Source: {s}"));
            }
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, hints));
        }
    }
}

/// Milliseconds as `12.3 ms`.
pub(super) fn ms(v: f64) -> String {
    format_value(Unit::Millis, v, crate::units::UnitPrefs::default())
}

/// A duration in ms as `3.6 s` or `420 ms`.
pub(super) fn span_text(ms: u64) -> String {
    if ms >= 1000 { format!("{:.1} s", ms as f64 / 1000.0) } else { format!("{ms} ms") }
}

/// Describes outages for a tooltip or caption: `6.2 s to 9.8 s (3.6 s, 14 probes lost)`.
pub(super) fn outage_text(o: &Outage) -> String {
    let tail = if o.ongoing { ", still ongoing at the end" } else { "" };
    format!(
        "{} to {} ({}, {} probes lost{tail})",
        span_text(o.start_ms),
        span_text(o.end_ms),
        span_text(o.duration_ms),
        o.lost_probes
    )
}

/// The outage timeline of one lane: the latency of every answered probe as a line that breaks at lost
/// probes (never a line to zero), lost probes as red ticks, outages as red blocks. A lost probe is a
/// measurement, so it is not drawn as a hatched "gap".
pub(super) fn timeline_strip(
    ui: &mut Ui,
    th: &Theme,
    name: &str,
    samples: &[ProbeSample],
    outages: &[Outage],
    span_ms: f64,
) {
    let t = th.tokens;
    let span = span_ms.max(1.0);
    let w = ui.available_width().max(60.0);
    let strip_h = 40.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, strip_h + 14.0), Sense::hover());
    let answered = samples.iter().filter(|s| s.rtt_ms.is_some()).count();
    let label = format!(
        "{name} timeline: {} probes, {} answered, {} outage{}",
        samples.len(),
        answered,
        outages.len(),
        if outages.len() == 1 { "" } else { "s" }
    );
    resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, label.clone()));
    let strip = Rect::from_min_size(rect.min, vec2(w, strip_h));
    let p = ui.painter_at(rect);
    p.rect_filled(strip, 3.0, t.bg_panel);
    p.rect_stroke(strip, 3.0, Stroke::new(1.0, t.line), egui::StrokeKind::Inside);
    let x = |ms: f64| strip.left() + (ms / span).clamp(0.0, 1.0) as f32 * strip.width();
    for o in outages {
        let (a, b) = (x(o.start_ms as f64), x(o.end_ms as f64).max(x(o.start_ms as f64) + 2.0));
        p.rect_filled(
            Rect::from_min_max(Pos2::new(a, strip.top()), Pos2::new(b, strip.bottom())),
            0.0,
            Theme::alpha(t.crit, 60),
        );
        p.rect_filled(Rect::from_min_max(Pos2::new(a, strip.top()), Pos2::new(b, strip.top() + 3.0)), 0.0, t.crit);
    }
    let max_rtt = samples.iter().filter_map(|s| s.rtt_ms).fold(1.0_f64, f64::max);
    let y = |rtt: f64| strip.bottom() - 4.0 - (rtt / max_rtt) as f32 * (strip_h - 12.0);
    let line = Stroke::new(1.5, th.series_color(SeriesKind::Network));
    let mut prev: Option<Pos2> = None;
    for s in samples {
        match s.rtt_ms {
            Some(r) if r.is_finite() => {
                let pt = Pos2::new(x(s.at_ms as f64), y(r));
                if let Some(q) = prev {
                    p.line_segment([q, pt], line);
                }
                prev = Some(pt);
            }
            _ => {
                prev = None;
                let lx = x(s.at_ms as f64);
                p.line_segment(
                    [Pos2::new(lx, strip.bottom() - 7.0), Pos2::new(lx, strip.bottom() - 1.0)],
                    Stroke::new(1.5, t.crit),
                );
            }
        }
    }
    let axis = egui::FontId::proportional(theme::SIZE_CAPTION - 1.0);
    p.text(Pos2::new(rect.left(), strip.bottom() + 2.0), egui::Align2::LEFT_TOP, "0 s", axis.clone(), t.text_faint);
    p.text(
        Pos2::new(rect.right(), strip.bottom() + 2.0),
        egui::Align2::RIGHT_TOP,
        format!("{:.0} s", span / 1000.0),
        axis,
        t.text_faint,
    );
    if !outages.is_empty() {
        let tip = outages.iter().take(8).map(outage_text).collect::<Vec<_>>().join("\n");
        resp.on_hover_text(format!("Outages (three or more probes lost in a row):\n{tip}"));
    }
}

/// The colour of one stage in the stacked bar.
fn stage_color(th: &Theme, s: Stage) -> Color32 {
    match s {
        Stage::Dns => th.tokens.info,
        Stage::Tcp => th.tokens.accent_2,
        Stage::Tls => th.tokens.accent,
        Stage::FirstByte => th.series_color(SeriesKind::Ram),
    }
}

/// What a stage is called on screen.
fn stage_name(s: Stage) -> &'static str {
    match s {
        Stage::FirstByte => "First byte",
        s => s.label(),
    }
}

/// The first of the texts (their widths, the most telling first) that fits a segment of `width` points with a
/// little room at both ends.
fn text_that_fits(width: f32, texts: &[f32]) -> Option<usize> {
    texts.iter().position(|w| w + 8.0 <= width)
}

/// DNS, TCP, TLS and first byte as one stacked bar, widths proportional to the time each took, with a
/// legend that spells out every stage (a stage that did not run says so; it is never `0 ms`).
pub(super) fn stage_bar(ui: &mut Ui, th: &Theme, rep: &StageReport) {
    let t = th.tokens;
    let timed: Vec<(Stage, f64, StageStatus)> = [Stage::Dns, Stage::Tcp, Stage::Tls, Stage::FirstByte]
        .into_iter()
        .filter_map(|s| {
            let r = rep.stage(s);
            r.elapsed_ms.value().copied().filter(|v| v.is_finite() && *v >= 0.0).map(|v| (s, v, r.status))
        })
        .collect();
    let total: f64 = timed.iter().map(|(_, v, _)| *v).sum();
    let desc = {
        let parts: Vec<String> = [Stage::Dns, Stage::Tcp, Stage::Tls, Stage::FirstByte]
            .into_iter()
            .map(|s| {
                let r = rep.stage(s);
                match (r.status, r.elapsed_ms.value()) {
                    (StageStatus::Ok, Some(v)) => format!("{} {}", stage_name(s), ms(*v)),
                    (StageStatus::Failed, Some(v)) => format!("{} failed after {}", stage_name(s), ms(*v)),
                    (StageStatus::Failed, None) => format!("{} failed", stage_name(s)),
                    _ => format!("{} not run", stage_name(s)),
                }
            })
            .collect();
        format!("Connection stages: {}", parts.join(", "))
    };
    let w = ui.available_width().max(100.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, desc.clone()));
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 3.0, t.bg_panel);
    let mut x0 = rect.left();
    // painted after all segments, each inside its own
    let mut labels = Vec::new();
    let font = egui::FontId::proportional(theme::SIZE_CAPTION);
    let ink = if th.is_dark() { Color32::BLACK } else { Color32::WHITE };
    for (s, v, status) in &timed {
        let seg_w = if total > 0.0 { (*v / total) as f32 * w } else { w / timed.len() as f32 };
        let seg = Rect::from_min_size(Pos2::new(x0, rect.top()), vec2(seg_w.max(2.0), rect.height()));
        let color = if *status == StageStatus::Failed { t.crit } else { stage_color(th, *s) };
        p.rect_filled(seg, 0.0, Theme::alpha(color, 200));
        let texts = [format!("{} {}", stage_name(*s), ms(*v)), ms(*v)].map(|s| p.layout_no_wrap(s, font.clone(), ink));
        if let Some(i) = text_that_fits(seg.width(), &[texts[0].size().x, texts[1].size().x]) {
            labels.push((seg, texts[i].clone()));
        }
        x0 += seg_w;
    }
    for (seg, text) in labels {
        let at = seg.center() - text.size() / 2.0;
        p.with_clip_rect(seg.intersect(p.clip_rect())).galley(at, text, ink);
    }
    p.rect_stroke(rect, 3.0, Stroke::new(1.0, t.line), egui::StrokeKind::Inside);
    if timed.is_empty() {
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "no stage ran",
            egui::FontId::proportional(theme::SIZE_CAPTION),
            t.text_faint,
        );
    }
    ui.add_space(theme::SPACE);
    // one item per row when the four do not fit side by side: a nested row cannot wrap
    let stacked = ui.available_width() < 520.0;
    let legend = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        for s in [Stage::Dns, Stage::Tcp, Stage::Tls, Stage::FirstByte] {
            let r = rep.stage(s);
            let color = if r.status == StageStatus::Failed { t.crit } else { stage_color(th, s) };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                glyph(ui, Glyph::Square, color, 10.0);
                ui.label(RichText::new(stage_name(s)).color(t.text_dim));
                match (r.status, r.elapsed_ms.value()) {
                    (StageStatus::Ok, Some(v)) => {
                        ui.label(RichText::new(ms(*v)).monospace());
                    }
                    (StageStatus::Failed, v) => {
                        let text = v.map_or_else(|| "failed".to_string(), |v| format!("failed after {}", ms(*v)));
                        ui.label(RichText::new(text).color(t.crit)).on_hover_text(sanitize_inline(&r.detail, 160));
                    }
                    _ => {
                        ui.label(RichText::new("not run").color(t.text_faint))
                            .on_hover_text(sanitize_inline(&r.detail, 160));
                    }
                }
            });
        }
    };
    if stacked {
        ui.vertical(legend);
    } else {
        ui.horizontal_wrapped(legend);
    }
    ui.add_space(2.0);
    let mut facts: Vec<String> = Vec::new();
    if total > 0.0 {
        facts.push(format!("total {}", ms(total)));
    }
    if let Some(a) = rep.connected_addr {
        facts.push(format!("connected to {a}"));
    }
    if let Some(c) = rep.http_status {
        facts.push(format!("HTTP {c}"));
    }
    if let Some(tls) = &rep.tls {
        facts.push(if tls.verified {
            "certificate verified".to_string()
        } else {
            "certificate NOT verified".to_string()
        });
    }
    if !facts.is_empty() {
        caption(ui, facts.join(" \u{b7} "));
    }
}

/// A one-line explanation for a state the view itself decided on (nothing loaded yet).
pub(super) fn waiting_label(ui: &mut Ui) {
    state_label(ui, &crate::widgets::reading::describe_state(DataState::Waiting, None, &StateHints::default()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stage_label_never_leaves_its_segment() {
        assert_eq!(text_that_fits(110.0, &[100.0, 40.0]), Some(0));
        assert_eq!(text_that_fits(107.0, &[100.0, 40.0]), Some(1), "the time alone");
        assert_eq!(text_that_fits(47.0, &[100.0, 40.0]), None);
        assert_eq!(text_that_fits(f32::NAN, &[100.0, 40.0]), None);
    }
}
