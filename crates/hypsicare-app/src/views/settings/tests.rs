//! Tests of the Settings view, driven headlessly (`egui_kittest`) over the in-memory provider and the
//! recorder fake. Nothing here touches the machine: no `systemctl`, no `df`, no config file.

use super::about::NO_NOTICES;
use super::provider::{DemoSettings, SettingsProvider};
use super::{Section, SettingsView};
use crate::services::demo::ManualClock;
use crate::services::recorder::{FakeRecorder, RecorderStatus, demo_status};
use crate::services::{ServiceParts, Services};
use crate::state::{AppState, LoadedSettings, Settings};
use crate::views::{View, ViewCtx};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use hypsicare_core::{Missing, Paths, Reading};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NOW: i64 = 1_797_735_600_000;

struct Fixture {
    state: AppState,
    services: Services,
    view: SettingsView,
    demo: Arc<DemoSettings>,
    rec: Arc<FakeRecorder>,
    _dir: tempfile::TempDir,
}

fn fixture(rec: FakeRecorder, section: Section) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let mut state =
        AppState::new(paths, LoadedSettings { settings: Settings::default(), first_run: false, warning: None });
    state.synthetic = true;
    state.persist_settings = false;
    let rec = Arc::new(rec);
    let mut parts = ServiceParts::demo(ManualClock::new(NOW).as_clock());
    parts.recorder = rec.clone();
    let services = Services::new(parts, Duration::from_secs(1), None);
    let demo = Arc::new(DemoSettings::default());
    let mut view = SettingsView::with_provider(demo.clone());
    view.section = section;
    Fixture { state, services, view, demo, rec, _dir: dir }
}

fn recording() -> FakeRecorder {
    let f = FakeRecorder::recording(NOW - 5_000_000);
    f.set_detail(Some(demo_status(NOW)));
    f
}

fn harness(fx: Fixture) -> Harness<'static, Fixture> {
    let mut first = true;
    let mut h = Harness::builder().with_size(egui::vec2(1100.0, 2400.0)).build_ui_state(
        move |ui, fx: &mut Fixture| {
            let mut ctx = ViewCtx::new(&mut fx.state, &mut fx.services);
            if first {
                ctx.state.theme.apply(ui.ctx());
                ui.set_style(ui.ctx().global_style());
                fx.view.on_show(&mut ctx);
                first = false;
            }
            fx.view.ui(ui, &mut ctx);
        },
        fx,
    );
    h.run_steps(3);
    h
}

/// Steps until `done` holds (jobs finish on worker threads).
fn until(h: &mut Harness<'static, Fixture>, what: &str, done: impl Fn(&Harness<'static, Fixture>) -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        h.run_steps(2);
        if done(h) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}");
}

fn texts(h: &Harness<'static, Fixture>) -> Vec<String> {
    let mut out = Vec::new();
    for n in h.query_all(By::new()) {
        let a = n.accesskit_node();
        if let Some(l) = a.label() {
            out.push(l.to_string());
        }
        if let Some(v) = a.value() {
            out.push(v.to_string());
        }
    }
    out
}

fn has_text(h: &Harness<'static, Fixture>, needle: &str) -> bool {
    texts(h).iter().any(|t| t.contains(needle))
}

fn disabled(h: &Harness<'static, Fixture>, label: &str) -> bool {
    h.get_by_role_and_label(Role::Button, label).accesskit_node().is_disabled()
}

fn replace_text(h: &mut Harness<'static, Fixture>, label: &str, text: &str) {
    let node = h.get_by_role_and_label(Role::TextInput, label);
    node.focus();
    h.run_steps(1);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, label).type_text(text);
    h.run_steps(3);
}

#[test]
fn the_recorder_section_shows_every_state_in_words_and_never_a_made_up_zero() {
    let h = harness(fixture(recording(), Section::Recorder));
    for needle in [
        "Recorder status",
        "Recording options",
        "Start on login",
        "unsupported",
        "read failed",
        "waiting",
        "needs permission",
        "not present",
    ] {
        assert!(has_text(&h, needle), "missing: {needle}");
    }
    let t = texts(&h);
    assert!(
        !t.iter().any(|s| s.trim() == "0" || s.trim() == "0 B" || s.trim() == "0 ms"),
        "an unavailable reading shows as a number: {t:?}"
    );
    assert!(has_text(&h, "Previous recording"), "the previous unterminated session is described");
}

#[test]
fn a_recorder_that_is_not_running_says_so_and_cannot_apply_live() {
    let mut h = harness(fixture(FakeRecorder::new(RecorderStatus::NotRecording), Section::Recorder));
    assert!(has_text(&h, "Not recording"));
    assert!(h.query_by_role_and_label(Role::Button, "Start recording").is_some());
    assert!(disabled(&h, "Save and apply now"));
    until(&mut h, "form loaded", |h| h.query_by_label("Sampling interval").is_some());
}

#[test]
fn an_unreachable_recorder_is_a_calm_state_not_an_error_wall() {
    let h = harness(fixture(
        FakeRecorder::new(RecorderStatus::Unreachable { reason: "no socket".into() }),
        Section::Recorder,
    ));
    assert!(has_text(&h, "Recorder unreachable"));
    assert!(disabled(&h, "Save and apply now"));
}

#[test]
fn a_bad_interval_gets_an_inline_error_and_disables_saving() {
    let mut h = harness(fixture(recording(), Section::Recorder));
    until(&mut h, "form loaded", |h| h.query_by_label("Sampling interval").is_some());
    replace_text(&mut h, "Sampling interval", "5");
    assert!(has_text(&h, "needs attention"), "{:?}", texts(&h));
    assert!(disabled(&h, "Save"));
    assert!(h.state().demo.calls().is_empty(), "nothing is saved while the form is invalid");
}

#[test]
fn saving_writes_through_the_provider_and_save_and_apply_reaches_the_running_recorder() {
    let mut h = harness(fixture(recording(), Section::Recorder));
    until(&mut h, "form loaded", |h| h.query_by_label("Sampling interval").is_some());
    replace_text(&mut h, "Sampling interval", "2000");
    h.get_by_role_and_label(Role::Button, "Save and apply now").click();
    until(&mut h, "saved", |h| h.state().demo.calls().iter().any(|c| c == "save_recorder"));
    until(&mut h, "applied", |h| h.state().rec.calls().iter().any(|c| c.starts_with("set_config")));
    assert_eq!(h.state().demo.saved_recorder().recorder.metrics_interval_ms, 2000);
    let calls = h.state().rec.calls();
    assert!(calls.iter().any(|c| c.starts_with("set_config") && c.contains("2000")), "{calls:?}");
}

#[test]
fn a_failing_save_is_reported_and_keeps_the_edit() {
    let fx = fixture(recording(), Section::Recorder);
    fx.demo.set_fail_saves(true);
    let mut h = harness(fx);
    until(&mut h, "form loaded", |h| h.query_by_label("Sampling interval").is_some());
    replace_text(&mut h, "Sampling interval", "2000");
    h.get_by_role_and_label(Role::Button, "Save").click();
    until(&mut h, "failure shown", |h| has_text(h, "demo provider was told to fail"));
    assert_eq!(h.state().demo.saved_recorder().recorder.metrics_interval_ms, 1000, "the stored value is unchanged");
    assert!(has_text(&h, "unsaved changes"));
}

#[test]
fn a_problem_in_the_recorder_table_is_shown_not_swallowed() {
    let fx = fixture(recording(), Section::Recorder);
    fx.demo.set_recorder_problem(Some("interval_ms: not a number".into()));
    let mut h = harness(fx);
    until(&mut h, "problem shown", |h| has_text(h, "interval_ms: not a number"));
}

/// The recorder does not start with such a file, so the defaults that are shown must be savable as they are.
#[test]
fn an_invalid_recorder_table_can_be_repaired_by_saving_what_is_shown() {
    let not_running = || FakeRecorder::new(RecorderStatus::NotRecording);
    for (rec, button) in [(not_running(), "Save"), (recording(), "Save"), (recording(), "Save and apply now")] {
        let fx = fixture(rec, Section::Recorder);
        fx.demo.set_recorder_problem(Some("interval_ms: not a number".into()));
        fx.demo.set_fail_saves(true);
        let mut h = harness(fx);
        until(&mut h, "problem shown", |h| has_text(h, "interval_ms: not a number"));
        assert!(!has_text(&h, "unsaved changes") && disabled(&h, "Revert"), "the user has edited nothing");
        assert!(!disabled(&h, button), "{button}");
        h.get_by_role_and_label(Role::Button, button).click();
        until(&mut h, "failure shown", |h| has_text(h, "demo provider was told to fail"));
        assert!(has_text(&h, "interval_ms: not a number") && !disabled(&h, button), "{button}: still not repaired");

        h.state().demo.set_fail_saves(false);
        h.get_by_role_and_label(Role::Button, button).click();
        until(&mut h, "saved", |h| has_text(h, "Saved in config.toml."));
        let written = h.state().demo.calls().iter().filter(|c| *c == "save_recorder").count();
        assert_eq!(written, 2, "{button}: the save that failed and this one");
        assert!(!has_text(&h, "interval_ms: not a number"), "{button}: the file is valid now");
        assert!(disabled(&h, "Save"), "{button}: nothing is left to save");
    }
}

#[test]
fn start_on_login_asks_first_with_the_exact_command_and_only_then_acts() {
    let mut h = harness(fixture(recording(), Section::Recorder));
    until(&mut h, "login state", |h| !disabled(h, "Enable start on login\u{2026}"));
    h.get_by_role_and_label(Role::Button, "Enable start on login\u{2026}").click();
    h.run_steps(2);
    {
        let fx = h.state();
        let req = fx.state.confirm.pending().expect("a confirmation is open");
        assert_eq!(req.command.as_deref(), Some("systemctl --user enable hypsicared.service"));
        assert!(fx.demo.calls().iter().all(|c| !c.starts_with("set_login")), "nothing ran before the answer");
    }
    h.state_mut().state.confirm.confirm();
    until(&mut h, "unit written", |h| h.state().demo.calls().iter().any(|c| c.starts_with("set_login: enable")));
    until(&mut h, "reflected", |h| has_text(h, "enabled"));
}

#[test]
fn cancelling_the_login_confirmation_changes_nothing() {
    let mut h = harness(fixture(recording(), Section::Recorder));
    until(&mut h, "login state", |h| !disabled(h, "Enable start on login\u{2026}"));
    h.get_by_role_and_label(Role::Button, "Enable start on login\u{2026}").click();
    h.run_steps(2);
    h.state_mut().state.confirm.cancel();
    h.run_steps(4);
    assert!(h.state().demo.calls().is_empty());
}

#[test]
fn without_a_recorder_binary_the_unit_cannot_be_offered() {
    let rec = recording();
    rec.set_daemon_binary(None);
    let mut h = harness(fixture(rec, Section::Recorder));
    until(&mut h, "binary looked up", |h| has_text(h, "hypsicared"));
    assert!(disabled(&h, "Enable start on login\u{2026}"));
}

#[test]
fn a_missing_login_tool_is_explained_by_name() {
    let fx = fixture(recording(), Section::Recorder);
    fx.demo.set_login_reading(Reading::Unavailable(Missing::service_absent("systemctl was not found")));
    let mut h = harness(fx);
    until(&mut h, "reading shown", |h| has_text(h, "systemctl"));
    assert!(disabled(&h, "Enable start on login\u{2026}"));
}

#[test]
fn the_interface_section_changes_units_through_the_shared_settings() {
    let mut h = harness(fixture(recording(), Section::Interface));
    assert!(!h.state().state.settings.fahrenheit);
    h.get_by_label("\u{b0}F").click();
    h.run_steps(3);
    assert!(h.state().state.settings.fahrenheit);
}

#[test]
fn test_defaults_validate_inline() {
    let mut h = harness(fixture(recording(), Section::Tests));
    h.get_by_role_and_label(Role::RadioButton, "Fixed number").click();
    h.run_steps(2);
    replace_text(&mut h, "Fixed number", "0");
    assert!(has_text(&h, "! "), "an invalid worker count shows an inline error: {:?}", texts(&h));
    replace_text(&mut h, "Keep free", "99");
    assert!(texts(&h).iter().filter(|t| t.starts_with("! ")).count() >= 2, "{:?}", texts(&h));
    replace_text(&mut h, "Keep free", "20");
    assert_eq!(h.state().state.settings.test_memory_margin_percent, 20);
}

#[test]
fn the_privacy_preview_replaces_what_the_policy_removes() {
    let mut h = harness(fixture(recording(), Section::Privacy));
    until(&mut h, "preview", |h| has_text(h, "<host-1>"));
    let t = texts(&h).join("\n");
    assert!(t.contains("<ip4-private-1>"), "{t}");
    assert!(!t.contains("demo-host") || t.contains("Before"), "the before side may show it, the after side must not");
    assert!(has_text(&h, "Save policy"));
}

#[test]
fn a_privacy_policy_edit_is_saved_through_the_provider() {
    let mut h = harness(fixture(recording(), Section::Privacy));
    until(&mut h, "preview", |h| has_text(h, "<host-1>"));
    replace_text(&mut h, "User names", "alice, bob");
    h.get_by_role_and_label(Role::Button, "Save policy").click();
    until(&mut h, "saved", |h| h.state().demo.calls().iter().any(|c| c == "save_privacy"));
    assert_eq!(h.state().demo.saved_privacy().usernames, vec!["alice".to_string(), "bob".to_string()]);
    // the saved policy is the one Export, AI access and every copy read
    until(&mut h, "the shared policy", |h| h.state().state.privacy.get().usernames.len() == 2);
    assert_eq!(h.state().state.privacy.get(), h.state().demo.saved_privacy());
    // and the page says what AI clients do not get from it
    assert!(has_text(&h, "does not read this policy"), "{:?}", texts(&h));
}

#[test]
fn an_invalid_privacy_table_can_be_repaired_by_saving_what_is_shown() {
    let fx = fixture(recording(), Section::Privacy);
    fx.demo.set_privacy_problem(Some("[privacy] must be a table; defaults are shown".into()));
    let mut h = harness(fx);
    until(&mut h, "problem shown", |h| has_text(h, "[privacy] must be a table"));
    assert!(!has_text(&h, "unsaved changes") && disabled(&h, "Revert"), "the user has edited nothing");
    h.get_by_role_and_label(Role::Button, "Save policy").click();
    until(&mut h, "saved", |h| has_text(h, "Privacy policy saved in config.toml."));
    assert!(!has_text(&h, "[privacy] must be a table"), "the file is valid now");
    assert!(disabled(&h, "Save policy"), "nothing is left to save");
}

#[test]
fn an_unsaved_policy_is_not_in_force() {
    let mut h = harness(fixture(recording(), Section::Privacy));
    until(&mut h, "preview", |h| has_text(h, "<host-1>"));
    replace_text(&mut h, "User names", "alice");
    h.run_steps(3);
    assert!(h.state().state.privacy.get().usernames.is_empty(), "only a saved policy counts");
}

#[test]
fn paths_show_the_disk_use_and_never_open_a_folder_in_demo() {
    let mut h = harness(fixture(recording(), Section::Paths));
    until(&mut h, "disk usage", |h| has_text(h, "in 3 recordings"));
    let buttons: Vec<_> = h.query_all_by_role_and_label(Role::Button, "Open folder").collect();
    assert!(!buttons.is_empty());
    assert!(buttons.iter().all(|b| b.accesskit_node().is_disabled()), "open-folder is disabled in demo");
    assert!(h.state().demo.calls().iter().all(|c| !c.starts_with("open_folder")));
}

#[test]
fn an_unreadable_free_space_figure_is_named_not_zeroed() {
    let fx = fixture(recording(), Section::Paths);
    fx.demo.set_free(Reading::Unavailable(Missing::service_absent("df was not found")));
    let mut h = harness(fx);
    until(&mut h, "disk usage", |h| has_text(h, "in 3 recordings"));
    assert!(has_text(&h, "df"), "{:?}", texts(&h));
}

#[test]
fn about_credits_the_logo_and_shows_the_notices_or_says_there_are_none() {
    let h = harness(fixture(recording(), Section::About));
    for needle in ["GPL-3.0-or-later", "Logo artwork by the project owner."] {
        assert!(has_text(&h, needle), "missing: {needle}");
    }
    let mut h = h;
    until(&mut h, "notices", |h| has_text(h, "Demo notices"));

    let fx = fixture(recording(), Section::About);
    fx.demo.set_notices(None);
    let mut h = harness(fx);
    until(&mut h, "placeholder", |h| has_text(h, &NO_NOTICES[..40]));
}

#[test]
fn the_section_list_covers_every_section() {
    let h = harness(fixture(recording(), Section::Recorder));
    for s in Section::ALL {
        assert!(
            h.query_by_role_and_label(Role::Button, s.title()).is_some() || has_text(&h, s.title()),
            "{}",
            s.title()
        );
    }
    let _ = h.state().demo.as_ref() as &dyn SettingsProvider;
}

#[test]
fn an_untouched_form_has_nothing_to_save() {
    let mut h = harness(fixture(FakeRecorder::new(RecorderStatus::NotRecording), Section::Recorder));
    until(&mut h, "form loaded", |h| h.query_by_label("Sampling interval").is_some());
    assert!(disabled(&h, "Save"));
    replace_text(&mut h, "Sampling interval", "2000");
    assert!(!disabled(&h, "Save"));
}
