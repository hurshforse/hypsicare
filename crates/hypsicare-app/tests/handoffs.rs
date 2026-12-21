//! The shell's navigation hand-offs, driven through the whole application: evidence targets with a time,
//! a test run or a unit, the suggested test for Stability and the brushed range for the sharing views.

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui_kittest::Harness;
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::state::StabilityHandoff;
use hypsicare_core::{SessionId, TestKind, TestSpec, TimeRange};
use std::time::Duration;

fn app<'a>(h: &'a mut Harness<'static, Shell>) -> &'a mut hypsicare_app::app::HypsicareApp {
    h.state_mut().app.as_mut().expect("app")
}

fn texts_contain(h: &Harness<'static, Shell>, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn run_until(h: &mut Harness<'static, Shell>, what: &str, cond: impl Fn(&Harness<'static, Shell>) -> bool) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        h.run_steps(2);
        if cond(h) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}; texts: {:?}", all_texts(h));
}

fn shell() -> (Home, Harness<'static, Shell>) {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let h = settled(init);
    (home, h)
}

#[test]
fn a_unit_target_opens_services_with_that_unit_searched_and_selected() {
    let (_home, mut h) = shell();
    app(&mut h).state.open_unit("bluetooth.service");
    h.run_steps(4);
    assert_eq!(app(&mut h).current_view(), ViewId::Services);
    run_until(&mut h, "the unit detail", |h| texts_contain(h, "Bluetooth service"));
    assert!(!texts_contain(&h, "avahi-daemon.service"), "every other unit is filtered out");
}

#[test]
fn a_test_run_target_opens_results_and_says_so_when_the_run_is_not_in_any_recording() {
    let (_home, mut h) = shell();
    app(&mut h).state.open_test_run(hypsicare_core::TestRunId("no-such-run".into()));
    h.run_steps(4);
    assert_eq!(app(&mut h).current_view(), ViewId::Results);
    run_until(&mut h, "the note", |h| texts_contain(h, "no-such-run"));
}

#[test]
fn a_timeline_target_opens_the_timeline_and_selects_the_window() {
    let (_home, mut h) = shell();
    let range = TimeRange::new(common::NOW_MS - 120_000, common::NOW_MS - 60_000);
    app(&mut h).state.open_timeline(None, range, None);
    h.run_steps(4);
    assert_eq!(app(&mut h).current_view(), ViewId::Timeline);
    run_until(&mut h, "the selection of the window", |h| texts_contain(h, "Selected"));
    assert_eq!(app(&mut h).state.time_selection, Some(range));
}

#[test]
fn a_suggested_test_prepares_stability_and_starts_nothing() {
    let (_home, mut h) = shell();
    let mut spec = TestSpec::new(TestKind::Ram, "RAM test around the incident");
    spec.duration_limit = Some(Duration::from_secs(600));
    let handoff = StabilityHandoff {
        suggestion_id: "ram.pattern".into(),
        spec,
        rationale: "Memory errors can look like random crashes.".into(),
        for_findings: vec!["Machine check".into()],
        session: SessionId::new(NOW - 1, 1),
    };
    app(&mut h).state.suggest_test(handoff);
    h.run_steps(4);
    assert_eq!(app(&mut h).current_view(), ViewId::Stability);
    run_until(&mut h, "the suggestion card", |h| texts_contain(h, "Suggested: RAM test around the incident"));
    assert!(texts_contain(&h, "Memory errors can look like random crashes."));
    assert!(texts_contain(&h, "Nothing has started"));
    assert!(app(&mut h).state.stability_request.is_none(), "the request was taken");
    assert!(app(&mut h).services.tests.running().iter().all(|r| !r.name.contains("around the incident")));
}

#[test]
fn a_gpu_stress_suggestion_points_to_moose_bench_instead_of_pretending_to_fit_the_checklist() {
    let (_home, mut h) = shell();
    let handoff = StabilityHandoff {
        suggestion_id: "gpu_stress.transitions".into(),
        spec: TestSpec::new(TestKind::GpuStress, "Moose Bench stress with load/idle transitions"),
        rationale: "Load transitions can expose power faults.".into(),
        for_findings: vec![],
        session: SessionId::new(NOW - 1, 1),
    };
    app(&mut h).state.suggest_test(handoff);
    h.run_steps(4);
    run_until(&mut h, "the explanation", |h| texts_contain(h, "runs from Moose Bench"));
    assert!(texts_contain(&h, "Open Moose Bench"));
}

#[test]
fn a_brushed_range_reaches_the_sharing_views_with_its_session() {
    let (_home, mut h) = shell();
    let range = TimeRange::new(common::NOW_MS - 3_600_000, common::NOW_MS - 3_000_000);
    let session = SessionId::new(common::NOW_MS - 3 * 3_600_000, 0xD370);
    app(&mut h).state.share_range(range, Some(session.clone()), ViewId::Export);
    h.run_steps(4);
    let a = app(&mut h);
    assert_eq!(a.current_view(), ViewId::Export);
    assert_eq!(a.state.time_selection, Some(range));
    assert_eq!(a.state.export.range, Some(range));
    assert_eq!(a.state.selected_session, Some(session));
}

#[test]
fn every_target_names_the_view_that_shows_it() {
    let t = TimeRange::new(1, 2);
    assert_eq!(EvidenceTarget::Timeline { session: None, range: t, origin: None }.view(), ViewId::Timeline);
    assert_eq!(EvidenceTarget::TestRun(hypsicare_core::TestRunId("r".into())).view(), ViewId::Results);
    assert_eq!(EvidenceTarget::Unit("a.service".into()).view(), ViewId::Services);
}

const NOW: i64 = common::NOW_MS;
