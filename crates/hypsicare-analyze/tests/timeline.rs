//! The unified timeline: lanes, density summarisation, recording state with gaps, unfinished tests.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::query::{Query, TestState};
use hypsicare_analyze::timeline::{EventLaneMode, RecordingState, TimelineRequest, build_timeline};
use hypsicare_core::{
    EndReason, EventFilter, EventSource, MetricId, Severity, TestKind, TimeRange, Unavailable, Unit, Verdict,
};

fn rich_session(e: &Env) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("gpu.0.temp", Unit::Celsius)]);
    fill_rich(&mut r);
    r.abandon();
}

fn fill_rich(r: &mut Rec) {
    for i in 0..300 {
        r.sample(T0 + i * SEC, &[("cpu.total.util", 10.0 + (i % 7) as f64), ("gpu.0.temp", 40.0 + (i / 10) as f64)]);
    }
    for i in 0..2000 {
        let sev = if i % 400 == 0 { Severity::Critical } else { Severity::Info };
        r.kernel(T0 + (i % 290) * SEC, sev, &format!("noise {i}"), &[]);
    }
    r.gap(T0 + 100 * SEC, T0 + 110 * SEC, "recorder paused");
    r.annotation(T0 + 50 * SEC, "started the overclock profile");
    r.service_change(T0 + 60 * SEC, "foo.service", "active/running", "failed/failed");
    let ok = r.next_run();
    r.test_started(&ok, TestKind::Ram, "ram", T0 + 10 * SEC);
    r.test_mismatch(&ok, T0 + 12 * SEC, "0xdead");
    r.test_finished(&ok, TestKind::Ram, "ram", T0 + 10 * SEC, T0 + 40 * SEC, Verdict::VerifiedErrors { count: 1 });
    let lost = r.next_run();
    r.test_started(&lost, TestKind::Vram, "vram", T0 + 200 * SEC);
    r.test_progress(&lost, T0 + 250 * SEC, 0);
}

fn rich_session_two_boots(e: &Env) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("gpu.0.temp", Unit::Celsius)]);
    fill_rich(&mut r);
    r.new_boot(T0 + 400 * SEC, 'b');
    r.sample(T0 + 401 * SEC, &[("cpu.total.util", 3.0)]);
    r.abandon();
}

#[test]
fn lanes_include_unfinished_tests_gaps_annotations_and_density() {
    let e = env();
    rich_session_two_boots(&e);

    let q = Query::new(&e.store, Scope::All);
    let mut req = TimelineRequest::new(sid(1));
    req.metrics = vec![MetricId::new("gpu.0.temp"), MetricId::new("not.there")];
    req.density_buckets = 30;
    let t = build_timeline(&q, &req).unwrap();

    // Tests lane: one finished with errors, one unfinished and interrupted.
    assert_eq!(t.lanes.tests.len(), 2);
    assert_eq!(t.lanes.tests[0].verdict, Verdict::VerifiedErrors { count: 1 });
    assert_eq!(t.lanes.tests[0].error_count, 1);
    assert_eq!(t.lanes.tests[1].state, TestState::Unfinished);
    assert!(matches!(t.lanes.tests[1].verdict, Verdict::Interrupted { .. }));
    assert_eq!(t.lanes.tests[1].range, TimeRange::new(T0 + 200 * SEC, T0 + 250 * SEC + 1));

    // Events: 2000 events > 400 ticks -> density with notable ticks; annotation not counted as an event.
    assert_eq!(t.lanes.events.mode, EventLaneMode::Density);
    assert_eq!(t.lanes.events.total, 2000);
    assert_eq!(t.lanes.events.density.iter().map(|b| u64::from(b.total)).sum::<u64>(), 2000);
    assert!(t.lanes.events.ticks.iter().all(|k| k.severity.is_at_least(Severity::Error)));
    assert!(!t.lanes.events.ticks.is_empty() && t.lanes.events.ticks.len() <= 50);
    assert_eq!(t.lanes.annotations.len(), 1);
    assert_eq!(t.lanes.annotations[0].text, "started the overclock profile");

    // Services, boots.
    assert_eq!(t.lanes.services.len(), 1);
    assert_eq!(t.lanes.boots.len(), 2);
    assert_eq!(t.lanes.boots[0].label, "aaaaaaaa");
    assert_eq!(t.lanes.boots[1].label, "bbbbbbbb");

    // Recording lane: has an explicit gap from the recorder; spans do not overlap and are ordered.
    let gaps: Vec<_> = t.lanes.recording.iter().filter(|s| matches!(s.state, RecordingState::Gap { .. })).collect();
    assert!(gaps.iter().any(|g| matches!(&g.state, RecordingState::Gap { reason } if reason == "recorder paused")));
    for w in t.lanes.recording.windows(2) {
        assert!(w[0].range.end_ms <= w[1].range.start_ms, "{:?}", t.lanes.recording);
    }

    // Metric lanes: one real series, one explicit "not recorded".
    assert!(t.lanes.metrics[0].series.is_value());
    let missing = t.lanes.metrics[1].series.missing_reason().unwrap();
    assert_eq!(missing.kind, Unavailable::NotPresent);
}

#[test]
fn few_events_stay_individual_ticks_and_range_is_respected() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    for i in 0..20 {
        r.event(T0 + i * SEC, Severity::Warning, EventSource::Kernel, &format!("w{i}"), &[]);
    }
    r.finish(EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let mut req = TimelineRequest::new(sid(1));
    req.range = Some(TimeRange::new(T0 + 5 * SEC, T0 + 10 * SEC));
    let t = build_timeline(&q, &req).unwrap();
    assert_eq!(t.lanes.events.mode, EventLaneMode::Ticks);
    assert_eq!(t.lanes.events.ticks.len(), 5);
    assert_eq!(t.range, TimeRange::new(T0 + 5 * SEC, T0 + 10 * SEC));
    // Filter applies.
    req.event_filter = EventFilter { text: Some("w7".into()), ..EventFilter::any() };
    assert_eq!(build_timeline(&q, &req).unwrap().lanes.events.ticks.len(), 1);
}

#[test]
fn the_end_of_an_unterminated_recording_is_shown_as_not_recorded() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 1.0)]);
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let mut req = TimelineRequest::new(sid(1));
    req.range = Some(TimeRange::new(T0, T0 + 10 * SEC));
    let t = build_timeline(&q, &req).unwrap();
    let last = t.lanes.recording.last().unwrap();
    match &last.state {
        RecordingState::NotRecorded { why } => assert!(why.contains("without an end record"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn timeline_obeys_scope() {
    let e = env();
    rich_session(&e);
    let scope = Scope::view(
        sid(1),
        TimeRange::new(T0 + 100 * SEC, T0 + 150 * SEC),
        &EventFilter { min_severity: Some(Severity::Critical), ..EventFilter::any() },
        vec![MetricId::new("gpu.0.temp")],
    );
    let q = Query::new(&e.store, scope);
    let mut req = TimelineRequest::new(sid(1));
    req.range = Some(TimeRange::new(T0, T0 + 300 * SEC));
    req.metrics = vec![MetricId::new("gpu.0.temp"), MetricId::new("cpu.total.util")];
    let t = build_timeline(&q, &req).unwrap();
    assert!(t.clamped);
    assert_eq!(t.range, TimeRange::new(T0 + 100 * SEC, T0 + 150 * SEC));
    assert!(t.lanes.events.ticks.iter().all(|k| k.severity.is_at_least(Severity::Critical)));
    assert!(t.lanes.events.ticks.iter().all(|k| (T0 + 100 * SEC..T0 + 150 * SEC).contains(&k.at.wall_ms)));
    assert!(t.lanes.annotations.is_empty(), "the annotation at +50s is outside the view");
    assert!(t.lanes.metrics[0].series.is_value());
    assert_eq!(t.lanes.metrics[1].series.missing_reason().unwrap().kind, Unavailable::PermissionDenied);
    assert!(t.lanes.tests.is_empty() || t.lanes.tests.iter().all(|b| b.range.overlaps(&t.range)));
    // Other sessions: refused.
    let other = TimelineRequest::new(sid(2));
    assert!(build_timeline(&q, &other).is_err());
}

#[test]
fn timeline_is_deterministic() {
    let e = env();
    rich_session(&e);
    let q = Query::new(&e.store, Scope::All);
    let mut req = TimelineRequest::new(sid(1));
    req.metrics = vec![MetricId::new("gpu.0.temp")];
    let a = serde_json::to_string(&build_timeline(&q, &req).unwrap()).unwrap();
    let b = serde_json::to_string(&build_timeline(&q, &req).unwrap()).unwrap();
    assert_eq!(a, b);
}
