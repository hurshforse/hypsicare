//! The Services view inside the whole application, on demo data: reached from the rail, honest about every
//! state, and any change to a service goes through the confirmation dialog first.

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

fn open_services() -> (Harness<'static, Shell>, Home) {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Services").click();
    h.run_steps(3);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Services);
    let end = Instant::now() + Duration::from_secs(8);
    while !all_texts(&h).iter().any(|t| t.contains("sshd.service")) {
        assert!(Instant::now() < end, "the unit list did not arrive");
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..4 {
        h.step();
    }
    (h, home)
}

fn has(h: &Harness<'static, Shell>, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

#[test]
fn the_services_view_renders_demo_units_with_the_exact_vocabulary() {
    let (h, _home) = open_services();
    for needle in ["Failed (2)", "Running (20)", "Enabled (22)", "demo-indexer.service", "Startup", "Restarts"] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    for words in ["unsupported", "not present", "needs permission", "read failed"] {
        assert!(has(&h, words), "missing the state {words:?}");
    }
}

#[test]
// A restart count of 0 is a real reading (the unit never restarted); sizes and times of unreadable units are states.
fn unavailable_readings_are_never_shown_as_zero() {
    let (h, _home) = open_services();
    let texts = all_texts(&h);
    // (the empty strings in the tree are the values of the two empty search boxes)
    let bad: Vec<_> = texts.iter().filter(|t| matches!(t.as_str(), "0 B" | "0 s" | "n/a" | "-")).collect();
    assert!(bad.is_empty(), "a made-up reading is shown: {bad:?}");
}

#[test]
fn a_restart_is_confirmed_with_the_exact_command_before_anything_runs() {
    let (mut h, _home) = open_services();
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Restart").click();
    h.run_steps(4);
    assert!(has(&h, "systemctl restart -- demo-indexer.service"));
    assert!(has(&h, "Hypsicare never sees the password"));
    h.get_by_label("Cancel").click();
    h.run_steps(4);
    assert!(!has(&h, "Done: systemctl restart"), "cancel must not run anything");
}
