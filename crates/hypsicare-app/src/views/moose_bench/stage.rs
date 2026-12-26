//! The stage: the picture of Hypsi Bench as large as the window or the screen allows, with one control strip
//! under it. The figures stay off the picture, as on the page.
//!
//! The shell decides what the mode is ([`BenchStage`]), draws no bars around it and handles `F11` and `Esc`
//! (`HypsicareApp::stage_keys`); this file draws it. In full screen with no run the strip lies over the bottom
//! of the picture and hides, with the pointer, once nothing has happened for [`HIDE_AFTER`] seconds.

use super::tap::TapState;
use super::{Drawn, MooseBenchView, PictureState, Surround, hint_line, phase_text, score_reading, temperature};
use crate::state::BenchStage;
use crate::theme;
use crate::views::ViewCtx;
use crate::widgets::toast::keep_bottom_clear;
use crate::widgets::{
    StateHints, caption, chip, describe_missing, sanitize_inline, state_label, text_width, verdict_chip_short,
    verdict_text,
};
use egui::{Align, Layout, Rect, RichText, Stroke, Ui, UiBuilder, Vec2, pos2, vec2};
use hypsicare_core::{GPU_LIMIT_NOT_ENFORCED, Reading, view_was_moved};
use hypsicare_gpu::bench::PAUSED_NOTE;

/// Seconds without the pointer or a key after which the strip of an idle full screen hides.
const HIDE_AFTER: f64 = 3.0;
/// Seconds it takes to fade.
const FADE: f32 = 0.2;
/// The shape of the picture.
const ASPECT: f32 = 16.0 / 9.0;
/// The picture keeps at least this height above the strip.
const PICTURE_LEAST: f32 = 80.0;
/// Margins of the strip.
const PAD: Vec2 = vec2(12.0, 6.0);
/// Added between two groups of figures.
const GROUP_GAP: f32 = 8.0;
/// The height taken for the strip before it was first drawn.
const FIRST_GUESS: f32 = 76.0;
/// From this width everything is in one row.
const ONE_ROW_FROM: f32 = 1560.0;
/// From this width the figures are in the row of Run / Stop.
const FIGURES_BESIDE_FROM: f32 = 1100.0;
/// From this width the exits are at the right of the row of Run / Stop; under it everything wraps.
const EXITS_RIGHT_FROM: f32 = 400.0;

/// What the stage remembers between frames.
#[derive(Debug, Default)]
pub struct StageState {
    /// The mode it was drawn in last.
    mode: BenchStage,
    /// When the pointer moved or a key was pressed last (egui time).
    active_at: f64,
    /// For this width, and with or without a run: the height the strip took.
    height: Option<((i32, bool), f32)>,
    /// A run finished here: the strip shows its result.
    result: bool,
    /// Nobody was here since it finished, so the strip waits with it.
    unseen: bool,
    /// The keyboard focus was in the strip.
    focus_in_strip: bool,
}

impl StageState {
    /// A run finished on the stage.
    pub fn show_result(&mut self) {
        (self.result, self.unseen) = (true, true);
    }

    /// A new run makes the result an old one.
    pub fn forget_result(&mut self) {
        (self.result, self.unseen) = (false, false);
    }
}

/// "Expand" and "Full screen", beside the view buttons of the page.
pub fn page_buttons(ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
    if ui.button("Expand").on_hover_text("Fills this window with the picture. Esc goes back to the page.").clicked() {
        go(ui, ctx, BenchStage::Expanded);
    }
    let tip = "Fills the screen with the picture (F11). Esc goes back.";
    if ui.button("Full screen").on_hover_text(tip).clicked() {
        go(ui, ctx, BenchStage::Page.toggle_full_screen());
    }
}

fn full_screen_label(mode: BenchStage) -> &'static str {
    if mode.full_screen() { "Exit full screen" } else { "Full screen" }
}

const BACK_LABEL: &str = "Back to the page";

/// The width of [`stage_exits`].
fn exits_width(ui: &Ui, ctx: &ViewCtx<'_>) -> f32 {
    let text = |s: &str| text_width(ui, s, &egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.x;
    text(full_screen_label(ctx.state.stage())) + ui.spacing().item_spacing.x + text(BACK_LABEL)
}

/// In and out of full screen, and back to the page.
fn stage_exits(ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
    let mode = ctx.state.stage();
    let tip = if mode.full_screen() { "Back to the window (F11 or Esc)." } else { "Fills the screen (F11)." };
    if ui.button(full_screen_label(mode)).on_hover_text(tip).clicked() {
        go(ui, ctx, mode.toggle_full_screen());
    }
    let tip = if mode.back().on() {
        "Shows the settings and the result again."
    } else {
        "Shows the settings and the result again (Esc)."
    };
    if ui.button(BACK_LABEL).on_hover_text(tip).clicked() {
        go(ui, ctx, BenchStage::Page);
    }
}

/// The hint in what is left of a row, less `keep` points; the whole of it is in the tooltip.
fn one_line_hint(ui: &mut Ui, ctx: &ViewCtx<'_>, drawn: &Drawn, keep: f32) {
    let room = ui.available_width() - keep;
    if room < 120.0 {
        return;
    }
    let hint = sanitize_inline(&drawn.state.hint(), 200);
    let t = ctx.tokens();
    let color = if drawn.state == PictureState::Moved { t.warn } else { t.text_faint };
    let text = RichText::new(&hint).size(theme::SIZE_CAPTION).color(color);
    let size = vec2(room.min(text_width(ui, &hint, &egui::TextStyle::Small) + 4.0), theme::BUTTON_HEIGHT);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.add(egui::Label::new(text).truncate()).on_hover_text(hint);
    });
}

/// Starts a new row if a chip with this text does not fit in the rest of a wrapping one, where it would break its
/// words instead of moving down.
fn whole_chip(ui: &mut Ui, text: &str) {
    let width = text_width(ui, text, &egui::TextStyle::Small) + 26.0;
    if ui.available_size_before_wrap().x < width {
        ui.end_row();
    }
}

fn go(ui: &Ui, ctx: &mut ViewCtx<'_>, stage: BenchStage) {
    ctx.state.bench_stage = stage;
    ui.ctx().request_repaint();
}

/// The largest 16:9 rectangle in the middle of `room`.
fn picture_in(room: Rect) -> Rect {
    let height = (room.width() / ASPECT).min(room.height());
    Rect::from_center_size(room.center(), vec2(height * ASPECT, height))
}

/// The user did something: moved or pressed the pointer, turned the wheel or pressed a key.
fn anybody_there(ui: &Ui) -> bool {
    ui.input(|i| {
        i.pointer.delta() != Vec2::ZERO
            || i.pointer.any_down()
            || i.smooth_scroll_delta != Vec2::ZERO
            || i.events.iter().any(|e| {
                matches!(e, egui::Event::Key { pressed: true, .. } | egui::Event::Text(_) | egui::Event::Touch { .. })
            })
    })
}

impl MooseBenchView {
    /// Draws the picture over the whole of `ui`, with its strip.
    pub(super) fn stage(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, tap: Option<&TapState>) {
        // both are about the page
        self.scroll_to_picture = false;
        self.picture_hidden = false;
        let full = ui.max_rect();
        let mode = ctx.state.stage();
        let running = tap.is_some();
        let now = ui.input(|i| i.time);
        if anybody_there(ui) || self.stage.mode != mode {
            self.stage.active_at = now;
            self.stage.unseen &= self.stage.mode != mode;
        }
        self.stage.mode = mode;

        // the figures of a run are always in sight, and never on the picture
        let docked = running || !mode.full_screen();
        let hide_in = HIDE_AFTER - (now - self.stage.active_at);
        let dialog = ui.memory(|m| m.top_modal_layer().is_some()) || egui::Popup::is_any_open(ui.ctx());
        let shown = docked || hide_in > 0.0 || self.stage.focus_in_strip || self.stage.unseen || dialog;
        if !docked && hide_in > 0.0 {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(hide_in));
        }
        let fade = ui.ctx().animate_bool_with_time(ui.scope_id().with("strip"), shown, if shown { 0.0 } else { FADE });
        let fade = if shown { 1.0 } else { fade };

        let key = (full.width().round() as i32, running);
        let known = self.stage.height.filter(|(k, _)| *k == key).map(|(_, h)| h);
        let height = known.unwrap_or(FIRST_GUESS).min(full.height() - PICTURE_LEAST);
        let strip = Rect::from_min_max(pos2(full.min.x, full.max.y - height), full.max);
        let room = if docked { Rect::from_min_max(full.min, pos2(full.max.x, strip.min.y)) } else { full };
        let place = picture_in(room);
        let surround = Surround::Stage { bare: !shown };
        let drawn =
            ui.scope_builder(UiBuilder::new().max_rect(place), |ui| self.picture(ui, ctx, place.height(), surround));
        let drawn = drawn.inner;

        self.stage.focus_in_strip = false;
        if fade <= 0.0 {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
            keep_bottom_clear(ui.ctx(), 0.0);
            return;
        }
        keep_bottom_clear(ui.ctx(), strip.height());
        let t = ctx.tokens();
        let inner = strip.shrink2(PAD);
        let used = ui.scope_builder(UiBuilder::new().max_rect(inner), |ui| {
            ui.set_opacity(fade);
            // the ground takes what falls between the buttons, which would turn the model otherwise; the keyboard
            // does not stop at it
            ui.interact(strip, ui.scope_id().with("ground"), egui::Sense::CLICK | egui::Sense::DRAG);
            ui.painter().rect_filled(strip, 0.0, t.bg_panel);
            ui.painter().hline(strip.x_range(), strip.min.y, Stroke::new(1.0, t.line));
            self.strip(ui, ctx, &drawn, tap);
            ui.min_rect().height()
        });
        let wanted = used.inner + 2.0 * PAD.y;
        // a docked strip only grows, so that the picture does not change size with every figure
        let most = known.filter(|_| docked).map_or(wanted, |k| k.max(wanted));
        if known.is_none_or(|k| (k - most).abs() > 0.5) {
            self.stage.height = Some((key, most));
            ui.ctx().request_repaint();
        }
        let focus = ui.memory(|m| m.focused()).and_then(|id| ui.ctx().read_response(id));
        self.stage.focus_in_strip = focus.is_some_and(|r| strip.contains_rect(r.rect));
    }

    fn strip(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, drawn: &Drawn, tap: Option<&TapState>) {
        let width = ui.available_width();
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        // Run / Stop and the exits come first, whatever has to wrap below them
        if width < EXITS_RIGHT_FROM {
            ui.horizontal_wrapped(|ui| {
                self.main_button(ui, ctx, tap.is_some());
                stage_exits(ui, ctx);
            });
        } else {
            ui.horizontal(|ui| {
                self.main_button(ui, ctx, tap.is_some());
                let exits = exits_width(ui, ctx);
                if width >= FIGURES_BESIDE_FROM {
                    ui.add_space(4.0);
                    self.figures(ui, ctx, tap, 220.0);
                }
                if width >= ONE_ROW_FROM {
                    ui.separator();
                    self.picture_tools(ui, drawn);
                    one_line_hint(ui, ctx, drawn, exits + 16.0);
                }
                // not a right-to-left layout: the keyboard goes through the buttons in the order they are made
                ui.add_space((ui.available_width() - exits).max(0.0));
                stage_exits(ui, ctx);
            });
        }
        if width < FIGURES_BESIDE_FROM {
            ui.horizontal_wrapped(|ui| self.figures(ui, ctx, tap, width.min(260.0)));
        }
        if tap.is_none() {
            self.warnings(ui, ctx);
        }
        if width >= ONE_ROW_FROM {
            return;
        }
        if width >= FIGURES_BESIDE_FROM {
            ui.horizontal(|ui| {
                self.picture_tools(ui, drawn);
                one_line_hint(ui, ctx, drawn, 0.0);
            });
        } else {
            if self.has_tools(drawn) {
                ui.horizontal_wrapped(|ui| self.picture_tools(ui, drawn));
            }
            hint_line(ui, &ctx.tokens(), &drawn.state);
        }
    }

    fn main_button(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, running: bool) {
        if running {
            self.stop_button(ui, ctx, vec2(88.0, theme::BUTTON_HEIGHT));
        } else {
            let blocked = self.backend.as_ref().and_then(|b| b.blocked());
            self.run_button(ui, ctx, blocked.as_ref());
        }
    }

    /// The run's progress and figures; the result of the run that finished here; or what Run would start.
    fn figures(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, tap: Option<&TapState>, bar: f32) {
        let t = ctx.tokens();
        if let Some(s) = tap {
            let phase = sanitize_inline(&phase_text(&s.phase), 40);
            match s.fraction {
                Some(f) => {
                    let text = format!("{phase} \u{b7} {:.0} %", f * 100.0);
                    ui.add(egui::ProgressBar::new(f).desired_width(bar).fill(t.progress_fill(t.accent)).text(text));
                }
                None => {
                    ui.add(crate::widgets::spinner_sized(16.0));
                    ui.label(phase);
                }
            }
            if let Some(last) = s.samples.last() {
                // a fixed number of digits: what follows holds still
                ui.label(RichText::new(format!("{:>4.0} FPS", last.fps)).monospace().size(18.0).color(t.text));
                ui.label(RichText::new(format!("{:>6.2} ms per frame", last.frame_ms)).monospace().color(t.text));
            } else {
                caption(ui, "waiting for the first frames");
            }
            ui.add_space(GROUP_GAP);
            temperature(ui, ctx, "GPU");
        } else if self.stage.result && self.card.is_some() {
            self.result_line(ui, ctx);
        } else {
            match self.backend.as_ref().and_then(|b| b.blocked()) {
                Some(m) => {
                    state_label(ui, &describe_missing(&m, &StateHints::thing("graphics device")))
                        .on_hover_text(sanitize_inline(&m.detail, 200));
                }
                None => {
                    caption(ui, self.what_runs());
                }
            }
            ui.add_space(GROUP_GAP);
            temperature(ui, ctx, "GPU");
        }
    }

    /// What the result card warns of, in a row of its own: a run that nothing guarded, or whose frame rates do not
    /// count, must not read as a clean one.
    fn warnings(&self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let Some(card) = self.card.as_ref().filter(|_| self.stage.result) else { return };
        let notes = &card.result.notes;
        let warnings: Vec<&str> = [
            (notes.iter().any(|n| n.contains(GPU_LIMIT_NOT_ENFORCED)), "Temperature limit not enforced"),
            (view_was_moved(notes), "View moved: not comparable"),
            (notes.iter().any(|n| n.starts_with(PAUSED_NOTE)), "Window resized: lows include pauses"),
        ]
        .into_iter()
        .filter_map(|(applies, text)| applies.then_some(text))
        .collect();
        if warnings.is_empty() {
            return;
        }
        let color = ctx.tokens().warn;
        ui.horizontal_wrapped(|ui| {
            for text in warnings {
                whole_chip(ui, text);
                chip(ui, text, color, false);
            }
        });
    }

    /// The result of the run in one line, and the way to all of it.
    fn result_line(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let Some(card) = &self.card else { return };
        let r = &card.result;
        for (name, score) in [("Average", "Average FPS"), ("1 % low", "1% low FPS")] {
            // an integrity pass has no frame rates, and a run cut short may have none
            if let Reading::Value(v) = score_reading(r, score) {
                ui.label(RichText::new(name).size(theme::SIZE_CAPTION).color(t.text_faint));
                ui.label(RichText::new(format!("{v:.1} FPS")).monospace().size(15.0).color(t.text));
                ui.add_space(GROUP_GAP);
            }
        }
        let verdict = verdict_text(&r.verdict);
        whole_chip(ui, verdict.split(" \u{2014} ").next().unwrap_or(&verdict));
        verdict_chip_short(ui, &r.verdict);
        if ui.button("Show the result").on_hover_text("Goes back to the page, to the result card.").clicked() {
            self.scroll_to_card = true;
            go(ui, ctx, BenchStage::Page);
        }
    }
}
