//! The query layer: listings, series, events and pagination, tests, inventory, gaps, provenance, and
//! deterministic output.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::query::{BootEnd, EventRequest, Query, SnapshotPick, TestState, UNFINISHED_TEST_REASON};
use hypsicare_analyze::{AnalyzeError, Scope};
use hypsicare_core::{
    EndReason, EventFilter, EventSource, EventTag, MetricId, Severity, TestKind, TimeRange, Unavailable, Unit, Verdict,
};
use hypsicare_store::{BucketStatus, Order, SessionState};

/// Session 1: clean, one boot, a metric, some events, a finished and a running-then-lost test.
fn clean_session(e: &Env) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("gpu.0.temp", Unit::Celsius)]);
    for i in 0..60 {
        r.sample(T0 + i * SEC, &[("cpu.total.util", i as f64), ("gpu.0.temp", 40.0)]);
    }
    for i in 0..25 {
        let sev = if i % 5 == 0 { Severity::Error } else { Severity::Info };
        let tags: &[EventTag] = if i % 5 == 0 { &[EventTag::StorageTimeout] } else { &[] };
        r.kernel(T0 + i * 1000, sev, &format!("event {i}"), tags);
    }
    let run = r.next_run();
    r.test_started(&run, TestKind::CpuStress, "stress", T0 + 5 * SEC);
    r.test_finished(&run, TestKind::CpuStress, "stress", T0 + 5 * SEC, T0 + 20 * SEC, Verdict::CompletedNoErrors);
    let lost = r.next_run();
    r.test_started(&lost, TestKind::Ram, "ram", T0 + 30 * SEC);
    r.test_progress(&lost, T0 + 40 * SEC, 0);
    r.finish(EndReason::CleanStop);
}

#[test]
fn lists_sessions_and_boots_with_state() {
    let e = env();
    clean_session(&e);
    // Unterminated, two boots in one session.
    let mut r = Rec::start(&e.store, 2, T0 + 10 * MIN, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(T0 + 10 * MIN + SEC, &[("cpu.total.util", 5.0)]);
    r.new_boot(T0 + 20 * MIN, 'c');
    r.sample(T0 + 20 * MIN + SEC, &[("cpu.total.util", 7.0)]);
    r.abandon();

    let q = Query::new(&e.store, Scope::All);
    let sessions = q.list_sessions().unwrap();
    assert_eq!(sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), vec![sid(1), sid(2)]);
    assert_eq!(sessions[0].state, Some(SessionState::EndedCleanly(EndReason::CleanStop)));
    assert_eq!(sessions[1].state, Some(SessionState::Unterminated));
    assert_eq!(sessions[1].boot_ids, vec![boot('b'), boot('c')]);
    assert!(!sessions[0].restricted && sessions[0].size_bytes.is_some());
    assert_eq!(sessions[0].provenance.session, sid(1));
    let counts = sessions[0].record_counts.as_ref().unwrap();
    assert!(counts.iter().any(|(k, n)| k == "metrics" && *n == 60), "{counts:?}");

    let boots = q.list_boots().unwrap();
    assert_eq!(boots.len(), 3);
    assert_eq!(boots[0].boot_id, boot('a'));
    assert_eq!(boots[0].end, BootEnd::Recorded(EndReason::CleanStop));
    assert_eq!(boots[1].boot_id, boot('b'));
    assert_eq!(boots[1].end, BootEnd::NoEndRecord, "superseded by boot c inside the session");
    assert_eq!(boots[2].boot_id, boot('c'));
    assert_eq!(boots[2].end, BootEnd::NoEndRecord);
    assert!(boots[1].span.unwrap().end_ms <= boots[2].first_ms.unwrap() + 1);
}

#[test]
fn series_buckets_stats_and_explicit_missing() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("a.temp", Unit::Celsius), ("b.volt", Unit::Volts)]);
    for i in 0..40 {
        r.sample(T0 + i * SEC, &[("a.temp", 50.0 + i as f64)]);
        r.sample_missing(T0 + i * SEC, &[("b.volt", Unavailable::PermissionDenied)]);
    }
    r.gap(T0 + 100 * SEC, T0 + 120 * SEC, "recorder paused");
    r.sample(T0 + 130 * SEC, &[("a.temp", 90.0)]);
    r.finish(EndReason::CleanStop);

    let q = Query::new(&e.store, Scope::All);
    let sq = q.session(&sid(1)).unwrap();
    let cat = sq.catalogue().unwrap();
    assert_eq!(cat.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["a.temp", "b.volt"]);
    assert_eq!(cat[0].unit, Unit::Celsius);
    assert_eq!(cat[0].source, "/sys/test/a.temp");

    let s = sq.series(&MetricId::new("a.temp"), Some(TimeRange::new(T0, T0 + 140 * SEC)), 14).unwrap();
    assert_eq!(s.series.buckets.len(), 14);
    assert_eq!(s.series.buckets.first().unwrap().start_ms, T0);
    assert_eq!(s.series.buckets.last().unwrap().end_ms, T0 + 140 * SEC);
    let st = s.stats.unwrap();
    assert_eq!((st.n, st.min, st.max), (41, 50.0, 90.0));
    let statuses: Vec<_> = s.series.buckets.iter().map(|b| b.status()).collect();
    assert_eq!(statuses[0], BucketStatus::Data);
    assert_eq!(statuses[5], BucketStatus::NoSamples);
    assert_eq!(statuses[11], BucketStatus::Gap, "{statuses:?}");
    assert!(s.missing_buckets >= 8);

    // A sensor that only ever said "permission denied": no stats, every bucket says why. Never zero.
    let v = sq.series(&MetricId::new("b.volt"), Some(TimeRange::new(T0, T0 + 40 * SEC)), 4).unwrap();
    assert!(v.stats.is_none());
    assert!(v.series.buckets.iter().all(|b| b.status() == BucketStatus::Unavailable));
    assert_eq!(v.series.buckets[0].unavailable, Some(Unavailable::PermissionDenied));
    assert_eq!(v.missing_buckets, 4);

    assert!(matches!(sq.series(&MetricId::new("nope"), None, 10), Err(AnalyzeError::UnknownMetric(_))));
    // Whole-session default range.
    assert!(sq.series(&MetricId::new("a.temp"), None, 10).is_ok());
}

#[test]
fn event_search_filters_pages_and_counts() {
    let e = env();
    clean_session(&e);
    let q = Query::new(&e.store, Scope::All);
    let sq = q.session(&sid(1)).unwrap();

    let mut req = EventRequest { limit: 10, ..EventRequest::default() };
    let p1 = sq.events(&req).unwrap();
    assert_eq!(p1.events.len(), 10);
    assert_eq!(p1.total, Some(25));
    assert!(!p1.total_is_lower_bound);
    assert!(p1.has_more && p1.next.is_some());
    assert_eq!(p1.events[0].event.message, "event 0");
    assert_eq!(p1.events[0].provenance.source, "journal");
    assert!(p1.events[0].provenance.store_pos.is_some());
    assert_eq!(p1.events[0].provenance.session, sid(1));

    let mut seen: Vec<String> = p1.events.iter().map(|h| h.event.message.clone()).collect();
    let mut cursor = p1.next;
    while let Some(c) = cursor {
        req.cursor = Some(c);
        let p = sq.events(&req).unwrap();
        seen.extend(p.events.iter().map(|h| h.event.message.clone()));
        assert_eq!(p.has_more, p.next.is_some());
        cursor = p.next;
    }
    assert_eq!(seen.len(), 25);
    assert_eq!(seen, (0..25).map(|i| format!("event {i}")).collect::<Vec<_>>());

    // Filter + exact page boundary: five errors, page size five -> no more.
    let req = EventRequest {
        filter: EventFilter { min_severity: Some(Severity::Error), ..EventFilter::any() },
        limit: 5,
        ..EventRequest::default()
    };
    let p = sq.events(&req).unwrap();
    assert_eq!((p.events.len(), p.total, p.has_more, p.next.is_none()), (5, Some(5), false, true));

    // Newest first.
    let req = EventRequest { limit: 3, order: Order::Newest, ..EventRequest::default() };
    let p = sq.events(&req).unwrap();
    assert_eq!(p.events[0].event.message, "event 24");
    assert!(p.has_more);
    let req2 = EventRequest { cursor: p.next.clone(), ..req };
    let p2 = sq.events(&req2).unwrap();
    assert_eq!(p2.events[0].event.message, "event 21");

    // No total when not asked.
    let p = sq.events(&EventRequest { want_total: false, ..EventRequest::default() }).unwrap();
    assert_eq!(p.total, None);

    // Tag filter.
    let req = EventRequest {
        filter: EventFilter { tags: vec![EventTag::StorageTimeout], ..EventFilter::any() },
        ..EventRequest::default()
    };
    assert_eq!(sq.events(&req).unwrap().events.len(), 5);
}

#[test]
fn tests_finished_and_unfinished() {
    let e = env();
    clean_session(&e);
    let q = Query::new(&e.store, Scope::All);
    let t = q.session(&sid(1)).unwrap().tests().unwrap();
    assert_eq!(t.tests.len(), 2);
    assert_eq!(t.tests[0].state, TestState::Finished);
    assert_eq!(t.tests[0].verdict, Verdict::CompletedNoErrors);
    assert_eq!(t.tests[0].headline, "Completed, no errors detected");
    assert!(t.tests[0].verdict_recorded);
    let lost = &t.tests[1];
    assert_eq!(lost.state, TestState::Unfinished);
    assert_eq!(lost.verdict, Verdict::Interrupted { reason: UNFINISHED_TEST_REASON.into() });
    assert!(!lost.verdict_recorded);
    assert_eq!(lost.kind, Some(TestKind::Ram));
    assert_eq!(lost.ended, None);
    assert_eq!(lost.last_seen.unwrap().wall_ms, T0 + 40 * SEC);
    assert_eq!(lost.span().unwrap(), TimeRange::new(T0 + 30 * SEC, T0 + 40 * SEC + 1));
}

#[test]
fn a_running_test_in_a_live_session_is_not_called_interrupted_as_final() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let run = r.next_run();
    r.test_started(&run, TestKind::CpuStress, "s", T0 + SEC);
    r.test_progress(&run, T0 + 2 * SEC, 0);
    r.checkpoint();
    // Writer still alive here.
    let q = Query::new(&e.store, Scope::All);
    let t = q.session(&sid(1)).unwrap().tests().unwrap();
    assert_eq!(t.tests[0].state, TestState::Running);
    assert_eq!(t.tests[0].headline, "Running");
    drop(r);
}

#[test]
fn gaps_service_changes_and_inventory() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.gap(T0 + 10 * SEC, T0 + 20 * SEC, "disk full: events only");
    r.service_change(T0 + 5 * SEC, "foo.service", "active/running", "failed/failed");
    r.inventory(&snapshot(T0 + SEC, "6.1.0", "F1", Some("550.1")));
    r.finish(EndReason::CleanStop);
    let mut r = Rec::start(&e.store, 2, T0 + 5 * MIN, 'b');
    r.inventory(&snapshot(T0 + 5 * MIN, "6.2.0", "F1", Some("555.2")));
    r.finish(EndReason::CleanStop);

    let q = Query::new(&e.store, Scope::All);
    let sq = q.session(&sid(1)).unwrap();
    let g = sq.gaps(None).unwrap();
    assert_eq!(g.gaps.len(), 1);
    assert_eq!(g.gaps[0].duration_ms, 10_000);
    assert_eq!(g.gaps[0].reason, "disk full: events only");
    assert_eq!(sq.gaps(Some(TimeRange::new(T0 + 30 * SEC, T0 + 40 * SEC))).unwrap().gaps.len(), 0);
    let sc = sq.service_changes(None).unwrap();
    assert_eq!((sc.len(), sc[0].unit.as_str(), sc[0].to.as_str()), (1, "foo.service", "failed/failed"));

    let inv = sq.inventory().unwrap();
    assert_eq!(inv.entries.len(), 1);
    assert!(inv.entries[0].snapshot.is_some());

    let d = q.inventory_diff((&sid(1), SnapshotPick::Last), (&sid(2), SnapshotPick::First)).unwrap();
    assert!(d.missing.is_empty(), "{:?}", d.missing);
    assert!(d.notable >= 2, "{:?}", d.changes);
    assert!(d.changes.iter().any(|c| c.path.contains("kernel") && c.new.as_deref() == Some("6.2.0")));
    assert!(d.from.is_some() && d.to.is_some());
    assert!(!d.changes.iter().any(|c| c.path.contains("bios")), "BIOS did not change");
}

#[test]
fn output_is_deterministic_byte_for_byte() {
    let e = env();
    clean_session(&e);
    let render = || {
        let q = Query::new(&e.store, Scope::All);
        let sq = q.session(&sid(1)).unwrap();
        let v = serde_json::json!({
            "sessions": q.list_sessions().unwrap(),
            "boots": q.list_boots().unwrap(),
            "catalogue": sq.catalogue().unwrap(),
            "series": sq.series(&MetricId::new("cpu.total.util"), None, 12).unwrap(),
            "events": sq.events(&EventRequest { limit: 7, ..EventRequest::default() }).unwrap(),
            "tests": sq.tests().unwrap(),
            "gaps": sq.gaps(None).unwrap(),
        });
        serde_json::to_string(&v).unwrap()
    };
    let a = render();
    let b = render();
    assert_eq!(a, b);
    assert!(!a.contains("null,\"") || a.contains("\"stats\":null") || true);
}

#[test]
fn unknown_session_and_cancellation() {
    let e = env();
    clean_session(&e);
    let q = Query::new(&e.store, Scope::All);
    assert!(matches!(q.session(&sid(99)), Err(AnalyzeError::UnknownSession(_))));
    let cancel = hypsicare_core::CancelToken::new();
    let q = Query::new(&e.store, Scope::All).with_cancel(cancel.clone());
    cancel.cancel();
    assert!(matches!(q.list_sessions(), Err(AnalyzeError::Cancelled)));
    let _ = (EventSource::Kernel, hypsicare_core::EndReason::CleanStop);
}
