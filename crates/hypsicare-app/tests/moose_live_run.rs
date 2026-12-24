//! Grabbing the model while a real run renders, on the software adapter: a click leaves the run alone, a drag
//! moves the view and marks the run, the mark survives "Reset view" and reaches the result, and such a result
//! cannot become a baseline. A stress run is used because it lasts until it is stopped.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use egui::accesskit::Role;
use egui::{Event, Modifiers, PointerButton, Pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::wgpu::{WgpuTestRenderer, create_render_state};
use hypsicare_app::app::{AppInit, HypsicareApp};
use hypsicare_app::headless::software_setup;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

struct State {
    init: Option<AppInit>,
    app: Option<HypsicareApp>,
}

type H = Harness<'static, State>;

fn open(home: &Home) -> Option<H> {
    let setup = software_setup();
    // the same check the other rendering tests make: without a software adapter there is nothing to test on
    let probe = hypsicare_gpu::device::create_headless_device(&hypsicare_gpu::device::AdapterSelect::Software);
    if let Err(e) = probe {
        eprintln!("no software adapter, skipping the live-run check: {e}");
        return None;
    }
    let rs = create_render_state(setup, eframe::egui_wgpu::RendererOptions::PREDICTABLE);
    let mut init = realistic_init(home, "proc");
    init.view = Some(ViewId::MooseBench);
    init.render_state = Some(rs.clone());
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 900.0))
        .with_step_dt(1.0 / 60.0)
        .allow_missing_glyphs()
        .renderer(WgpuTestRenderer::from_render_state(rs))
        .build_ui_state(
            |ui, s: &mut State| {
                if s.app.is_none() {
                    s.app = Some(HypsicareApp::new(ui.ctx(), s.init.take().expect("built once")));
                }
                s.app.as_mut().expect("built").show(ui);
            },
            State { init: Some(init), app: None },
        );
    until(&mut h, "the live preview", |h| preview(h).1 == "Preview (LIVE)");
    Some(h)
}

/// Steps until `done`, for at most three minutes (the software adapter is slow on a busy machine).
fn until(h: &mut H, what: &str, done: impl Fn(&H) -> bool) {
    let end = Instant::now() + Duration::from_secs(180);
    while Instant::now() < end {
        h.step();
        if done(h) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let labels: Vec<String> =
        h.query_all(egui_kittest::kittest::By::new()).filter_map(|n| n.accesskit_node().label()).collect();
    panic!("timed out waiting for {what}: {labels:#?}");
}

/// Steps for a while, to give something that must not happen the time to happen.
fn a_while(h: &mut H) {
    for _ in 0..20 {
        h.step();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The picture's rectangle and name; empty until the page is drawn.
fn preview(h: &H) -> (egui::Rect, String) {
    let Some(n) = h.query_by_label_contains("Preview (") else { return (egui::Rect::NOTHING, String::new()) };
    let b = n.accesskit_node().bounding_box().expect("laid out");
    let rect = egui::Rect::from_min_max(Pos2::new(b.x0 as f32, b.y0 as f32), Pos2::new(b.x1 as f32, b.y1 as f32));
    (rect, n.accesskit_node().label().unwrap_or_default())
}

fn press(h: &mut H, at: Pos2, down: bool) {
    h.event(Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed: down,
        modifiers: Modifiers::NONE,
    });
    h.step();
}

fn drag(h: &mut H, by: egui::Vec2) {
    let at = preview(h).0.center();
    h.hover_at(at);
    h.step();
    press(h, at, true);
    for i in 1..=6 {
        h.hover_at(at + by * (i as f32 / 6.0));
        h.step();
        std::thread::sleep(Duration::from_millis(15));
    }
    press(h, at + by, false);
}

fn button(h: &mut H, label: &str) {
    h.get_by_role_and_label(Role::Button, label).scroll_to_me();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, label).click();
    h.run_steps(3);
}

fn disabled(h: &H, label: &str) -> bool {
    h.query_by_role_and_label(Role::Button, label).is_none_or(|n| n.accesskit_node().is_disabled())
}

#[test]
fn grabbing_the_model_during_a_run_moves_it_and_marks_the_result() {
    let home = Home::new(true);
    let Some(mut h) = open(&home) else { return };
    button(&mut h, "720p");
    h.get_by_label("Stress").click();
    h.run_steps(4);
    button(&mut h, "Run");
    button(&mut h, "Start stress test");
    until(&mut h, "the run's picture to take input", |h| preview(h).1.contains("RUN") && !disabled(h, "Reset view"));
    h.run_steps(3);

    let at = preview(&h).0.center();
    h.hover_at(at);
    h.step();
    press(&mut h, at, true);
    press(&mut h, at, false);
    a_while(&mut h);
    assert!(!preview(&h).1.contains("MOVED"), "a click is not a move: {}", preview(&h).1);

    drag(&mut h, vec2(200.0, 60.0));
    until(&mut h, "the moved mark", |h| preview(h).1.contains("VIEW MOVED"));

    button(&mut h, "Reset view");
    a_while(&mut h);
    assert!(preview(&h).1.contains("VIEW MOVED"), "a reset does not undo the mark: {}", preview(&h).1);

    button(&mut h, "Stop");
    until(&mut h, "the result card", |h| h.query_by_label("View moved: not comparable").is_some());
    assert!(disabled(&h, "Save as baseline"));
    let app = h.state().app.as_ref().expect("built");
    let result = app.services.tests.finished().last().expect("the run finished");
    assert!(hypsicare_core::view_was_moved(&result.notes), "{:?}", result.notes);
}
