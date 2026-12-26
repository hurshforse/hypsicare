//! Grabbing the model while a real run renders, on the software adapter: a click leaves the run alone, a drag
//! moves the view and marks the run, the mark survives "Reset view" and reaches the result, and such a result
//! cannot become a baseline. A stress run is used because it lasts until it is stopped.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
mod view_sweep_support;

use common::*;
use egui::accesskit::Role;
use egui::{Event, Modifiers, PointerButton, Pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::wgpu::{WgpuTestRenderer, create_render_state};
use hypsicare_app::app::{AppInit, HypsicareApp};
use hypsicare_app::headless::software_setup;
use hypsicare_app::nav::ViewId;
use hypsicare_app::state::BenchStage;
use hypsicare_app::theme::UiScale;
use std::time::{Duration, Instant};

struct State {
    init: Option<AppInit>,
    app: Option<HypsicareApp>,
}

type H = Harness<'static, State>;

/// Held by every test of this file for as long as it runs. The Vulkan loader is not safe against one thread setting up
/// an instance (which unloads the drivers that have no device) while another calls into its own device: the process
/// crashes.
static VULKAN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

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
    let _vulkan = VULKAN.lock();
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

/// How long the last frame lets the window sleep.
fn delay(h: &H) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// The shortest sleep of the next frames, which are drawn as fast as they come.
fn shortest_delay(h: &mut H) -> Duration {
    (0..30)
        .map(|_| {
            h.step();
            delay(h)
        })
        .min()
        .expect("frames")
}

/// The stage with the picture and the view buttons a real machine has, at every size; and what the picture asks
/// for while it turns and while it stands still.
#[test]
fn the_live_picture_fills_the_stage_and_rests_when_paused() {
    let _vulkan = VULKAN.lock();
    let home = Home::new(true);
    let Some(mut h) = open(&home) else { return };
    let set = |h: &mut H, stage: BenchStage, native: (f32, f32), percent: u16| {
        h.state_mut().app.as_mut().expect("built").state.bench_stage = stage;
        h.state_mut().app.as_mut().expect("built").state.scale_override = Some(UiScale::Percent(percent));
        for _ in 0..3 {
            let now = h.state().app.as_ref().expect("built").state.ui_percent;
            h.set_size(vec2(native.0, native.1) * (100.0 / f32::from(now)));
            h.run_steps(4);
        }
    };
    let mut failures = Vec::new();
    for (size, percent) in [
        ((480.0, 480.0), 100),
        ((480.0, 480.0), 200),
        ((800.0, 600.0), 100),
        ((1280.0, 800.0), 100),
        ((1280.0, 800.0), 200),
        ((1920.0, 1080.0), 100),
        ((2560.0, 1440.0), 100),
    ] {
        for stage in [BenchStage::Page, BenchStage::Expanded] {
            set(&mut h, stage, size, percent);
            let at = format!("{stage:?} {size:?} {percent} %");
            let window = h.ctx.content_rect();
            let found = view_sweep_support::defects_of(&view_sweep_support::widgets(&h.ctx), window.width());
            failures.extend(found.iter().map(|d| format!("{at}: {d}")));
            if stage == BenchStage::Expanded {
                for label in ["Run", "Reset view", "Pause rotation", "Side view", "Full screen", "Back to the page"] {
                    let r = h.get_by_role_and_label(Role::Button, label).rect();
                    if !window.contains_rect(r) {
                        failures.push(format!("{at}: {label} at {r:?} is outside {window:?}"));
                    }
                }
            }
            if let Some(dir) = std::env::var_os("HYPSI_SHOTS") {
                let name = format!("live_{stage:?}_{}x{}_{percent}.png", size.0, size.1);
                h.render().expect("render").save(std::path::PathBuf::from(dir).join(name)).expect("save");
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // the tests of the demo have a heartbeat of their own
    let tests_run = |h: &H| {
        let t = &h.state().app.as_ref().expect("built").services.tests;
        t.starting() || !t.running().is_empty()
    };
    h.state_mut().app.as_mut().expect("built").services.tests.stop_all();
    until(&mut h, "the demo's tests to stop", |h| !tests_run(h));

    // it turns on the page, and draws nothing while it stands still
    set(&mut h, BenchStage::Page, (1280.0, 800.0), 100);
    let quiet = Duration::from_millis(400);
    let page = shortest_delay(&mut h);
    assert!(page < quiet, "it turns: {page:?}");
    assert!(h.query_by_label("Pause rotation").is_some());
    button(&mut h, "Pause rotation");
    // the click counts as interaction for a moment, and messages about the stopped tests wake it when they end
    let still = (0..60).map(|_| shortest_delay(&mut h)).find(|d| *d >= quiet).unwrap_or_default();
    assert!(still >= quiet, "nothing moves, but the window is drawn every {still:?}");
}
