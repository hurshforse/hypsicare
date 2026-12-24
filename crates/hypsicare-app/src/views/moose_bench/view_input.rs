//! Grabbing and moving the model with the pointer, the wheel and the keyboard.
//!
//! [`ViewController`] turns what happens on the preview into a [`ViewTarget`] and publishes it through a
//! [`ViewHandle`]. It holds no GPU resources, so tests drive it without a device.
//!
//! A moved view makes a timed run's score not comparable, so nothing here counts an accident: a click or a
//! still press changes nothing, and a plain wheel scrolls the page unless the preview was clicked first.

use egui::{CursorIcon, EventFilter, Key, PointerButton, Rect, Response, Ui, Vec2, vec2};
use hypsicare_gpu::moose::scene::{CAMERA_EYE, CAMERA_TARGET, camera_tan_half_fov};
use hypsicare_gpu::moose::view::{ViewHandle, ViewTarget};
use std::f32::consts::{PI, TAU};

/// How far a released drag coasts: this many seconds of the pointer's last speed.
const THROW_SECONDS: f32 = 0.30;
/// A pointer that rested this long before the release throws nothing.
const THROW_STALE_SECONDS: f64 = 0.1;
/// Longest throw, in points.
const THROW_LIMIT: f32 = 200.0;
/// Turn for a drag across the whole picture (rad).
const YAW_PER_WIDTH: f32 = 1.5 * PI;
/// Pitch for a drag over the whole height of the picture (rad).
const PITCH_PER_HEIGHT: f32 = TAU / 3.0;
/// Orbit speed of the arrow keys (rad/s).
const KEY_TURN: f32 = PI / 3.0;
/// Pan speed of Shift and the arrow keys (m/s at no zoom).
const KEY_PAN: f32 = 0.6;
/// One press of `+` or `-`, as log2 of the magnification.
pub const ZOOM_STEP: f32 = 0.2;
/// Wheel travel in points that doubles the magnification.
const WHEEL_POINTS_PER_DOUBLING: f32 = 200.0;

/// The close-up of the shoulder feathers.
const DETAIL: ViewTarget = ViewTarget { yaw: 0.0, pitch: 0.0, zoom: 1.4, pan: [0.45, 0.04], held: false, home: false };

#[derive(Debug, Clone, Copy)]
struct Drag {
    pan: bool,
    /// Pointer speed in points per second.
    velocity: Vec2,
    /// Time of the last movement; `None` while the press has not moved.
    moved_at: Option<f64>,
}

/// The view the user is asking for, built up from their input.
#[derive(Debug, Default)]
pub struct ViewController {
    target: ViewTarget,
    drag: Option<Drag>,
    detail: bool,
}

impl ViewController {
    /// The feather close-up is what is being shown.
    #[must_use]
    pub fn detail(&self) -> bool {
        self.detail
    }

    fn publish(&mut self, handle: &ViewHandle) {
        self.target = self.target.limited();
        handle.set(self.target);
    }

    /// Any movement leaves the reset and the close-up behind.
    fn touch(&mut self) {
        self.target.home = false;
        self.detail = false;
    }

    /// Back to the fixed benchmark view.
    pub fn reset(&mut self, handle: &ViewHandle) {
        *self = Self { target: ViewTarget { home: true, ..ViewTarget::default() }, ..Self::default() };
        self.publish(handle);
    }

    /// Zooms by `step` (log2).
    pub fn zoom_by(&mut self, handle: &ViewHandle, step: f32) {
        self.touch();
        self.target.zoom += step;
        self.publish(handle);
    }

    /// Looks closely at the feathers of the shoulder.
    pub fn feather_detail(&mut self, handle: &ViewHandle) {
        *self = Self { target: DETAIL, detail: true, ..Self::default() };
        self.publish(handle);
    }

    /// Lets go of the model: for when the preview goes away in the middle of a drag.
    pub fn release(&mut self, handle: &ViewHandle) {
        self.drag = None;
        self.target.held = false;
        self.publish(handle);
    }

    /// `points` of pointer movement over a picture of size `picture`.
    fn move_by(&mut self, points: Vec2, pan: bool, picture: Rect) {
        self.touch();
        if pan {
            // One to one: the model stays under the pointer.
            let distance = (CAMERA_EYE - CAMERA_TARGET).length();
            let tan_half = camera_tan_half_fov() * (-self.target.zoom).exp2();
            let metres = 2.0 * distance * tan_half / picture.height().max(1.0);
            self.target.pan[0] -= points.x * metres;
            self.target.pan[1] += points.y * metres;
        } else {
            let finer = (-0.5 * self.target.zoom).exp2();
            self.target.yaw += YAW_PER_WIDTH * points.x / picture.width().max(1.0) * finer;
            self.target.pitch += PITCH_PER_HEIGHT * points.y / picture.height().max(1.0) * finer;
        }
        self.target = self.target.limited();
    }

    /// Reads this frame's input on `area` (sensing clicks and drags), whose picture occupies `picture`.
    /// Call it inside the scroll area that holds the preview: the wheel is taken before the page sees it.
    pub fn input(&mut self, ui: &mut Ui, area: &Response, picture: Rect, handle: &ViewHandle) {
        if area.clicked() {
            area.request_focus();
        }
        if area.clicked_elsewhere() {
            area.surrender_focus();
        }
        if area.double_clicked() {
            self.reset(handle);
        }
        self.pointer(ui, area, picture);
        self.wheel(ui, area);
        if area.has_focus() {
            self.keys(ui, area, handle);
        }
        // A reset is already published; this publishes drags, wheel and keys, and ignores no change.
        self.publish(handle);
        if area.hovered() || self.drag.is_some() {
            ui.ctx().set_cursor_icon(match self.drag {
                Some(d) if d.pan => CursorIcon::Move,
                Some(_) => CursorIcon::Grabbing,
                None => CursorIcon::Grab,
            });
        }
    }

    fn pointer(&mut self, ui: &Ui, area: &Response, picture: Rect) {
        let (now, dt, shift) = ui.input(|i| (i.time, i.stable_dt.clamp(1.0 / 240.0, 0.1), i.modifiers.shift));
        if area.drag_started() {
            let pan = shift || area.dragged_by(PointerButton::Secondary) || area.dragged_by(PointerButton::Middle);
            self.drag = Some(Drag { pan, velocity: Vec2::ZERO, moved_at: None });
        }
        let Some(mut drag) = self.drag else { return };
        if area.dragged() {
            let delta = area.drag_delta();
            if delta != Vec2::ZERO {
                self.move_by(delta, drag.pan, picture);
                // Held only once it moved: a long still press must not stop the turntable.
                self.target.held = true;
                drag.velocity = drag.velocity * 0.5 + delta / dt * 0.5;
                drag.moved_at = Some(now);
            }
            self.drag = Some(drag);
        } else {
            // Released, or the drag was lost (the widget was disabled, a dialog opened).
            if area.drag_stopped() && drag.moved_at.is_some_and(|t| now - t <= THROW_STALE_SECONDS) {
                let throw = drag.velocity * THROW_SECONDS;
                let length = throw.length();
                self.move_by(throw * (THROW_LIMIT / length.max(THROW_LIMIT)), drag.pan, picture);
            }
            self.target.held = false;
            self.drag = None;
        }
    }

    fn wheel(&mut self, ui: &mut Ui, area: &Response) {
        if !area.hovered() {
            return;
        }
        // Ctrl+wheel and pinch always zoom.
        let factor = ui.input(|i| i.zoom_delta());
        if factor != 1.0 && factor > 0.0 {
            self.touch();
            self.target.zoom += factor.log2();
        } else if area.has_focus() {
            let travel = ui.input(|i| i.smooth_scroll_delta().y);
            if travel != 0.0 {
                self.touch();
                self.target.zoom += travel / WHEEL_POINTS_PER_DOUBLING;
            }
            // The scroll area around the preview reads this after its content: the page stays still.
            ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
        }
    }

    fn keys(&mut self, ui: &mut Ui, area: &Response, handle: &ViewHandle) {
        // Keep the arrows here instead of moving focus. Escape still leaves.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                area.id,
                EventFilter { horizontal_arrows: true, vertical_arrows: true, ..EventFilter::default() },
            );
        });
        let (direction, shift, zoom, home, dt) = ui.input(|i| {
            if i.modifiers.command || i.modifiers.alt {
                return (Vec2::ZERO, false, 0.0, false, 0.0);
            }
            let held = |k| if i.key_down(k) || i.key_pressed(k) { 1.0 } else { 0.0 };
            let direction =
                vec2(held(Key::ArrowRight) - held(Key::ArrowLeft), held(Key::ArrowDown) - held(Key::ArrowUp));
            let mut zoom = 0.0;
            if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
                zoom += ZOOM_STEP;
            }
            if i.key_pressed(Key::Minus) {
                zoom -= ZOOM_STEP;
            }
            let home = i.key_pressed(Key::Home) || i.key_pressed(Key::Num0);
            (direction, i.modifiers.shift, zoom, home, i.stable_dt.min(0.1))
        });
        if home {
            self.reset(handle);
            return;
        }
        if direction != Vec2::ZERO {
            self.touch();
            if shift {
                // The model moves the way the arrow points.
                let step = KEY_PAN * (-self.target.zoom).exp2() * dt;
                self.target.pan[0] -= direction.x * step;
                self.target.pan[1] += direction.y * step;
            } else {
                // Right turns like a drag to the right; up raises the camera.
                self.target.yaw += direction.x * KEY_TURN * dt;
                self.target.pitch -= direction.y * KEY_TURN * dt;
            }
            ui.ctx().request_repaint();
        }
        if zoom != 0.0 {
            self.touch();
            self.target.zoom += zoom;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, MouseWheelSource, MouseWheelUnit, Pos2, Sense, TouchPhase, pos2};
    use egui_kittest::Harness;

    struct Page {
        view: ViewController,
        handle: ViewHandle,
        /// The preview is drawn.
        shown: bool,
        /// How far the page has scrolled down.
        scroll: f32,
        rect: Rect,
        focused: bool,
    }

    fn page() -> Harness<'static, Page> {
        let state = Page {
            view: ViewController::default(),
            handle: ViewHandle::open(),
            shown: true,
            scroll: 0.0,
            rect: Rect::NOTHING,
            focused: false,
        };
        let mut h = Harness::builder().with_size(vec2(800.0, 600.0)).with_step_dt(1.0 / 60.0).build_ui_state(
            |ui, p: &mut Page| {
                let top = ui.available_rect_before_wrap().top();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    p.scroll = top - ui.cursor().top();
                    if p.shown {
                        let (rect, area) = ui.allocate_exact_size(vec2(640.0, 360.0), Sense::click_and_drag());
                        p.view.input(ui, &area, rect, &p.handle);
                        p.rect = rect;
                        p.focused = area.has_focus();
                    } else {
                        p.view.release(&p.handle);
                    }
                    ui.allocate_space(vec2(640.0, 2000.0));
                });
            },
            state,
        );
        h.run_steps(2);
        h
    }

    fn target(h: &Harness<'static, Page>) -> ViewTarget {
        h.state().handle.target()
    }

    fn centre(h: &Harness<'static, Page>) -> Pos2 {
        h.state().rect.center()
    }

    fn button(h: &mut Harness<'static, Page>, pos: Pos2, button: PointerButton, pressed: bool, m: Modifiers) {
        h.event(Event::ModifiersChanged(m));
        h.event(Event::PointerButton { pos, button, pressed, modifiers: m });
        h.run_steps(2);
    }

    fn drag(h: &mut Harness<'static, Page>, by: Vec2, which: PointerButton, m: Modifiers) {
        let from = centre(h);
        h.hover_at(from);
        h.run_steps(2);
        button(h, from, which, true, m);
        for i in 1..=4 {
            h.hover_at(from + by * (i as f32 / 4.0));
            h.run_steps(1);
        }
        // Rest before letting go, so that nothing is thrown.
        h.run_steps(20);
        button(h, from + by, which, false, m);
        h.event(Event::ModifiersChanged(Modifiers::NONE));
        h.run_steps(2);
    }

    fn click(h: &mut Harness<'static, Page>) {
        let at = centre(h);
        h.hover_at(at);
        h.run_steps(2);
        button(h, at, PointerButton::Primary, true, Modifiers::NONE);
        button(h, at, PointerButton::Primary, false, Modifiers::NONE);
        // Long enough that a later click is not a double click.
        h.run_steps(40);
    }

    fn wheel(h: &mut Harness<'static, Page>, y: f32, modifiers: Modifiers) {
        let at = centre(h);
        h.hover_at(at);
        h.run_steps(2);
        h.event(Event::ModifiersChanged(modifiers));
        h.event(Event::MouseWheel {
            unit: MouseWheelUnit::Point,
            delta: vec2(0.0, y),
            phase: TouchPhase::Move,
            source: MouseWheelSource::Wheel,
            modifiers,
        });
        h.run_steps(30);
        h.event(Event::ModifiersChanged(Modifiers::NONE));
        h.run_steps(2);
    }

    #[test]
    fn a_click_or_a_still_press_is_not_a_touch() {
        let mut h = page();
        click(&mut h);
        assert_eq!(h.state().handle.epoch(), 0);
        assert!(h.state().focused);
        // A press held long past a click counts as a drag to egui, but the pointer never moved.
        let at = centre(&h);
        button(&mut h, at, PointerButton::Primary, true, Modifiers::NONE);
        h.run_steps(120);
        button(&mut h, at, PointerButton::Primary, false, Modifiers::NONE);
        assert_eq!(h.state().handle.epoch(), 0, "{:?}", target(&h));
    }

    #[test]
    fn a_drag_turns_and_tilts_and_lets_go() {
        let mut h = page();
        drag(&mut h, vec2(160.0, 60.0), PointerButton::Primary, Modifiers::NONE);
        let t = target(&h);
        // A quarter of the width is three eighths of a half turn; egui's drag threshold may eat a little.
        assert!(t.yaw > 0.8 && t.yaw <= YAW_PER_WIDTH / 4.0 + 1e-4, "{t:?}");
        assert!(t.pitch > 0.2 && t.pitch <= PITCH_PER_HEIGHT / 6.0 + 1e-4, "{t:?}");
        assert!(!t.held && !t.home && t.zoom == 0.0 && t.pan == [0.0, 0.0], "{t:?}");
    }

    #[test]
    fn a_drag_holds_the_model_and_a_quick_release_throws_it() {
        let mut h = page();
        let from = centre(&h);
        h.hover_at(from);
        h.run_steps(2);
        button(&mut h, from, PointerButton::Primary, true, Modifiers::NONE);
        for i in 1..=4 {
            h.hover_at(from + vec2(20.0 * i as f32, 0.0));
            h.run_steps(1);
        }
        let held = target(&h);
        assert!(held.held, "{held:?}");
        h.event(Event::PointerButton {
            pos: from + vec2(80.0, 0.0),
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        h.run_steps(2);
        let thrown = target(&h);
        assert!(!thrown.held && thrown.yaw > held.yaw, "{held:?} {thrown:?}");
    }

    #[test]
    fn a_preview_that_goes_away_lets_go_of_the_model() {
        let mut h = page();
        let from = centre(&h);
        h.hover_at(from);
        h.run_steps(2);
        button(&mut h, from, PointerButton::Primary, true, Modifiers::NONE);
        h.hover_at(from + vec2(50.0, 0.0));
        h.run_steps(2);
        assert!(target(&h).held);
        h.state_mut().shown = false;
        h.run_steps(2);
        assert!(!target(&h).held);
    }

    #[test]
    fn shift_right_and_middle_drags_pan_with_the_pointer() {
        for (which, m) in [
            (PointerButton::Primary, Modifiers::SHIFT),
            (PointerButton::Secondary, Modifiers::NONE),
            (PointerButton::Middle, Modifiers::NONE),
        ] {
            let mut h = page();
            drag(&mut h, vec2(100.0, 80.0), which, m);
            let t = target(&h);
            // The point looked at moves against the drag, so the model follows the pointer.
            assert!(t.pan[0] < -0.2 && t.pan[1] > 0.15, "{which:?}: {t:?}");
            assert_eq!((t.yaw, t.pitch), (0.0, 0.0), "{which:?}");
        }
    }

    #[test]
    fn a_plain_wheel_without_focus_scrolls_the_page() {
        let mut h = page();
        wheel(&mut h, -100.0, Modifiers::NONE);
        assert_eq!(h.state().handle.epoch(), 0);
        assert!(h.state().scroll > 50.0, "{}", h.state().scroll);
    }

    #[test]
    fn a_plain_wheel_with_focus_zooms_and_keeps_the_page_still() {
        let mut h = page();
        click(&mut h);
        wheel(&mut h, 100.0, Modifiers::NONE);
        assert!(target(&h).zoom > 0.3, "{:?}", target(&h));
        let zoomed = target(&h).zoom;
        wheel(&mut h, -100.0, Modifiers::NONE);
        assert!(target(&h).zoom < zoomed, "{:?}", target(&h));
        assert_eq!(h.state().scroll, 0.0);
    }

    #[test]
    fn a_click_elsewhere_gives_the_wheel_back_to_the_page() {
        let mut h = page();
        click(&mut h);
        let below = pos2(100.0, 500.0);
        h.hover_at(below);
        button(&mut h, below, PointerButton::Primary, true, Modifiers::NONE);
        button(&mut h, below, PointerButton::Primary, false, Modifiers::NONE);
        assert!(!h.state().focused);
        wheel(&mut h, -100.0, Modifiers::NONE);
        assert_eq!(h.state().handle.epoch(), 0);
        assert!(h.state().scroll > 50.0);
    }

    #[test]
    fn ctrl_wheel_zooms_without_focus() {
        let mut h = page();
        wheel(&mut h, 60.0, Modifiers::COMMAND);
        assert!(target(&h).zoom > 0.1, "{:?}", target(&h));
        assert_eq!(h.state().scroll, 0.0);
    }

    #[test]
    fn keys_orbit_pan_zoom_reset_and_leave() {
        let mut h = page();
        h.key_press(Key::ArrowRight);
        h.run_steps(2);
        assert_eq!(h.state().handle.epoch(), 0, "keys do nothing without focus");
        click(&mut h);
        h.key_down(Key::ArrowRight);
        h.run_steps(30);
        h.key_up(Key::ArrowRight);
        h.run_steps(2);
        let t = target(&h);
        // About half a second at 60 degrees per second.
        assert!(t.yaw > 0.4 && t.yaw < 0.7, "{t:?}");
        assert!(h.state().focused, "arrows must not move the focus away");
        h.key_press(Key::ArrowUp);
        h.run_steps(2);
        assert!(target(&h).pitch > 0.0 && h.state().focused);
        h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
        h.run_steps(3);
        assert!(target(&h).pan[0] < 0.0, "{:?}", target(&h));
        h.event(Event::ModifiersChanged(Modifiers::NONE));
        h.key_press(Key::Plus);
        h.run_steps(2);
        assert!((target(&h).zoom - ZOOM_STEP).abs() < 1e-6);
        h.key_press(Key::Minus);
        h.run_steps(2);
        assert!(target(&h).zoom.abs() < 1e-6);
        for reset in [Key::Home, Key::Num0] {
            h.key_press(Key::Plus);
            h.run_steps(2);
            h.key_press(reset);
            h.run_steps(2);
            let t = target(&h);
            assert_eq!(t, ViewTarget { home: true, ..ViewTarget::default() }, "{reset:?}");
        }
        h.key_press(Key::Escape);
        h.run_steps(2);
        assert!(!h.state().focused);
    }

    #[test]
    fn a_double_click_resets() {
        let mut h = page();
        drag(&mut h, vec2(160.0, 0.0), PointerButton::Primary, Modifiers::NONE);
        h.run_steps(40);
        let at = centre(&h);
        h.hover_at(at);
        for _ in 0..2 {
            h.event(Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            });
            h.event(Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            });
        }
        h.run_steps(6);
        assert_eq!(target(&h), ViewTarget { home: true, ..ViewTarget::default() });
    }

    #[test]
    fn the_buttons_zoom_show_the_feathers_and_reset() {
        let handle = ViewHandle::open();
        let mut view = ViewController::default();
        view.zoom_by(&handle, ZOOM_STEP);
        assert!((handle.target().zoom - ZOOM_STEP).abs() < 1e-6);
        view.feather_detail(&handle);
        assert!(view.detail() && handle.target().zoom > 1.3);
        view.zoom_by(&handle, -ZOOM_STEP);
        assert!(!view.detail());
        view.reset(&handle);
        assert!(handle.target().home);
        view.zoom_by(&handle, ZOOM_STEP);
        assert!(!handle.target().home);
    }
}
