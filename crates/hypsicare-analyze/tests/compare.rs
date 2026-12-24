//! Comparison of test runs and sessions, including the overclocking summary.
#![allow(clippy::unwrap_used, clippy::too_many_arguments)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::compare::{CompareRequest, OverclockVerdict, RunRef, compare};
use hypsicare_analyze::error::AnalyzeError;
use hypsicare_analyze::query::Query;
use hypsicare_core::{EndReason, EventTag, Score, Severity, TestKind, TestResult, TestSpec, Unit, Verdict};
use std::time::Duration;

fn spec(dwell: u64) -> TestSpec {
    let mut s = TestSpec::new(TestKind::CpuBench, "bench");
    s.params = serde_json::json!({"mode": {"per_core": {"dwell_ms": dwell}}, "pin": true});
    s.duration_limit = Some(Duration::from_secs(300));
    s
}

fn result(
    r: &mut Rec,
    start: i64,
    end: i64,
    dwell: u64,
    score: f64,
    verdict: Verdict,
    ttfe: Option<u64>,
) -> hypsicare_core::TestRunId {
    let run = r.next_run();
    let sp = spec(dwell);
    r.test_started(&run, TestKind::CpuBench, "bench", start);
    let mut res = TestResult::with_verdict(run.clone(), sp, ts(start), ts(end), verdict);
    res.scores = vec![Score { name: "single".into(), value: score, unit: "pts".into(), higher_is_better: true }];
    res.time_to_first_error = ttfe.map(Duration::from_millis);
    r.test_finished_result(res);
    run
}

fn session(
    e: &Env,
    n: u32,
    boot_c: char,
    freq: f64,
    temp: f64,
    score: f64,
    verdict: Verdict,
    kernel: &str,
    events: &[(i64, EventTag)],
) -> hypsicare_core::TestRunId {
    let mut r = Rec::start(&e.store, n, T0 + i64::from(n) * 3_600_000, boot_c);
    r.declare(&[("cpu.freq", Unit::Hertz), ("cpu.temp", Unit::Celsius)]);
    let b = T0 + i64::from(n) * 3_600_000;
    r.run(b, b + 5 * MIN, 5 * SEC, |_| vec![("cpu.freq", freq), ("cpu.temp", temp)]);
    r.inventory(&snapshot(b + SEC, kernel, "F1", None));
    for (off, tag) in events {
        r.kernel(b + off, Severity::Error, "report", &[*tag]);
    }
    let run = result(&mut r, b + 10 * SEC, b + 290 * SEC, 20_000, score, verdict, None);
    r.finish_at(b + 5 * MIN + SEC, EndReason::CleanStop);
    run
}

fn tref(n: u32, run: hypsicare_core::TestRunId) -> RunRef {
    RunRef::Test { session: sid(n), run }
}

#[test]
fn higher_clocks_and_temperatures_are_neutral_and_not_instability() {
    let e = env();
    let a = session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let b =
        session(&e, 2, 'b', 4.8e9, 78.0, 1180.0, Verdict::CompletedNoErrors, "6.8", &[(60 * SEC, EventTag::Thermal)]);
    let q = Query::new(&e.store, Scope::All);
    let rep = compare(&q, &CompareRequest { baseline: tref(1, a), candidate: tref(2, b) }).unwrap();
    assert_eq!(rep.scores.len(), 1);
    assert_eq!(rep.scores[0].improved, Some(true));
    assert!((rep.scores[0].percent.unwrap() - 18.0).abs() < 1e-9);
    assert!(rep.params.is_empty());
    assert_eq!(rep.overclock.verdict, OverclockVerdict::NoNewInstabilitySignals);
    assert!(rep.overclock.instability_signals.is_empty());
    assert!(rep.overclock.observations.iter().any(|o| o.source == "cpu.freq"));
    assert!(
        rep.overclock
            .observations
            .iter()
            .any(|o| o.text.contains("thermal-limit") && o.text.contains("not by itself instability"))
    );
    assert!(rep.overclock.statement.contains("does not show that the settings are stable"));
}

#[test]
fn mismatches_machine_checks_and_worse_verdicts_are_signals() {
    let e = env();
    let a = session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let b = session(
        &e,
        2,
        'b',
        4.8e9,
        70.0,
        1100.0,
        Verdict::VerifiedErrors { count: 3 },
        "6.8",
        &[(30 * SEC, EventTag::Mce), (40 * SEC, EventTag::Mce)],
    );
    let q = Query::new(&e.store, Scope::All);
    let rep = compare(&q, &CompareRequest { baseline: tref(1, a), candidate: tref(2, b) }).unwrap();
    assert_eq!(rep.overclock.verdict, OverclockVerdict::MoreInstabilitySignals);
    let texts: Vec<&str> = rep.overclock.instability_signals.iter().map(|s| s.text.as_str()).collect();
    assert!(texts.iter().any(|t| t.contains("machine-check")));
    assert!(texts.iter().any(|t| t.contains("worse verdict")));
    let mc = rep.overclock.instability_signals.iter().find(|s| s.text.contains("machine-check")).unwrap();
    assert_eq!((mc.baseline_count, mc.candidate_count), (0, 2));
}

#[test]
fn parameter_differences_and_inventory_changes_are_listed() {
    let e = env();
    let a = session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let mut r = Rec::start(&e.store, 2, T0 + 2 * 3_600_000, 'b');
    let b0 = T0 + 2 * 3_600_000;
    r.declare(&[("cpu.freq", Unit::Hertz), ("cpu.temp", Unit::Celsius)]);
    r.run(b0, b0 + 5 * MIN, 5 * SEC, |_| vec![("cpu.freq", 4.0e9), ("cpu.temp", 60.0)]);
    r.inventory(&snapshot(b0 + SEC, "6.9", "F1", None));
    let b = result(&mut r, b0 + 10 * SEC, b0 + 290 * SEC, 5_000, 900.0, Verdict::CompletedNoErrors, None);
    r.finish_at(b0 + 5 * MIN + SEC, EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let rep = compare(&q, &CompareRequest { baseline: tref(1, a), candidate: tref(2, b) }).unwrap();
    assert!(rep.params.iter().any(|p| p.path == "mode.per_core.dwell_ms"
        && p.baseline.as_deref() == Some("20000")
        && p.candidate.as_deref() == Some("5000")));
    assert_eq!(rep.scores[0].improved, Some(false));
    let inv = rep.inventory.unwrap();
    assert!(inv.iter().any(|c| c.path.contains("kernel") && c.notable));
}

#[test]
fn sessions_can_be_compared_and_unlike_lengths_are_flagged() {
    let e = env();
    session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let mut r = Rec::start(&e.store, 2, T0 + 2 * 3_600_000, 'b');
    let b0 = T0 + 2 * 3_600_000;
    r.declare(&[("cpu.freq", Unit::Hertz)]);
    r.run(b0, b0 + 20 * MIN, 5 * SEC, |_| vec![("cpu.freq", 4.4e9)]);
    r.finish_at(b0 + 20 * MIN + SEC, EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let rep = compare(
        &q,
        &CompareRequest {
            baseline: RunRef::Session { session: sid(1), boot: None },
            candidate: RunRef::Session { session: sid(2), boot: None },
        },
    )
    .unwrap();
    assert!(rep.not_like_for_like.iter().any(|m| m.contains("differ in length")));
    assert!(rep.metrics.iter().any(|m| m.metric.as_str() == "cpu.freq" && m.mean_delta > 0.0));
    assert!(rep.missing.iter().any(|m| m.contains("cpu.temp") || m.contains("one side only")));
}

#[test]
fn scope_and_unknown_references_fail_cleanly() {
    let e = env();
    let a = session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let b = session(&e, 2, 'b', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let q = Query::new(&e.store, Scope::session(sid(2)));
    let err = compare(&q, &CompareRequest { baseline: tref(1, a.clone()), candidate: tref(2, b.clone()) }).unwrap_err();
    assert!(matches!(err, AnalyzeError::OutOfScope { .. }));
    let q = Query::new(&e.store, Scope::All);
    let nope = hypsicare_core::TestRunId("run-nope".into());
    assert!(matches!(
        compare(&q, &CompareRequest { baseline: tref(1, a), candidate: tref(2, nope) }),
        Err(AnalyzeError::NotApplicable(_))
    ));
}

#[test]
fn comparison_is_deterministic_and_finite() {
    let e = env();
    let a = session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let b = session(&e, 2, 'b', 4.4e9, 61.0, 1010.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let q = Query::new(&e.store, Scope::All);
    let req = CompareRequest { baseline: tref(1, a), candidate: tref(2, b) };
    let x = serde_json::to_string(&compare(&q, &req).unwrap()).unwrap();
    let y = serde_json::to_string(&compare(&q, &req).unwrap()).unwrap();
    assert_eq!(x, y);
    assert!(!x.contains("NaN") && !x.contains("Infinity"));
}

// ---- Review regressions ----

#[test]
fn a_user_stop_or_a_broken_test_is_not_an_instability_signal() {
    for verdict in [
        Verdict::Interrupted { reason: "user pressed stop".into() },
        Verdict::Failed { reason: "allocation failure".into() },
        Verdict::Unsupported { reason: "no root".into() },
    ] {
        let e = env();
        let a = session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
        let b = session(&e, 2, 'b', 4.0e9, 60.0, 1000.0, verdict.clone(), "6.8", &[]);
        let q = Query::new(&e.store, Scope::All);
        let rep = compare(&q, &CompareRequest { baseline: tref(1, a), candidate: tref(2, b) }).unwrap();
        assert!(rep.overclock.instability_signals.is_empty(), "{verdict:?}: {:?}", rep.overclock.instability_signals);
        assert_eq!(rep.overclock.verdict, OverclockVerdict::NotComparable, "{verdict:?}");
        assert!(rep.not_like_for_like.iter().any(|m| m.contains("candidate test")), "{:?}", rep.not_like_for_like);
    }
}

#[test]
fn session_error_counts_sum_recorded_tests_and_are_missing_not_zero() {
    let e = env();
    // Session 1: a test with 3 verified errors. Session 2: no test at all.
    session(&e, 1, 'a', 4.0e9, 60.0, 1000.0, Verdict::VerifiedErrors { count: 3 }, "6.8", &[]);
    let mut r = Rec::start(&e.store, 2, T0 + 2 * 3_600_000, 'b');
    let b0 = T0 + 2 * 3_600_000;
    r.declare(&[("cpu.freq", Unit::Hertz), ("cpu.temp", Unit::Celsius)]);
    r.run(b0, b0 + 5 * MIN, 5 * SEC, |_| vec![("cpu.freq", 4.0e9), ("cpu.temp", 60.0)]);
    r.finish_at(b0 + 5 * MIN + SEC, EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let rep = compare(
        &q,
        &CompareRequest {
            baseline: RunRef::Session { session: sid(1), boot: None },
            candidate: RunRef::Session { session: sid(2), boot: None },
        },
    )
    .unwrap();
    assert_eq!(rep.errors.baseline_errors, Some(3), "the session's test mismatches are counted");
    assert_eq!(rep.errors.baseline_tests, 1);
    assert_eq!(rep.errors.candidate_errors, None, "a recording without tests has no count, not zero");
    assert!(rep.missing.iter().any(|m| m.contains("no test run")), "{:?}", rep.missing);
    assert!(rep.overclock.instability_signals.is_empty(), "no count on one side is no signal");
}

#[test]
fn stock_baseline_marks_are_found_and_reported() {
    use hypsicare_analyze::compare::{baseline_marks, find_stock_baseline};
    let e = env();
    // Session 1 carries the user's stock mark; session 2 is the overclocked candidate.
    let mut r = Rec::start(&e.store, 1, T0 + 3_600_000, 'a');
    let b = T0 + 3_600_000;
    r.declare(&[("cpu.freq", Unit::Hertz)]);
    r.run(b, b + 5 * MIN, 5 * SEC, |_| vec![("cpu.freq", 4.0e9)]);
    r.annotation(b + 10 * SEC, "Baseline:Stock");
    r.annotation(b + 20 * SEC, "just a note");
    r.finish_at(b + 5 * MIN + SEC, EndReason::CleanStop);
    session(&e, 2, 'b', 4.4e9, 60.0, 1000.0, Verdict::CompletedNoErrors, "6.8", &[]);
    let q = Query::new(&e.store, Scope::All);
    let marks = baseline_marks(&q, &sid(1)).unwrap();
    assert_eq!(marks.len(), 1);
    assert!(marks[0].stock && marks[0].label == "Stock");
    assert!(baseline_marks(&q, &sid(2)).unwrap().is_empty());
    let cand = RunRef::Session { session: sid(2), boot: None };
    let (base, mark) = find_stock_baseline(&q, &cand).unwrap().unwrap();
    assert_eq!(base, RunRef::Session { session: sid(1), boot: None });
    assert!(mark.stock);
    let rep = compare(&q, &CompareRequest { baseline: base, candidate: cand.clone() }).unwrap();
    assert!(rep.baseline_mark.as_ref().is_some_and(|m| m.stock));
    assert!(rep.overclock.statement.starts_with("The baseline is the user's marked stock-settings recording"));
    // The first session has no earlier baseline of its own.
    assert!(find_stock_baseline(&q, &RunRef::Session { session: sid(1), boot: None }).unwrap().is_none());
}

#[test]
fn tests_in_one_session_are_compared_with_the_inventory_in_force_when_each_started() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.freq", Unit::Hertz)]);
    r.run(T0, T0 + 20 * MIN, 5 * SEC, |_| vec![("cpu.freq", 4.0e9)]);
    r.inventory(&snapshot(T0 + SEC, "6.8", "F1", None));
    let first = result(&mut r, T0 + 2 * MIN, T0 + 3 * MIN, 20_000, 1000.0, Verdict::CompletedNoErrors, None);
    r.inventory(&snapshot(T0 + 5 * MIN, "6.9", "F1", None));
    let second = result(&mut r, T0 + 8 * MIN, T0 + 9 * MIN, 20_000, 1000.0, Verdict::CompletedNoErrors, None);
    r.inventory(&snapshot(T0 + 15 * MIN, "7.0", "F1", None));
    r.finish_at(T0 + 20 * MIN, EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let rep = compare(&q, &CompareRequest { baseline: tref(1, first), candidate: tref(1, second) }).unwrap();
    let ch = rep.inventory.unwrap();
    let kernel: Vec<_> = ch.iter().filter(|c| c.path.contains("release")).collect();
    assert_eq!(kernel.len(), 1, "{ch:?}");
    assert_eq!((kernel[0].old.as_deref(), kernel[0].new.as_deref()), (Some("6.8"), Some("6.9")), "not 6.8 to 7.0");
}

#[test]
fn a_run_with_a_moved_view_is_not_compared_on_speed() {
    let e = env();
    let run = |n: u32, note: &str| {
        let mut r = Rec::start(&e.store, n, T0 + i64::from(n) * 3_600_000, 'a');
        let b = T0 + i64::from(n) * 3_600_000;
        let id = r.next_run();
        r.test_started(&id, TestKind::GpuMooseBench, "bench", b + 10 * SEC);
        let mut res = TestResult::with_verdict(
            id.clone(),
            TestSpec::new(TestKind::GpuMooseBench, "bench"),
            ts(b + 10 * SEC),
            ts(b + 290 * SEC),
            Verdict::CompletedNoErrors,
        );
        let score = |name: &str, value: f64, unit: &str| Score {
            name: name.into(),
            value,
            unit: unit.into(),
            higher_is_better: unit != "ms",
        };
        res.scores = vec![
            score("Average FPS", 100.0 + f64::from(n), "fps"),
            score("Average frame time", 10.0, "ms"),
            score("Frames rendered", 600.0, "frames"),
            score("GPU temperature (max)", 70.0, "C"),
        ];
        res.notes = vec![note.to_string()];
        r.test_finished_result(res);
        r.finish_at(b + 5 * MIN, EndReason::CleanStop);
        tref(n, id)
    };
    let plain = run(1, "Adapter: x");
    let untouched = run(2, "Adapter: x");
    let moved = run(3, &format!("{}: 5 of 600 frames", hypsicare_core::VIEW_MOVED_NOTE));
    let q = Query::new(&e.store, Scope::All);

    let rep = compare(&q, &CompareRequest { baseline: plain.clone(), candidate: untouched }).unwrap();
    assert_eq!(rep.scores.len(), 4);
    assert!(rep.not_like_for_like.is_empty(), "{:?}", rep.not_like_for_like);
    assert!(!rep.missing.iter().any(|m| m.contains("view")), "{:?}", rep.missing);
    assert_eq!(rep.overclock.verdict, OverclockVerdict::NoNewInstabilitySignals);

    for (baseline, candidate, side) in [(plain.clone(), moved.clone(), "candidate"), (moved, plain, "baseline")] {
        let rep = compare(&q, &CompareRequest { baseline, candidate }).unwrap();
        let names: Vec<&str> = rep.scores.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Frames rendered", "GPU temperature (max)"]);
        assert_eq!(rep.not_like_for_like.len(), 1, "{:?}", rep.not_like_for_like);
        assert!(rep.not_like_for_like[0].contains(&format!("during the {side} run")));
        assert_eq!(rep.missing.iter().filter(|m| m.contains("view was moved")).count(), 1, "{:?}", rep.missing);
        assert_eq!(rep.overclock.verdict, OverclockVerdict::NotComparable);
    }
}

#[test]
fn hypsi_bench_runs_of_different_or_unrecorded_scenes_get_no_verdict() {
    let e = env();
    let run = |n: u32, kind: TestKind, revision: Option<u32>| {
        let mut r = Rec::start(&e.store, n, T0 + i64::from(n) * 3_600_000, 'a');
        let b = T0 + i64::from(n) * 3_600_000;
        let id = r.next_run();
        r.test_started(&id, kind, "bench", b + 10 * SEC);
        let mut res = TestResult::with_verdict(
            id.clone(),
            TestSpec::new(kind, "bench"),
            ts(b + 10 * SEC),
            ts(b + 290 * SEC),
            Verdict::CompletedNoErrors,
        );
        res.scores = vec![Score {
            name: "Average FPS".into(),
            value: 100.0 + f64::from(n),
            unit: "fps".into(),
            higher_is_better: true,
        }];
        res.notes = vec!["Adapter: x".to_string()];
        res.notes.extend(revision.map(|v| format!("{}{v}", hypsicare_core::SCENE_REVISION_NOTE)));
        r.test_finished_result(res);
        r.finish_at(b + 5 * MIN, EndReason::CleanStop);
        tref(n, id)
    };
    let q = Query::new(&e.store, Scope::All);
    let mut n = 0;
    for kind in [TestKind::GpuMooseBench, TestKind::GpuStress] {
        for (old, new, warning) in [
            (Some(1), Some(1), None),
            // two results from before the revision was recorded compare as they did
            (None, None, None),
            (Some(1), Some(2), Some("revision 1 and revision 2")),
            (None, Some(1), Some("the baseline run does not record")),
            (Some(1), None, Some("the candidate run does not record")),
        ] {
            let (a, b) = (run(n + 1, kind, old), run(n + 2, kind, new));
            n += 2;
            let rep = compare(&q, &CompareRequest { baseline: a, candidate: b }).unwrap();
            let s = &rep.scores[0];
            match warning {
                None => {
                    assert_eq!((s.improved, s.not_comparable), (Some(true), false), "{kind:?} {old:?} {new:?}");
                    assert!(s.percent.is_some() && rep.not_like_for_like.is_empty(), "{:?}", rep.not_like_for_like);
                }
                Some(w) => {
                    assert_eq!((s.improved, s.percent, s.not_comparable), (None, None, true), "{old:?} {new:?}");
                    assert_eq!(rep.not_like_for_like.len(), 1, "{:?}", rep.not_like_for_like);
                    assert!(rep.not_like_for_like[0].contains(w), "{:?}", rep.not_like_for_like);
                    assert_eq!(rep.overclock.verdict, OverclockVerdict::NotComparable);
                }
            }
        }
    }
}
