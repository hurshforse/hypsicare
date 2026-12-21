//! The Events view inside the whole application, on demo data: reached from the rail and from the evidence
//! links of other views, honest about every state, and fast with a hundred thousand events.

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

fn has(h: &Harness<'static, Shell>, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn wait_for(h: &mut Harness<'static, Shell>, what: &str, needle: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while !has(h, needle) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..4 {
        h.step();
    }
}

fn open_events() -> (Harness<'static, Shell>, Home) {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Events").click();
    h.run_steps(3);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Events);
    wait_for(&mut h, "the event table", "loaded of 120,025");
    (h, home)
}

#[test]
fn the_events_view_renders_demo_events_with_the_exact_vocabulary() {
    let (h, _home) = open_events();
    for needle in [
        "Newest first",
        "Time (UTC)",
        "Unit / component",
        "Clear filters",
        "Hardware",
        "Event density over time",
        "Incomplete: kernel ring buffer: permission denied",
    ] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
}

#[test]
// A hundred thousand events are loaded in pages and drawn as a window of rows, never all at once.
fn a_hundred_thousand_events_are_never_all_drawn() {
    let (h, _home) = open_events();
    let rows = h.query_all_by_label_contains("[demo]").count();
    assert!((10..120).contains(&rows), "{rows} rows are drawn");
}

#[test]
// A reading that is absent is shown as a state, never as a made-up zero or a dash.
fn unavailable_readings_are_never_shown_as_zero() {
    let (mut h, _home) = open_events();
    h.query_all_by_label_contains("[demo]").next().expect("a row").click();
    h.run_steps(4);
    assert!(has(&h, "Where it came from"));
    let bad: Vec<_> = all_texts(&h).into_iter().filter(|t| matches!(t.as_str(), "0 B" | "0 s" | "n/a" | "-")).collect();
    assert!(bad.is_empty(), "a made-up reading is shown: {bad:?}");
}

#[test]
fn adding_to_the_export_selection_and_showing_on_the_timeline_work_from_the_drawer() {
    let (mut h, _home) = open_events();
    h.query_all_by_label_contains("[demo]").next().expect("a row").click();
    h.run_steps(4);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Add to export selection").click();
    h.run_steps(4);
    assert!(has(&h, "In the export selection"), "the button says it is already in");
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Show on timeline").click();
    h.run_steps(4);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Timeline);
}

#[test]
// What the "Open" links of the other views do: ask the shell to open the event, which switches the view and
// leaves the target for the Events view to select.
fn opening_an_event_from_another_view_selects_it() {
    for (kind, locator, shown) in
        [("demo", "demo:2", "demo-indexer.service entered failed state"), ("kmsg", "demo:dev:3", "Where it came from")]
    {
        let home = Home::new(true);
        let (init, _clock) = demo_init(&home);
        let mut h = settled(init);
        let origin = hypsicare_core::EventOrigin::new(kind, locator);
        h.state_mut().app.as_mut().expect("app").state.open(hypsicare_app::nav::EvidenceTarget::Event(origin));
        h.run_steps(4);
        assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Events);
        wait_for(&mut h, "the selected event", "Where it came from");
        wait_for(&mut h, "its text", shown);
    }
}
