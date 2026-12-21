//! The Settings view inside the whole application (demo mode, no window): navigation, what it says, and the
//! interactions that must never touch the machine.

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui::{Key, Modifiers, accesskit::Role};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

type H = Harness<'static, Shell>;

fn open_settings(h: &mut H) {
    // the rail scrolls when the window is short: bring the item into view first
    h.get_by_role_and_label(Role::Button, "Settings").scroll_to_me();
    h.run_steps(25);
    h.get_by_role_and_label(Role::Button, "Settings").click();
    h.run_steps(4);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Settings);
}

fn until(h: &mut H, what: &str, done: impl Fn(&H) -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        h.run_steps(2);
        if done(h) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}\n{:#?}", all_texts(h));
}

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn section(h: &mut H, name: &str) {
    h.get_by_role_and_label(Role::Button, name).click();
    h.run_steps(3);
}

#[test]
fn the_rail_opens_settings_with_its_six_sections() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    for s in ["Recorder", "Interface", "Tests", "Privacy", "Paths and storage", "About and licences"] {
        assert!(h.query_by_role_and_label(Role::Button, s).is_some(), "section {s}");
    }
}

#[test]
fn the_recorder_section_speaks_plainly_about_what_is_missing() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    until(&mut h, "recorder form", |h| has(h, "Recording options"));
    for needle in ["unsupported", "read failed", "needs permission", "not present"] {
        assert!(has(&h, needle), "{needle}");
    }
    let t = all_texts(&h);
    for bad in ["NaN", "null", "None", "N/A", "undefined"] {
        assert!(!t.iter().any(|s| s.split_whitespace().any(|w| w == bad)), "vocabulary: {bad}");
    }
    assert!(!t.iter().any(|s| s.trim() == "0"), "a missing value shows as a bare zero: {t:?}");
}

#[test]
fn start_on_login_shows_the_exact_command_and_demo_never_runs_it() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let config_before = std::fs::read_to_string(home.paths.config_file()).expect("read");
    let mut h = settled(init);
    open_settings(&mut h);
    until(&mut h, "login ready", |h| {
        h.query_by_role_and_label(Role::Button, "Enable start on login\u{2026}")
            .is_some_and(|b| !b.accesskit_node().is_disabled())
    });
    h.get_by_role_and_label(Role::Button, "Enable start on login\u{2026}").scroll_to_me();
    h.run_steps(25);
    h.get_by_role_and_label(Role::Button, "Enable start on login\u{2026}").click();
    h.run_steps(4);
    assert!(
        has(&h, "systemctl --user enable hypsicared.service"),
        "the dialog shows the command: {:#?}",
        all_texts(&h)
    );
    assert!(has(&h, "Enable"), "{:?}", all_texts(&h));
    // confirming in demo changes nothing on the machine and says so
    h.get_by_role_and_label(Role::Button, "Enable").click();
    until(&mut h, "demo note", |h| has(h, "nothing on this machine was changed"));
    assert_eq!(
        std::fs::read_to_string(home.paths.config_file()).expect("read"),
        config_before,
        "demo mode never rewrites the config file"
    );
}

#[test]
fn an_invalid_interval_is_refused_inline_and_a_valid_one_is_kept_in_memory_only() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    until(&mut h, "form", |h| h.query_by_role_and_label(Role::TextInput, "Sampling interval").is_some());
    let edit = |h: &mut H, text: &str| {
        h.get_by_role_and_label(Role::TextInput, "Sampling interval").focus();
        h.run_steps(1);
        h.key_press_modifiers(Modifiers::COMMAND, Key::A);
        h.run_steps(1);
        h.get_by_role_and_label(Role::TextInput, "Sampling interval").type_text(text);
        h.run_steps(3);
    };
    edit(&mut h, "10");
    assert!(has(&h, "need attention"));
    edit(&mut h, "2s");
    assert!(!has(&h, "need attention"), "2s is a valid interval");
    assert!(has(&h, "unsaved changes"));
}

#[test]
fn the_privacy_preview_and_paths_work_in_demo() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    section(&mut h, "Privacy");
    until(&mut h, "preview", |h| has(h, "<host-1>"));
    section(&mut h, "Paths and storage");
    until(&mut h, "disk", |h| has(h, "recording(s)"));
    assert!(
        h.query_all_by_role_and_label(Role::Button, "Open folder").all(|b| b.accesskit_node().is_disabled()),
        "open-folder is disabled in demo"
    );
}

#[test]
fn about_names_the_licence_and_credits_the_logo() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    section(&mut h, "About and licences");
    assert!(has(&h, "GPL-3.0-or-later"));
    assert!(has(&h, "Logo artwork by the project owner."));
}

#[test]
fn units_and_theme_changes_apply_at_once() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    section(&mut h, "Interface");
    h.get_by_label("\u{b0}F").click();
    h.run_steps(3);
    assert!(h.state().app.as_ref().expect("app").state.settings.fahrenheit);
}
