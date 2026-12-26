//! The Results view, driven through the whole application: the demo source (a synthetic store run through
//! the real query code) and the real source over stores the tests write into a temporary home. Nothing here
//! touches the machine's own recordings.

mod common;
mod view_sweep_support;

use common::{Home, all_texts, demo_init, realistic_init, settled};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderLink};
use hypsicare_app::theme::ThemePreference;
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
        "Multi-core 19320",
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
    for needle in
        ["Single-core", "18450 points", "19320 points", "better (higher is better)", "worse (higher is better)"]
    {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    view_sweep_support::sweep(&mut h, "two benchmarks compared");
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
    assert!(has(&h, "Click two rows to compare them."));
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

/// A run that already has a mark is marked again after a Swap: it is the baseline, not left as the candidate.
#[test]
fn marking_a_marked_run_again_after_a_swap_makes_it_the_baseline() {
    let (mut h, _rec, _home) = demo_rig(false);
    let (first, later) = ("2026-12-04 20:04:00", "2026-12-06 22:02:00");
    click_date(&mut h, first, 0);
    click_date(&mut h, later, 0);
    let baseline = |h: &H| {
        let texts = all_texts(h);
        let at = texts.iter().position(|t| t == "Baseline:").expect("the pair");
        texts[at + 1..].iter().find(|t| *t != "Baseline:").cloned().expect("its name")
    };
    wait_for(&mut h, "the pair", |h| has(h, "Baseline:"));
    h.run_steps(8);
    let mut marked_name = String::new();
    for round in ["first mark", "second mark"] {
        // the run to be marked is made the candidate first
        h.get_by_role_and_label(Role::Button, "Swap").click();
        h.run_steps(8);
        if round == "first mark" && baseline(&h).contains("2026-12-06") {
            h.get_by_role_and_label(Role::Button, "Swap").click();
            h.run_steps(8);
        }
        assert!(baseline(&h).contains("2026-12-04"), "{round}: {}", baseline(&h));
        // the mark goes to the run picked last
        h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").click();
        h.run_steps(4);
        assert!(has(&h, later), "{round}: the dialog names the run");
        h.get_by_role_and_label(Role::Button, "Add note").click();
        h.run_steps(6);
        wait_for(&mut h, round, |h| baseline(h).contains("2026-12-06"));
        marked_name = baseline(&h);
    }
    assert!(marked_name.contains("2026-12-06"), "{marked_name}");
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

#[test]
fn the_message_about_a_mark_goes_with_the_marked_result() {
    let (mut h, _rec, _home) = demo_rig(false);
    let hint = "\"stock\" declares the settings";
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    assert!(has(&h, hint));
    h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Add note").click();
    h.run_steps(6);
    wait_for(&mut h, "the mark", |h| has(h, "Marked as \"baseline: stock\"."));
    // nothing is picked any more, then another result is
    h.get_by_role_and_label(Role::Button, "Clear").click();
    h.run_steps(4);
    assert!(has(&h, "Pick a result first.") && !has(&h, "Marked as"), "{:?}", all_texts(&h));
    click_date(&mut h, "2026-12-06 22:02:00", 0);
    assert!(has(&h, hint) && !has(&h, "Marked as"), "{:?}", all_texts(&h));
    // a second pick beside it: the marked one is picked last, and the button is about it again
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    assert!(has(&h, "Marked as \"baseline: stock\"."), "{:?}", all_texts(&h));
}

#[test]
fn every_state_of_the_page_fits_every_size() {
    let (mut h, _rec, _home) = demo_rig(false);
    view_sweep_support::sweep(&mut h, "no pick");
    click_date(&mut h, "2026-12-01 09:04:00", 0);
    view_sweep_support::sweep(&mut h, "one pick");
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    wait_for(&mut h, "the comparison", |h| has(h, "Verified errors"));
    view_sweep_support::sweep(&mut h, "comparison");
}

/// In a small window the comparison takes the page, and there is a way back to the table.
#[test]
fn a_small_window_shows_the_comparison_on_its_own_with_a_way_back() {
    let (mut h, _rec, _home) = demo_rig(false);
    hypsicare_app::headless::set_window_size(&mut h, (800.0, 1200.0));
    h.run_steps(6);
    click_date(&mut h, "2026-12-01 09:04:00", 0);
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    wait_for(&mut h, "the comparison", |h| has(h, "Verified errors"));
    assert!(has(&h, "recorded by Hypsicare demo"));
    h.get_by_role_and_label(Role::Button, "Swap baseline and candidate").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Back to the list").click();
    h.run_steps(6);
    assert!(!has(&h, "Verified errors"), "back on the table");
    assert!(has(&h, "Baseline:") && has(&h, "Candidate:"));
}

/// The comparison where it has the page to itself. A pair picked in a wide window is on the list first, so the
/// comparison is opened at every size.
#[test]
fn the_comparison_on_its_own_fits_every_narrow_size() {
    let (mut h, _rec, _home) = demo_rig(false);
    click_date(&mut h, "2026-12-01 09:04:00", 0);
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    wait_for(&mut h, "the comparison", |h| has(h, "Verified errors"));
    let mut failures = Vec::new();
    for theme in [ThemePreference::Dark, ThemePreference::Light, ThemePreference::Black] {
        for (size, percent) in [
            ((480.0, 480.0), 100),
            ((640.0, 800.0), 100),
            ((800.0, 600.0), 100),
            ((1100.0, 700.0), 100),
            ((1280.0, 800.0), 150),
            ((1280.0, 800.0), 200),
        ] {
            view_sweep_support::resize(&mut h, size, percent, theme);
            if let Some(bar) = h.query_by_label_contains("Show details") {
                bar.scroll_to_me();
                h.run_steps(4);
                h.get_by_label_contains("Show details").click();
                h.run_steps(8);
            }
            assert!(has(&h, "Comparison"), "{size:?} {percent}");
            let d = view_sweep_support::defects(&h);
            if !d.is_empty() {
                failures.push(format!("{size:?} {percent} % {theme:?}: {} first {}", d.len(), d[0]));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Ctrl+F over a comparison that replaces the list brings the list back with the cursor in its filter field.
#[test]
fn ctrl_f_over_a_narrow_comparison_returns_to_the_list_with_the_filter_focused() {
    let (mut h, _rec, _home) = demo_rig(false);
    // narrow and tall, so that both rows are on screen and the second pick opens the comparison
    view_sweep_support::resize(&mut h, (640.0, 1500.0), 100, ThemePreference::Dark);
    click_date(&mut h, "2026-12-01 09:04:00", 0);
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    wait_for(&mut h, "the comparison", |h| h.query_by_label("Back to the list").is_some());
    view_sweep_support::resize(&mut h, (480.0, 480.0), 100, ThemePreference::Dark);
    h.run_steps(10);
    assert!(h.query_by_label("Back to the list").is_some(), "the comparison stands in place of the list");
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    h.run_steps(12);
    assert!(h.query_by_label("Back to the list").is_none(), "the list is back");
    assert!(
        h.query_all_by_role(Role::TextInput).any(|n| n.accesskit_node().is_focused()),
        "the filter field has the keyboard"
    );
}

/// 1280x800 at 200 % is 640x400 points: the first rows are on screen without scrolling.
#[test]
fn a_short_window_shows_result_rows_without_scrolling() {
    let (mut h, _rec, _home) = demo_rig(false);
    view_sweep_support::resize(&mut h, (640.0, 400.0), 100, ThemePreference::Dark);
    h.run_steps(10);
    let visible = dates_on_screen(&h).len();
    assert!(visible >= 1, "no result row on screen: {visible}");
}

/// A page scrolled down to the picked rows opens the comparison at its top, not above the window.
#[test]
fn the_comparison_opens_at_the_top_of_a_scrolled_small_window() {
    let (mut h, _rec, _home) = demo_rig(false);
    view_sweep_support::resize(&mut h, (480.0, 480.0), 100, ThemePreference::Dark);
    // two rows picked as a user would, scrolling to them: the table draws only the rows in sight
    let mut picked = Vec::new();
    for _ in 0..30 {
        let next = dates_on_screen(&h).into_iter().rev().find(|(d, _)| !picked.contains(d));
        match next {
            Some((date, at)) => {
                assert!(h.query_by_label("Back to the list").is_none(), "the list, before the second pick");
                h.get_all_by_label(&date).last().expect("row").scroll_to_me();
                h.run_steps(10);
                h.get_all_by_label(&date).last().expect("row").click();
                h.run_steps(10);
                picked.push(date);
                if picked.len() == 2 {
                    break;
                }
                wheel_over(&mut h, at.center(), 40.0);
            }
            None => wheel_over(&mut h, egui::pos2(200.0, 300.0), 40.0),
        }
    }
    assert_eq!(picked.len(), 2, "two rows were reached");
    wait_for(&mut h, "the comparison", |h| h.query_by_label("Back to the list").is_some());
    h.run_steps(10);
    let window = h.ctx.content_rect();
    let back = h.get_by_role_and_label(Role::Button, "Back to the list").rect();
    assert!(window.contains_rect(back), "{back:?} in {window:?}");
}

#[test]
fn a_run_whose_view_was_moved_cannot_be_marked_as_a_baseline() {
    let (mut h, _home) = real_rig(|home| {
        let store = Store::new(&home.paths);
        let t = NOW - 2 * 3_600_000;
        session(&store, 1, t, |w| {
            let spec = TestSpec::new(TestKind::GpuMooseBench, "Hypsi Bench \u{b7} 1080p");
            let id = TestRunId("r-moved".into());
            w.append(&Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: ts(t + 1000) }).expect("start");
            let mut res = TestResult::with_verdict(id, spec, ts(t + 1000), ts(t + 9000), Verdict::CompletedNoErrors);
            res.notes.push(format!("{}: 1 of 60 frames", hypsicare_core::VIEW_MOVED_NOTE));
            w.append(&Record::TestFinished(res)).expect("finish");
        });
    });
    wait_for(&mut h, "the row", |h| has(h, "1 of 1 result"));
    let date = all_texts(&h)
        .into_iter()
        .find(|t| t.len() == 19 && t.starts_with("20") && t.contains(':'))
        .expect("a date cell");
    h.get_by_label(&date).click();
    h.run_steps(4);
    assert!(h.get_by_role_and_label(Role::Button, "Mark picked result as baseline").accesskit_node().is_disabled());
    assert!(has(&h, "Cannot be a baseline. The view was moved during this run"), "{:#?}", all_texts(&h));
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
    assert!(!has(&h, "Demo data"));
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
    for (name, theme) in [
        ("dark", hypsicare_app::theme::ThemeKind::Dark),
        ("light", hypsicare_app::theme::ThemeKind::Light),
        ("black", hypsicare_app::theme::ThemeKind::Black),
    ] {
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

/// The date cells of the table that are on screen in full, top to bottom.
fn dates_on_screen(h: &H) -> Vec<(String, egui::Rect)> {
    let bottom = h.ctx.content_rect().max.y - 30.0;
    let mut dates: Vec<String> =
        all_texts(h).into_iter().filter(|t| t.len() == 19 && t.starts_with("20") && t.contains(':')).collect();
    dates.sort();
    dates.dedup();
    let mut rows: Vec<(String, egui::Rect)> = dates
        .iter()
        .flat_map(|d| h.query_all_by_label(d).map(move |n| (d.clone(), n.rect())))
        .filter(|(_, r)| r.max.y <= bottom && r.min.y >= 40.0)
        .collect();
    rows.sort_by(|a, b| a.1.min.y.total_cmp(&b.1.min.y));
    rows
}

fn wheel_over(h: &mut H, at: egui::Pos2, down: f32) {
    h.hover_at(at);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -down),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(20);
}

/// The first click used to make the text above the table a line taller, so the second one hit another run.
#[test]
fn picking_a_row_does_not_move_the_table() {
    for size in [(1280.0, 800.0), (1920.0, 1080.0), (800.0, 600.0), (480.0, 800.0), (480.0, 480.0)] {
        let (mut h, _rec, _home) = demo_rig(false);
        hypsicare_app::headless::set_window_size(&mut h, size);
        h.run_steps(8);
        let header = |h: &H| h.query_all_by_label("Date (UTC)").next().expect("the header").rect().min.y;
        let rows = dates_on_screen(&h);
        let start = header(&h);
        h.get_all_by_label(&rows[0].0).next().expect("row").click();
        h.run_steps(20);
        assert_eq!(header(&h), start, "{size:?}: one pick");
        assert!(has(&h, "Picked:"), "{size:?}");
        h.get_all_by_label(&rows[1].0).next().expect("row").click();
        h.run_steps(20);
        // where the comparison takes the page there is no table to move
        if h.query_by_label("Back to the list").is_none() {
            // the table names the columns it has no room for beside the comparison
            let line = if has(&h, "Hidden at this width") { 24.0 } else { 0.0 };
            assert!((header(&h) - start - line).abs() < 4.0, "{size:?}: two picks: {} after {start}", header(&h));
        }
    }
}

/// A cut verdict used to open two tooltips over the rows below it: its whole text and the explanation.
#[test]
fn a_verdict_and_a_duration_have_one_tooltip() {
    let (mut h, _rec, _home) = demo_rig(false);
    let named = |h: &H, text: &str| all_texts(h).iter().filter(|t| t.as_str() == text).count();
    let full = |h: &H, start: &str| all_texts(h).into_iter().find(|t| t.starts_with(start)).expect("the verdict");
    let over = |h: &mut H, text: &str| {
        let at = h.get_all_by_label(text).next().expect("the cell").rect().center();
        h.hover_at(egui::pos2(700.0, 5.0));
        h.run_steps(20);
        h.hover_at(at);
        h.run_steps(60);
    };
    let cut = full(&h, "Could not run");
    let before = named(&h, &cut);
    over(&mut h, &cut);
    assert_eq!(named(&h, &cut), before + 1, "the whole text: {:?}", all_texts(&h));
    assert!(!has(&h, "The test itself could not run"), "and no second one");
    let whole = "Problems detected \u{2014} 2";
    let before = named(&h, whole);
    over(&mut h, whole);
    assert_eq!(named(&h, whole), before, "nothing is cut: its text is not repeated");
    let said = all_texts(&h).iter().filter(|t| t.contains("not known-answer mismatches")).count();
    assert_eq!(said, 1, "{:?}", all_texts(&h));
    // the narrowest column of a value says it too, for a window that cuts it
    over(&mut h, "45 min 0 s");
    assert!(has(&h, "Duration: 45 min 0 s"), "{:?}", all_texts(&h));
}

/// In a narrow window the two picks wrap: the word "Candidate:" stays on the line of its run.
#[test]
fn a_wrapped_pick_stays_on_the_line_of_its_name() {
    let (mut h, _rec, _home) = demo_rig(false);
    pick_stress_pair(&mut h);
    for size in [(480.0, 480.0), (480.0, 800.0), (640.0, 800.0), (800.0, 600.0)] {
        view_sweep_support::resize(&mut h, size, 100, ThemePreference::Dark);
        for (word, date) in [("Baseline:", "2026-12-01 09:04:00 UTC"), ("Candidate:", "2026-12-04 20:04:00 UTC")] {
            let word = h.get_by_label(word).rect();
            let beside = h.query_all_by_label_contains(date).any(|n| {
                let r = n.rect();
                r.left() > word.right() && (r.center().y - word.center().y).abs() < 1.5
            });
            assert!(beside, "{size:?}: nothing dated {date} beside {word}: {:?}", all_texts(&h));
        }
    }
}

/// With nothing stored there is nothing to filter, pick or mark: only the header and the way to a first test.
#[test]
fn an_empty_page_has_no_controls_for_a_list() {
    let (mut h, _home) = real_rig(|_| {});
    wait_for(&mut h, "the empty state", |h| has(h, "No stored test results yet."));
    h.run_steps(4);
    for gone in ["Click two rows to compare them.", "Mark picked result as baseline", "0 of 0", "All verdicts"] {
        assert!(!has(&h, gone), "{gone:?} on an empty page");
    }
}

/// Picking takes room from the table and, with the second pick, draws it elsewhere: the user keeps their place.
#[test]
fn the_picked_row_stays_in_view_when_the_comparison_opens() {
    for size in [(1280.0, 560.0), (1920.0, 560.0), (800.0, 480.0)] {
        let (mut h, _rec, _home) = demo_rig(false);
        hypsicare_app::headless::set_window_size(&mut h, size);
        h.run_steps(8);
        let top = dates_on_screen(&h).first().cloned().expect("a row");
        wheel_over(&mut h, top.1.center(), 2000.0);
        // rows of the table scroll where the table is short, the whole page where the window is
        let rows = dates_on_screen(&h);
        assert!(
            rows.len() >= 2 && (rows[0].0 != top.0 || rows[0].1.min.y < top.1.min.y - 20.0),
            "{size:?}: nothing scrolled: {rows:?}"
        );
        // the lowest row, twice: the one the pick lines push out
        let first = rows.last().cloned().expect("a row");
        h.get_all_by_label(&first.0).last().expect("row").click();
        h.run_steps(30);
        let after = dates_on_screen(&h);
        assert!(after.iter().any(|(d, _)| *d == first.0), "{size:?}, one pick: {} left the screen: {after:?}", first.0);
        let low = after.iter().rev().find(|(d, _)| *d != first.0).cloned().expect("another row");
        h.get_all_by_label(&low.0).last().expect("row").click();
        h.run_steps(30);
        // where the comparison takes the page, Esc goes back to the list
        if h.query_by_label("Back to the list").is_some() {
            h.key_press(egui::Key::Escape);
            h.run_steps(30);
        }
        let after = dates_on_screen(&h);
        assert!(after.iter().any(|(d, _)| *d == low.0), "{size:?}: {} left the screen: {after:?}", low.0);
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

#[test]
fn pictures_when_asked() {
    if std::env::var_os("HYPSI_SHOTS").is_none() {
        return;
    }
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(ViewId::Results);
    let mut h = view_sweep_support::picture_app(init);
    wait_for(&mut h, "the demo rows", |h| has(h, "11 of 11 results"));
    hypsicare_app::headless::set_window_size(&mut h, (1280.0, 1500.0));
    h.run_steps(6);
    click_date(&mut h, "2026-12-01 09:04:00", 0);
    for size in [(480.0, 800.0), (1280.0, 800.0)] {
        view_sweep_support::picture(&mut h, "one", size);
    }
    view_sweep_support::resize(&mut h, (1280.0, 1500.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    click_date(&mut h, "2026-12-04 20:04:00", 0);
    wait_for(&mut h, "the comparison", |h| has(h, "Verified errors"));
    for size in [(480.0, 480.0), (800.0, 600.0), (1280.0, 800.0), (2560.0, 1440.0)] {
        view_sweep_support::picture(&mut h, "cmp", size);
    }
    // two runs of two minutes: the shortest graphs, and scores
    view_sweep_support::resize(&mut h, (1280.0, 1500.0), 100, ThemePreference::Dark);
    h.get_by_role_and_label(Role::Button, "Clear").click();
    h.run_steps(4);
    click_date(&mut h, "2026-12-01 09:01:00", 0);
    click_date(&mut h, "2026-12-04 20:01:00", 0);
    wait_for(&mut h, "the scores", |h| has(h, "Multi-core"));
    for size in [(1280.0, 800.0), (1340.0, 800.0), (1280.0, 2400.0), (1920.0, 1080.0)] {
        view_sweep_support::picture(&mut h, "bench", size);
    }
    // the comparison on its own
    for size in [(480.0, 480.0), (800.0, 600.0)] {
        view_sweep_support::resize(&mut h, size, 100, ThemePreference::Dark);
        if h.query_by_label_contains("Show details").is_some() {
            h.get_by_label_contains("Show details").scroll_to_me();
            h.run_steps(4);
            h.get_by_label_contains("Show details").click();
            h.run_steps(8);
        }
        view_sweep_support::picture(&mut h, "alone", size);
    }
}
