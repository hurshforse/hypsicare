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
        "Covered 7.9 GiB of 32.0 GiB installed; 24.1 GiB not accessible while Linux is running",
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
    // one line per test, in words
    let limit = "stops at 90 \u{b0}C";
    assert!(has(&r.h, &format!("CPU stress \u{b7} Quick check: 5 min, 8 workers, {limit}")), "{:?}", all_texts(&r.h));
    assert!(has(&r.h, "RAM test \u{b7} Quick check: 5 min, ") && has(&r.h, "locks up to"));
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

/// The foot says it in one line; the whole reason is in the tooltip.
#[test]
fn the_reason_of_an_unreachable_recorder_is_whole_in_the_tooltip() {
    let reason = "the recorder program was not found next to this program or on PATH, and no socket answered at /run/user/1000/hypsicare/recorder.sock";
    let mut r = rig_with(RecorderStatus::Unreachable { reason: reason.into() }, false);
    let line = "Recorder unreachable: these tests will not be recorded.";
    let at = r.h.get_by_label(line).rect().center();
    r.h.hover_at(at);
    wait_for(&mut r.h, "the tooltip", |h| h.query_by_label(reason).is_some());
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
    assert!(has(&r.h, "GPU compute \u{b7} Custom: until its work is done"), "{:?}", all_texts(&r.h));
    assert!(has(&r.h, "VRAM test \u{b7} Custom: ") && has(&r.h, "of video memory"));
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
        "Time to first error none so far",
        "Time to first error 1 min 34 s",
        "Rate 1840 iterations/s",
        "Workers 16",
        "Verify rate 5.0 GiB/s",
        "Latest mismatch: region 1, word 0x2a10",
        "Covered 4.0 GiB of 32.0 GiB installed; 28.0 GiB not accessible while Linux is running",
        "2 running",
    ] {
        assert!(has(&r.h, needle), "missing {needle:?}");
    }
}

#[test]
fn a_test_that_reports_no_share_of_its_work_is_not_drawn_at_zero() {
    let mut r = rig_with(RecorderStatus::NotRecording, false);
    r.tests.push(RunnerEvent::Started {
        run: TestRunId("stress".into()),
        spec: Box::new(TestSpec::new(TestKind::GpuStress, "Hypsi Bench stress: 1080p")),
    });
    let bars = |h: &Harness<'static, Shell>| h.query_all_by_role(Role::ProgressIndicator).count();
    wait_for(&mut r.h, "the lane", |h| has(h, "1 running"));
    assert!(has(&r.h, "Waiting for the first progress report"), "{:?}", all_texts(&r.h));
    assert_eq!(bars(&r.h), 0);
    r.tests.push(RunnerEvent::Progress(TestProgress {
        run: TestRunId("stress".into()),
        ts: Timestamp::new(NOW - 5_000, 0),
        fraction: None,
        phase: "full load".into(),
        errors: 0,
        metrics: Vec::new(),
    }));
    wait_for(&mut r.h, "the report", |h| has(h, "This test reports no percentage"));
    assert_eq!(bars(&r.h), 0);
    let stop = |r: &Rig| r.h.get_by_role_and_label(Role::Button, "Stop").rect();
    let facts = |r: &Rig| r.h.get_by_label("Errors 0").rect().top() - stop(r).top();
    let without = facts(&r);
    // the card keeps its height when a percentage arrives
    r.tests.push(progress("stress", 0.4, 0, NOW - 4_000, &[]));
    wait_for(&mut r.h, "the bar", |h| bars(h) == 1);
    r.h.run_steps(4);
    assert!((facts(&r) - without).abs() < 0.5, "{} and {without}", facts(&r));
}

#[test]
fn details_show_the_evidence_of_a_finding() {
    use hypsicare_core::{Confidence, Evidence, Finding, Novelty, Severity};
    let mut r = rig_with(RecorderStatus::NotRecording, false);
    r.h.run_steps(6);
    let mut res = TestResult::with_verdict(
        TestRunId("net".into()),
        spec(TestKind::NetGuided, "Guided network test", 60),
        Timestamp::new(NOW - 70_000, 0),
        Timestamp::new(NOW - 10_000, 0),
        Verdict::ProblemsDetected { count: 1 },
    );
    res.findings = vec![Finding {
        id: "net.guided.route_change".into(),
        title: "Routing or gateway changed during the test".into(),
        confidence: Confidence::Verified,
        severity: Severity::Warning,
        summary: "The routing table changed while testing.".into(),
        evidence: vec![Evidence {
            description: "+8000 ms: default gateway 192.0.2.1 via wlp3s0 -> none".into(),
            events: Vec::new(),
            metrics: Vec::new(),
            test: None,
        }],
        missing: Vec::new(),
        next_tests: Vec::new(),
        novelty: Novelty::New,
    }];
    r.tests.push(RunnerEvent::Finished(Box::new(res)));
    wait_for(&mut r.h, "the finished row", |h| has(h, "Guided network test"));
    r.h.run_steps(4);
    r.h.get_all_by_role_and_label(Role::Button, "Details").next().expect("the new row").click_accesskit();
    r.h.run_steps(4);
    assert!(has(&r.h, "192.0.2.1 via wlp3s0 -> none"), "{:?}", all_texts(&r.h));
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
    assert!(has(&r.h, "No memory was covered"));
}

/// On a small window the result of the test that just ended is on screen, not below four idle graphs.
#[test]
fn a_finished_result_is_on_screen_in_a_small_window() {
    for size in [(480.0, 480.0), (800.0, 600.0), (1100.0, 700.0)] {
        let mut r = rig_with(RecorderStatus::NotRecording, false);
        hypsicare_app::headless::set_window_size(&mut r.h, size);
        r.h.run_steps(6);
        let ram = spec(TestKind::Ram, "RAM test \u{b7} Quick check", 300);
        r.tests.push(RunnerEvent::Started { run: TestRunId("lane-ram".into()), spec: Box::new(ram.clone()) });
        r.h.run_steps(8);
        let res = TestResult::with_verdict(
            TestRunId("lane-ram".into()),
            ram,
            Timestamp::new(NOW - 138_000, 0),
            Timestamp::new(NOW - 10_000, 0),
            Verdict::VerifiedErrors { count: 7 },
        );
        r.tests.push(RunnerEvent::Finished(Box::new(res)));
        wait_for(&mut r.h, "the verdict row", |h| h.query_all_by_label("Errors verified \u{2014} 7").next().is_some());
        r.h.run_steps(20);
        let window = r.h.ctx.content_rect();
        let at = r.h.get_all_by_label("Errors verified \u{2014} 7").next().expect("the chip").rect();
        assert!(window.contains_rect(at), "{size:?}: the verdict is at {at:?}");
    }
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

// ---- sizes -------------------------------------------------------------------------------------------

/// Widgets that leave the window sideways or are cut off sideways by the area they are in.
fn sideways(h: &Harness<'static, Shell>) -> Vec<String> {
    let width = h.ctx.content_rect().width();
    h.ctx.viewport(|v| {
        let mut out = Vec::new();
        for (layer, list) in v.prev_pass.widgets.layers() {
            if !matches!(layer.order, egui::Order::Background | egui::Order::Middle) {
                continue;
            }
            for w in list.iter().filter(|w| w.visible && w.rect.width() > 0.0) {
                // egui's root reaches 8 points past the window
                let outside = w.rect.max.x > width + 9.0 || w.rect.min.x < -9.0;
                let cut = w.interact_rect.width() < w.rect.max.x.min(width) - w.rect.min.x.max(0.0) - 4.0;
                if outside || cut {
                    out.push(format!("{:?} shows {:.0}", w.rect, w.interact_rect.width()));
                }
            }
        }
        out
    })
}

fn size(h: &mut Harness<'static, Shell>, native: (f32, f32)) {
    hypsicare_app::headless::set_window_size(h, native);
    h.run_steps(8);
}

fn on_screen(h: &Harness<'static, Shell>, label: &str) -> bool {
    h.ctx.content_rect().contains_rect(h.get_by_role_and_label(Role::Button, label).rect())
}

const NARROW: [(f32, f32); 4] = [(320.0, 420.0), (480.0, 480.0), (640.0, 800.0), (800.0, 600.0)];

#[test]
fn every_option_and_the_live_run_fit_every_width() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    for c in ["Storage", "GPU compute", "VRAM"] {
        r.h.get_by_role_and_label(Role::CheckBox, c).click();
        r.h.run_steps(4);
    }
    wait_for(&mut r.h, "the adapter list", |h| has(h, "Demo GPU 12 GB (synthetic)"));
    for storage_mode in ["Read verify", "Write test (bounded temporary file)"] {
        size(&mut r.h, (1280.0, 2600.0));
        click_button(&mut r.h, storage_mode);
        for s in NARROW {
            size(&mut r.h, s);
            for tab in ["Set up", "Live run (2 running)"] {
                click_button(&mut r.h, tab);
                assert_eq!(sideways(&r.h), Vec::<String>::new(), "{tab} at {s:?}, {storage_mode}");
                assert!(on_screen(&r.h, "Start 5 tests"), "{tab} at {s:?}");
            }
        }
        for s in [(1100.0, 700.0), (1280.0, 800.0), (2560.0, 1440.0)] {
            size(&mut r.h, s);
            assert_eq!(sideways(&r.h), Vec::<String>::new(), "{s:?}, {storage_mode}");
            assert!(on_screen(&r.h, "Start 5 tests"), "{s:?}");
            assert!(r.h.query_by_label("Set up").is_none(), "side by side at {s:?}");
        }
    }
}

#[test]
fn a_narrow_page_opens_on_the_live_run_and_the_setup_is_one_click_away() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    size(&mut r.h, (640.0, 800.0));
    assert!(has(&r.h, "Errors 2"), "running tests are shown first");
    assert!(!has(&r.h, "Stop on first error"));
    click_button(&mut r.h, "Set up");
    assert!(has(&r.h, "Stop on first error") && !has(&r.h, "Errors 2"));
    // the offline guidance opens in place, not in the half that is out of sight
    size(&mut r.h, (640.0, 2600.0));
    r.h.get_by_role_and_label(Role::Link, "When to use an offline memory test").click();
    r.h.run_steps(4);
    assert!(has(&r.h, "MemTest86+"));
}

#[test]
fn starting_from_a_narrow_setup_shows_the_live_run() {
    let mut r = rig();
    size(&mut r.h, (640.0, 800.0));
    assert!(has(&r.h, "Stop on first error"), "nothing runs: the setup comes first");
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "the live run", |h| has(h, "2 running") && !has(h, "Stop on first error"));
}

#[test]
fn a_finished_row_with_its_details_fits_a_narrow_page() {
    let mut r = rig();
    r.h.get_all_by_role_and_label(Role::Button, "Details").nth(2).expect("a row").click();
    r.h.run_steps(4);
    for s in NARROW {
        size(&mut r.h, s);
        click_button(&mut r.h, "Live run and results");
        assert_eq!(sideways(&r.h), Vec::<String>::new(), "{s:?}");
    }
}

#[test]
fn a_suggestion_turns_a_narrow_page_to_the_setup_and_fits() {
    for s in [(480.0, 480.0), (640.0, 800.0)] {
        let mut r = rig_with(RecorderStatus::NotRecording, true);
        size(&mut r.h, s);
        assert!(has(&r.h, "Errors 2"), "the live run is shown first at {s:?}");
        let handoff = hypsicare_app::state::StabilityHandoff {
            suggestion_id: "ram.pattern".into(),
            spec: spec(TestKind::Ram, "RAM test around the incident", 600),
            rationale: "Memory errors can look like random crashes.".into(),
            for_findings: vec!["Machine check".into()],
            session: hypsicare_core::SessionId::new(NOW - 1, 1),
        };
        // suggestions come from another view
        r.h.state_mut().app.as_mut().expect("app").state.navigate(ViewId::Overview);
        r.h.run_steps(3);
        r.h.state_mut().app.as_mut().expect("app").state.suggest_test(handoff);
        wait_for(&mut r.h, "the suggestion card", |h| has(h, "Nothing has started"));
        r.h.run_steps(4);
        assert!(has(&r.h, "Suggested: RAM test around the incident") && !has(&r.h, "Errors 2"), "{s:?}");
        assert_eq!(sideways(&r.h), Vec::<String>::new(), "{s:?}");
    }
}

#[test]
fn the_confirmation_says_whether_the_tests_are_recorded() {
    let mut r = rig();
    click_button(&mut r.h, "Start 2 tests");
    assert!(has(&r.h, "A recording starts too."));
    click_button(&mut r.h, "Cancel");
    r.h.get_by_role_and_label(Role::CheckBox, "Start recording too").click();
    r.h.run_steps(3);
    click_button(&mut r.h, "Start 2 tests");
    assert!(has(&r.h, "These tests will not be recorded."));
}

/// At the first window size a finished run is one row: its name and its buttons stand on one line, and the time says
/// which clock it is.
#[test]
fn a_finished_run_is_one_row_at_1280() {
    let mut r = rig();
    size(&mut r.h, (1280.0, 2600.0));
    let row = |h: &Harness<'static, Shell>, name: &str| h.get_all_by_label(name).last().expect(name).rect();
    let name = row(&r.h, "CPU stress \u{b7} Quick check");
    let buttons = r.h.get_all_by_role_and_label(Role::Button, "Details").map(|n| n.rect()).collect::<Vec<_>>();
    assert!(buttons.iter().any(|b| (b.center().y - name.center().y).abs() < 1.0), "{name:?} {buttons:?}");
    assert!(has(&r.h, " UTC \u{b7} 5 min 0 s"), "{:?}", all_texts(&r.h));
    // stacked, the button stays at the right of the name
    size(&mut r.h, (480.0, 2600.0));
    click_button(&mut r.h, "Live run and results");
    let name = row(&r.h, "CPU stress \u{b7} Quick check");
    let first = r.h.get_all_by_role_and_label(Role::Button, "Details").next().expect("a button").rect();
    assert!((first.center().y - name.center().y).abs() < 1.0 && first.min.x > name.max.x, "{name:?} {first:?}");
}

/// The kernels are named in words, in columns.
#[test]
fn the_cpu_kernels_stand_in_columns_under_readable_names() {
    let mut r = rig();
    size(&mut r.h, (1280.0, 2600.0));
    let names = ["Large primes", "Integer transform", "Matrix maths", "FFT", "SHA-256", "CRC", "Integer mix"];
    let mut lefts: Vec<i32> =
        names.map(|n| r.h.get_by_role_and_label(Role::CheckBox, n).rect().min.x.round() as i32).to_vec();
    lefts.sort_unstable();
    lefts.dedup();
    assert!(lefts.len() < names.len() - 2, "{lefts:?}");
    assert!(!has(&r.h, "mersenne_ll"));
    r.h.get_by_role_and_label(Role::CheckBox, "FFT").click();
    r.h.run_steps(4);
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "both starts", |_| r.tests.started.lock().len() == 2);
    let params = r.tests.started.lock()[0].params.to_string();
    assert!(params.contains("mersenne_ll") && !params.contains("fp_fft"), "{params}");
}

fn top_of(h: &Harness<'static, Shell>, label: &str) -> f32 {
    h.get_by_label(label).rect().center().y
}

#[test]
fn no_width_leaves_one_graph_card_alone() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    for width in [1100.0, 1280.0, 1440.0, 1600.0, 1760.0, 1920.0, 2200.0, 2560.0] {
        size(&mut r.h, (width, 2600.0));
        let heading = |g| r.h.get_by_role_and_label(Role::Label, g).rect().center().y;
        let tops = ["Temperature", "Power", "Clocks", "Throttling"].map(heading);
        let same = |a: usize, b: usize| (tops[a] - tops[b]).abs() < 1.0;
        // one, two or four to a row, never three
        let stacked = !same(0, 1) && !same(1, 2) && !same(2, 3);
        assert!(stacked || (same(0, 1) && same(2, 3)), "a card is alone at {width}: {tops:?}");
        // (wider windows are drawn at a larger automatic scale, so they hold fewer points)
        if width == 1920.0 {
            assert!(same(0, 3), "one row of four at {width}: {tops:?}");
        }
    }
}

#[test]
fn the_presets_and_the_cpu_choices_share_their_rows_at_1280() {
    let mut r = rig();
    size(&mut r.h, (1280.0, 800.0));
    let presets = ["Quick check (5 min)", "Sustained (1 h)", "Alternating load / idle", "Custom"];
    let tops = presets.map(|p| r.h.get_by_role_and_label(Role::Button, p).rect().center().y);
    assert!(tops.iter().all(|y| (y - tops[0]).abs() < 1.0), "{tops:?}");
    assert!((top_of(&r.h, "Working set") - top_of(&r.h, "Mode")).abs() < 1.0);
}

#[test]
fn a_start_that_fails_on_a_narrow_page_leaves_the_setup_in_view() {
    let mut r = rig();
    *r.tests.fail_start.lock() = true;
    size(&mut r.h, (640.0, 800.0));
    click_button(&mut r.h, "Start 2 tests");
    click_button(&mut r.h, "Start tests");
    wait_for(&mut r.h, "the error toast", |h| has(h, "A test could not start"));
    assert!(has(&r.h, "Stop on first error"));
}

#[test]
fn the_offline_guidance_keeps_a_readable_line_length_on_a_wide_window() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    size(&mut r.h, (1920.0, 2600.0));
    r.h.get_all_by_role_and_label(Role::Link, "When to use an offline memory test").next().expect("a link").click();
    r.h.run_steps(4);
    let width = r.h.get_by_label_contains("MemTest86+").rect().width();
    assert!(width > 100.0 && width < 700.0, "{width}");
}

#[test]
fn every_cpu_mode_fits_beside_the_working_set() {
    let mut r = rig_with(RecorderStatus::NotRecording, true);
    let mut shown = "Sustained";
    for mode in ["Load / idle bursts", "One core at a time"] {
        size(&mut r.h, (1280.0, 2600.0));
        r.h.get_by_role_and_label(Role::ComboBox, "Mode").click();
        r.h.run_steps(3);
        click_button(&mut r.h, mode);
        for s in [(1100.0, 700.0), (1280.0, 800.0), (1920.0, 1080.0)] {
            size(&mut r.h, s);
            assert_eq!(sideways(&r.h), Vec::<String>::new(), "{mode} at {s:?} (was {shown})");
        }
        shown = mode;
    }
}

#[test]
fn a_narrow_page_shows_the_live_run_for_tests_that_started_while_it_was_not_shown() {
    let mut r = rig();
    size(&mut r.h, (640.0, 800.0));
    r.h.state_mut().app.as_mut().expect("app").state.navigate(ViewId::Overview);
    r.h.run_steps(3);
    r.tests.push(RunnerEvent::Started {
        run: TestRunId("elsewhere".into()),
        spec: Box::new(spec(TestKind::Ram, "RAM test", 300)),
    });
    r.h.run_steps(5);
    r.h.state_mut().app.as_mut().expect("app").state.navigate(ViewId::Stability);
    r.h.run_steps(4);
    assert!(has(&r.h, "1 running") && !has(&r.h, "Stop on first error"));
}

#[test]
fn an_unenforced_temperature_limit_is_never_one_of_the_notes_left_out() {
    let mut r = rig_with(RecorderStatus::NotRecording, false);
    r.h.run_steps(6);
    let mut res = TestResult::with_verdict(
        TestRunId("bench".into()),
        spec(TestKind::GpuStress, "Hypsi Bench stress: 1080p", 60),
        Timestamp::new(NOW - 70_000, 0),
        Timestamp::new(NOW - 10_000, 0),
        Verdict::CompletedNoErrors,
    );
    let gpu = "The 90 \u{b0}C GPU temperature limit was NOT enforced: no GPU temperature sensor was readable during this run.";
    let cpu = "could not start the temperature monitor (x); the limit is not enforced";
    res.notes = (1..=5).map(|i| format!("ordinary note {i}")).chain([gpu.to_string(), cpu.to_string()]).collect();
    r.tests.push(RunnerEvent::Finished(Box::new(res)));
    wait_for(&mut r.h, "the finished row", |h| has(h, "Hypsi Bench stress: 1080p"));
    r.h.run_steps(4);
    r.h.get_all_by_role_and_label(Role::Button, "Details").next().expect("the new row").click_accesskit();
    r.h.run_steps(4);
    assert!(has(&r.h, gpu) && has(&r.h, cpu), "{:?}", all_texts(&r.h));
    // the other notes keep their four places
    assert!(has(&r.h, "ordinary note 4") && !has(&r.h, "ordinary note 5"));
}

/// Writes pictures of the states that a start picture cannot show when `HYPSICARE_SHOT_DIR` is set: every option, the
/// confirmation, running lanes and an opened result.
#[test]
fn screenshots_of_run_states_when_asked() {
    use hypsicare_app::theme::ThemeKind;
    let Some(dir) = std::env::var_os("HYPSICARE_SHOT_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("shot dir");
    let sizes = [(480.0, 800.0), (800.0, 600.0), (1280.0, 800.0), (1920.0, 1080.0)];
    for (theme, name) in [(ThemeKind::Dark, "dark"), (ThemeKind::Light, "light")] {
        for lanes in [false, true] {
            let home = Home::new(true);
            let (mut init, clock) = demo_init(&home);
            let tests = Arc::new(FakeTests::default());
            if lanes {
                scripted_lanes(&tests);
            }
            let mut parts = ServiceParts::demo(clock.as_clock());
            parts.tests = Arc::clone(&tests) as Arc<dyn TestControl>;
            init.parts = Some(parts);
            init.view = Some(ViewId::Stability);
            init.theme = Some(theme);
            init.persist_settings = false;
            let mut h = hypsicare_app::headless::harness_lenient(init, (1280.0, 3000.0), true);
            wait_for(&mut h, "the host facts", |h| has(h, "Will use "));
            h.run_steps(6);
            let shot = |h: &mut Harness<'static, Shell>, what: &str| {
                let file = format!("stability-{what}-{name}.png");
                h.render().expect("render").save(dir.join(file)).expect("save");
            };
            if lanes {
                h.get_all_by_role_and_label(Role::Button, "Details").nth(2).expect("a row").click();
                h.run_steps(4);
                shot(&mut h, "running-tall");
            } else {
                for c in ["Storage", "GPU compute", "VRAM", "Stop after a number of passes"] {
                    h.get_by_role_and_label(Role::CheckBox, c).click();
                    h.run_steps(4);
                }
                click_button(&mut h, "Write test (bounded temporary file)");
                h.get_by_label_contains("Patterns (").click();
                h.run_steps(20);
                shot(&mut h, "options-tall");
            }
            for (w, tall) in sizes {
                size(&mut h, (w, tall));
                shot(&mut h, &format!("{}-{w}x{tall}", if lanes { "running" } else { "options" }));
            }
            if !lanes {
                size(&mut h, (1280.0, 800.0));
                h.get_by_label_contains("Start 5 tests").click();
                wait_for(&mut h, "the confirmation", |h| has(h, "Start stability tests?"));
                for (w, tall) in [(1280.0, 800.0), (480.0, 800.0)] {
                    size(&mut h, (w, tall));
                    shot(&mut h, &format!("confirm-{w}x{tall}"));
                }
            }
            if let Some(a) = h.state_mut().app.as_mut() {
                a.shutdown();
            }
        }
    }
}
