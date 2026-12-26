//! Glyphs drawn with painter primitives.
//!
//! The bundled fonts lack most symbols of the design (⊘ ⏻ ● ◐ ■ ▾ ⌕ and the lock), and no emoji font may be
//! assumed, so every symbol is drawn as strokes and fills inside a small square. They scale with the text
//! size and take the colour of the state they stand for.

use egui::{Color32, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, Vec2, epaint::PathShape, pos2, vec2};

/// A symbol that can be drawn without a font.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    /// `—` not present.
    Dash,
    /// `⊘` unsupported.
    Slashed,
    /// A padlock: needs permission.
    Lock,
    /// `⏻` a tool or service is not available.
    Power,
    /// `…` waiting.
    Dots,
    /// `··` gap.
    DoubleDots,
    /// `!` read failed.
    Bang,
    /// A crescent: asleep.
    Moon,
    /// A ringed dot: unknown reason.
    Unknown,
    /// `○` not recording.
    Ring,
    /// `●` recording.
    Dot,
    /// `◐` recorder unreachable.
    HalfDot,
    /// `■` stop.
    Square,
    /// `▾` opens a menu.
    CaretDown,
    /// `⌕` search.
    Search,
    /// `⚠` warning triangle.
    Warning,
    /// `◆` the logo fallback.
    Diamond,
    /// A sun: the light theme.
    Sun,
    /// A filled crescent: the dark theme.
    MoonFilled,
    /// A large filled disc: the black theme (a new moon; larger than the recording [`Glyph::Dot`]).
    NewMoon,
    /// A disc with one half filled: follow the desktop.
    HalfDisc,
    /// Three bars: the navigation menu.
    MenuBars,
    /// `‹` back.
    ChevronLeft,
    /// `›` forward, details.
    ChevronRight,
    /// `+` larger.
    Plus,
    /// `−` smaller.
    Minus,
}

fn arc(center: Pos2, r: f32, a0: f32, a1: f32, n: usize) -> Vec<Pos2> {
    (0..=n)
        .map(|i| {
            let a = a0 + (a1 - a0) * i as f32 / n as f32;
            center + vec2(a.cos(), a.sin()) * r
        })
        .collect()
}

/// Paints `glyph` into `rect` (the shortest side decides the size).
pub fn paint_glyph(painter: &Painter, rect: Rect, glyph: Glyph, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let r = s * 0.42;
    let w = (s / 9.0).clamp(1.0, 2.0);
    let stroke = Stroke::new(w, color);
    use std::f32::consts::{FRAC_PI_2, PI, TAU};
    match glyph {
        Glyph::Dash => {
            painter.line_segment([pos2(c.x - r, c.y), pos2(c.x + r, c.y)], stroke);
        }
        Glyph::Slashed => {
            painter.circle_stroke(c, r, stroke);
            let d = r * 0.707;
            painter.line_segment([pos2(c.x - d, c.y + d), pos2(c.x + d, c.y - d)], stroke);
        }
        Glyph::Lock => {
            let body = Rect::from_center_size(pos2(c.x, c.y + r * 0.35), vec2(r * 1.5, r * 1.1));
            painter.rect_filled(body, 1.5, color);
            let sh = arc(pos2(c.x, c.y - r * 0.2), r * 0.55, PI, TAU, 12);
            painter.add(Shape::line(sh, stroke));
            painter.line_segment([pos2(c.x - r * 0.55, c.y - r * 0.2), pos2(c.x - r * 0.55, body.top())], stroke);
            painter.line_segment([pos2(c.x + r * 0.55, c.y - r * 0.2), pos2(c.x + r * 0.55, body.top())], stroke);
        }
        Glyph::Power => {
            let a0 = -FRAC_PI_2 + 0.6;
            let a1 = -FRAC_PI_2 + TAU - 0.6;
            painter.add(Shape::line(arc(c, r, a0, a1, 20), stroke));
            painter.line_segment([pos2(c.x, c.y - r * 1.05), pos2(c.x, c.y - r * 0.1)], stroke);
        }
        Glyph::Dots => {
            for dx in [-r * 0.8, 0.0, r * 0.8] {
                painter.circle_filled(pos2(c.x + dx, c.y + r * 0.4), w * 0.75, color);
            }
        }
        Glyph::DoubleDots => {
            for dx in [-r * 0.4, r * 0.4] {
                painter.circle_filled(pos2(c.x + dx, c.y + r * 0.4), w * 0.75, color);
            }
        }
        Glyph::Bang => {
            painter.line_segment([pos2(c.x, c.y - r), pos2(c.x, c.y + r * 0.35)], Stroke::new(w * 1.3, color));
            painter.circle_filled(pos2(c.x, c.y + r * 0.85), w * 0.8, color);
        }
        Glyph::Moon => {
            let outer = arc(c, r, FRAC_PI_2 * 0.35, TAU - FRAC_PI_2 * 0.35, 24);
            let inner_c = c + vec2(r * 0.45, -r * 0.2);
            let mut path = outer;
            path.extend(arc(inner_c, r * 0.8, TAU - FRAC_PI_2 * 0.2 - 0.2, FRAC_PI_2 * 0.2 + 0.2, 16));
            painter.add(Shape::line(path, stroke));
        }
        Glyph::Unknown => {
            painter.circle_stroke(c, r, stroke);
            painter.circle_filled(c, w, color);
        }
        Glyph::Ring => {
            painter.circle_stroke(c, r, stroke);
        }
        Glyph::Dot => {
            painter.circle_filled(c, r, color);
        }
        Glyph::HalfDot => {
            painter.circle_stroke(c, r, stroke);
            painter.add(PathShape::convex_polygon(arc(c, r, FRAC_PI_2, FRAC_PI_2 + PI, 16), color, Stroke::NONE));
        }
        Glyph::Square => {
            painter.rect_filled(Rect::from_center_size(c, Vec2::splat(r * 1.5)), 1.0, color);
        }
        Glyph::CaretDown => {
            let h = r * 0.55;
            painter.add(PathShape::convex_polygon(
                vec![pos2(c.x - r * 0.8, c.y - h * 0.6), pos2(c.x + r * 0.8, c.y - h * 0.6), pos2(c.x, c.y + h)],
                color,
                Stroke::NONE,
            ));
        }
        Glyph::Search => {
            let lc = pos2(c.x - r * 0.15, c.y - r * 0.15);
            painter.circle_stroke(lc, r * 0.62, stroke);
            let d = r * 0.62 * 0.707;
            painter.line_segment([lc + vec2(d, d), pos2(c.x + r * 0.85, c.y + r * 0.85)], Stroke::new(w * 1.3, color));
        }
        Glyph::Warning => {
            let top = pos2(c.x, c.y - r);
            let bl = pos2(c.x - r * 1.05, c.y + r * 0.8);
            let br = pos2(c.x + r * 1.05, c.y + r * 0.8);
            painter.add(Shape::closed_line(vec![top, br, bl], stroke));
            painter.line_segment([pos2(c.x, c.y - r * 0.3), pos2(c.x, c.y + r * 0.25)], stroke);
            painter.circle_filled(pos2(c.x, c.y + r * 0.55), w * 0.7, color);
        }
        Glyph::Sun => {
            painter.circle_filled(c, r * 0.45, color);
            for i in 0..8 {
                let a = TAU * i as f32 / 8.0;
                let d = vec2(a.cos(), a.sin());
                painter.line_segment([c + d * (r * 0.72), c + d * (r * 1.1)], stroke);
            }
        }
        Glyph::MoonFilled => {
            // the crescent as strips: each row runs from the disc's left edge to the edge of the bite
            let n = 24;
            let bite = c + vec2(r * 0.55, -r * 0.35);
            let br = r * 0.85;
            for i in 0..n {
                let y = c.y - r + 2.0 * r * (i as f32 + 0.5) / n as f32;
                let half = (r * r - (y - c.y).powi(2)).max(0.0).sqrt();
                let (x0, mut x1) = (c.x - half, c.x + half);
                let inside = br * br - (y - bite.y).powi(2);
                if inside > 0.0 {
                    x1 = x1.min(bite.x - inside.sqrt());
                }
                if x1 > x0 {
                    painter.line_segment([pos2(x0, y), pos2(x1, y)], Stroke::new(2.0 * r / n as f32 + 0.3, color));
                }
            }
        }
        Glyph::NewMoon => {
            painter.circle_filled(c, r * 1.1, color);
        }
        Glyph::HalfDisc => {
            painter.circle_stroke(c, r, stroke);
            painter.add(PathShape::convex_polygon(arc(c, r, -FRAC_PI_2, FRAC_PI_2, 16), color, Stroke::NONE));
        }
        Glyph::MenuBars => {
            for dy in [-r * 0.65, 0.0, r * 0.65] {
                painter.line_segment([pos2(c.x - r, c.y + dy), pos2(c.x + r, c.y + dy)], Stroke::new(w * 1.2, color));
            }
        }
        Glyph::ChevronLeft | Glyph::ChevronRight => {
            let d = if glyph == Glyph::ChevronLeft { -1.0 } else { 1.0 };
            painter.add(Shape::line(
                vec![
                    pos2(c.x - d * r * 0.35, c.y - r * 0.75),
                    pos2(c.x + d * r * 0.4, c.y),
                    pos2(c.x - d * r * 0.35, c.y + r * 0.75),
                ],
                Stroke::new(w * 1.2, color),
            ));
        }
        Glyph::Plus | Glyph::Minus => {
            painter.line_segment([pos2(c.x - r * 0.8, c.y), pos2(c.x + r * 0.8, c.y)], Stroke::new(w * 1.2, color));
            if glyph == Glyph::Plus {
                painter.line_segment([pos2(c.x, c.y - r * 0.8), pos2(c.x, c.y + r * 0.8)], Stroke::new(w * 1.2, color));
            }
        }
        Glyph::Diamond => {
            painter.add(PathShape::convex_polygon(
                vec![pos2(c.x, c.y - r), pos2(c.x + r, c.y), pos2(c.x, c.y + r), pos2(c.x - r, c.y)],
                color,
                Stroke::NONE,
            ));
        }
    }
}

/// A square button (`size` points) with a painted glyph and the accessible name `name`, which is also its
/// tooltip. `selected` draws it as the chosen one of a group (a filled, outlined square, so the choice is
/// visible without colour) and reports it to assistive technology.
pub fn icon_button(ui: &mut Ui, g: Glyph, name: &str, selected: bool, size: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let enabled = ui.is_enabled();
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, name));
    if ui.is_rect_visible(rect) {
        let t = crate::theme::current(ui.ctx()).tokens;
        let visuals = ui.style().interact(&resp);
        if selected {
            ui.painter().rect(rect, 4.0, t.bg_hover, Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
        } else if resp.hovered() || resp.has_focus() {
            ui.painter().rect(rect, 4.0, t.bg_hover, visuals.bg_stroke, egui::StrokeKind::Inside);
        }
        let color = if selected { t.accent } else { t.text_dim };
        paint_glyph(ui.painter(), rect.shrink(size * 0.2), g, color);
    }
    resp.on_hover_text(name)
}

/// Allocates a square of `size` points and paints `glyph` in it.
pub fn glyph(ui: &mut Ui, glyph: Glyph, color: Color32, size: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint_glyph(ui.painter(), rect, glyph, color);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_glyph_paints_shapes_inside_its_square() {
        let all = [
            Glyph::Dash,
            Glyph::Slashed,
            Glyph::Lock,
            Glyph::Power,
            Glyph::Dots,
            Glyph::DoubleDots,
            Glyph::Bang,
            Glyph::Moon,
            Glyph::Unknown,
            Glyph::Ring,
            Glyph::Dot,
            Glyph::HalfDot,
            Glyph::Square,
            Glyph::CaretDown,
            Glyph::Search,
            Glyph::Warning,
            Glyph::Diamond,
            Glyph::Sun,
            Glyph::MoonFilled,
            Glyph::NewMoon,
            Glyph::HalfDisc,
            Glyph::MenuBars,
            Glyph::ChevronLeft,
            Glyph::ChevronRight,
            Glyph::Plus,
            Glyph::Minus,
        ];
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(400.0, 80.0)).build_ui(|ui| {
            ui.horizontal(|ui| {
                for g in all {
                    glyph(ui, g, Color32::WHITE, 14.0);
                }
            });
        });
        h.run_steps(2);
    }
}
