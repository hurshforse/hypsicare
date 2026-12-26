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
    // a renderer only when pictures are asked for
    let mut h = if std::env::var_os("HYPSICARE_SHOT_DIR").is_some() {
        let mut h = hypsicare_app::headless::harness(init, (1280.0, 720.0), true);
        assert!(hypsicare_app::headless::settle(&mut h, Duration::from_secs(10)), "the demo data did not arrive");
        h
    } else {
        settled(init)
    };
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Services").click();
    h.run_steps(3);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Services);
    let end = Instant::now() + Duration::from_secs(8);
    // a row near the top of the list: the table draws only the rows that are in sight
    while !all_texts(&h).iter().any(|t| t.contains("avahi-daemon.service")) {
        assert!(Instant::now() < end, "the unit list did not arrive");
        h.step();
        std::thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..4 {
        h.step();
    }
    (h, home)
}

/// Words that only the details of a unit have.
const DETAILS: &str = "Each action asks for confirmation";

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
    // (an empty string in the tree is the value of the empty search box)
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

/// The narrow layout: the list has the width, a bar opens the details of the selected unit, and both the
/// bar "Back to the list" and `Esc` return. With `HYPSICARE_SHOT_DIR` set the details are written as
/// pictures too.
#[test]
fn a_narrow_window_opens_the_details_and_goes_back() {
    let (mut h, _home) = open_services();
    let shots = std::env::var_os("HYPSICARE_SHOT_DIR").map(std::path::PathBuf::from);
    for (w, height) in [(480.0, 480.0), (800.0, 600.0), (480.0, 1400.0)] {
        hypsicare_app::headless::set_window_size(&mut h, (w, height));
        h.run_steps(6);
        assert!(!has(&h, DETAILS), "an automatic selection does not open the details");
        let bar = h.get_by_label("Show details: demo-indexer.service");
        bar.scroll_to_me();
        h.run_steps(3);
        h.get_by_label("Show details: demo-indexer.service").click();
        h.run_steps(6);
        assert!(has(&h, DETAILS), "{w}: the details are open");
        if let Some(dir) = &shots {
            let theme = [
                (hypsicare_app::theme::ThemePreference::Dark, "dark"),
                (hypsicare_app::theme::ThemePreference::Light, "light"),
                (hypsicare_app::theme::ThemePreference::Black, "black"),
            ];
            for (pref, name) in theme {
                let state = &mut h.state_mut().app.as_mut().expect("app").state;
                state.theme_override = Some(pref);
                state.resolve_theme();
                h.run_steps(4);
                if let Ok(img) = h.render() {
                    std::fs::create_dir_all(dir).expect("shot dir");
                    img.save(dir.join(format!("services-details-{w}x{height}-{name}.png"))).expect("save");
                }
            }
        }
        h.get_by_label("Back to the list").click();
        h.run_steps(6);
        assert!(!has(&h, DETAILS), "{w}: back on the list");
        h.get_by_label("Show details: demo-indexer.service").click();
        h.run_steps(6);
        h.key_press(egui::Key::Escape);
        h.run_steps(6);
        assert!(!has(&h, DETAILS), "{w}: Esc goes back too");
    }
}

#[test]
fn a_filter_pressed_over_the_narrow_details_shows_the_filtered_list() {
    let (mut h, _home) = open_services();
    hypsicare_app::headless::set_window_size(&mut h, (800.0, 600.0));
    h.run_steps(6);
    h.get_by_label("Show details: demo-indexer.service").click();
    h.run_steps(6);
    assert!(has(&h, DETAILS), "the details are open");
    h.get_by_label_contains("Failed (").click();
    h.run_steps(8);
    assert!(!has(&h, DETAILS), "the filter changes the list, so the list is shown");
}
