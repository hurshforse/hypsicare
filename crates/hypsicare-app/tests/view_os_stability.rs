//! The OS stability view inside the whole application, on demo data: grouped findings, the probe behind a
//! confirmation, and the probe going through the shell's test service (the top-bar chip).

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

fn open_view() -> (Harness<'static, Shell>, Home) {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "OS stability").click();
    h.run_steps(3);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::OsStability);
    let end = Instant::now() + Duration::from_secs(8);
    while !all_texts(&h).iter().any(|t| t.contains("New near an incident")) {
        assert!(Instant::now() < end, "the findings did not arrive");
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
fn findings_are_grouped_and_every_finding_states_its_confidence() {
    let (h, _home) = open_view();
    for needle in ["New near an incident (3)", "Repeated (2)", "Routine background (2)", "Verified", "Suspected"] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
}

#[test]
fn unavailable_readings_are_states_never_zero() {
    let (h, _home) = open_view();
    assert!(has(&h, "unsupported"));
    let bad: Vec<_> = all_texts(&h).into_iter().filter(|t| matches!(t.as_str(), "0 s" | "n/a" | "-")).collect();
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn the_probe_asks_first_and_the_cancelled_run_does_nothing() {
    let (mut h, _home) = open_view();
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Run probe\u{2026}").click();
    h.run_steps(4);
    assert!(has(&h, "Run the responsiveness probe?"));
    h.get_by_label("Cancel").click();
    h.run_steps(4);
    assert!(!has(&h, "Responsiveness probe (demo)"), "nothing is listed as running");
}
