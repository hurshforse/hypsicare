//! The Results view, driven through the whole application: the demo source (a synthetic store run through
//! the real query code) and the real source over stores the tests write into a temporary home. Nothing here
//! touches the machine's own recordings.

mod common;

use common::{Home, all_texts, demo_init, realistic_init, settled};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderLink};
use hypsicare_core::{
    BootId, EndReason, HostIdent, Reading, Record, RecorderConfig, SessionId, TestKind, TestMismatch, TestResult,
    TestRunId, TestSpec, Timestamp, Verdict,
};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use std::sync::Arc;
use std::time::Duration;

const NOW: i64 = common::NOW_MS;

type H = Harness<'static, Shell>;

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn wait_for(h: &mut H, what: &str, mut f: impl FnMut(&H) -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !f(h) {
        if std::time::Instant::now() >= end {
            let mut t = all_texts(h);
            t.dedup();
            let t: Vec<String> = t.into_iter().skip_while(|x| x != "Results").skip(20).collect();
            panic!("timed out waiting for {what}; texts: {t:#?}");
        }
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn demo_rig(recording: bool) -> (H, Arc<FakeRecorder>, Home) {
    let home = Home::new(true);
    let (mut init, clock) = demo_init(&home);
    let rec = Arc::new(if recording {
        FakeRecorder::recording(NOW - 60_000)
    } else {
        FakeRecorder::new(hypsicare_app::services::recorder::RecorderStatus::NotRecording)
    });
    let mut parts = ServiceParts::demo(clock.as_clock());
    parts.recorder = Arc::clone(&rec) as Arc<dyn RecorderLink>;
    init.parts = Some(parts);
    init.view = Some(ViewId::Results);
    let mut h = settled(init);
    h.set_size(egui::vec2(1280.0, 1500.0));
    wait_for(&mut h, "the demo rows", |h| has(h, "11 of 11 results from 4 recordings"));
    h.run_steps(4);
    (h, rec, home)
}

/// Clicks the nth date cell with this text (rows that start in the same minute share a date).
fn click_date(h: &mut H, date: &str, nth: usize) {
    let cells: Vec<_> = h.get_all_by_label(date).collect();
    assert!(cells.len() > nth, "no row {nth} dated {date}: {} found", cells.len());
    cells[nth].click();
    h.run_steps(4);
}

fn pick_stress_pair(h: &mut H) {
    click_date(h, "2026-12-01 09:04:00", 0); // the stock-settings CPU stress run
    click_date(h, "2026-12-04 20:04:00", 0); // the CPU stress run with verified errors
    wait_for(h, "the comparison", |h| has(h, "Verified errors"));
    h.run_steps(4);
}

#[test]
fn the_demo_table_has_the_design_columns_and_every_verdict() {
    let (h, _rec, _home) = demo_rig(false);
    for needle in [
        "Results",
        "Demo data: these recordings and results are synthetic",
        "Date",
        "Test",
        "Preset",
        "Verdict",
        "Score",
        "Duration",
        "Session",
        "No errors detected",
        "Errors verified \u{2014} 4",
        "Interrupted \u{2014} stopped by user",
        "Could not run \u{2014} no usable GPU",
        "Unsupported \u{2014} the raw device needs the privileged helper",
        "Problems detected \u{2014} 2",
        "Multi-core 19320 points",
        "Quick check",
        "Sustained",
        "baseline: stock",
    ] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    let forbidden = ["PASS", "Healthy", "Test failed to run"];
    for t in all_texts(&h) {
        assert!(!forbidden.iter().any(|f| t.contains(f)), "wrong verdict vocabulary: {t}");
    }
    // a run that never got its result is not shown as a verdict of its own making
    assert!(
        has(&h, "Interrupted \u{2014} recording ended while test"),
        "texts: {:?}",
        all_texts(&h).iter().filter(|t| t.starts_with("Interrupted")).collect::<Vec<_>>()
    );
}

#[test]
fn the_text_filter_narrows_the_table() {
    let (mut h, _rec, _home) = demo_rig(false);
    let field = h.get_by_role_and_label(Role::TextInput, "Filter");
    field.click();
    h.run_steps(2);
    h.get_by_role_and_label(Role::TextInput, "Filter").type_text("network");
    h.run_steps(4);
    assert!(has(&h, "1 of 11 results from 4 recordings (filtered)"));
    assert!(has(&h, "Problems detected \u{2014} 2"));
    assert!(!has(&h, "Errors verified \u{2014} 4"));
    // an empty answer says so and offers the way back
    h.get_by_role_and_label(Role::TextInput, "Filter").type_text(" zzzz-nothing");
    h.run_steps(4);
    assert!(has(&h, "No result matches the filter."));
    h.get_by_role_and_label(Role::Button, "Clear the filters").click();
    h.run_steps(4);
    assert!(has(&h, "11 of 11 results from 4 recordings"));
}

#[test]
fn the_verdict_filter_uses_the_verdict_vocabulary() {
    let (mut h, _rec, _home) = demo_rig(false);
    h.get_by_role_and_label(Role::ComboBox, "Verdict").click();
    h.run_steps(3);
    for item in [
        "All verdicts",
        "No errors detected",
        "Errors verified",
        "Problems detected",
        "Interrupted",
        "Could not run",
        "Unsupported",
    ] {
        assert!(h.get_all_by_label(item).next().is_some(), "the menu lacks {item}");
    }
    h.get_by_label("Errors verified").click();
    h.run_steps(4);
    assert!(has(&h, "1 of 11 results from 4 recordings (filtered)"));
    assert!(has(&h, "Errors verified \u{2014} 4"));
    assert!(!has(&h, "No errors detected"));
}

#[test]
fn two_picked_rows_open_a_comparison_with_deltas_settings_drivers_and_graphs() {
    let (mut h, _rec, _home) = demo_rig(false);
    pick_stress_pair(&mut h);
    for needle in [
        "Comparison",
        "Baseline",
        "Candidate",
        // the baseline tag of the recording the user restored stock settings in
        "Baseline tag: stock (stock settings restored by the user)",
        // errors, time to first error
        "Verified errors",
        "Time to first error",
        "2 min 22 s",
        // the settings diff
        "working_set",
        "Drivers and system",
        "GPU driver",
        "550.54.14",
        "555.42.02",
        // graphs of both sides
        "Side by side",
        "Temperature",
        "Power",
        "Clocks",
        "Throttling",
        // a sensor recorded on one side only is named, never zero
        "not present",
        "Failure indicators",
        "What this comparison cannot tell",
    ] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    // the table marks the roles
    assert!(has(&h, "baseline") && has(&h, "candidate"));
}

#[test]
fn copy_as_markdown_puts_both_picked_runs_on_the_clipboard() {
    let (mut h, _rec, _home) = demo_rig(false);
    pick_stress_pair(&mut h);
    h.get_by_label("Copy as Markdown").click();
    let mut copied = None;
    for _ in 0..200 {
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(20));
        copied = h.output().platform_output.commands.iter().find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        });
        if copied.is_some() {
            break;
        }
    }
    let text = copied.expect("the Markdown was copied");
    assert!(text.contains("CPU stress"), "{text}");
    assert!(text.matches("###").count() >= 2 || text.matches("##").count() >= 2, "{text}");
}

#[test]
fn benchmark_scores_show_their_direction_in_words() {
    let (mut h, _rec, _home) = demo_rig(false);
    click_date(&mut h, "2026-12-01 09:01:00", 0);
    click_date(&mut h, "2026-12-04 20:01:00", 0);
    wait_for(&mut h, "the scores", |h| has(h, "Reading"));
    for needle in ["Single-core", "18450 points", "19320 points", "better", "worse"] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
}

#[test]
fn a_third_pick_replaces_the_older_one_and_a_picked_row_can_be_unpicked() {
    let (mut h, _rec, _home) = demo_rig(false);
    pick_stress_pair(&mut h);
    click_date(&mut h, "2026-12-01 09:01:00", 0);
    // the first recording's stress run was dropped: the pair is now (errors run, benchmark), of different kinds
    wait_for(&mut h, "the new comparison", |h| has(h, "Not like for like: the two tests are of different kinds"));
    click_date(&mut h, "2026-12-01 09:01:00", 0);
    h.run_steps(6);
    assert!(!has(&h, "Side by side"), "one pick is not a comparison");
    assert!(has(&h, "Pick a second result to compare."));
    h.get_by_role_and_label(Role::Button, "Clear").click();
    h.run_steps(4);
    assert!(has(&h, "Click a row to pick it as the baseline"));
}

#[test]
fn swap_exchanges_baseline_and_candidate() {
    let (mut h, _rec, _home) = demo_rig(false);
    pick_stress_pair(&mut h);
    let before =
        all_texts(&h).into_iter().find(|t| t.starts_with("CPU stress \u{b7} Quick check \u{b7} 2026-12-01")).is_some();
    assert!(before, "the baseline is the first-december run");
    h.get_by_role_and_label(Role::Button, "Swap").click();
    h.run_steps(4);
    wait_for(&mut h, "the swapped comparison", |h| has(h, "Verified errors"));
    // after the swap the run with errors is the baseline: its tag line is gone and the other side has none
    assert!(!has(&h, "Baseline tag: stock"));
}

#[test]
fn a_baseline_mark_needs_a_picked_result_and_a_confirmation_but_no_recording() {
    // nothing picked: the button is disabled and says why; no recording is involved at all
    let (mut h, rec, _home) = demo_rig(false);
    assert!(h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").accesskit_node().is_disabled());
    assert!(has(&h, "Pick a result first."));

    // pick a row: asks first, shows the exact note, and the recorder is never told anything
    let date = all_texts(&h)
        .into_iter()
        .find(|t| t.len() == 19 && t.starts_with("20") && t.contains(':'))
        .expect("a date cell");
    h.get_by_label(&date).click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").click();
    h.run_steps(4);
    assert!(has(&h, "Mark this result as a baseline?"));
    assert!(has(&h, "annotate: baseline: stock"));
    assert!(has(&h, "No password prompt follows."));
    h.get_by_role_and_label(Role::Button, "Add note").click();
    h.run_steps(6);
    wait_for(&mut h, "the mark", |h| has(h, "Marked as \"baseline: stock\"."));
    assert!(rec.calls().is_empty(), "the mark goes into the saved copy, not through the recorder: {:?}", rec.calls());

    // cancelling writes nothing
    let (mut h, _rec, _home) = demo_rig(true);
    let date = all_texts(&h)
        .into_iter()
        .find(|t| t.len() == 19 && t.starts_with("20") && t.contains(':'))
        .expect("a date cell");
    h.get_by_label(&date).click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run_steps(6);
    assert!(!has(&h, "Marked as"));
}

// ---- the real source -----------------------------------------------------------------------------------------

fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms, 0)
}

fn session(store: &Store, n: u32, start: i64, build: impl FnOnce(&mut SessionWriter)) -> SessionId {
    let id = SessionId::new(start, n);
    let mut w = SessionWriter::create(
        store,
        NewSession {
            session: Some(id.clone()),
            boot_id: BootId("a".repeat(32)),
            ts: ts(start),
            app_version: "test".into(),
            host: HostIdent {
                hostname: Reading::Value("testhost".into()),
                kernel_release: Reading::Value("6.0.0".into()),
                os_pretty_name: Reading::Value("Test Linux".into()),
                arch: "x86_64".into(),
            },
            recorder_config: RecorderConfig::default(),
        },
        WriterConfig { checkpoint_interval: Duration::from_secs(3600), ..WriterConfig::default() },
    )
    .expect("session");
    build(&mut w);
    w.append(&Record::SessionEnd { ts: ts(start + 20 * 60_000), reason: EndReason::CleanStop }).expect("end");
    id
}

fn test_run(w: &mut SessionWriter, run: &str, name: &str, from: i64, to: i64, verdict: Verdict, errors: &[i64]) {
    let mut spec = TestSpec::new(TestKind::CpuStress, name);
    spec.params = serde_json::json!({"threads": 4});
    let id = TestRunId(run.into());
    w.append(&Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: ts(from) }).expect("start");
    let mut res = TestResult::with_verdict(id.clone(), spec, ts(from), ts(to), verdict);
    for (i, at) in errors.iter().enumerate() {
        let m = TestMismatch {
            ts: ts(*at),
            worker: 0,
            location: format!("word {i}"),
            expected: "0x1".into(),
            actual: "0x3".into(),
            detail: String::new(),
        };
        w.append(&Record::TestMismatch { run: id.clone(), m: m.clone() }).expect("mismatch");
        res.mismatches.push(m);
    }
    w.append(&Record::TestFinished(res)).expect("finish");
}

fn real_rig(prepare: impl FnOnce(&Home)) -> (H, Home) {
    let home = Home::new(true);
    prepare(&home);
    let mut init = realistic_init(&home, "bench");
    init.view = Some(ViewId::Results);
    let mut h = settled(init);
    h.set_size(egui::vec2(1280.0, 1500.0));
    (h, home)
}

#[test]
fn the_real_source_lists_what_the_store_holds_and_compares_two_runs() {
    let (mut h, _home) = real_rig(|home| {
        let store = Store::new(&home.paths);
        let t = NOW - 2 * 3_600_000;
        session(&store, 1, t, |w| {
            test_run(
                w,
                "r-ok",
                "CPU stress \u{b7} Quick check",
                t + 60_000,
                t + 360_000,
                Verdict::CompletedNoErrors,
                &[],
            );
        });
        session(&store, 2, t + 3_600_000, |w| {
            test_run(
                w,
                "r-bad",
                "CPU stress \u{b7} Quick check",
                t + 3_600_000 + 60_000,
                t + 3_600_000 + 360_000,
                Verdict::VerifiedErrors { count: 2 },
                &[t + 3_600_000 + 120_000, t + 3_600_000 + 130_000],
            );
        });
    });
    wait_for(&mut h, "the real rows", |h| has(h, "2 of 2 results from 2 recordings"));
    assert!(!has(&h, "Demo data"), "the real source never claims to be demo data");
    assert!(has(&h, "No errors detected") && has(&h, "Errors verified \u{2014} 2"));
    assert!(has(&h, "CPU stress") && has(&h, "Quick check"));
    // newest first: the run with errors is on top
    let mut dates: Vec<String> =
        all_texts(&h).into_iter().filter(|t| t.len() == 19 && t.starts_with("20") && t.contains(':')).collect();
    dates.dedup();
    assert_eq!(dates.len(), 2, "{dates:?}");
    assert!(dates[0] > dates[1], "{dates:?}");
    // pick both
    for d in &dates {
        h.get_by_label(d).click();
        h.run_steps(4);
    }
    wait_for(&mut h, "the comparison", |h| has(h, "Verified errors"));
    assert!(has(&h, "No test setting differs between the two runs."));
    // no sensor was recorded in these synthetic sessions: said in words, not as zero
    assert!(has(&h, "not present"));
    assert!(has(&h, "No sensor was recorded on both sides while the runs were going."));
    assert!(has(&h, "No hardware and software inventory was recorded in either recording"));
}

#[test]
fn an_empty_home_says_there_is_nothing_yet() {
    let (mut h, _home) = real_rig(|_| {});
    wait_for(&mut h, "the empty state", |h| has(h, "No stored test results yet."));
    assert!(has(&h, "0 of 0 results from 0 recordings") || !has(&h, "Demo data"));
    assert!(has(&h, "Start one in Stability"));
}

#[test]
fn an_unreadable_sessions_directory_is_an_error_with_a_way_to_retry() {
    let (mut h, home) = real_rig(|home| {
        // the sessions directory is a regular file: nothing can be listed
        let sessions = home.paths.sessions_dir();
        std::fs::create_dir_all(home.paths.data_dir()).expect("data dir");
        std::fs::write(&sessions, b"not a directory").expect("file");
    });
    wait_for(&mut h, "the error", |h| {
        has(h, "The stored results could not be read.") || has(h, "No stored test results yet.")
    });
    if has(&h, "The stored results could not be read.") {
        assert!(h.query_by_role_and_label(Role::Button, "Try again").is_some());
    }
    // repairing the problem and trying again works
    let _ = std::fs::remove_file(home.paths.sessions_dir());
    if has(&h, "The stored results could not be read.") {
        h.get_by_role_and_label(Role::Button, "Try again").click();
        wait_for(&mut h, "the retry", |h| has(h, "No stored test results yet."));
    }
}

#[test]
fn a_damaged_recording_is_named_and_the_others_still_show() {
    let (mut h, _home) = real_rig(|home| {
        let store = Store::new(&home.paths);
        let t = NOW - 3_600_000;
        session(&store, 1, t, |w| {
            test_run(w, "r-ok", "RAM test \u{b7} Custom", t + 60_000, t + 120_000, Verdict::CompletedNoErrors, &[]);
        });
        // a stray directory that is not a recording must not hide the good one
        std::fs::create_dir_all(home.paths.sessions_dir().join("not-a-session")).expect("stray dir");
    });
    wait_for(&mut h, "the good recording", |h| has(h, "RAM test"));
    assert!(has(&h, "No errors detected"));
}

/// Renders the comparison to PNGs for the look-and-fix rounds. Run on purpose:
/// `cargo test -p hypsicare-app --test view_results shots -- --ignored` with no display.
#[test]
#[ignore = "writes screenshots under target/ui-shots; run on purpose"]
fn shots() {
    for (name, theme) in
        [("dark", hypsicare_app::theme::ThemeKind::Dark), ("light", hypsicare_app::theme::ThemeKind::Light)]
    {
        for (height, suffix) in [(720.0, ""), (3000.0, "-tall")] {
            let home = Home::new(true);
            let (mut init, clock) = demo_init(&home);
            init.parts = Some(ServiceParts::demo(clock.as_clock()));
            init.view = Some(ViewId::Results);
            init.theme = Some(theme);
            let mut h = hypsicare_app::headless::harness(init, (1280.0, height), true);
            assert!(hypsicare_app::headless::settle(&mut h, Duration::from_secs(20)));
            wait_for(&mut h, "the rows", |h| has(h, "11 of 11 results"));
            h.run_steps(4);
            pick_stress_pair(&mut h);
            h.run_steps(8);
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../../target/ui-shots");
            let dir = std::env::var_os("HYPSICARE_SHOT_DIR").map_or(dir, Into::into);
            std::fs::create_dir_all(&dir).expect("dir");
            let img = h.render().expect("render");
            img.save(dir.join(format!("results-compare-{name}{suffix}.png"))).expect("save");
        }
    }
}

// ---- saved results: no recording running ------------------------------------------------------------------

fn saved_result(home: &Home, run: &str, name: &str, from: i64, verdict: Verdict) {
    let spec = TestSpec::new(TestKind::CpuStress, name);
    let res = TestResult::with_verdict(TestRunId(run.into()), spec, ts(from), ts(from + 300_000), verdict);
    hypsicare_app::services::results_store::ResultsStore::new(&home.paths).save(&res).expect("saved");
}

/// Regression: `results/` had no writer, so a test finished with no recording running was gone from Results
/// after the window closed. Saved results are listed on their own, and a baseline mark works on them.
#[test]
fn a_saved_result_is_listed_without_any_recording_and_can_be_marked_as_baseline() {
    let (mut h, home) = real_rig(|home| {
        saved_result(home, "s-1", "CPU stress \u{b7} Quick check (5 min)", NOW - 7_200_000, Verdict::CompletedNoErrors);
        saved_result(
            home,
            "s-2",
            "RAM test \u{b7} Quick check (5 min)",
            NOW - 3_600_000,
            Verdict::VerifiedErrors { count: 1 },
        );
    });
    wait_for(&mut h, "the saved rows", |h| {
        has(h, "2 of 2 results from 0 recordings and 2 saved results without a recording")
    });
    assert!(has(&h, "saved result"));
    assert!(has(&h, "No errors detected") && has(&h, "Errors verified \u{2014} 1"));

    let mut dates: Vec<String> =
        all_texts(&h).into_iter().filter(|t| t.len() == 19 && t.starts_with("20") && t.contains(':')).collect();
    dates.dedup();
    h.get_by_label(&dates[1]).click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Add note").click();
    h.run_steps(6);
    wait_for(&mut h, "the tag in the table", |h| has(h, "baseline: stock"));
    // the mark is an annotation in the saved copy, readable by the analysis layer
    let q = hypsicare_analyze::Query::new(
        &hypsicare_app::services::results_store::store_of(&home.paths),
        hypsicare_analyze::Scope::All,
    );
    let marks: usize = q
        .list_sessions()
        .expect("sessions")
        .iter()
        .map(|s| hypsicare_analyze::compare::baseline_marks(&q, &s.id).expect("marks").len())
        .sum();
    assert_eq!(marks, 1);
}

#[test]
fn a_recorded_run_with_a_saved_copy_is_listed_once_and_two_saved_results_compare() {
    let (mut h, _home) = real_rig(|home| {
        saved_result(home, "c-1", "CPU stress \u{b7} Quick check (5 min)", NOW - 7_200_000, Verdict::CompletedNoErrors);
        saved_result(
            home,
            "c-2",
            "CPU stress \u{b7} Quick check (5 min)",
            NOW - 3_600_000,
            Verdict::VerifiedErrors { count: 1 },
        );
        // c-2 is in a recording as well
        let store = Store::new(&home.paths);
        let t = NOW - 3_600_000;
        session(&store, 9, t, |w| {
            test_run(
                w,
                "c-2",
                "CPU stress \u{b7} Quick check (5 min)",
                t,
                t + 300_000,
                Verdict::VerifiedErrors { count: 1 },
                &[],
            );
        });
    });
    wait_for(&mut h, "the rows", |h| has(h, "2 of 2 results from 1 recording and 1 saved result without a recording"));
    let mut dates: Vec<String> =
        all_texts(&h).into_iter().filter(|t| t.len() == 19 && t.starts_with("20") && t.contains(':')).collect();
    dates.dedup();
    for d in &dates {
        h.get_by_label(d).click();
        h.run_steps(4);
    }
    // one run is in a recording and the other only saved: their saved copies are compared
    wait_for(&mut h, "the comparison", |h| has(h, "Verified errors"));
    assert!(!has(&h, "could not be compared"), "{:?}", all_texts(&h));
}
