//! The metric card of the Overview: big value, sparkline, `min / avg / max` and secondary readings.

use super::chips::{caption, stat_line};
use super::graph::{GraphPoint, GraphSeries, TimeGraph, YAxis};
use super::reading::{StateHints, describe_missing, reading_label, reading_value, state_label};
use crate::theme::{self, CARD_PADDING, CARD_RADIUS};
use crate::units::{UnitPrefs, format_value};
use egui::{Color32, CornerRadius, Frame, Margin, Response, RichText, Role, Sense, Stroke, Ui, WidgetInfo};
use hypsicare_core::{Reading, Stats, Unit};

/// The value of a secondary line.
#[derive(Debug, Clone, PartialEq)]
pub enum SecondaryValue {
    /// A number with a unit.
    Number(Reading<f64>, Unit),
    /// Text (a driver version, an interface name).
    Text(Reading<String>),
}

/// A secondary reading under the big value, for example `Frequency 3.45 GHz`.
#[derive(Debug, Clone, PartialEq)]
pub struct Secondary {
    /// Label.
    pub label: String,
    /// What it shows.
    pub value: SecondaryValue,
    /// Names the thing for the tooltip of a missing value (`This machine has no ⟨thing⟩.`).
    pub thing: String,
    /// The whole text for the tooltip of a text value shown in a shortened form.
    pub hover: Option<String>,
}

impl Secondary {
    /// A numeric secondary.
    #[must_use]
    pub fn number(label: &str, value: Reading<f64>, unit: Unit) -> Self {
        Self {
            label: label.to_string(),
            value: SecondaryValue::Number(value, unit),
            thing: label.to_lowercase(),
            hover: None,
        }
    }

    /// A text secondary.
    #[must_use]
    pub fn text(label: &str, value: Reading<String>) -> Self {
        Self { label: label.to_string(), value: SecondaryValue::Text(value), thing: label.to_lowercase(), hover: None }
    }

    /// Keeps the whole text for the tooltip when the value shown is a shortened form of it.
    #[must_use]
    pub fn with_hover(mut self, full: impl Into<String>) -> Self {
        self.hover = Some(full.into());
        self
    }
}

/// A live card. Build it, then [`MetricCard::show`]; the returned response is clicked when the user opens
/// the detail graph.
pub struct MetricCard<'a> {
    title: &'a str,
    color: Color32,
    primary: Reading<f64>,
    unit: Unit,
    stats: Option<Stats>,
    spark: Vec<GraphPoint>,
    x_range: (f64, f64),
    y: YAxis,
    secondaries: Vec<Secondary>,
    footer: Option<Secondary>,
    selected: bool,
    prefs: UnitPrefs,
    gap_ms: f64,
    min_height: f32,
}

impl<'a> MetricCard<'a> {
    /// A card titled `title` in series colour `color`.
    #[must_use]
    pub fn new(title: &'a str, color: Color32, primary: Reading<f64>, unit: Unit) -> Self {
        Self {
            title,
            color,
            primary,
            unit,
            stats: None,
            spark: Vec::new(),
            x_range: (0.0, 1.0),
            y: YAxis::Auto { zero_based: true },
            secondaries: Vec::new(),
            footer: None,
            selected: false,
            prefs: UnitPrefs::default(),
            gap_ms: 5000.0,
            min_height: 0.0,
        }
    }

    /// Minimum inner height, so the cards of a row line up.
    #[must_use]
    pub fn min_height(mut self, h: f32) -> Self {
        self.min_height = h;
        self
    }

    /// Statistics over the selected range.
    #[must_use]
    pub fn stats(mut self, s: Option<Stats>) -> Self {
        self.stats = s;
        self
    }

    /// The sparkline samples and the visible time range.
    #[must_use]
    pub fn spark(mut self, points: Vec<GraphPoint>, x_range: (f64, f64), gap_ms: f64) -> Self {
        self.spark = points;
        self.x_range = x_range;
        self.gap_ms = gap_ms;
        self
    }

    /// Vertical axis of the sparkline.
    #[must_use]
    pub fn y_axis(mut self, y: YAxis) -> Self {
        self.y = y;
        self
    }

    /// Secondary readings.
    #[must_use]
    pub fn secondaries(mut self, s: Vec<Secondary>) -> Self {
        self.secondaries = s;
        self
    }

    /// A caption line at the bottom (for example the GPU driver version), drawn like a secondary reading but
    /// in the caption size.
    #[must_use]
    pub fn footer(mut self, f: Option<Secondary>) -> Self {
        self.footer = f;
        self
    }

    /// Highlights the card as the expanded one.
    #[must_use]
    pub fn selected(mut self, s: bool) -> Self {
        self.selected = s;
        self
    }

    /// Display preferences.
    #[must_use]
    pub fn prefs(mut self, p: UnitPrefs) -> Self {
        self.prefs = p;
        self
    }

    /// Draws the card.
    pub fn show(self, ui: &mut Ui) -> Response {
        let th = theme::current(ui.ctx());
        let t = th.tokens;
        let stroke = if self.selected { Stroke::new(1.5, t.accent) } else { Stroke::new(1.0, t.line) };
        let width = ui.available_width();
        let inner = Frame::new()
            .fill(t.bg_raised)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .inner_margin(Margin::same(CARD_PADDING as i8))
            .show(ui, |ui| {
                // the selected card's outline is thicker: the card must still be as wide as its column
                ui.set_width(width - 2.0 * CARD_PADDING - 2.0 * stroke.width);
                ui.set_min_height(self.min_height);
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                    ui.painter().rect_filled(r, 2.0, self.color);
                    ui.label(RichText::new(self.title).color(t.text_dim).strong());
                });
                match &self.primary {
                    Reading::Value(v) => {
                        ui.label(
                            RichText::new(format_value(self.unit, *v, self.prefs)).monospace().size(26.0).color(t.text),
                        );
                    }
                    Reading::Unavailable(m) => {
                        state_label(ui, &describe_missing(m, &StateHints::thing(&self.title.to_lowercase())));
                    }
                }
                let series = [GraphSeries::new(self.title, self.color, self.unit, self.spark.clone()).filled()];
                TimeGraph::new(("spark", self.title), "sparkline", &series, self.x_range)
                    .height(44.0)
                    .axes(false)
                    .interactive(false)
                    .y_axis(self.y)
                    .gap_threshold_ms(self.gap_ms)
                    .prefs(self.prefs)
                    .show(ui);
                stat_line(ui, self.stats.as_ref(), self.unit, self.prefs);
                ui.add_space(theme::SPACE);
                // what a text value may take: the card's inner width less the widest label and the column gap
                let font = egui::FontId::proportional(theme::SIZE_CAPTION);
                let label_column = self.secondaries.iter().fold(0.0_f32, |w, s| {
                    ui.fonts_mut(|f| w.max(f.layout_no_wrap(s.label.clone(), font.clone(), t.text_dim).size().x))
                });
                let text_room = (ui.available_width() - label_column - 13.0).max(60.0);
                egui::Grid::new(("secondaries", self.title))
                    .num_columns(2)
                    .min_row_height(22.0)
                    .spacing([12.0, 2.0])
                    .show(ui, |ui| {
                        for s in &self.secondaries {
                            ui.label(RichText::new(&s.label).size(theme::SIZE_CAPTION).color(t.text_dim));
                            let hints = StateHints::thing(&s.thing);
                            match &s.value {
                                SecondaryValue::Number(r, u) => {
                                    reading_value(ui, r, *u, self.prefs, &hints);
                                }
                                SecondaryValue::Text(r) => {
                                    // a long value (a package name, a dated event line) is cut with an ellipsis
                                    // and kept whole in the tooltip: the card never grows past its column
                                    ui.scope(|ui| {
                                        ui.set_max_width(text_room);
                                        match r {
                                            Reading::Value(v) => {
                                                let full = super::chips::sanitize_inline(v, 200);
                                                ui.add(
                                                    egui::Label::new(RichText::new(&full).monospace().color(t.text))
                                                        .truncate()
                                                        // one tooltip, not the label's own as well
                                                        .show_tooltip_when_elided(false),
                                                )
                                                .on_hover_text(s.hover.clone().unwrap_or(full));
                                            }
                                            Reading::Unavailable(_) => {
                                                reading_label(ui, r, &hints, Clone::clone);
                                            }
                                        }
                                    });
                                }
                            }
                            ui.end_row();
                        }
                    });
                if let Some(f) = &self.footer {
                    ui.horizontal_wrapped(|ui| {
                        caption(ui, format!("{}:", f.label));
                        let hints = StateHints::thing(&f.thing);
                        match &f.value {
                            SecondaryValue::Number(r, u) => {
                                reading_value(ui, r, *u, self.prefs, &hints);
                            }
                            SecondaryValue::Text(r) => {
                                reading_label(ui, r, &hints, |s| super::chips::sanitize_inline(s, 80));
                            }
                        }
                    });
                }
            });
        let rect = inner.response.rect;
        let resp = ui.interact(rect, inner.response.id.with("click"), Sense::click());
        let title = self.title.to_string();
        resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{title} card")));
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() || resp.has_focus() {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(CARD_RADIUS),
                Stroke::new(2.0, t.accent),
                egui::StrokeKind::Inside,
            );
        }
        resp
    }
}
