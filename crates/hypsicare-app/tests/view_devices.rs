//! The Devices view inside the whole application, on demo data: reached from the rail, honest about every
//! state, and a proposed change only runs after the confirmation dialog.

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

fn open_devices() -> (Harness<'static, Shell>, Home) {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Devices").click();
    h.run_steps(3);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Devices);
    let end = Instant::now() + Duration::from_secs(8);
    while !all_texts(&h).iter().any(|t| t.contains("Demo Wi-Fi 6E adapter")) {
        assert!(Instant::now() < end, "the device list did not arrive");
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
fn the_devices_view_renders_the_demo_machine_with_the_exact_vocabulary() {
    let (mut h, _home) = open_devices();
    // wide enough for every column
    h.set_size(egui::vec2(1920.0, 1080.0));
    h.run_steps(4);
    for needle in [
        "No driver bound (3)",
        "Load failures (3)",
        "Suspected conflicts (1)",
        "Updates available (1)",
        "Address",
        "Firmware",
        "Version",
    ] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    for words in ["not present", "unsupported", "read failed"] {
        assert!(has(&h, words), "missing the state {words:?}");
    }
}

#[test]
fn unavailable_readings_are_never_shown_as_made_up_values() {
    let (h, _home) = open_devices();
    let bad: Vec<_> = all_texts(&h).into_iter().filter(|t| matches!(t.as_str(), "0" | "0 B" | "n/a" | "-")).collect();
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn apply_is_disabled_and_the_exact_command_can_be_copied() {
    let (mut h, _home) = open_devices();
    assert!(
        h.get_by_role_and_label(egui::accesskit::Role::Button, "Apply\u{2026}").accesskit_node().is_disabled(),
        "this version does not apply driver changes"
    );
    assert!(has(&h, "Hypsicare does not apply driver changes in this version."));
    assert!(has(&h, "modprobe"), "the exact command is shown");
    assert!(h.query_all_by_role_and_label(egui::accesskit::Role::Button, "Copy").count() >= 1);
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Apply\u{2026}").click();
    h.run_steps(4);
    assert!(!has(&h, "pkexec"), "no confirmation dialog opens");
    assert!(!has(&h, "Done: modprobe"), "nothing ran");
}
