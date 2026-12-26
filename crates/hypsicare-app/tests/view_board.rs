//! The Board view inside the whole application, demo data, no window.

mod common;

use common::{Home, all_texts, demo_init};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_app::headless::{Shell, harness, settle};
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

fn open_board() -> (Harness<'static, Shell>, Home) {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::Board);
    let mut h = harness(init, (1280.0, 2800.0), false);
    settle(&mut h, Duration::from_secs(10));
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && h.query_all_by_label_contains("Temperatures").count() == 0 {
        h.step();
        std::thread::sleep(Duration::from_millis(15));
    }
    h.run_steps(3);
    (h, home)
}

fn has(h: &Harness<'static, Shell>, text: &str) -> bool {
    h.query_all_by_label_contains(text).count() > 0
}

#[test]
fn the_board_shows_the_disclaimer_groups_and_both_mapping_chips() {
    let (h, _home) = open_board();
    assert!(has(&h, "Evidence worth investigating \u{2014} not a certification of the board or power supply."));
    for group in ["Temperatures", "Fans", "Voltages", "Power"] {
        assert!(has(&h, group), "group {group} missing");
    }
    assert!(has(&h, "chip label"));
    assert!(has(&h, "generic input \u{2014} mapping uncertain"));
    assert!(has(&h, "Synthetic demo data"));
}

#[test]
fn every_unavailable_state_is_spelled_out_and_none_is_a_number() {
    let (h, _home) = open_board();
    for words in ["read failed", "asleep", "not present", "needs permission", "unsupported"] {
        assert!(has(&h, words), "state {words:?} is not on screen");
    }
    for t in all_texts(&h) {
        let t = t.trim();
        assert!(
            !matches!(t, "0.0 \u{b0}C" | "0 RPM" | "0.000 V" | "0.0 W"),
            "an unavailable sensor is drawn as zero: {t:?}"
        );
    }
}

#[test]
fn sparklines_come_from_the_live_histories_where_they_exist() {
    let (h, _home) = open_board();
    assert!(h.query_all_by_role_and_label(Role::Image, "sensor history").count() >= 2);
    assert!(!has(&h, "no history"), "a dash is enough for a channel without a series");
    assert_eq!(h.query_all_by_label("History").count(), 4, "one column in every table");
}

#[test]
fn aer_counters_carry_a_last_seen_time_and_an_evidence_link_that_opens_events() {
    let (mut h, _home) = open_board();
    assert!(has(&h, "UTC"));
    let link =
        h.query_all_by_role_and_label(Role::Link, "Open event (evidence link)").next().expect("an evidence link");
    link.click();
    h.run_steps(4);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Events);
}

#[test]
fn findings_are_worded_as_evidence_with_a_confidence_chip() {
    let (h, _home) = open_board();
    assert!(has(&h, "evidence worth investigating, not a verdict"));
    assert!(has(&h, "Uncertain"));
    assert!(!has(&h, "Healthy"));
    assert!(!has(&h, "PASS"));
}

#[test]
fn edac_absence_is_stated_not_hidden() {
    let (h, _home) = open_board();
    assert!(has(&h, "Memory controller errors (EDAC)"));
    assert!(
        has(&h, "says nothing about the memory"),
        "the absence explanation is shown: {:?}",
        h.query_all_by_label_contains("EDAC").count()
    );
}

/// The sensor cards keep their tables at the usual window sizes and sit side by side on a wide one.
#[test]
fn sensor_tables_stay_tables_and_pair_up_on_a_wide_window() {
    let (mut h, _home) = open_board();
    for (width, side_by_side) in [(1100.0, false), (1280.0, false), (1920.0, true)] {
        hypsicare_app::headless::set_window_size(&mut h, (width, 2800.0));
        h.run_steps(8);
        assert_eq!(h.query_all_by_label("Sensor").count(), 4, "every group is a table at {width}");
        let top = |name: &str| h.get_by_label(name).rect().min.y;
        assert_eq!((top("Temperatures") - top("Fans")).abs() < 1.0, side_by_side, "at {width}");
    }
}

#[test]
fn long_explanations_keep_a_readable_line_length_on_a_wide_window() {
    let (mut h, _home) = open_board();
    hypsicare_app::headless::set_window_size(&mut h, (1920.0, 2800.0));
    h.run_steps(8);
    let widest = h
        .query_all_by_label_contains("no EDAC memory controller is registered")
        .map(|n| n.rect().width())
        .fold(0.0_f32, f32::max);
    assert!(widest > 100.0 && widest < 600.0, "{widest}");
}
