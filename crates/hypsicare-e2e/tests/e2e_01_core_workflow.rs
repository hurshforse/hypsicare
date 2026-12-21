//! CRITERION: "Core workflow, end to end: record -> run tests -> annotate -> the machine dies -> next boot ->
//! the previous-run view tells the truth: where the recording stopped, which test was unfinished, what is
//! missing, and that nothing proves a crash; the incident report answers the four questions and says what
//! it cannot know."
//!
//! A real `hypsicared` child records with a hermetic sysroot fixture (so the boot id is under test control),
//! two real tests (CPU verified arithmetic, RAM 16 MiB) run through `hypsicare-engines`' `TestRunner` and are
//! forwarded to the recorder exactly the way the GUI does (`runner_event_record` of the app: Started,
//! Progress, Mismatch, Finished become `Record::Test*` sent with `RecorderClient::test_record`), an
//! annotation is added, a third (RAM) test is running when the daemon is SIGKILLed, and a new daemon with a
//! different boot id (the "next boot") starts. Then `hypsicare-analyze` answers.
//! Run: `cargo test -p hypsicare-e2e --test e2e_01_core_workflow -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::incident::{IncidentRequest, build_incident};
use hypsicare_analyze::previous_run::{
    EndingClass, NextBootSource, PreviousBootLogs, PreviousRunRequest, RecordingEnd, build_previous_run,
};
use hypsicare_analyze::query::{TestState, UNFINISHED_TEST_REASON};
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{BootId, Record, ResourceBudget, TestKind, TestSpec, Timestamp, Verdict};
use hypsicare_engines::{RunnerConfig, RunnerEvent, TestRunner};
use hypsicare_recorder::client::RecorderClient;
use serde_json::json;
use std::time::{Duration, Instant};

const BOOT_A: &str = "0123456789abcdef0123456789abcdef";
const BOOT_B: &str = "fedcba9876543210fedcba9876543210";
/// `DaemonOpts::default()`: checkpoint every second, sample every 250 ms.
const CHECKPOINT_MS: i64 = 1_000;
const INTERVAL_MS: i64 = 250;

/// Mirrors `hypsicare_app::services::recorder::runner_event_record`, which the GUI uses (the app crate
/// pulls in the whole GUI stack, so the three-line conversion is repeated here; keep them identical).
fn runner_event_record(ev: &RunnerEvent) -> Option<Record> {
    Some(match ev {
        RunnerEvent::Started { run, spec } => {
            Record::TestStarted { run: run.clone(), spec: (**spec).clone(), ts: Timestamp::now() }
        }
        RunnerEvent::Progress(p) => Record::TestProgress(p.clone()),
        RunnerEvent::Mismatch { run, m } => Record::TestMismatch { run: run.clone(), m: m.clone() },
        RunnerEvent::Finished(r) => Record::TestFinished((**r).clone()),
        _ => return None,
    })
}

fn forward(events: &hypsicare_engines::RunnerEvents, client: &mut RecorderClient) -> usize {
    let mut n = 0;
    for e in events.drain() {
        if let Some(r) = runner_event_record(&e) {
            client.test_record(r).expect("the recorder accepts test records");
            n += 1;
        }
    }
    n
}

fn cpu_spec() -> TestSpec {
    let mut s = TestSpec::new(TestKind::CpuStress, "e2e cpu verified arithmetic");
    s.params = json!({"kernels": ["mersenne_ll", "sha256"], "working_set": "small", "progress_interval_ms": 200});
    s.duration_limit = Some(Duration::from_millis(1000));
    s.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
    s
}

fn ram_spec(name: &str, passes: Option<u32>) -> TestSpec {
    let mut s = TestSpec::new(TestKind::Ram, name);
    s.params = json!({"patterns": ["solid_0"], "mlock": false, "progress_interval_ms": 100});
    if let Some(p) = passes {
        s.params["passes"] = json!(p);
    }
    s.budget =
        ResourceBudget { workers: Some(1), memory_bytes: Some(16 * 1024 * 1024), disk_bytes: None, intensity: 1.0 };
    s
}

#[test]
fn a_killed_recording_is_reported_as_what_it_is_and_not_as_a_crash() {
    let home = Home::new();
    let sys_a = SysFixture::new(BOOT_A);
    let sys_b = SysFixture::new(BOOT_B);
    let opts_a = DaemonOpts { sysroot: Some(sys_a.path()), collectors: "cpu,memory,hwmon", ..DaemonOpts::default() };
    let mut d1 = Daemon::spawn(&home, &opts_a);
    let st = d1.status();
    let session1 = st.session.as_ref().expect("recording").id.clone();
    let mut client = d1.client();

    // --- two real tests, forwarded like the GUI does ---------------------------------------------------
    let (runner, events) = TestRunner::new(RunnerConfig::default());
    let h1 = runner.start_spec(cpu_spec()).expect("cpu test starts");
    let mut forwarded = 0;
    let r1 = loop {
        forwarded += forward(&events, &mut client);
        if let Some(r) = h1.wait_timeout(Duration::from_millis(100)) {
            break r;
        }
    };
    assert_eq!(r1.verdict, Verdict::CompletedNoErrors, "{:?}", r1);
    let h2 = runner.start_spec(ram_spec("e2e ram 16MiB one pattern", Some(1))).expect("ram test starts");
    let r2 = loop {
        forwarded += forward(&events, &mut client);
        if let Some(r) = h2.wait_timeout(Duration::from_millis(100)) {
            break r;
        }
    };
    assert_eq!(r2.verdict, Verdict::CompletedNoErrors, "{:?}", r2);
    std::thread::sleep(Duration::from_millis(100));
    forwarded += forward(&events, &mut client);
    assert!(forwarded >= 4, "started/progress/finished for both tests were forwarded ({forwarded})");

    // --- an annotation ------------------------------------------------------------------------------
    client.annotate("e2e: about to run the long memory test").expect("annotate");

    // --- the third test, killed in the middle ------------------------------------------------------------
    let h3 = runner.start_spec(ram_spec("e2e ram long (killed mid-run)", Some(1_000_000))).expect("third test starts");
    let run3 = h3.id().clone();
    let begin = Instant::now();
    let mut progress_seen = false;
    while begin.elapsed() < Duration::from_secs(10) && !progress_seen {
        for e in events.drain() {
            if matches!(e, RunnerEvent::Progress(_)) {
                progress_seen = true;
            }
            if let Some(r) = runner_event_record(&e) {
                client.test_record(r).unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(progress_seen, "the third test never reported progress");
    // let at least one checkpoint (1 s) and a few samples pass while the test is running
    std::thread::sleep(Duration::from_millis(1600));
    let killed_at_ms = d1.kill9();
    // the GUI keeps its test running until it notices; stopping it now must not need the dead recorder
    h3.stop();
    let _ = h3.wait();
    runner.shutdown();
    drop(client);

    // --- the next boot --------------------------------------------------------------------------------
    let opts_b = DaemonOpts { sysroot: Some(sys_b.path()), collectors: "cpu,memory,hwmon", ..DaemonOpts::default() };
    let mut d2 = Daemon::spawn(&home, &opts_b);
    let st2 = d2.status();
    let prev = st2.previous_session.as_ref().expect("the new daemon reports the unterminated previous session");
    assert_eq!(prev.id, session1, "the previous session is the killed one");
    let session2 = st2.session.as_ref().expect("recording again").id.clone();
    assert_ne!(session2, session1, "a new session, not a continuation");
    std::thread::sleep(Duration::from_millis(1200)); // a checkpoint of the new session
    let store = home.store();

    // --- previous run ----------------------------------------------------------------------------------
    let q = Query::new(&store, Scope::All);
    let req = PreviousRunRequest { current_boot: Some(BootId(BOOT_B.into())), ..PreviousRunRequest::default() };
    let rep = build_previous_run(&q, &req, None).expect("previous run report");
    assert_eq!(rep.session, session1, "the unterminated session is the one analysed");
    assert_eq!(rep.boot_id, Some(BootId(BOOT_A.into())));
    assert_eq!(rep.recording_end, RecordingEnd::NoEndRecord, "no end record: SIGKILL");
    let last_sample = rep.last_sample.expect("a last saved sample").wall_ms;
    let lag = killed_at_ms - last_sample;
    // criterion: the last saved sample is within one checkpoint period (1 s) of the kill, plus at most one
    // sampling interval (250 ms) for the sample that was in flight. (The lower bound allows a sample stamped a
    // few ms after the wall-clock read taken just before the kill.)
    assert!(
        (-300..=CHECKPOINT_MS + INTERVAL_MS).contains(&lag),
        "last saved sample {lag} ms before the kill (period {CHECKPOINT_MS} + interval {INTERVAL_MS})"
    );
    // the ending: nothing positive says crash, and the report must not claim it
    assert!(
        !matches!(rep.ending.class, EndingClass::EvidenceOfCrash { .. }),
        "a killed recorder with no kernel evidence must not be classed as a crash: {:?}",
        rep.ending
    );
    let text = format!("{} {}", rep.ending.summary, rep.ending.reasons.join(" ")).to_lowercase();
    assert!(!text.contains("kernel panic") && !text.contains("system crashed"), "{text}");
    assert!(rep.caveats.iter().any(|c| c.contains("does not by itself show that Linux crashed")), "{:?}", rep.caveats);
    assert!(rep.caveats.iter().any(|c| c.contains("power loss")), "{:?}", rep.caveats);
    // next boot, found in the next session, with a different boot id
    let nb = rep.next_boot.as_ref().expect("the next boot is found");
    assert_eq!(nb.boot_id, Some(BootId(BOOT_B.into())));
    assert!(matches!(nb.source, NextBootSource::LaterSession | NextBootSource::SameSession), "{:?}", nb.source);
    assert_eq!(nb.session.as_ref(), Some(&session2));
    // the stretch between the last saved record and the next boot's first record is the gap the report lists
    let started2 = st2.session.as_ref().unwrap().started.wall_ms;
    let gap = rep.gap_ms.expect("the gap to the next boot is reported");
    let last_record = rep.last_record.expect("last record").wall_ms;
    assert!(
        gap > 0 && (gap - (started2 - last_record)).abs() <= 1_000,
        "gap {gap} ms vs next session start {started2} - last record {last_record}"
    );
    assert!(gap >= started2 - killed_at_ms - 1_000, "the gap covers the time from the kill to the next boot: {gap} ms");
    // the unfinished third test, reported as interrupted, and the two finished ones are not
    assert_eq!(
        rep.unfinished_tests.len(),
        1,
        "{:#?}",
        rep.unfinished_tests.iter().map(|t| (&t.run, &t.name)).collect::<Vec<_>>()
    );
    let t3 = &rep.unfinished_tests[0];
    assert_eq!(t3.run, run3);
    assert_ne!(t3.state, TestState::Finished);
    assert!(
        matches!(&t3.verdict, Verdict::Interrupted { reason } if reason == UNFINISHED_TEST_REASON),
        "{:?}",
        t3.verdict
    );
    assert!(t3.last_progress.is_some(), "its last progress before the kill is kept");
    // missing data is listed, with the limits of the recording spelled out
    assert_eq!(rep.missing_samples.expected_interval_ms, Some(250));
    // records other than samples (checkpoints, test progress) that outlived the last sample are reported as the
    // silent tail; when the last record IS the last sample there is none, and the two must agree
    let silent_tail = rep.missing_samples.silent_tail_ms.unwrap_or(0);
    assert!((0..=CHECKPOINT_MS + INTERVAL_MS).contains(&silent_tail), "silent tail {silent_tail} ms");
    assert_eq!(
        rep.last_record.unwrap().wall_ms - last_sample,
        silent_tail,
        "silent tail vs last record and last sample"
    );
    assert!(!rep.missing.is_empty(), "the report must list what it could not see");
    assert!(
        rep.missing.iter().any(|m| m.to_lowercase().contains("previous-boot logs unavailable")),
        "the missing list must name the absent journal: {:?}",
        rep.missing
    );
    // nothing damaged this recording: no torn tail is claimed, and no frame was skipped
    assert_eq!(rep.missing_samples.skipped_frames, 0);
    assert!(
        matches!(rep.previous_boot_logs, PreviousBootLogs::Unavailable { .. }),
        "no journal was supplied: the report says the logs are unavailable: {:?}",
        rep.previous_boot_logs
    );
    assert!(!rep.timeline.lanes.metrics.is_empty(), "the final minutes timeline has metric lanes");

    // --- the tests as stored ---------------------------------------------------------------------------
    let tests = q.session(&session1).unwrap().tests().unwrap();
    assert_eq!(tests.tests.len(), 3);
    let finished: Vec<_> = tests.tests.iter().filter(|t| t.state == TestState::Finished).collect();
    assert_eq!(finished.len(), 2);
    assert!(finished.iter().all(|t| t.verdict == Verdict::CompletedNoErrors));
    assert!(
        finished.iter().any(|t| t.kind == Some(TestKind::CpuStress))
            && finished.iter().any(|t| t.kind == Some(TestKind::Ram))
    );
    // the annotation is in the recording
    let ev = q.session(&session1).unwrap().events(&hypsicare_analyze::query::EventRequest::default()).unwrap();
    assert!(
        ev.events.iter().any(|e| e.event.message.contains("about to run the long memory test")),
        "annotation missing"
    );

    // --- incident report: the four questions -------------------------------------------------------------
    let inc = build_incident(&q, &IncidentRequest::new(session1.clone())).expect("incident report");
    // 1 what changed: the question is answered (here: nothing notable). The annotation under "what changed" is
    // asserted by `annotations_made_through_the_daemon_are_recognised_by_the_analysis`.
    assert!(
        inc.what_changed.inventory.is_none(),
        "the daemon ran without inventory: nothing to compare: {:?}",
        inc.what_changed.inventory
    );
    assert!(inc.what_changed.services.is_empty(), "no service tracking in this run");
    // 2 what was found: no verified fault in this recording; the verdict is explicit
    assert!(
        matches!(
            inc.assessment.state,
            hypsicare_analyze::incident::AssessmentState::Inconclusive
                | hypsicare_analyze::incident::AssessmentState::WeakSignalsOnly
        ),
        "{:?}",
        inc.assessment
    );
    assert_eq!(inc.assessment.verified, 0, "no verified finding may come out of a killed recorder");
    // 3 what is missing: explicit list
    assert!(!inc.missing.is_empty(), "the incident report must list what could not be examined");
    // 4 what to test next: with no finding there is nothing targeted to follow up, and the report must not
    // invent one (see `evidence_in_the_last_minutes_yields_targeted_test_suggestions` for the other side).
    assert!(
        inc.suggested_tests.is_empty(),
        "no finding, so no targeted test may be invented: {:?}",
        inc.suggested_tests.iter().map(|t| &t.id).collect::<Vec<_>>()
    );
    assert!(!inc.caveats.is_empty());

    evidence!(
        "core-workflow/previous-run",
        "killed daemon: last sample {lag} ms before kill, ending class {:?}, next boot via {:?} after {} ms, 1 unfinished test reported Interrupted, incident {:?} with {} missing items and {} suggested tests",
        rep.ending.class,
        nb.source,
        rep.gap_ms.unwrap_or(-1),
        inc.assessment.state,
        inc.missing.len(),
        inc.suggested_tests.len()
    );
    d2.stop_clean(&home);
}

/// Regression (hypsicare-recorder `annotate`, hypsicare-core `Event::is_annotation`): the recorder stored an
/// annotation with origin kind `recorder` while `hypsicare-analyze` only recognised origin kind `annotation`,
/// so a note the user adds through the daemon never showed up as an annotation in the timeline lane or under
/// "what changed" of the incident report.
#[test]
fn annotations_made_through_the_daemon_are_recognised_by_the_analysis() {
    let home = Home::new();
    let sys = SysFixture::new(BOOT_A);
    let mut d = Daemon::spawn(&home, &DaemonOpts { sysroot: Some(sys.path()), ..DaemonOpts::default() });
    let session = d.status().session.expect("session").id;
    d.client().annotate("e2e annotation recognised?").unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    d.stop_clean(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let tl = hypsicare_analyze::timeline::build_timeline(
        &q,
        &hypsicare_analyze::timeline::TimelineRequest::new(session.clone()),
    )
    .unwrap();
    assert!(
        tl.lanes.annotations.iter().any(|a| a.text.contains("annotation recognised")),
        "the timeline has no annotation mark: {:?}",
        tl.lanes.annotations
    );
    let inc = build_incident(&q, &IncidentRequest::new(session)).unwrap();
    assert!(inc.what_changed.annotations.iter().any(|a| a.event.message.contains("annotation recognised")));
}

/// The other half of "suggests targeted tests": when the last minutes before the stop do contain hardware
/// evidence, the incident report names the tests that would narrow it down (never run without approval) and
/// still refuses to call the stop a crash.
#[test]
fn evidence_in_the_last_minutes_yields_targeted_test_suggestions() {
    use hypsicare_core::{EndReason, EventSource, EventTag, Severity, Unit};
    let home = Home::new();
    let store = home.store();
    let mut r = Rec::start(&store, 1, T0, 'a', host_named("evidence-host"));
    r.declare(&[("cpu.total.util", Unit::Percent), ("mem.available", Unit::Bytes)]);
    for i in 0..60 {
        r.sample(T0 + 10 * SEC + i * 5 * SEC, &[("cpu.total.util", 20.0), ("mem.available", 8.0e9)]);
    }
    r.event(
        T0 + 4 * MIN,
        Severity::Critical,
        EventSource::Hardware,
        "mce: [Hardware Error]: Machine check events logged",
        &[EventTag::Mce],
    );
    r.event(
        T0 + 4 * MIN + 20 * SEC,
        Severity::Error,
        EventSource::Kernel,
        "EDAC MC0: 1 CE memory read error on CPU_SrcID#0_Ha#0_Chan#1_DIMM#0",
        &[EventTag::Edac],
    );
    r.unfinished_test(T0 + 4 * MIN + 30 * SEC);
    let id = r.abandon();
    let q = Query::new(&store, Scope::All);
    let prev = build_previous_run(&q, &PreviousRunRequest::default(), None).unwrap();
    assert_eq!(prev.session, id);
    assert_eq!(prev.unfinished_tests.len(), 1);
    let inc = build_incident(&q, &IncidentRequest::new(id)).unwrap();
    assert!(inc.assessment.suspected + inc.assessment.verified + inc.assessment.uncertain >= 1, "{:?}", inc.assessment);
    assert!(
        inc.suggested_tests.iter().any(|t| t.kind == TestKind::Ram),
        "{:#?}",
        inc.suggested_tests.iter().map(|t| &t.id).collect::<Vec<_>>()
    );
    assert!(inc.suggested_tests.iter().all(|t| t.needs_user_approval));
    assert!(!inc.offline_guidance.is_empty(), "memory errors need the offline memory-test advice");
    let _ = EndReason::CleanStop;
    evidence!(
        "core-workflow/targeted-suggestions",
        "{} findings, suggested tests {:?}, {} offline guidance items, assessment {:?}",
        inc.findings.len(),
        inc.suggested_tests.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        inc.offline_guidance.len(),
        inc.assessment.state
    );
}

/// A verified mismatch must survive the whole path. A gate-open injected run goes through the real
/// `TestRunner`, its records are forwarded to the real daemon exactly like the GUI does, and the stored session
/// must show `VerifiedErrors`, an error count and the mismatch with its location. A recorder that silently
/// discarded `TestMismatch` records, or stored the verdict without them, fails here.
#[test]
fn a_verified_mismatch_forwarded_through_the_daemon_is_stored_with_its_location() {
    let home = Home::new();
    let sys = SysFixture::new(BOOT_A);
    let mut d = Daemon::spawn(&home, &DaemonOpts { sysroot: Some(sys.path()), ..DaemonOpts::default() });
    let session = d.status().session.expect("recording").id;
    let mut client = d.client();
    // the harness flag opens the fault gate for this runner only; the process environment is not touched
    let (runner, events) = TestRunner::new(RunnerConfig { harness_fault_injection: true, ..RunnerConfig::default() });
    let mut spec = TestSpec::new(TestKind::CpuBench, "e2e injected bit flip");
    spec.params = json!({"chunks": 4, "repeats": 1, "mode": "single", "warmup": false, "inject_fault": {"after_ops": 0, "kind": "BitFlip"}});
    spec.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
    let h = runner.start_spec(spec).expect("starts");
    let mut mismatch_events = 0;
    let result = loop {
        for e in events.drain() {
            if matches!(e, RunnerEvent::Mismatch { .. }) {
                mismatch_events += 1;
            }
            if let Some(r) = runner_event_record(&e) {
                client.test_record(r).expect("the recorder accepts test records");
            }
        }
        if let Some(r) = h.wait_timeout(Duration::from_millis(100)) {
            break r;
        }
    };
    for e in events.drain() {
        if matches!(e, RunnerEvent::Mismatch { .. }) {
            mismatch_events += 1;
        }
        if let Some(r) = runner_event_record(&e) {
            client.test_record(r).unwrap();
        }
    }
    assert!(
        matches!(result.verdict, Verdict::VerifiedErrors { count } if count >= 1),
        "the injected run must be detected: {:?}",
        result.verdict
    );
    assert!(mismatch_events >= 1, "the runner emitted no mismatch event");
    let want = &result.mismatches.first().expect("the engine result carries its mismatch").location;
    std::thread::sleep(Duration::from_millis(1200)); // a checkpoint
    d.stop_clean(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let tests = q.session(&session).unwrap().tests().unwrap();
    let t = tests.tests.iter().find(|t| t.name.as_deref() == Some("e2e injected bit flip")).expect("the run is stored");
    assert!(matches!(t.verdict, Verdict::VerifiedErrors { count } if count >= 1), "stored verdict {:?}", t.verdict);
    assert!(t.verdict_recorded && t.error_count >= 1, "{t:?}");
    assert!(!t.mismatches.is_empty(), "the TestMismatch record was lost between the runner and the store");
    assert_eq!(&t.mismatches[0].location, want, "the stored mismatch is the engine's");
    assert!(!t.mismatches[0].location.is_empty() && t.mismatches[0].expected != t.mismatches[0].actual);
    assert!(t.time_to_first_error_ms.is_some(), "time to first error is stored");
    evidence!(
        "core-workflow/verified-mismatch",
        "gate-open injected cpu_bench run forwarded through the daemon: stored VerifiedErrors x{}, {} mismatch record(s), first at `{}` after {:?} ms",
        t.error_count,
        t.mismatches.len(),
        t.mismatches[0].location.chars().take(50).collect::<String>(),
        t.time_to_first_error_ms
    );
}
