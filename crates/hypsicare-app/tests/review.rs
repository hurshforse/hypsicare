//! Regression tests for the independent review of the shell: configuration safety, hostile text in the
//! screenshot path, wording of the frame, shortcuts, data-state wording through AccessKit and navigation.

mod common;

use common::{Home, NOW_MS, demo_init, realistic_init, settled, write_config};
use egui::{Key, Modifiers, accesskit::Role};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::{Shell, render_view};
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use hypsicare_app::theme::{Theme, ThemeKind};
use hypsicare_app::widgets::reading::describe_state;
use hypsicare_app::widgets::{DataState, StateHints, reading_value, state_label};
use hypsicare_core::{Missing, Reading, Unit};
use std::sync::Arc;
use std::time::Duration;

type H = Harness<'static, Shell>;

fn app(h: &H) -> &hypsicare_app::app::HypsicareApp {
    h.state().app.as_ref().expect("app")
}

// ---- configuration safety -------------------------------------------------------------------------

const FUTURE_CONFIG: &str =
    "theme = \"high-contrast\"\nwelcome_dismissed = true\n[recorder]\ninterval_ms = 500\ndisk_cap_mb = 2048\n";

#[test]
fn starting_the_app_never_destroys_a_config_it_could_not_fully_read() {
    let home = Home::new(false);
    write_config(&home, FUTURE_CONFIG);
    let mut h = settled(realistic_init(&home, "worker"));
    h.run_steps(10);
    std::thread::sleep(Duration::from_millis(100));
    h.run_steps(5);
    h.state_mut().app.as_mut().expect("app").shutdown();
    let table: toml::Table = std::fs::read_to_string(home.paths.config_file()).expect("read").parse().expect("toml");
    assert_eq!(table["theme"].as_str(), Some("high-contrast"), "a value from a newer version survives");
    assert_eq!(table["welcome_dismissed"].as_bool(), Some(true));
    assert_eq!(table["recorder"]["interval_ms"].as_integer(), Some(500), "the recorder section survives");
    assert_eq!(table["recorder"]["disk_cap_mb"].as_integer(), Some(2048));
}

#[test]
fn a_config_that_is_not_toml_is_never_overwritten() {
    let home = Home::new(false);
    write_config(&home, "theme = [[[ nope");
    let mut h = settled(realistic_init(&home, "worker"));
    h.run_steps(10);
    std::thread::sleep(Duration::from_millis(100));
    h.run_steps(5);
    h.state_mut().app.as_mut().expect("app").shutdown();
    assert_eq!(std::fs::read_to_string(home.paths.config_file()).expect("read"), "theme = [[[ nope");
}

/// The last change is queued as a job, and every worker can be busy with something slow when the window closes.
#[test]
fn a_setting_changed_right_before_closing_is_saved_though_no_worker_is_free() {
    let home = Home::new(false);
    write_config(&home, "theme = \"dark\"\n");
    let mut h = settled(realistic_init(&home, "worker"));
    let app = h.state_mut().app.as_mut().expect("app");
    let busy: Vec<_> = (0..8)
        .map(|_| {
            app.services.jobs.spawn("busy", |_| {
                std::thread::sleep(Duration::from_secs(8));
                Ok(())
            })
        })
        .collect();
    app.state.set_theme(ThemeKind::Black);
    h.run_steps(3);
    let app = h.state_mut().app.as_mut().expect("app");
    assert!(!app.state.settings_dirty, "the save is on its way to a worker");
    app.shutdown();
    let table: toml::Table = std::fs::read_to_string(home.paths.config_file()).expect("read").parse().expect("toml");
    assert_eq!(table["theme"].as_str(), Some("black"));
    drop(busy);
}

#[test]
fn the_theme_override_is_not_persisted() {
    let home = Home::new(false);
    write_config(&home, "theme = \"dark\"\n");
    let mut init = realistic_init(&home, "worker");
    init.theme = Some(ThemeKind::Light);
    let mut h = settled(init);
    assert_eq!(app(&h).state.theme.kind, ThemeKind::Light, "the override is in force for this run");
    h.run_steps(10);
    std::thread::sleep(Duration::from_millis(100));
    h.run_steps(5);
    h.state_mut().app.as_mut().expect("app").shutdown();
    let table: toml::Table = std::fs::read_to_string(home.paths.config_file()).expect("read").parse().expect("toml");
    assert_eq!(table["theme"].as_str(), Some("dark"));
}

#[test]
fn a_screenshot_run_leaves_the_users_config_byte_for_byte_alone() {
    let home = Home::new(false);
    write_config(&home, "theme = \"dark\"\n[recorder]\nx = 1\n");
    let before = std::fs::read(home.paths.config_file()).expect("read");
    let init = realistic_init(&home, "worker");
    let img = render_view(init, ViewId::Overview, (800, 600), Some(ThemeKind::Light)).expect("render");
    assert_eq!(img.width(), 800);
    assert_eq!(std::fs::read(home.paths.config_file()).expect("read"), before);
}

// ---- hostile text in the screenshot path ------------------------------------------------------------

#[test]
fn screenshot_survives_process_names_no_bundled_font_can_draw() {
    let home = Home::new(true);
    // CJK, emoji and a private-use character
    let init = realistic_init(&home, "\u{8fdb}\u{7a0b}-worker \u{1f980} \u{e000}");
    let img =
        render_view(init, ViewId::Overview, (1280, 720), Some(ThemeKind::Dark)).expect("renders, boxes for the glyphs");
    assert_eq!((img.width(), img.height()), (1280, 720));
}

// ---- frame wording ------------------------------------------------------------------------------------

fn with_recorder(status: RecorderStatus) -> (H, Home) {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut init = init;
    let mut parts =
        hypsicare_app::services::ServiceParts::demo(hypsicare_app::services::demo::ManualClock::new(NOW_MS).as_clock());
    parts.recorder = Arc::new(FakeRecorder::new(status));
    init.parts = Some(parts);
    (settled(init), home)
}

#[test]
fn recorder_pill_uses_the_design_wording() {
    let (h, _home) = with_recorder(RecorderStatus::NotRecording);
    h.get_by_label_contains("Not recording");
    h.get_by_role_and_label(Role::Button, "Start recording");
    let (h, _home) = with_recorder(RecorderStatus::Unreachable { reason: "socket missing".into() });
    h.get_by_label_contains("Recorder unreachable");
    assert!(h.query_by_label_contains("Recorder not running").is_none());
    let (h, _home) = with_recorder(RecorderStatus::Recording {
        session: hypsicare_core::SessionId::new(NOW_MS - 5_000_000, 7),
        started_ms: NOW_MS - 5_025_000,
        bytes: hypsicare_core::Reading::Value(12_400_000),
        last_saved_ms: Some(NOW_MS - 3_000),
    });
    h.get_by_label_contains("Recording 01:23:45 \u{b7} 11.8 MiB \u{b7} saved 3 s ago");
}

#[test]
fn banner_and_range_selector_use_the_design_wording() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let h = settled(init);
    h.get_by_role_and_label(Role::Button, "Review previous run");
    h.get_by_label_contains("range: Live \u{b7} 5 min");
}

// ---- shortcuts ----------------------------------------------------------------------------------------

#[test]
fn escape_closes_a_confirmation_dialog_and_answers_no() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    h.state_mut().app.as_mut().expect("app").state.confirm.request(hypsicare_app::widgets::ConfirmRequest {
        id: "x".into(),
        title: "Do it?".into(),
        summary: "Changes something.".into(),
        command: Some("systemctl restart foo".into()),
        password: hypsicare_app::widgets::PasswordPrompt::None,
        confirm_label: "Do it".into(),
        destructive: false,
    });
    h.run_steps(3);
    h.get_by_label_contains("systemctl restart foo");
    h.key_press(Key::Escape);
    h.run_steps(3);
    let st = &mut h.state_mut().app.as_mut().expect("app").state;
    assert!(!st.confirm.is_open());
    assert_eq!(st.confirm.take_answer("x"), Some(false));
}

#[test]
fn ctrl_period_stops_every_running_test() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    assert!(!app(&h).services.tests.running().is_empty(), "the demo has running tests");
    assert!(app(&h).services.tests.running().iter().all(|r| !r.stopping));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Period);
    h.run_steps(3);
    assert!(app(&h).services.tests.running().iter().all(|r| r.stopping), "every run was asked to stop");
}

// ---- data-state wording through AccessKit ---------------------------------------------------------------

#[test]
fn every_data_state_is_spelled_out_in_the_accessibility_tree() {
    let mut h = Harness::builder().with_size(egui::vec2(600.0, 500.0)).build_ui(|ui| {
        Theme::of(ThemeKind::Dark).apply(ui.ctx());
        let hints = StateHints { tool: Some("smartctl"), ..StateHints::default() };
        let p = hypsicare_app::units::UnitPrefs::default();
        for m in [
            Missing::new(hypsicare_core::Unavailable::NotPresent),
            Missing::new(hypsicare_core::Unavailable::Unsupported),
            Missing::new(hypsicare_core::Unavailable::PermissionDenied),
            Missing::service_absent("smartctl"),
            Missing::new(hypsicare_core::Unavailable::NotSampled),
            Missing::new(hypsicare_core::Unavailable::Asleep),
            Missing::new(hypsicare_core::Unavailable::Error),
        ] {
            reading_value(ui, &Reading::Unavailable(m), Unit::Celsius, p, &hints);
        }
        state_label(ui, &describe_state(DataState::Gap, None, &StateHints::default()));
        reading_value(ui, &Reading::Value(41.5), Unit::Celsius, p, &hints);
    });
    h.run();
    for words in [
        "not present",
        "unsupported",
        "needs permission",
        "smartctl not available",
        "waiting",
        "gap",
        "asleep",
        "read failed",
    ] {
        assert_eq!(h.query_all_by_label(words).count(), 1, "exactly one node says {words:?}");
    }
    h.get_by_label_contains("41.5");
}

// ---- navigation ---------------------------------------------------------------------------------------

#[test]
fn clicking_every_rail_item_shows_that_view_with_its_title() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    for id in ViewId::ALL {
        // the rail scrolls when the window is short: bring the item into view first
        h.get_by_role_and_label(Role::Button, id.title()).scroll_to_me();
        h.run_steps(25);
        h.get_by_role_and_label(Role::Button, id.title()).click();
        h.run_steps(3);
        assert_eq!(app(&h).current_view(), id);
        let in_content = h.query_all_by_label(id.title()).filter(|n| n.accesskit_node().role() != Role::Button).count();
        assert!(in_content >= 1, "{}: no title in the content area", id.title());
    }
}

// ---- screenshots of a stub view -----------------------------------------------------------------------

#[test]
fn a_stub_view_renders_offscreen_in_every_theme_at_1280x720() {
    for kind in ThemeKind::ALL {
        let home = Home::new(true);
        let (init, _) = demo_init(&home);
        let img = render_view(init, ViewId::Processes, (1280, 720), Some(kind)).expect("software render");
        assert_eq!((img.width(), img.height()), (1280, 720));
        let th = Theme::of(kind);
        let near = |p: [u8; 4], c: egui::Color32| {
            let d = |x: u8, y: u8| i16::from(x).abs_diff(i16::from(y));
            d(p[0], c.r()) <= 6 && d(p[1], c.g()) <= 6 && d(p[2], c.b()) <= 6
        };
        let mut distinct = std::collections::HashSet::new();
        let (mut accent, mut bg) = (0usize, 0usize);
        for p in img.pixels() {
            distinct.insert(p.0);
            accent += usize::from(near(p.0, th.tokens.accent));
            bg += usize::from(near(p.0, th.tokens.bg_window));
        }
        assert!(distinct.len() > 100, "{kind:?}: nearly blank ({} colours)", distinct.len());
        assert!(accent > 20, "{kind:?}: accent pixels {accent}");
        assert!(bg > 10_000, "{kind:?}: background pixels {bg}");
    }
}
