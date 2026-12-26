//! Regression tests for the first independent GUI review: the search shortcut, the Overview evidence link and
//! the recorder pill's honesty about an unknown session size.

mod common;

use common::{Home, NOW_MS, all_texts, demo_init, settled};
use egui::{Key, Modifiers, accesskit::Role};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use hypsicare_core::Reading;
use std::sync::Arc;

type H = Harness<'static, Shell>;

fn app(h: &H) -> &hypsicare_app::app::HypsicareApp {
    h.state().app.as_ref().expect("app")
}

fn open(view: ViewId) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(view);
    (settled(init), home)
}

fn text_inputs(h: &H) -> usize {
    h.query_all_by_role(Role::TextInput).count()
}

fn focused_input(h: &H) -> Option<String> {
    h.query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().is_focused())
        .map(|n| n.accesskit_node().label().unwrap_or_default().to_string())
}

#[test]
fn ctrl_f_focuses_the_search_field_of_the_view_that_has_one() {
    let (mut h, _home) = open(ViewId::Services);
    h.run_steps(6);
    assert!(focused_input(&h).is_none());
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(4);
    assert!(focused_input(&h).is_some(), "Ctrl+F put the cursor in the Services search field");
    assert!(!app(&h).state.focus_search, "the request is consumed, not left pending");
    // on a view with no search at all the request is dropped, not kept for later
    let (mut o, _h2) = open(ViewId::Overview);
    o.key_press_modifiers(Modifiers::COMMAND, Key::F);
    o.run_steps(4);
    assert!(!app(&o).state.focus_search);
    assert_eq!(text_inputs(&o), 0);
}

#[test]
fn show_on_timeline_names_the_metric_of_the_expanded_card() {
    let (mut h, _home) = open(ViewId::Overview);
    // expand the Network card, brush a selection, follow the link
    h.get_by_role_and_label(Role::Button, "Network card, download").scroll_to_me();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Network card, download").click();
    h.run_steps(4);
    h.state_mut().app.as_mut().expect("app").state.live_brush =
        Some(hypsicare_core::TimeRange::new(NOW_MS - 120_000, NOW_MS - 60_000));
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Show on timeline").scroll_to_me();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Show on timeline").click();
    h.run_steps(30);
    // the link was followed: the Timeline is shown with a network metric picked, not CPU
    assert_eq!(app(&h).current_view(), ViewId::Timeline);
    // the recording is read on a worker thread: wait for the lane, not for a number of frames
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !all_texts(&h).iter().any(|t| t.contains("receive graph")) && std::time::Instant::now() < end {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let texts = all_texts(&h);
    assert!(texts.iter().any(|t| t.contains("receive graph")), "the network lane is on the Timeline: {texts:?}");
    assert!(
        !texts.iter().any(|t| t.contains("CPU") && t.contains("graph")),
        "not the CPU lane the old code always chose"
    );
}

fn with_recorder(status: RecorderStatus) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    let mut parts = hypsicare_app::services::ServiceParts::demo(ManualClock::new(NOW_MS).as_clock());
    parts.recorder = Arc::new(FakeRecorder::new(status));
    init.parts = Some(parts);
    (settled(init), home)
}

#[test]
fn an_unknown_session_size_is_said_to_be_unknown_never_zero_bytes() {
    let (h, _home) = with_recorder(RecorderStatus::Recording {
        session: hypsicare_core::SessionId::new(NOW_MS - 5_000_000, 7),
        started_ms: NOW_MS - 5_025_000,
        bytes: Reading::not_sampled(),
        last_saved_ms: Some(NOW_MS - 3_000),
    });
    let pill = h.get_by_label_contains("size unknown");
    let label = pill.accesskit_node().label().unwrap_or_default().to_string();
    assert!(label.starts_with("Recording") && !label.contains(" 0 B "), "{label}");
}
