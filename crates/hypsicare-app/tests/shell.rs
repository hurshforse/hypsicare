//! Navigation, shortcuts, recorder pill and the Overview, driven through the whole application.

mod common;

use common::{Home, all_texts, demo_init, init_with_recorder, settled};
use egui::{Key, Modifiers, accesskit::Role};
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::nav::{RailGroup, ViewId};
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use std::sync::Arc;

#[test]
fn rail_lists_every_view_in_design_order_with_its_title() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let h = settled(init);
    let rail_titles: Vec<&str> = RailGroup::ALL.iter().flat_map(|g| g.items().iter().map(|v| v.title())).collect();
    assert_eq!(rail_titles.len(), 19);
    // Every title is a button, and the buttons appear in rail order (top to bottom).
    let mut last_y = f32::MIN;
    for title in rail_titles {
        let node = h.get_by_role_and_label(Role::Button, title);
        let y = node.rect().min.y;
        assert!(y > last_y, "{title} is out of order");
        last_y = y;
    }
}

#[test]
fn clicking_a_rail_item_shows_that_view() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_role_and_label(Role::Button, "Processes").click();
    h.run_steps(3);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Processes);
}

#[test]
fn ctrl_number_selects_rail_groups_and_cycles() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    let current = |h: &egui_kittest::Harness<'static, hypsicare_app::headless::Shell>| {
        h.state().app.as_ref().expect("app").current_view()
    };
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(3);
    assert_eq!(current(&h), ViewId::Stability, "Ctrl+2 goes to the first item of the Test group");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(3);
    assert_eq!(current(&h), ViewId::MooseBench, "pressing it again cycles inside the group");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(3);
    assert_eq!(current(&h), ViewId::Overview);
}

#[test]
fn ctrl_f_focuses_search_and_ctrl_r_toggles_recording() {
    let home = Home::new(true);
    let rec = Arc::new(FakeRecorder::new(RecorderStatus::NotRecording));
    // the top-bar box exists where it filters something: Processes
    let mut init = init_with_recorder(&home, Arc::clone(&rec));
    init.view = Some(ViewId::Processes);
    let mut h = settled(init);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    assert!(h.query_all_by_role(Role::TextInput).any(|n| n.accesskit_node().is_focused()), "a search field has focus");
    h.key_press_modifiers(Modifiers::COMMAND, Key::R);
    h.run_steps(4);
    std::thread::sleep(std::time::Duration::from_millis(100));
    h.run_steps(4);
    assert!(rec.calls().iter().any(|c| c.contains("start")), "calls: {:?}", rec.calls());
}

#[test]
fn recorder_pill_wording_follows_the_recorder_status() {
    for (status, expect) in [
        (RecorderStatus::NotRecording, "Not recording"),
        (RecorderStatus::Unreachable { reason: "socket missing".into() }, "Recorder unreachable"),
    ] {
        let home = Home::new(true);
        let h = settled(init_with_recorder(&home, Arc::new(FakeRecorder::new(status))));
        h.get_by_label_contains(expect);
    }
    let home = Home::new(true);
    let h = settled(init_with_recorder(&home, Arc::new(FakeRecorder::recording(common::NOW_MS - 3_725_000))));
    h.get_by_label_contains("Recording 01:02:05 \u{b7} 12.4 MB");
}

#[test]
fn overview_in_demo_shows_six_cards_and_never_zero_for_unavailable() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let h = settled(init);
    for title in ["CPU", "GPU", "Memory", "VRAM", "Disk", "Network"] {
        assert!(h.query_all_by_role_and_label(Role::Label, title).count() >= 1, "card {title} missing");
    }
    // Unavailable readings are spelled out.
    for text in ["needs permission", "unsupported", "not present", "asleep"] {
        assert!(h.query_all_by_label_contains(text).count() >= 1, "state text {text:?} missing");
    }
    // ... and no label is a bare zero.
    for t in all_texts(&h) {
        let t = t.trim();
        let bare_zero = t == "0" || t.starts_with("0 ") && t.len() < 12 || t.starts_with("0.0 ");
        assert!(!bare_zero, "a bare zero is shown: {t:?}");
    }
    // The GPU driver line is there.
    assert!(h.query_all_by_label_contains("demo-driver").count() >= 1);
}

#[test]
fn clicking_a_card_expands_the_detail_graph() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    assert!(h.query_by_label_contains("CPU detail").is_none());
    h.query_all_by_role_and_label(Role::Label, "CPU").next().expect("CPU card title").click();
    h.run_steps(4);
    assert!(h.query_by_label_contains("CPU detail").is_some());
}

#[test]
fn welcome_panel_shows_until_dismissed() {
    let home = Home::new(false);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_label_contains("Welcome to Hypsicare");
    h.get_by_role_and_label(Role::Button, "Got it").click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("Welcome to Hypsicare").is_none());
}

#[test]
fn theme_switches_at_run_time_from_the_status_bar() {
    use hypsicare_app::theme::ThemeKind;
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.theme = Some(ThemeKind::Dark);
    let mut h = settled(init);
    h.get_by_role_and_label(Role::Button, "Theme: light").click();
    h.run_steps(4);
    assert_eq!(h.state().app.as_ref().expect("app").state.theme.kind, ThemeKind::Light);
    let chosen = |name: &str| h.get_by_role_and_label(Role::Button, name).accesskit_node().toggled();
    assert_eq!(chosen("Theme: light"), Some(egui::accesskit::Toggled::True));
    assert_eq!(chosen("Theme: dark"), Some(egui::accesskit::Toggled::False));
    assert_eq!(chosen("Theme: system"), Some(egui::accesskit::Toggled::False));
}

#[test]
fn previous_run_banner_can_be_opened_and_dismissed() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_label_contains("did not end cleanly");
    h.get_by_role_and_label(Role::Button, "Dismiss").click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("did not end cleanly").is_none());
}

#[test]
fn status_bar_shows_sampling_dropped_and_no_root() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let h = settled(init);
    let text = all_texts(&h).into_iter().find(|t| t.contains("sampling 1 s")).expect("the status line");
    assert!(text.contains("dropped 0") && text.contains("recorder overhead"), "{text}");
}
