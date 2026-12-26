//! The Settings view inside the whole application (demo mode, no window): navigation, what it says, and the
//! interactions that must never touch the machine.

mod common;
mod view_sweep_support;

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
    assert!(has(&h, "needs attention"));
    edit(&mut h, "2s");
    assert!(!has(&h, "needs attention"), "2s is a valid interval");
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
    until(&mut h, "disk", |h| has(h, "in 3 recordings"));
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

/// The shared size sweep opens only the first section; every section has to fit every size.
#[test]
fn every_section_fits_every_size() {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::Settings);
    init.scale = Some(hypsicare_app::theme::UiScale::Percent(100));
    let mut h = settled(init);
    view_sweep_support::resize(&mut h, (1280.0, 3000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    until(&mut h, "recorder form", |h| h.query_by_role_and_label(Role::TextInput, "Sampling interval").is_some());
    // the longest state of the form: an invalid value and unsaved changes
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").focus();
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").type_text("5");
    h.run_steps(3);
    view_sweep_support::sweep(&mut h, "Recorder");
    valid_unsaved_edit(&mut h);
    view_sweep_support::sweep(&mut h, "Recorder, unsaved");
    for (name, ready) in [
        ("Interface", "Repaint cap"),
        ("Tests", "Memory safety margin"),
        ("Privacy", "<host-1>"),
        ("Paths and storage", "in 3 recordings"),
        ("About and licences", "Demo notices"),
    ] {
        section(&mut h, name);
        until(&mut h, ready, |h| has(h, ready));
        view_sweep_support::sweep(&mut h, name);
        if name == "Privacy" {
            h.get_by_role_and_label(Role::TextInput, "User names").focus();
            h.run_steps(1);
            h.get_by_role_and_label(Role::TextInput, "User names").type_text("alice");
            h.run_steps(3);
            assert!(has(&h, "exports still use the saved policy"));
            view_sweep_support::sweep(&mut h, "Privacy, unsaved");
        }
    }
}

/// Puts the sampling interval right again and turns on a setting a running recorder cannot take live: the
/// page must say that a restart is needed before anything is saved.
fn valid_unsaved_edit(h: &mut H) {
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").focus();
    h.run_steps(1);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").type_text("2000");
    h.run_steps(3);
    h.get_by_label("Run the network monitor (opt-in)").click();
    h.run_steps(3);
    assert!(has(h, "a restart is needed: network monitor"), "{:?}", all_texts(h));
}

#[test]
fn unsaved_edits_survive_leaving_settings_and_coming_back() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    open_settings(&mut h);
    until(&mut h, "form", |h| h.query_by_role_and_label(Role::TextInput, "Sampling interval").is_some());
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").focus();
    h.run_steps(1);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").type_text("2000");
    h.run_steps(3);
    assert!(has(&h, "unsaved changes"));
    for view in [ViewId::Overview, ViewId::Settings] {
        h.state_mut().app.as_mut().expect("app").state.navigate(view);
        h.run_steps(3);
    }
    // the file is read again in the background; give it time to answer before looking
    for _ in 0..25 {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(12));
    }
    assert!(has(&h, "unsaved changes"), "the edit was thrown away");
    let field = h.get_by_role_and_label(Role::TextInput, "Sampling interval");
    assert_eq!(field.accesskit_node().value().as_deref(), Some("2000"));
}

/// Pictures of every section, tall enough to show all of it:
/// `cargo test -p hypsicare-app --test view_settings shots -- --ignored`.
#[test]
#[ignore = "writes screenshots under target/ui-shots; run on purpose"]
fn shots() {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::Settings);
    let mut h = view_sweep_support::picture_app(init);
    view_sweep_support::resize(&mut h, (1280.0, 2000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    until(&mut h, "recorder form", |h| h.query_by_role_and_label(Role::TextInput, "Sampling interval").is_some());
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").focus();
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").type_text("5");
    h.run_steps(3);
    view_sweep_support::picture(&mut h, "recorder", (1100.0, 1900.0));
    view_sweep_support::picture(&mut h, "recorder", (480.0, 2400.0));
    view_sweep_support::resize(&mut h, (1280.0, 2000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    valid_unsaved_edit(&mut h);
    view_sweep_support::picture(&mut h, "unsaved", (1100.0, 1900.0));
    view_sweep_support::resize(&mut h, (1280.0, 2000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    section(&mut h, "Interface");
    view_sweep_support::picture(&mut h, "interface", (1100.0, 1300.0));
    view_sweep_support::picture(&mut h, "interface", (480.0, 1900.0));
    view_sweep_support::resize(&mut h, (1280.0, 2000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    section(&mut h, "About and licences");
    view_sweep_support::picture(&mut h, "about", (480.0, 1500.0));
    for (name, file, ready) in [
        ("Tests", "tests", "Memory safety margin"),
        ("Privacy", "privacy", "<host-1>"),
        ("Paths and storage", "paths", "in 3 recordings"),
    ] {
        view_sweep_support::resize(&mut h, (1280.0, 2000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
        section(&mut h, name);
        until(&mut h, ready, |h| has(h, ready));
        view_sweep_support::picture(&mut h, file, (1100.0, 1100.0));
        view_sweep_support::picture(&mut h, file, (480.0, 1500.0));
    }
}

/// Settings with its recorder form ready, at `size` points and 100 %.
fn form_at(size: (f32, f32)) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::Settings);
    init.scale = Some(hypsicare_app::theme::UiScale::Percent(100));
    let mut h = settled(init);
    view_sweep_support::resize(&mut h, size, 100, hypsicare_app::theme::ThemePreference::Dark);
    until(&mut h, "recorder form", |h| h.query_by_role_and_label(Role::TextInput, "Sampling interval").is_some());
    (h, home)
}

fn type_interval(h: &mut H, text: &str) {
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").focus();
    h.run_steps(1);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, "Sampling interval").type_text(text);
    h.run_steps(3);
}

/// Lets the background jobs answer.
fn wait(h: &mut H) {
    for _ in 0..25 {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn leave_and_return(h: &mut H) {
    for view in [ViewId::Overview, ViewId::Settings] {
        h.state_mut().app.as_mut().expect("app").state.navigate(view);
        h.run_steps(3);
    }
    wait(h);
}

fn click(h: &mut H, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(3);
}

#[test]
fn a_saved_value_typed_another_way_is_not_reported_as_unsaved() {
    let (mut h, _home) = form_at((1280.0, 2000.0));
    type_interval(&mut h, "2s");
    assert!(has(&h, "unsaved changes"));
    assert!(h.query_by_role_and_label(Role::Button, "Recorder (unsaved)").is_some(), "the list says where");
    h.get_by_role_and_label(Role::Button, "Save and apply now").click();
    until(&mut h, "saved", |h| has(h, "Saved in config.toml."));
    for after in ["saving", "leaving and returning"] {
        assert!(!has(&h, "unsaved changes"), "after {after}: {:?}", all_texts(&h));
        assert!(h.query_by_role_and_label(Role::Button, "Recorder").is_some(), "after {after}");
        let field = h.get_by_role_and_label(Role::TextInput, "Sampling interval");
        assert_eq!(field.accesskit_node().value().as_deref(), Some("2000"), "after {after}");
        leave_and_return(&mut h);
    }
}

#[test]
fn switching_the_network_monitor_off_again_leaves_nothing_unsaved_and_save_names_the_restart() {
    let (mut h, _home) = form_at((1280.0, 2000.0));
    click(&mut h, "Run the network monitor (opt-in)");
    click(&mut h, "Probe the gateway and DNS resolver");
    h.get_by_role_and_label(Role::Button, "Save").click();
    until(&mut h, "saved", |h| has(h, "Saved in config.toml."));
    // a plain save does not reach the running recorder: the note still names what needs a restart
    assert!(has(&h, "Read only when the recorder process starts: network monitor"), "{:?}", all_texts(&h));
    click(&mut h, "Run the network monitor (opt-in)");
    assert!(has(&h, "unsaved changes"));
    h.get_by_role_and_label(Role::Button, "Save").click();
    wait(&mut h);
    assert!(!has(&h, "unsaved changes"), "{:?}", all_texts(&h));
    leave_and_return(&mut h);
    assert!(!has(&h, "unsaved changes"), "{:?}", all_texts(&h));
}

#[test]
fn another_section_starts_at_its_top() {
    let (mut h, _home) = form_at((480.0, 480.0));
    h.get_by_role_and_label(Role::Button, "Save").scroll_to_me();
    h.run_steps(30);
    assert!(h.get_by_label("Recorder status").rect().bottom() < 0.0, "the page did scroll");
    for (name, heading) in [("Paths and storage", "Where things are"), ("Recorder", "Recorder status")] {
        section(&mut h, name);
        wait(&mut h);
        let r = h.get_by_label(heading).rect();
        // below the row of sections, not merely inside the window
        let row = h.get_by_role_and_label(Role::Button, "About and licences").rect();
        assert!(r.top() > row.bottom() && r.bottom() < 480.0, "{name}: {r:?} under {row:?}");
    }
}

/// The section list stays where it is when another section is opened, however long its introduction.
#[test]
fn choosing_a_section_does_not_move_the_section_list() {
    let (mut h, _home) = form_at((1000.0, 700.0));
    let at = |h: &H| h.get_by_role_and_label(Role::Button, "Tests").rect().min.y;
    let first = at(&h);
    for section in ["Interface", "Paths and storage", "Recorder", "About and licences"] {
        h.get_by_role_and_label(Role::Button, section).click();
        h.run_steps(6);
        assert!((at(&h) - first).abs() < 0.5, "{section}: {} then {}", first, at(&h));
    }
}
