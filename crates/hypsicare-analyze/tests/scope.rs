//! Scope enforcement: no leakage of sessions, time ranges, metrics, filters or cursors outside the scope.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::query::{EventCursor, EventRequest, Query, SnapshotPick};
use hypsicare_analyze::{AnalyzeError, Scope};
use hypsicare_core::{EndReason, EventFilter, EventTag, MetricId, Severity, TestKind, TimeRange, Unit, Verdict};

fn two_sessions(e: &Env) {
    for n in [1_u32, 2] {
        let start = T0 + i64::from(n) * 10 * MIN;
        let mut r = Rec::start(&e.store, n, start, if n == 1 { 'a' } else { 'b' });
        r.declare(&[("cpu.total.util", Unit::Percent), ("gpu.0.temp", Unit::Celsius)]);
        for i in 0..100 {
            r.sample(start + i * SEC, &[("cpu.total.util", i as f64), ("gpu.0.temp", 50.0)]);
        }
        for i in 0..100 {
            let sev = if i % 2 == 0 { Severity::Error } else { Severity::Info };
            r.kernel(start + i * SEC, sev, &format!("s{n} event {i}"), &[]);
        }
        r.inventory(&snapshot(start, &format!("6.{n}.0"), "F1", None));
        let run = r.next_run();
        r.test_started(&run, TestKind::CpuStress, "early", start + 5 * SEC);
        r.test_finished(
            &run,
            TestKind::CpuStress,
            "early",
            start + 5 * SEC,
            start + 10 * SEC,
            Verdict::CompletedNoErrors,
        );
        let run = r.next_run();
        r.test_started(&run, TestKind::Ram, "late", start + 80 * SEC);
        r.test_finished(&run, TestKind::Ram, "late", start + 80 * SEC, start + 90 * SEC, Verdict::CompletedNoErrors);
        r.finish(EndReason::CleanStop);
    }
}

fn view(n: u32, from_s: i64, to_s: i64, filter: &EventFilter, metrics: &[&str]) -> Scope {
    let start = T0 + i64::from(n) * 10 * MIN;
    Scope::view(
        sid(n),
        TimeRange::new(start + from_s * SEC, start + to_s * SEC),
        filter,
        metrics.iter().map(|m| MetricId::new(*m)).collect(),
    )
}

#[test]
fn a_session_scope_shows_only_that_session() {
    let e = env();
    two_sessions(&e);
    let q = Query::new(&e.store, Scope::session(sid(1)));
    assert_eq!(q.list_sessions().unwrap().iter().map(|s| s.id.clone()).collect::<Vec<_>>(), vec![sid(1)]);
    assert_eq!(q.list_boots().unwrap().len(), 1);
    assert!(matches!(q.session(&sid(2)), Err(AnalyzeError::OutOfScope { .. })));
    assert!(q.earlier_sessions(&sid(1)).unwrap().is_empty());
    assert!(q.later_sessions(&sid(1)).unwrap().is_empty(), "session 2 exists but is outside the scope");
    let d = q.inventory_diff((&sid(1), SnapshotPick::Last), (&sid(2), SnapshotPick::First)).unwrap();
    assert!(d.changes.is_empty() && d.to.is_none());
    assert!(d.missing.iter().any(|m| m.contains("outside the sharing scope")), "{:?}", d.missing);
    // Everything inside the session is available.
    let sq = q.session(&sid(1)).unwrap();
    assert_eq!(sq.events(&EventRequest::default()).unwrap().total, Some(100));
    assert!(sq.series(&MetricId::new("gpu.0.temp"), None, 5).is_ok());
}

#[test]
fn a_view_scope_clips_time_filter_and_metrics() {
    let e = env();
    two_sessions(&e);
    let f = EventFilter { min_severity: Some(Severity::Error), ..EventFilter::any() };
    let q = Query::new(&e.store, view(1, 20, 40, &f, &["gpu.0.temp"]));
    let sq = q.session(&sid(1)).unwrap();
    let start = T0 + 10 * MIN;

    // Events: only errors (even i) in [20,40): i = 20,22,...,38 -> 10 events, across every page.
    let mut req = EventRequest { limit: 3, ..EventRequest::default() };
    let mut all = Vec::new();
    loop {
        let p = sq.events(&req).unwrap();
        assert_eq!(p.total, Some(10));
        all.extend(p.events);
        match p.next {
            Some(c) => req.cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(all.len(), 10);
    for h in &all {
        assert!(h.event.severity.is_at_least(Severity::Error));
        assert!((start + 20 * SEC..start + 40 * SEC).contains(&h.event.ts.wall_ms));
    }

    // A request wider than the view is clamped and says so; a request outside is refused.
    let wide = EventRequest {
        filter: EventFilter { range: Some(TimeRange::new(start, start + 100 * SEC)), ..EventFilter::any() },
        limit: 1000,
        ..EventRequest::default()
    };
    let p = sq.events(&wide).unwrap();
    assert!(p.range_clamped);
    assert_eq!(p.events.len(), 10);
    let outside = EventRequest {
        filter: EventFilter { range: Some(TimeRange::new(start + 50 * SEC, start + 60 * SEC)), ..EventFilter::any() },
        ..EventRequest::default()
    };
    assert!(matches!(sq.events(&outside), Err(AnalyzeError::OutOfScope { .. })));
    // The request filter cannot widen the view filter: asking for Info events yields none.
    let info = EventRequest {
        filter: EventFilter { text: Some("event 21".into()), ..EventFilter::any() },
        ..EventRequest::default()
    };
    assert_eq!(sq.events(&info).unwrap().events.len(), 0, "event 21 is Info, outside the view filter");

    // Metrics: only the allow-listed one.
    let cat = sq.catalogue().unwrap();
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].id.as_str(), "gpu.0.temp");
    assert!(matches!(sq.series(&MetricId::new("cpu.total.util"), None, 5), Err(AnalyzeError::OutOfScope { .. })));
    assert!(matches!(sq.stats(&MetricId::new("cpu.total.util"), None), Err(AnalyzeError::OutOfScope { .. })));
    let s = sq.series(&MetricId::new("gpu.0.temp"), Some(TimeRange::new(start, start + 100 * SEC)), 10).unwrap();
    assert!(s.clamped);
    assert_eq!(s.range, TimeRange::new(start + 20 * SEC, start + 40 * SEC));
    assert_eq!(s.stats.unwrap().n, 20);

    // Tests: only the one overlapping the view; none for the early/late ones.
    assert_eq!(sq.tests().unwrap().tests.len(), 0);
    // Inventory snapshot was taken at the session start, outside the view: withheld, not shown.
    let inv = sq.inventory().unwrap();
    assert_eq!((inv.entries.len(), inv.withheld), (0, 1));
    // Summary is flagged restricted and withholds counts and sizes.
    let sum = sq.summary();
    assert!(sum.restricted && sum.size_bytes.is_none() && sum.record_counts.is_none());
    assert_eq!(sum.start_ms, Some(start + 20 * SEC));
    assert!(sum.last_sample_ms.is_none_or(|t| t < start + 40 * SEC));
    // Other session: not there at all.
    assert!(matches!(q.session(&sid(2)), Err(AnalyzeError::OutOfScope { .. })));
}

#[test]
fn view_with_no_metrics_grants_no_metrics() {
    let e = env();
    two_sessions(&e);
    let q = Query::new(&e.store, view(1, 0, 100, &EventFilter::any(), &[]));
    let sq = q.session(&sid(1)).unwrap();
    assert!(sq.catalogue().unwrap().is_empty());
    assert!(sq.series(&MetricId::new("gpu.0.temp"), None, 5).is_err());
}

#[test]
fn cursors_cannot_cross_scopes_sessions_or_queries() {
    let e = env();
    two_sessions(&e);
    let req = EventRequest { limit: 5, ..EventRequest::default() };
    let all = Query::new(&e.store, Scope::All);
    let page = all.session(&sid(1)).unwrap().events(&req).unwrap();
    let cursor = page.next.clone().unwrap();

    // Same query: accepted.
    let again = EventRequest { cursor: Some(cursor.clone()), ..req.clone() };
    assert!(all.session(&sid(1)).unwrap().events(&again).is_ok());

    // A cursor issued under Scope::All presented under a narrower scope: refused.
    let narrow = Query::new(&e.store, Scope::session(sid(1)));
    assert!(matches!(narrow.session(&sid(1)).unwrap().events(&again), Err(AnalyzeError::InvalidCursor(_))));
    let v = Query::new(&e.store, view(1, 0, 50, &EventFilter::any(), &[]));
    assert!(matches!(v.session(&sid(1)).unwrap().events(&again), Err(AnalyzeError::InvalidCursor(_))));

    // A cursor of session 1 used for session 2 (even under All): refused.
    assert!(matches!(all.session(&sid(2)).unwrap().events(&again), Err(AnalyzeError::InvalidCursor(_))));

    // A cursor reused with a different filter: refused.
    let other = EventRequest {
        filter: EventFilter { min_severity: Some(Severity::Error), ..EventFilter::any() },
        ..again.clone()
    };
    assert!(matches!(all.session(&sid(1)).unwrap().events(&other), Err(AnalyzeError::InvalidCursor(_))));

    // Hand-crafted cursors: another session's text, wrong digest, junk.
    let crafted = EventCursor(format!("ev1.{}.1.16.0000000000000000", sid(2)));
    let bad = EventRequest { cursor: Some(crafted), ..req.clone() };
    assert!(matches!(narrow.session(&sid(1)).unwrap().events(&bad), Err(AnalyzeError::InvalidCursor(_))));
    for junk in ["", "ev1", "../../etc/passwd", "ev1.a.b.c.d", &"9".repeat(1000)] {
        let r = EventRequest { cursor: Some(EventCursor(junk.into())), ..req.clone() };
        assert!(matches!(all.session(&sid(1)).unwrap().events(&r), Err(AnalyzeError::InvalidCursor(_))), "{junk:?}");
    }

    // Even a *valid* cursor cannot widen a view: pages stay inside the view whatever the position.
    let vq = Query::new(&e.store, view(1, 40, 60, &EventFilter::any(), &[]));
    let vsq = vq.session(&sid(1)).unwrap();
    let start = T0 + 10 * MIN;
    let mut cur = None;
    let mut n = 0;
    loop {
        let p = vsq.events(&EventRequest { limit: 4, cursor: cur, ..EventRequest::default() }).unwrap();
        for h in &p.events {
            assert!((start + 40 * SEC..start + 60 * SEC).contains(&h.event.ts.wall_ms));
            n += 1;
        }
        cur = p.next;
        if cur.is_none() {
            break;
        }
    }
    assert_eq!(n, 20);
}

#[test]
fn tag_filters_in_views_and_total_counts_stay_in_scope() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    for i in 0..30 {
        let tags: &[EventTag] = if i % 3 == 0 { &[EventTag::Thermal] } else { &[] };
        r.kernel(T0 + i * SEC, Severity::Warning, &format!("e{i}"), tags);
    }
    r.finish(EndReason::CleanStop);
    let f = EventFilter { tags: vec![EventTag::Thermal], ..EventFilter::any() };
    let q = Query::new(&e.store, Scope::view(sid(1), TimeRange::new(T0, T0 + 15 * SEC), &f, vec![]));
    let p = q.session(&sid(1)).unwrap().events(&EventRequest::default()).unwrap();
    assert_eq!(p.total, Some(5));
    assert_eq!(p.events.len(), 5);
}

// ---- Review regression: a view must not leak tests, boots or timestamps that lie outside its range ----

/// Boot `a` from T0 to T0+60 s, boot `b` from T0+120 s to T0+180 s. A RAM test starts in boot `a` at
/// T0+10 s, records a mismatch at T0+150 s and finishes at T0+170 s with one verified error.
fn straddling_session(e: &Env) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    for i in 0..60 {
        r.sample(T0 + i * SEC, &[("cpu.total.util", 10.0)]);
    }
    let run = r.next_run();
    r.test_started(&run, TestKind::Ram, "straddler", T0 + 10 * SEC);
    r.new_boot(T0 + 120 * SEC, 'b');
    for i in 120..180 {
        r.sample(T0 + i * SEC, &[("cpu.total.util", 90.0)]);
    }
    r.test_mismatch(&run, T0 + 150 * SEC, "0x1000");
    r.test_finished(
        &run,
        TestKind::Ram,
        "straddler",
        T0 + 10 * SEC,
        T0 + 170 * SEC,
        Verdict::VerifiedErrors { count: 1 },
    );
    r.finish(EndReason::CleanStop);
}

fn first_30s() -> Scope {
    Scope::view(sid(1), TimeRange::new(T0, T0 + 30 * SEC), &EventFilter::any(), vec![MetricId::new("cpu.total.util")])
}

#[test]
fn a_view_does_not_leak_a_test_that_straddles_its_edge() {
    let e = env();
    straddling_session(&e);
    let q = Query::new(&e.store, first_30s());
    let t = q.session(&sid(1)).unwrap().tests().unwrap();
    assert!(t.tests.is_empty(), "the run's verdict, end and error count come from outside the view: {:?}", t.tests);
    assert_eq!(t.withheld, 1);
    // Wide enough to contain the whole run: it is shown, with everything it knows.
    let wide = Scope::view(
        sid(1),
        TimeRange::new(T0, T0 + 200 * SEC),
        &EventFilter::any(),
        vec![MetricId::new("cpu.total.util")],
    );
    let t = Query::new(&e.store, wide).session(&sid(1)).unwrap().tests().unwrap();
    assert_eq!(t.tests.len(), 1);
    assert_eq!(t.tests[0].error_count, 1);
    assert_eq!(t.withheld, 0);
}

#[test]
fn a_view_does_not_leak_boots_or_timestamps_outside_its_range() {
    let e = env();
    straddling_session(&e);
    let q = Query::new(&e.store, first_30s());
    let w = T0 + 30 * SEC;

    let boots = q.list_boots().unwrap();
    assert_eq!(boots.len(), 1, "boot b lies wholly outside the view: {boots:?}");
    assert_eq!(boots[0].boot_id, boot('a'));
    assert!(boots[0].last_ms.is_some_and(|l| l <= w), "{:?}", boots[0]);
    assert_eq!(boots[0].end, hypsicare_analyze::query::BootEnd::NotVisible, "boot a's end is outside the view");

    let s = &q.list_sessions().unwrap()[0];
    assert_eq!(s.boot_ids, vec![boot('a')]);
    assert!(s.state.is_none(), "how the recording ended is outside the view");
    assert!(s.recovery.is_none());
    assert!(s.last_record_ms.is_none(), "no record time that is not inside the view: {:?}", s.last_record_ms);
    assert!(s.provenance.at.is_none_or(|t| t.wall_ms <= w), "{:?}", s.provenance.at);
    assert!(s.span.is_some_and(|sp| sp.end_ms <= w), "{:?}", s.span);

    let spans = q.session(&sid(1)).unwrap().boot_spans().unwrap();
    assert_eq!(spans.len(), 1);
    assert!(spans[0].end_ms <= w && !spans[0].end_visible, "{:?}", spans[0]);
}

#[test]
fn gaps_crossing_the_edge_are_clipped_and_the_timeline_shows_no_outside_test() {
    use hypsicare_analyze::timeline::{TimelineRequest, build_timeline};
    let e = env();
    straddling_session(&e);
    let q = Query::new(&e.store, first_30s());
    let g = q.session(&sid(1)).unwrap().gaps(None);
    // The only gap (T0+60 s .. T0+120 s) starts after the view: nothing to show.
    assert!(g.unwrap().gaps.is_empty());
    let wide_gap = Scope::view(
        sid(1),
        TimeRange::new(T0 + 90 * SEC, T0 + 100 * SEC),
        &EventFilter::any(),
        vec![MetricId::new("cpu.total.util")],
    );
    let g = Query::new(&e.store, wide_gap).session(&sid(1)).unwrap().gaps(None).unwrap();
    assert_eq!(g.gaps.len(), 1);
    assert_eq!((g.gaps[0].from_ms, g.gaps[0].to_ms), (T0 + 90 * SEC, T0 + 100 * SEC), "clipped to the view");
    let mut req = TimelineRequest::new(sid(1));
    req.range = None;
    let t = build_timeline(&q, &req).unwrap();
    assert!(t.lanes.tests.is_empty(), "{:?}", t.lanes.tests);
}
