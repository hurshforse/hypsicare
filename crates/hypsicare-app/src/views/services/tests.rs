use super::ui::testkit::{Env, H, harness, texts, wait};
use super::*;
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};

const SIZE: (f32, f32) = (1100.0, 1000.0);

fn loaded(view: ServicesView) -> H<ServicesView> {
    let mut h = harness(view, SIZE);
    wait(&mut h, "the unit list", |v, _| !v.units.is_empty() && !v.extras.is_loading() && v.detail.value().is_some());
    h
}

fn has(h: &H<ServicesView>, needle: &str) -> bool {
    texts(h).iter().any(|t| t.contains(needle))
}

#[test]
fn the_demo_machine_is_listed_with_every_data_state() {
    let h = loaded(ServicesView::demo());
    let all = texts(&h);
    for needle in ["sshd.service", "demo-indexer.service", "Failed (2)", "Running (20)", "Enabled (22)", "systemd"] {
        assert!(all.iter().any(|t| t.contains(needle)), "missing {needle:?}");
    }
    // not a value: each state in the design vocabulary appears with its exact words
    for words in ["unsupported", "not present", "needs permission", "read failed"] {
        assert!(has(&h, words), "no row shows {words:?}");
    }
    // the unreadable unit never shows a made-up state
    let (v, _) = h.state();
    let row = (0..v.table.len()).filter_map(|i| v.table.row(i)).find(|r| r.unit.name == "demo-telemetry.service");
    assert!(row.is_some_and(|r| r.unit.active.is_unavailable() && r.unit.startup.is_unavailable()));
}

#[test]
fn memory_and_cpu_of_units_without_accounting_are_states_never_zero() {
    let h = loaded(ServicesView::demo());
    let (v, _) = h.state();
    for i in 0..v.table.len() {
        let r = v.table.row(i).expect("row");
        if r.unit.name == "demo-indexer.service" || r.unit.name == "demo-legacy.service" {
            assert!(r.memory.is_unavailable() && r.cpu_ns.is_unavailable(), "{}", r.unit.name);
        }
    }
    assert!(!has(&h, "0 B"), "a zero byte count would be a made-up reading");
}

#[test]
fn the_first_failed_unit_is_selected_and_the_filters_narrow_the_table() {
    let mut h = loaded(ServicesView::demo());
    assert_eq!(h.state().0.selected_unit(), Some("demo-indexer.service"));
    let total = h.state().0.table.len();
    assert!(total > 20);
    h.get_by_label_contains("Failed (2)").click();
    h.run_steps(3);
    assert_eq!(h.state().0.table.len(), 2);
    h.get_by_label_contains("Failed (2)").click();
    h.get_by_label_contains("Running (20)").click();
    h.run_steps(3);
    assert_eq!(h.state().0.table.len(), 20);
    h.get_by_label_contains("Enabled (22)").click();
    h.run_steps(3);
    let n = h.state().0.table.len();
    assert!(n > 0 && n < 20, "running and enabled: {n}");
    h.get_by_label("Clear filters").click();
    h.run_steps(3);
    assert_eq!(h.state().0.table.len(), total);
}

#[test]
fn searching_matches_name_and_description_case_insensitively() {
    let mut h = loaded(ServicesView::demo());
    h.get_by_role(Role::TextInput).click();
    h.run_steps(2);
    h.get_by_role(Role::TextInput).type_text("SSH");
    h.run_steps(4);
    let (v, _) = h.state();
    assert_eq!(v.table.len(), 1);
    assert_eq!(v.table.row(0).map(|r| r.unit.name.as_str()), Some("sshd.service"));
    assert!(has(&h, "showing 1 of 30"));
}

#[test]
fn the_user_scope_lists_the_user_manager() {
    let mut h = loaded(ServicesView::demo());
    h.get_by_label("User").click();
    wait(&mut h, "the user units", |v, _| {
        v.scope == ServiceScope::User && v.units.len() == 6 && !v.extras.is_loading()
    });
    assert!(has(&h, "pipewire.service"));
    assert!(!has(&h, "sshd.service"));
}

fn click_action(h: &mut H<ServicesView>, label: &str) {
    h.get_by_role_and_label(Role::Button, label).click();
    h.run_steps(4);
}

#[test]
fn restart_shows_the_exact_command_asks_polkit_and_only_then_calls_the_backend() {
    let mut h = loaded(ServicesView::demo());
    assert!(h.state().0.executed_commands().is_empty());
    click_action(&mut h, "Restart");
    // the dialog: exact argv, authorisation prompt
    h.get_by_label("systemctl restart -- demo-indexer.service");
    assert!(h.query_all_by_label_contains("Hypsicare never sees the password").count() >= 1);
    assert!(!has(&h, "Your system password"), "the notice says it, the sentence above it does not say it again");
    assert!(h.state().0.executed_commands().is_empty(), "nothing runs before the answer");
    // cancel: still nothing
    h.get_by_label("Cancel").click();
    h.run_steps(4);
    assert!(h.state().0.executed_commands().is_empty());
    // again, and confirm
    click_action(&mut h, "Restart");
    let confirm: Vec<_> = h.query_all_by_role_and_label(Role::Button, "Restart").collect();
    assert_eq!(confirm.len(), 2, "the panel button and the dialog button");
    confirm.last().expect("dialog button").click();
    wait(&mut h, "the action", |v, _| v.last_outcome.is_some());
    assert_eq!(h.state().0.executed_commands(), ["systemctl restart -- demo-indexer.service"]);
    assert!(has(&h, "Done: systemctl restart -- demo-indexer.service"));
}

#[test]
fn stopping_a_running_unit_warns_and_user_scope_needs_no_password() {
    let mut h = loaded(ServicesView::demo());
    h.get_by_label("User").click();
    wait(&mut h, "user units", |v, _| v.scope == ServiceScope::User && v.units.len() == 6 && !v.extras.is_loading());
    h.get_by_label("pipewire.service").click();
    wait(&mut h, "its details", |v, _| v.detail.value().is_some_and(|d| d.name == "pipewire.service"));
    click_action(&mut h, "Stop");
    h.get_by_label("systemctl --user stop -- pipewire.service");
    assert!(!has(&h, "polkit"), "the user manager needs no password");
    h.get_by_label_contains("may stop working");
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(h.state().0.executed_commands().is_empty());
}

#[test]
fn actions_that_make_no_sense_are_disabled_with_a_reason() {
    let mut h = loaded(ServicesView::demo());
    // the failed unit is selected: it is not running, so Stop is disabled and Start is not
    assert!(h.get_by_role_and_label(Role::Button, "Stop").accesskit_node().is_disabled());
    assert!(!h.get_by_role_and_label(Role::Button, "Start").accesskit_node().is_disabled());
    let stop = h.get_by_role_and_label(Role::Button, "Stop").rect().center();
    h.hover_at(stop);
    h.run_steps(20);
    assert!(has(&h, "The unit is not running; to stop it failing again"), "{:?}", texts(&h));
    h.get_by_label("sshd.service").click();
    wait(&mut h, "details", |v, _| v.detail.value().is_some_and(|d| d.name == "sshd.service"));
    assert!(h.get_by_role_and_label(Role::Button, "Start").accesskit_node().is_disabled());
    assert!(!h.get_by_role_and_label(Role::Button, "Stop").accesskit_node().is_disabled());
}

#[test]
fn an_invalid_unit_name_is_refused_before_any_dialog() {
    let mut h = loaded(ServicesView::demo());
    let (v, env) = h.state_mut();
    let mut ctx = ViewCtx::new(&mut env.state, &mut env.services);
    v.request_action(&mut ctx, "../x; reboot", ServiceOp::Restart, false);
    assert!(!env.state.confirm.is_open());
    assert!(v.executed_commands().is_empty());
}

#[test]
fn the_detail_panel_shows_dependencies_restart_history_and_the_log() {
    let h = loaded(ServicesView::demo());
    for needle in [
        "local-fs.target",
        "Conflicts",
        "demo-legacy.service",
        "Restart counter",
        "Scheduled restart job, restart counter is at 3.",
        "index shard 14 is corrupt, rebuilding",
        "Failed with result 'exit-code'.",
    ] {
        assert!(has(&h, needle), "the detail panel lacks {needle:?}");
    }
}

#[test]
fn the_details_name_every_state_word_and_say_that_log_times_are_utc() {
    let h = loaded(ServicesView::demo());
    let left = |label: &str| h.get_by_label(label).rect().min.x;
    let keys = ["Load state", "Last result", "Main PID", "Tasks"].map(|k| h.query_by_label(k).map(|n| n.rect()));
    assert!(keys.iter().flatten().count() >= 3 && has(&h, "Load state"), "{:?}", texts(&h));
    // the values stand in one column, whatever the length of their labels
    assert!((left("loaded") - left("exit-code")).abs() < 1.0, "{} {}", left("loaded"), left("exit-code"));
    assert!(h.query_all_by_label_contains(" UTC").count() >= 3);
    assert!(h.query_all_by_label("Open event (evidence link)").count() >= 3);
}

/// Many running units and a failed one that sorts last; the user's scope has as many and none that failed.
fn a_long_list() -> ServicesView {
    use hypsicare_sysmgmt::services::FakeServiceManager;
    let unit = |name: String, active: ActiveState| ServiceUnit {
        name,
        scope: ServiceScope::System,
        unit_type: "service".into(),
        description: "A unit".into(),
        load: Reading::Value(LoadState::Loaded),
        active: Reading::Value(active),
        sub: Reading::Value("running".into()),
        startup: Reading::Value(StartupState::Enabled),
    };
    let mut m = FakeServiceManager::new();
    for i in 0..100 {
        let name = format!("{}-{i:03}.service", if i % 2 == 0 { "Demo" } else { "demo" });
        m = m.with_unit(unit(name, ActiveState::Active));
        let mine = unit(format!("mine-{i:03}.service"), ActiveState::Active);
        m = m.with_unit(ServiceUnit { scope: ServiceScope::User, ..mine });
    }
    m = m.with_unit(unit("zz-broken.service".into(), ActiveState::Failed));
    ServicesView::with_backend(Arc::new(ManagerBackend::synthetic(Box::new(m))))
}

#[test]
fn the_failed_unit_that_opens_first_is_in_sight_in_the_list() {
    let mut h = loaded(a_long_list());
    h.run_steps(3);
    let list = h.query_all_by_label("zz-broken.service").map(|n| n.rect()).filter(|r| r.max.x < 600.0);
    assert!(list.into_iter().any(|r| r.max.y < SIZE.1), "the selected row was not scrolled to: {:?}", texts(&h));
    // upper and lower case are one alphabet
    let names: Vec<&str> = (0..4).filter_map(|i| h.state().0.table.row(i)).map(|r| r.unit.name.as_str()).collect();
    assert_eq!(names, ["Demo-000.service", "demo-001.service", "Demo-002.service", "demo-003.service"]);
    // the other scope opens at its top, not where the list before it was scrolled to, and lands on nothing
    h.get_by_label("User").click();
    wait(&mut h, "user units", |v, _| v.scope == ServiceScope::User && v.units.len() == 100);
    h.run_steps(3);
    assert!(h.query_by_label("mine-000.service").is_some() && h.state().0.selected.is_none(), "{:?}", texts(&h));
    // and back again at the failed unit
    h.get_by_label("System").click();
    wait(&mut h, "system units", |v, _| v.scope == ServiceScope::System && v.units.len() == 101);
    assert_eq!(h.state().0.selected.as_deref(), Some("zz-broken.service"));
}

#[test]
fn nothing_is_counted_before_a_list_was_read() {
    let zeros = |h: &H<ServicesView>| has(h, "(0)") || has(h, "0 units");
    // the user manager cannot be read
    let mut h = harness(ServicesView::demo_list_error(), SIZE);
    assert!(!zeros(&h), "while it loads: {:?}", texts(&h));
    wait(&mut h, "the error", |v, _| v.list_error.is_some());
    assert!(!zeros(&h), "{:?}", texts(&h));
    assert!(h.get_by_label("Failed").accesskit_node().is_disabled(), "there is nothing to filter");
    // another scope is read anew, without the words of the one before it
    let mut h = loaded(ServicesView::demo());
    h.get_by_label("User").click();
    h.step();
    h.step();
    let (v, _) = h.state();
    if !v.listed {
        assert!(!zeros(&h) && !has(&h, "lists no units"), "{:?}", texts(&h));
    }
}

#[test]
fn a_unit_without_details_shows_the_state_not_blank_fields() {
    let mut h = loaded(ServicesView::demo());
    h.get_by_label("bluetooth.service").click();
    wait(&mut h, "details", |v, _| v.detail.value().is_some_and(|d| d.name == "bluetooth.service"));
    // NRestarts is not exposed: unsupported, not zero
    let (v, _) = h.state();
    let info = v.detail.value().expect("info");
    assert!(info.details.value().is_some_and(|d| d.restarts.is_unavailable()));
}

#[test]
fn without_systemd_the_view_explains_what_is_and_is_not_available() {
    let mut h = harness(ServicesView::demo_non_systemd(), SIZE);
    wait(&mut h, "the explanation", |v, _| v.init.is_some());
    assert!(has(&h, "systemd was not found on this machine"));
    assert!(has(&h, "a read-only list of services"));
    assert!(has(&h, "Hypsicare controls services through systemctl only"));
    assert!(has(&h, "unsupported"));
}

#[test]
fn a_failing_listing_says_why_instead_of_an_empty_table() {
    let mut h = harness(ServicesView::demo_list_error(), SIZE);
    wait(&mut h, "the error", |v, _| v.list_error.is_some());
    assert!(has(&h, "systemctl not available"));
    assert!(!has(&h, "No unit matches"));
}

#[test]
fn a_failing_listing_does_not_read_as_no_failed_units_on_the_rail() {
    let mut h = harness(ServicesView::demo_list_error(), SIZE);
    h.state_mut().1.state.set_badge(ViewId::Services, Some(Badge::Count(3)));
    wait(&mut h, "the error", |v, _| v.list_error.is_some());
    assert_eq!(h.state().1.state.badges.get(&ViewId::Services), Some(&Badge::Count(3)));
}

#[test]
fn an_empty_manager_renders_an_empty_state() {
    let mut h = harness(ServicesView::demo_empty(), SIZE);
    wait(&mut h, "the empty listing", |v, _| v.init.is_some());
    assert!(has(&h, "The service manager lists no units in this scope."));
    assert!(has(&h, "Select a unit to see its dependencies, restarts and log."));
}

#[test]
fn failed_units_become_the_rail_badge() {
    let h = loaded(ServicesView::demo());
    assert_eq!(h.state().1.state.badges.get(&ViewId::Services), Some(&Badge::Count(2)));
}

#[test]
fn hostile_unit_text_is_sanitised() {
    use hypsicare_sysmgmt::services::FakeServiceManager;
    let evil = ServiceUnit {
        name: "evil\u{1b}[31m.service".into(),
        scope: ServiceScope::System,
        unit_type: "service".into(),
        description: format!("\u{202e}reversed {}", "x".repeat(5000)),
        load: Reading::Value(LoadState::Loaded),
        active: Reading::Value(ActiveState::Other("weird\nstate".into())),
        sub: Reading::Value("a".repeat(500)),
        startup: Reading::Value(StartupState::Other("\u{0}".into())),
    };
    let be = ManagerBackend::synthetic(Box::new(FakeServiceManager::new().with_unit(evil)));
    let mut h = harness(ServicesView::with_backend(Arc::new(be)), SIZE);
    wait(&mut h, "the unit", |v, _| !v.units.is_empty());
    assert!(!texts(&h).iter().any(|t| t.chars().any(|c| c == '\u{202e}' || c == '\u{1b}')));
    let _ = Env::new;
}
