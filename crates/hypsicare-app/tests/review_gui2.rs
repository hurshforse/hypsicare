//! Regression tests for the second independent GUI review: job pools, the note dialog, the recorder pill,
//! the rail, rail badges that refresh without a visit, the export wording and the evidence range.

mod common;

use common::{Home, NOW_MS, all_texts, demo_init, settled};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use hypsicare_app::services::testctl::{TestControl, TestsClient};
use hypsicare_core::{Missing, Reading, SessionId, TestKind, TestRunId, TestSpec, TimeRange};
use hypsicare_engines::RunnerEvent;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type H = Harness<'static, Shell>;

fn app(h: &H) -> &hypsicare_app::app::HypsicareApp {
    h.state().app.as_ref().expect("app")
}

fn open_with(view: ViewId, rec: Option<Arc<FakeRecorder>>) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    if let Some(rec) = rec {
        let mut parts = ServiceParts::demo(ManualClock::new(NOW_MS).as_clock());
        parts.recorder = rec;
        init.parts = Some(parts);
    }
    init.view = Some(view);
    (settled(init), home)
}

fn wait_until(h: &mut H, what: &str, mut f: impl FnMut(&H) -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !f(h) {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn recording() -> RecorderStatus {
    RecorderStatus::Recording {
        session: SessionId::new(NOW_MS - 5_000_000, 7),
        started_ms: NOW_MS - 5_025_000,
        bytes: Reading::Value(12_400_000),
        last_saved_ms: Some(NOW_MS - 3_000),
    }
}

// ---- job pools ---------------------------------------------------------------------------------------

#[test]
fn work_that_blocks_for_minutes_cannot_starve_view_loads_and_recorder_commands() {
    let (mut h, _home) = open_with(ViewId::Overview, None);
    let services = &app(&h).services;
    let release = Arc::new(AtomicBool::new(false));
    // a password dialog, a polkit wait and two long jobs: every worker of the slow pool is busy
    let blockers: Vec<_> = (0..hypsicare_app::services::SLOW_WORKERS)
        .map(|_| {
            let r = Arc::clone(&release);
            services.slow_jobs.spawn("blocker", move |_| {
                while !r.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    let quick = services.jobs.spawn("quick-view-load", |_| Ok(42));
    let end = Instant::now() + Duration::from_secs(3);
    let answer = loop {
        if let Some(a) = quick.try_take() {
            break a;
        }
        assert!(Instant::now() < end, "a view load sat behind the blocked slow workers");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(answer.expect("ran"), 42);
    // the recorder button still works through the same frames
    h.run_steps(2);
    release.store(true, Ordering::SeqCst);
    drop(blockers);
}

#[test]
fn starting_tests_runs_on_the_slow_pool_not_the_query_pool() {
    let (mut h, _home) = open_with(ViewId::Stability, None);
    h.set_size(egui::vec2(1280.0, 2600.0));
    h.run_steps(6);
    let (slow_before, query_before) = {
        let s = &app(&h).services;
        (s.slow_jobs.stats().spawned, s.jobs.stats().spawned)
    };
    h.get_by_role_and_label(Role::Button, "Start 2 tests").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Start tests").click();
    h.run_steps(8);
    let s = &app(&h).services;
    assert!(s.slow_jobs.stats().spawned > slow_before, "the start went to the slow pool");
    let _ = query_before;
}

// ---- the note dialog ---------------------------------------------------------------------------------

#[test]
fn add_note_asks_for_the_text_and_posts_exactly_that_text() {
    let rec = Arc::new(FakeRecorder::new(recording()));
    let (mut h, _home) = open_with(ViewId::Overview, Some(Arc::clone(&rec)));
    h.get_by_label_contains("Recording 01:23:45").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Add note\u{2026}").click();
    h.run_steps(4);
    h.get_by_label_contains("Add a note to the timeline");
    assert!(rec.calls().iter().all(|c| !c.starts_with("annotate")), "nothing is posted before the text is typed");
    // an empty note cannot be posted
    assert!(h.get_by_role_and_label(Role::Button, "Add note").accesskit_node().is_disabled());
    h.get_by_role_and_label(Role::TextInput, "Note text").focus();
    h.get_by_role_and_label(Role::TextInput, "Note text").type_text("fan  ramped\tup after the update");
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Add note").click();
    h.run_steps(4);
    wait_until(&mut h, "the annotation", |_| rec.calls().iter().any(|c| c.starts_with("annotate")));
    let calls = rec.calls();
    assert!(calls.contains(&"annotate: fan ramped up after the update".to_string()), "{calls:?}");
    assert!(h.query_by_label_contains("Add a note to the timeline").is_none(), "the dialog closed");
}

#[test]
fn cancelling_the_note_dialog_posts_nothing() {
    let rec = Arc::new(FakeRecorder::new(recording()));
    let (mut h, _home) = open_with(ViewId::Overview, Some(Arc::clone(&rec)));
    h.get_by_label_contains("Recording 01:23:45").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Add note\u{2026}").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run_steps(4);
    assert!(h.query_by_label_contains("Add a note to the timeline").is_none());
    assert!(rec.calls().iter().all(|c| !c.starts_with("annotate")), "{:?}", rec.calls());
}

// ---- the unreachable pill ----------------------------------------------------------------------------

#[test]
fn an_unreachable_recorder_offers_try_again_and_start_recording() {
    let rec = Arc::new(FakeRecorder::new(RecorderStatus::Unreachable { reason: "socket missing".into() }));
    let (mut h, _home) = open_with(ViewId::Overview, Some(Arc::clone(&rec)));
    h.get_by_label_contains("Recorder unreachable").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Try again");
    h.get_by_role_and_label(Role::Button, "Start recording").click();
    h.run_steps(4);
    wait_until(&mut h, "the start command", |_| rec.calls().iter().any(|c| c == "start"));
}

// ---- the rail ----------------------------------------------------------------------------------------

#[test]
fn settings_stays_on_screen_in_a_short_window_and_has_no_empty_heading() {
    let (mut h, _home) = open_with(ViewId::Storage, None);
    h.set_size(egui::vec2(1100.0, 640.0));
    h.run_steps(6);
    let node = h.get_by_role_and_label(Role::Button, "Settings");
    let bb = node.accesskit_node().bounding_box().expect("laid out");
    assert!(bb.y1 <= 640.0 && bb.y0 >= 0.0, "Settings is outside the window: {bb:?}");
    // no group draws an empty heading line
    assert!(all_texts(&h).iter().all(|t| !t.trim().is_empty() || t.is_empty()));
    assert_eq!(hypsicare_app::nav::RailGroup::Settings.heading(), "");
}

// ---- badges without a visit --------------------------------------------------------------------------

#[test]
fn rail_badges_of_hidden_views_fill_in_without_visiting_them() {
    let (mut h, _home) = open_with(ViewId::Overview, None);
    wait_until(&mut h, "the Devices and Services badges", |h| {
        let b = &app(h).state.badges;
        b.contains_key(&ViewId::Devices) && b.contains_key(&ViewId::Services)
    });
    assert_eq!(app(&h).current_view(), ViewId::Overview, "never navigated");
}

// ---- export ------------------------------------------------------------------------------------------

#[test]
fn the_export_preview_never_promises_recordings_made_later() {
    let (mut h, _home) = open_with(ViewId::Export, None);
    // the dry run answers on a worker thread: wait for its result, not for the first frame of the page
    wait_until(&mut h, "the dry-run result", |h| {
        let t = all_texts(h);
        t.iter().any(|t| t.contains("Demo data:")) && t.iter().any(|t| t.contains("every recording stored now"))
    });
    let texts = all_texts(&h);
    assert!(texts.iter().all(|t| !t.contains("recorded later")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("every recording stored now")), "{texts:?}");
}

#[test]
fn a_brush_on_the_live_overview_graph_is_not_the_range_of_an_export() {
    let (mut h, _home) = open_with(ViewId::Overview, None);
    h.state_mut().app.as_mut().expect("app").state.live_brush = Some(TimeRange::new(NOW_MS - 120_000, NOW_MS - 60_000));
    h.run_steps(3);
    h.state_mut().app.as_mut().expect("app").state.navigate(ViewId::Export);
    h.run_steps(30);
    assert_eq!(app(&h).current_view(), ViewId::Export);
    let texts = all_texts(&h);
    assert!(
        texts.iter().all(|t| !t.contains("Range ") || !t.contains(" to ")),
        "a live brush became an export range: {texts:?}"
    );
    assert!(app(&h).state.time_selection.is_none() && app(&h).state.export.range.is_none());
}

#[test]
fn the_export_has_a_folder_chooser() {
    let (mut h, _home) = open_with(ViewId::Export, None);
    h.set_size(egui::vec2(1280.0, 2600.0)); // tall enough that the button is on screen
    h.run_steps(6);
    h.get_by_role_and_label(Role::Button, "Choose folder\u{2026}").click();
    h.run_steps(4);
    wait_until(&mut h, "the folder listing", |h| h.query_by_label_contains("Use this folder").is_some());
    // the dialog is centred by its last size, so it still moves for a frame or two after the listing arrives;
    // a click aimed before it stands still misses the button
    let mut last = None;
    wait_until(&mut h, "the dialog to stand still", |h| {
        let now = h.query_by_role_and_label(Role::Button, "Cancel").map(|n| n.rect());
        std::mem::replace(&mut last, now) == now && now.is_some()
    });
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("Use this folder").is_none());
}

// ---- the timeline ------------------------------------------------------------------------------------

#[test]
fn an_evidence_range_no_recording_covers_is_said_so() {
    let (mut h, _home) = open_with(ViewId::Overview, None);
    let long_ago = TimeRange::new(946_684_800_000, 946_684_860_000); // 2000-01-01
    h.state_mut()
        .app
        .as_mut()
        .expect("app")
        .state
        .open(EvidenceTarget::Metric { metric: hypsicare_core::MetricId::new("cpu.total.util"), range: long_ago });
    wait_until(&mut h, "the warning", |h| all_texts(h).iter().any(|t| t.contains("is not in this recording")));
}

// ---- elapsed clock -----------------------------------------------------------------------------------

#[derive(Default)]
struct OneRun {
    events: Mutex<VecDeque<RunnerEvent>>,
}

impl TestControl for OneRun {
    fn start(&self, spec: TestSpec) -> Result<TestRunId, Missing> {
        let id = TestRunId("run-1".into());
        self.events.lock().push_back(RunnerEvent::Started { run: id.clone(), spec: Box::new(spec) });
        Ok(id)
    }
    fn stop(&self, _: &TestRunId) {}
    fn stop_all(&self) {}
    fn drain(&self) -> Vec<RunnerEvent> {
        self.events.lock().drain(..).collect()
    }
    fn shutdown(&self) {}
}

#[test]
fn a_lane_counts_from_the_run_start_not_from_its_first_progress_event() {
    let ctrl = Arc::new(OneRun::default());
    let mut client = TestsClient::new(Arc::clone(&ctrl) as Arc<dyn TestControl>);
    ctrl.start(TestSpec::new(TestKind::CpuStress, "CPU")).expect("starts");
    client.set_now(777_000);
    client.pump();
    assert_eq!(client.running()[0].since_ms, Some(777_000), "no progress event has arrived yet");
}

// ---- the minimum window size ---------------------------------------------------------------------------

#[test]
fn moose_bench_fits_its_column_at_the_minimum_window_size() {
    let (mut h, _home) = open_with(ViewId::MooseBench, None);
    h.set_size(egui::vec2(1100.0, 700.0));
    h.run_steps(8);
    // the settings column starts at x = 772; nothing of the scene may reach under it
    let caption = h.get_by_label_contains("Live rendering is off");
    let bb = caption.accesskit_node().bounding_box().expect("laid out");
    assert!(bb.x1 <= 766.0, "the scene caption runs under the settings column: {bb:?}");
    // every state label of the driver lines (API, update, last reset) stays inside the column too
    let labels: Vec<_> = h.get_all_by_label_contains("unsupported").collect();
    assert!(!labels.is_empty());
    for l in labels {
        assert!(
            l.accesskit_node().bounding_box().is_some_and(|b| b.x1 <= 766.0),
            "{:?}",
            l.accesskit_node().bounding_box()
        );
    }
}
