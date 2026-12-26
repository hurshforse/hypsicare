//! The window costs next to nothing while nobody uses it (UI_DESIGN principle 4): no view may keep it drawing
//! faster than the heartbeat, except where something on screen moves.
#![allow(missing_docs, clippy::unwrap_used)]

mod common;

use common::{Home, demo_init};
use egui_kittest::Harness;
use hypsicare_app::headless::{Shell, harness, settle};
use hypsicare_app::nav::ViewId;
use std::time::Duration;

/// The delay after which the frame just drawn asked for the next one.
fn next_frame(h: &Harness<'static, Shell>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// Draws frames until the last ones asked for no early next frame, and returns their shortest delay.
fn rest(h: &mut Harness<'static, Shell>) -> Duration {
    let mut shortest = Duration::ZERO;
    for _ in 0..300 {
        let mut delays = Vec::new();
        for _ in 0..8 {
            h.step();
            std::thread::sleep(Duration::from_millis(4));
            delays.push(next_frame(h));
        }
        shortest = delays.into_iter().min().unwrap_or_default();
        if shortest >= Duration::from_millis(240) {
            break;
        }
    }
    shortest
}

#[test]
fn a_view_at_rest_asks_for_no_more_than_the_heartbeat() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = harness(init, (1280.0, 800.0), false);
    assert!(settle(&mut h, Duration::from_secs(30)));
    // the demo always runs a test, which has the faster heartbeat
    let running = |h: &Harness<'static, Shell>| {
        let t = &h.state().app.as_ref().unwrap().services.tests;
        t.starting() || !t.running().is_empty()
    };
    assert!(running(&h));
    assert_eq!(rest(&mut h), Duration::from_millis(250));
    h.state_mut().app.as_mut().unwrap().services.tests.stop_all();
    for _ in 0..500 {
        if !running(&h) {
            break;
        }
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!running(&h), "the demo's tests stop");
    let mut bad = Vec::new();
    for v in ViewId::ALL {
        h.state_mut().app.as_mut().unwrap().state.navigate(v);
        let d = rest(&mut h);
        println!("{v:?}: {d:?}");
        if d < Duration::from_millis(490) {
            bad.push((v, d));
        }
    }
    assert!(bad.is_empty(), "these views keep the window drawing: {bad:?}");
}

/// Lets the app tick as `eframe` does without a frame, and returns the delays it asked for. `occluded` is what
/// the window system says about the window: nothing at all on Wayland.
fn tick(h: &mut Harness<'static, Shell>, occluded: Option<bool>) -> Vec<Duration> {
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&asked);
    let ctx = egui::Context::default();
    ctx.set_request_repaint_callback(move |i| log.lock().unwrap().push(i.delay));
    let window = egui::ViewportInfo { occluded, minimized: Some(false), ..Default::default() };
    let input =
        egui::RawInput { viewports: [(egui::ViewportId::ROOT, window)].into_iter().collect(), ..Default::default() };
    // a new context wants its own first frame at once
    let _ = ctx.run_logic(&input, |_| ());
    asked.lock().unwrap().clear();
    let app = h.state_mut().app.as_mut().unwrap();
    let _ = ctx.run_logic(&input, |ctx| app.while_hidden(ctx));
    asked.lock().unwrap().clone()
}

#[test]
fn a_hidden_window_still_takes_its_samples_and_its_finished_tests() {
    // Wayland never says that a window is hidden; it only stops asking for frames
    for hidden in [Some(true), None] {
        let home = Home::new(true);
        let (init, _clock) = demo_init(&home);
        let mut h = harness(init, (1280.0, 800.0), false);
        assert!(settle(&mut h, Duration::from_secs(30)));
        let seen = tick(&mut h, Some(false));
        assert!(seen.is_empty(), "a window that is seen has its frames, but this asked for {seen:?}");
        let running = |h: &Harness<'static, Shell>| h.state().app.as_ref().unwrap().services.tests.running().len();
        assert!(running(&h) > 0);
        h.state_mut().app.as_mut().unwrap().services.tests.stop_all();
        // no frame is drawn from here on
        for _ in 0..500 {
            assert_eq!(tick(&mut h, hidden), [Duration::from_secs(1)], "occluded: {hidden:?}");
            if running(&h) == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(running(&h), 0, "occluded: {hidden:?}: the end of the tests was taken over without a frame");
    }
}
