//! The Stability view, driven through the whole application with fakes: nothing here starts a real test,
//! touches a GPU or reads a device.

mod common;

use common::{Home, all_texts, demo_init, realistic_init, settled};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderLink, RecorderStatus};
use hypsicare_app::services::testctl::TestControl;
use hypsicare_core::{
    Missing, TestKind, TestMismatch, TestProgress, TestResult, TestRunId, TestSpec, Timestamp, Verdict,
};
use hypsicare_engines::RunnerEvent;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

const NOW: i64 = common::NOW_MS;

/// A test control that records what it is asked and replays scripted events.
#[derive(Default)]
struct FakeTests {
    started: Mutex<Vec<TestSpec>>,
    stopped: Mutex<Vec<String>>,
    stop_all_calls: Mutex<usize>,
    events: Mutex<VecDeque<RunnerEvent>>,
    fail_start: Mutex<bool>,
    /// A recorder to look at whenever a test starts, and what it said each time.
    watch: Mutex<Option<Arc<FakeRecorder>>>,
    recording_at_start: Mutex<Vec<bool>>,
}

impl FakeTests {
    fn push(&self, e: RunnerEvent) {
        self.events.lock().push_back(e);
    }
}

impl TestControl for FakeTests {
    fn start(&self, spec: TestSpec) -> Result<TestRunId, Missing> {
        if *self.fail_start.lock() {
            return Err(Missing::not_present("no usable GPU: fake"));
        }
        if let Some(rec) = self.watch.lock().as_ref() {
            let on = matches!(rec.status(), RecorderStatus::Recording { .. });
            self.recording_at_start.lock().push(on);
        }
        let mut s = self.started.lock();
        s.push(spec.clone());
        let id = TestRunId(format!("fake-run-{}", s.len()));
        self.events.lock().push_back(RunnerEvent::Started { run: id.clone(), spec: Box::new(spec) });
        Ok(id)
    }
    fn stop(&self, run: &TestRunId) {
        self.stopped.lock().push(run.0.clone());
    }
    fn stop_all(&self) {
        *self.stop_all_calls.lock() += 1;
    }
    fn drain(&self) -> Vec<RunnerEvent> {
        self.events.lock().drain(..).collect()
    }
    fn shutdown(&self) {}
}

fn spec(kind: TestKind, name: &str, secs: u64) -> TestSpec {
    let mut s = TestSpec::new(kind, name);
    s.duration_limit = Some(Duration::from_secs(secs));
    s
}

fn progress(run: &str, frac: f32, errors: u64, ts_ms: i64, metrics: &[(&str, f64)]) -> RunnerEvent {
    RunnerEvent::Progress(TestProgress {
        run: TestRunId(run.into()),
        ts: Timestamp::new(ts_ms, 0),
        fraction: Some(frac),
        phase: "walking ones".into(),
        errors,
        metrics: metrics.iter().map(|(n, v)| ((*n).to_string(), *v)).collect(),
    })
}

/// Two lanes already running: CPU (clean) and RAM (two verified errors, first one 94 s in).
fn scripted_lanes(t: &FakeTests) {
    t.push(RunnerEvent::Started {
        run: TestRunId("lane-cpu".into()),
        spec: Box::new(spec(TestKind::CpuStress, "CPU stress \u{b7} Quick check", 300)),
    });
    t.push(RunnerEvent::Started {
        run: TestRunId("lane-ram".into()),
        spec: Box::new(spec(TestKind::Ram, "RAM test \u{b7} Quick check", 300)),
    });
    t.push(progress("lane-cpu", 0.46, 0, NOW - 138_000, &[("iterations_per_s", 1840.0), ("workers", 16.0)]));
    t.push(progress("lane-ram", 0.1, 0, NOW - 138_000, &[("covered_mib", 1024.0)]));
    t.push(RunnerEvent::Mismatch {
        run: TestRunId("lane-ram".into()),
        m: TestMismatch {
            ts: Timestamp::new(NOW - 44_000, 0),
            worker: 1,
            location: "region 1, word 0x2a10".into(),
            expected: "0x1".into(),
            actual: "0x3".into(),
            detail: String::new(),
        },
    });
    t.push(progress("lane-ram", 0.3, 2, NOW - 30_000, &[("covered_mib", 4096.0), ("verify_mib_per_s", 5120.0)]));
}

struct Rig {
    h: Harness<'static, Shell>,
    tests: Arc<FakeTests>,
    rec: Arc<FakeRecorder>,
    _home: Home,
}

fn rig_with(status: RecorderStatus, lanes: bool) -> Rig {
    let home = Home::new(true);
    let (mut init, clock) = demo_init(&home);
    let tests = Arc::new(FakeTests::default());
    if lanes {
        scripted_lanes(&tests);
    }
    let rec = Arc::new(FakeRecorder::new(status));
    *tests.watch.lock() = Some(Arc::clone(&rec));
    let mut parts = ServiceParts::demo(clock.as_clock());
    parts.tests = Arc::clone(&tests) as Arc<dyn TestControl>;
    parts.recorder = Arc::clone(&rec) as Arc<dyn hypsicare_app::services::recorder::RecorderLink>;
    init.parts = Some(parts);
    init.view = Some(ViewId::Stability);
    let mut h = settled(init);
    // tall enough that every card of the left column is on screen (kittest cannot click what is off screen)
    h.set_size(egui::vec2(1280.0, 2600.0));
    h.run_steps(6);
    Rig { h, tests, rec, _home: home }
}

fn rig() -> Rig {
    rig_with(RecorderStatus::NotRecording, false)
}

fn has(h: &Harness<'static, Shell>, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn click_button(h: &mut Harness<'static, Shell>, label: &str) {
    h.get_by_role_and_label(Role::Button, label).click();
    h.run_steps(4);
}

fn wait_for(h: &mut Harness<'static, Shell>, what: &str, mut f: impl FnMut(&Harness<'static, Shell>) -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !f(h) {
        assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn the_view_renders_in_demo_mode_with_the_design_wording() {
    let r = rig();
    for needle in [
        "Quick check (5 min)",
        "Sustained (1 h)",
        "Alternating load / idle",
        "Custom",
        "Stop on first error",
        "Temperature limit",
        "Max errors",
        "Will use 16 of 16 threads, 5.5 GiB RAM, 0 B disk writes.",
        "Start recording too",
        "Start 2 tests",
        "No errors detected",
        "Errors verified \u{2014} 3",
        "Interrupted \u{2014} stopped by user",
        "Could not run \u{2014} no usable GPU",
        "Unsupported \u{2014} the raw device needs the privileged helper",
        "covered 7.9 GiB of 32.0 GiB installed; 24.1 GiB not accessible while Linux is running",
        "When to use an offline memory test",
    ] {
        assert!(
            has(&r.h, needle),
            "missing {needle:?}; estimate texts: {:?}",
            all_texts(&r.h).iter().filter(|t| t.contains("Will use")).collect::<Vec<_>>()
        );
    }
    let texts = all_texts(&r.h);
    let forbidden = ["PASS", "Healthy", "Test failed to run", "Errors detected"];
    for t in &texts {
        assert!(!forbidden.iter().any(|f| t.contains(f)), "wrong verdict vocabulary: {t}");
    }
}

#[test]
fn unavailable_readings_are_states_never_zero() {
    let r = rig();
    // CPU power is root-only in the demo, the GPU memory clock sleeps, the throttle counter is unsupported
    assert!(has(&r.h, "needs permission"));
    assert!(has(&r.h, "asleep"));
    assert!(has(&r.h, "unsupported"));
    for t in all_texts(&r.h) {
        if t.starts_with("CPU package") || t.starts_with("GPU memory") || t.starts_with("CPU thermal") {
            assert!(!t.contains("0 W") && !t.contains("0 Hz") && !t.contains("0.0"), "a state shown as a number: {t}");
        }
    }
    // the unreadable inaccessible-memory figure is named unknown
    assert!(has(&r.h, "the part not accessible while Linux is running is unknown (read failed)"));
}

#[test]
fn start_asks_for_confirmation_and_then_starts_the_exact_specs() {
    let mut r = rig();
    click_button(&mut r.h, "Start 2 tests");
    assert!(r.tests.started.lock().is_empty(), "nothing starts before the confirmation");
    assert!(has(&r.h, "Start stability tests?"));
    assert!(has(&r.h, "CPU stress \u{b7} Quick check"));
    assert!(has(&r.h, "[cpu_stress]"));
    assert!(has(&r.h, "No password prompt follows."));
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "both starts", |_| r.tests.started.lock().len() == 2);
    let s = r.tests.started.lock().clone();
    assert_eq!((s[0].kind, s[1].kind), (TestKind::CpuStress, TestKind::Ram));
    assert!(s.iter().all(|s| s.duration_limit == Some(Duration::from_secs(300))));
    assert_eq!(s[1].name, "RAM test \u{b7} Quick check");
    // "Start recording too" is on by default and the recorder was off
    wait_for(&mut r.h, "the recorder start", |_| r.rec.calls().iter().any(|c| c == "start"));
}

#[test]
fn tests_start_only_once_the_recorder_records_so_test_started_is_not_lost() {
    let mut r = rig();
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "both starts", |_| r.tests.started.lock().len() == 2);
    let seen = r.tests.recording_at_start.lock().clone();
    assert_eq!(seen, [true, true], "a test began before the recorder had a session to put its record in");
}

#[test]
fn an_unreachable_recorder_does_not_hold_the_tests_back_and_the_user_is_told() {
    let mut r = rig_with(RecorderStatus::Unreachable { reason: "socket missing".into() }, false);
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "both starts", |_| r.tests.started.lock().len() == 2);
    wait_for(&mut r.h, "the warning", |h| has(h, "not on the timeline"));
}

#[test]
fn cancelling_the_confirmation_starts_nothing() {
    let mut r = rig();
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Cancel");
    r.h.run_steps(5);
    assert!(r.tests.started.lock().is_empty());
    assert!(r.rec.calls().is_empty());
    assert!(!has(&r.h, "Start stability tests?"));
}

#[test]
fn start_recording_too_can_be_declined_and_is_not_offered_while_recording() {
    let mut r = rig();
    r.h.get_by_role_and_label(Role::CheckBox, "Start recording too").click();
    r.h.run_steps(3);
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "starts", |_| r.tests.started.lock().len() == 2);
    r.h.run_steps(10);
    assert!(r.rec.calls().is_empty(), "calls: {:?}", r.rec.calls());

    let rec = FakeRecorder::recording(NOW - 60_000);
    let r2 = rig_with(rec.status(), false);
    assert!(r2.h.query_by_label("Start recording too").is_none());
    assert!(has(&r2.h, "Recording: the tests will appear on the timeline."));
}

#[test]
fn presets_choose_components_durations_and_load_shapes() {
    let mut r = rig();
    click_button(&mut r.h, "Sustained (1 h)");
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "starts", |_| r.tests.started.lock().len() == 2);
    assert!(r.tests.started.lock().iter().all(|s| s.duration_limit == Some(Duration::from_secs(3600))));

    let mut r = rig();
    click_button(&mut r.h, "Alternating load / idle");
    assert!(has(&r.h, "Start 1 test"));
    click_button(&mut r.h, "Start 1 test");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "start", |_| r.tests.started.lock().len() == 1);
    let s = r.tests.started.lock()[0].clone();
    assert_eq!(s.duration_limit, Some(Duration::from_secs(1200)));
    let mode = &s.params["mode"];
    assert_eq!(mode["burst"]["load_ms"], 15_000, "params: {}", s.params);
}

#[test]
fn global_limits_reach_the_started_specs() {
    let mut r = rig();
    r.h.get_by_role_and_label(Role::CheckBox, "Stop on first error").click();
    r.h.get_by_role_and_label(Role::CheckBox, "Max errors").click();
    // the temperature limit is on from the start (90 degrees C); only the other two are ticked here
    r.h.run_steps(3);
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "starts", |_| r.tests.started.lock().len() == 2);
    for s in r.tests.started.lock().iter() {
        assert!(s.stop.on_first_error);
        assert_eq!(s.stop.max_errors, Some(10));
        assert_eq!(s.stop.max_temp_c, Some(90.0));
    }
}

#[test]
fn the_temperature_limit_is_on_by_default_says_what_it_covers_and_can_be_switched_off() {
    let mut r = rig();
    assert!(has(&r.h, "Stops CPU and RAM tests at the CPU sensor"), "the label names the components it covers");
    r.h.get_by_role_and_label(Role::CheckBox, "Temperature limit").click();
    r.h.run_steps(3);
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "starts", |_| r.tests.started.lock().len() == 2);
    assert!(r.tests.started.lock().iter().all(|s| s.stop.max_temp_c.is_none()), "unticked means no limit");
}

#[test]
fn an_incomplete_storage_selection_blocks_start_and_says_why() {
    let mut r = rig();
    r.h.get_by_role_and_label(Role::CheckBox, "Storage").click();
    r.h.run_steps(4);
    assert!(has(&r.h, "Storage: enter the file or device to read."));
    assert!(r.h.get_by_role_and_label(Role::Button, "Start 3 tests").accesskit_node().is_disabled());
    assert!(has(&r.h, "Reads every block twice and compares. Nothing is written."));
}

#[test]
fn a_device_the_user_cannot_read_is_reported_before_anything_starts() {
    let mut r = rig();
    r.h.get_by_role_and_label(Role::CheckBox, "Storage").click();
    r.h.run_steps(4);
    let inputs = r.h.get_all_by_role(Role::TextInput).collect::<Vec<_>>();
    let path = inputs.last().expect("the path field");
    path.focus();
    r.h.run_steps(2);
    r.h.get_all_by_role(Role::TextInput).last().expect("field").type_text("/dev/sdb");
    r.h.run_steps(3);
    click_button(&mut r.h, "Start 3 tests");
    wait_for(&mut r.h, "the check", |h| has(h, "needs permission"));
    assert!(has(&r.h, "Storage: needs permission"));
    assert!(!has(&r.h, "Start stability tests?"), "no confirmation for a target that cannot be read");
    assert!(r.tests.started.lock().is_empty());
}

#[test]
fn gpu_and_vram_entries_show_the_adapter_and_start_gpu_specs() {
    let mut r = rig();
    r.h.get_by_role_and_label(Role::CheckBox, "GPU compute").click();
    r.h.run_steps(3);
    r.h.get_by_role_and_label(Role::CheckBox, "VRAM").click();
    r.h.run_steps(3);
    wait_for(&mut r.h, "the adapter list", |h| has(h, "Demo GPU 12 GB (synthetic)"));
    click_button(&mut r.h, "Start 4 tests");
    assert!(has(&r.h, "[gpu_compute]") && has(&r.h, "[vram]"));
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "starts", |_| r.tests.started.lock().len() == 4);
    let kinds: Vec<_> = r.tests.started.lock().iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [TestKind::CpuStress, TestKind::Ram, TestKind::GpuCompute, TestKind::Vram]);
}

#[test]
fn heat_can_run_alongside_cpu_ram_and_vram() {
    let mut r = rig();
    r.h.get_by_role_and_label(Role::CheckBox, "GPU compute").click();
    r.h.run_steps(3);
    r.h.get_by_label("Heat stress").click();
    r.h.run_steps(3);
    assert!(has(&r.h, "Continuous floating-point"));
    r.h.get_by_role_and_label(Role::CheckBox, "VRAM").click();
    r.h.run_steps(3);
    click_button(&mut r.h, "Start 4 tests");
    assert!(has(&r.h, "GPU heat stress"));
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "four tests", |_| r.tests.started.lock().len() == 4);
    let tests = r.tests.started.lock();
    assert_eq!(
        tests.iter().map(|s| s.kind).collect::<Vec<_>>(),
        [TestKind::CpuStress, TestKind::Ram, TestKind::GpuCompute, TestKind::Vram]
    );
    assert_eq!(tests[2].params["mode"], "heat");
    assert_eq!(tests[2].duration_limit, tests[0].duration_limit);
    assert!(tests[2].duration_limit.is_some());
    assert!(tests[2].stop.max_temp_c.is_some());
}

#[test]
fn a_failed_start_is_reported_not_swallowed() {
    let mut r = rig();
    *r.tests.fail_start.lock() = true;
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "the error toast", |h| has(h, "A test could not start"));
}

#[test]
fn lanes_show_progress_errors_rates_and_the_ram_coverage_sentence() {
    let r = rig_with(RecorderStatus::NotRecording, true);
    for needle in [
        "CPU stress \u{b7} Quick check",
        "RAM test \u{b7} Quick check",
        "00:02:18 of 00:05:00",
        "Errors 0",
        "Errors 2",
        "time to first error: none so far",
        "first error after 1 min 34 s",
        "Rate 1840 iterations/s",
        "Workers 16",
        "Verify rate 5.0 GiB/s",
        "latest mismatch: region 1, word 0x2a10",
        "covered 4.0 GiB of 32.0 GiB installed; 28.0 GiB not accessible while Linux is running",
        "2 running",
    ] {
        assert!(has(&r.h, needle), "missing {needle:?}");
    }
}

#[test]
fn the_offline_guidance_opens_from_the_link() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    assert!(!has(&r.h, "Memory used by the kernel, by other processes"));
    r.h.get_all_by_role_and_label(Role::Link, "When to use an offline memory test").next().expect("a link").click();
    r.h.run_steps(4);
    assert!(has(&r.h, "MemTest86+"), "the guidance text is shown");
}

#[test]
fn per_test_stop_and_stop_all_reach_the_runner() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    let stops = r.h.get_all_by_role_and_label(Role::Button, "Stop").collect::<Vec<_>>();
    assert_eq!(stops.len(), 2);
    stops[1].click();
    r.h.run_steps(4);
    assert_eq!(r.tests.stopped.lock().as_slice(), ["lane-ram"]);
    // the top bar has its own Stop all; the view's is the one inside the page
    let all = r.h.get_all_by_role_and_label(Role::Button, "Stop all").collect::<Vec<_>>();
    assert!(!all.is_empty());
    all.last().expect("button").click();
    r.h.run_steps(5);
    assert_eq!(*r.tests.stop_all_calls.lock(), 1);
}

#[test]
fn finished_runs_become_verdict_rows() {
    let mut r = rig_with(FakeRecorder::recording(NOW - 60_000).status(), true);
    r.h.run_steps(10);
    let mut res = TestResult::with_verdict(
        TestRunId("lane-ram".into()),
        spec(TestKind::Ram, "RAM test \u{b7} Quick check", 300),
        Timestamp::new(NOW - 138_000, 0),
        Timestamp::new(NOW - 10_000, 0),
        Verdict::VerifiedErrors { count: 2 },
    );
    res.time_to_first_error = Some(Duration::from_secs(94));
    r.tests.push(RunnerEvent::Finished(Box::new(res)));
    wait_for(&mut r.h, "the verdict row", |h| has(h, "Errors verified \u{2014} 2"));
    assert!(has(&r.h, "1 running"), "the RAM lane left the live panel");
    // a finished RAM run without coverage says so instead of inventing numbers
    assert!(has(&r.h, "no memory was covered"));
}

#[test]
fn details_of_a_finished_run_list_the_evidence() {
    let mut r = rig();
    let details = r.h.get_all_by_role_and_label(Role::Button, "Details").collect::<Vec<_>>();
    details[2].click();
    r.h.run_steps(4);
    assert!(has(&r.h, "first error after 1 min 34 s"));
    assert!(has(&r.h, "region 2, word 0x1f4a20 expected 0xaaaaaaaaaaaaaaaa got 0xaaaaaaaaaaaaaaae"));
    assert!(has(&r.h, "3 errors"));
}

#[test]
fn the_real_provider_path_shows_an_empty_run_panel_honestly() {
    // a source that is not synthetic selects the real provider (reads /proc and /sys only)
    let home = Home::new(true);
    let mut init = realistic_init(&home, "bench");
    init.view = Some(ViewId::Stability);
    let mut h = settled(init);
    wait_for(&mut h, "the host facts", |h| has(h, "Will use "));
    // the realistic shell's fake runner has two lanes; the real view must not invent finished demo rows
    assert!(!has(&h, "Errors verified"), "the real view never shows demo results");
    assert!(!has(&h, "Finished"));
}
