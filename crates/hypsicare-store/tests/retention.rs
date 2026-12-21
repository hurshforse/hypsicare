//! Retention by age and size: never the active session, never a pinned one.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason};
use hypsicare_store::{RemovalReason, RetentionPolicy, SessionWriter, Store, StoreError};

const DAY: i64 = 86_400_000;

/// Writes a session whose records sit at `T0 + n * DAY` and whose size is roughly `records` frames.
fn session_at(store: &Store, n: u32, records: usize, end: Option<EndReason>) -> Option<SessionWriter> {
    let mut new = new_session(n);
    let base = T0 + i64::from(n) * DAY;
    new.ts = ts(base);
    let mut w = SessionWriter::create(store, new, cfg()).unwrap();
    w.append(&table(0, "m")).unwrap();
    for i in 0..records {
        w.append(&metrics(base + i as i64, &[(0, 1.0)])).unwrap();
    }
    match end {
        Some(r) => {
            w.finish(r).unwrap();
            None
        }
        None => Some(w),
    }
}

fn ids(store: &Store) -> Vec<u32> {
    let mut v: Vec<u32> =
        store.list_sessions().unwrap().iter().map(|i| (0..20).find(|n| sid(*n) == i.id).expect("known id")).collect();
    v.sort_unstable();
    v
}

fn policy(age_days: Option<u64>, cap: Option<u64>) -> RetentionPolicy {
    RetentionPolicy {
        max_age: age_days.map(|d| std::time::Duration::from_secs(d * 86_400)),
        max_total_bytes: cap,
        keep_latest_unterminated: true,
    }
}

#[test]
fn age_sweep_removes_old_finished_sessions_but_never_active_pinned_or_the_newest_unterminated() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    for n in 1..=3 {
        session_at(&store, n, 5, Some(EndReason::CleanStop));
    }
    session_at(&store, 4, 5, Some(EndReason::CleanStop)); // pinned below
    drop(session_at(&store, 5, 5, None)); // unterminated, older
    drop(session_at(&store, 6, 5, None)); // unterminated, newest -> protected
    let _active = session_at(&store, 7, 5, None).unwrap(); // live writer
    store.pin(&sid(4)).unwrap();
    assert_eq!(ids(&store), vec![1, 2, 3, 4, 5, 6, 7]);

    // The writer stamps checkpoints and the end record with the real clock, so "now" is real + 100 days.
    let now = hypsicare_core::Timestamp::now().wall_ms + 100 * DAY;
    let rep = store.retention_sweep_at(&policy(Some(10), None), now, &CancelToken::new()).unwrap();
    assert_eq!(ids(&store), vec![4, 6, 7]);
    assert_eq!(rep.removed.len(), 4);
    assert!(rep.removed.iter().all(|r| r.reason == RemovalReason::Age && r.bytes > 0));
    assert_eq!((rep.kept_active, rep.kept_pinned, rep.kept_latest_unterminated), (1, 1, 1));
    assert!(rep.bytes_after < rep.bytes_before);

    // Nothing is old enough: nothing happens.
    let rep = store
        .retention_sweep_at(&policy(Some(1000), None), hypsicare_core::Timestamp::now().wall_ms, &CancelToken::new())
        .unwrap();
    assert!(rep.removed.is_empty());
}

#[test]
fn size_sweep_removes_oldest_first_and_reports_when_the_cap_is_unreachable() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    for n in 1..=5 {
        session_at(&store, n, 100, Some(EndReason::CleanStop));
    }
    let _active = session_at(&store, 6, 100, None).unwrap();
    store.pin(&sid(2)).unwrap();
    let one = store.session_info(&sid(1)).unwrap().size_bytes;
    let total = store.total_bytes();

    // Room for roughly three sessions: 1 (oldest unprotected) and 3 go, 2 is pinned, 4 and 5 stay.
    let cap = total - 2 * one + one / 2;
    let rep = store.retention_sweep_at(&policy(None, Some(cap)), T0 + 10 * DAY, &CancelToken::new()).unwrap();
    assert_eq!(ids(&store), vec![2, 4, 5, 6]);
    assert_eq!(rep.removed.iter().map(|r| r.id.clone()).collect::<Vec<_>>(), vec![sid(1), sid(3)]);
    assert!(rep.removed.iter().all(|r| r.reason == RemovalReason::Size));
    assert!(!rep.over_budget);
    assert!(store.total_bytes() <= cap);

    // An impossible cap removes every candidate and then says so, leaving active and pinned alone.
    let rep = store.retention_sweep_at(&policy(None, Some(1)), T0 + 10 * DAY, &CancelToken::new()).unwrap();
    assert_eq!(ids(&store), vec![2, 6]);
    assert!(rep.over_budget);
    assert_eq!((rep.kept_active, rep.kept_pinned), (1, 1));
}

#[test]
fn explicit_delete_refuses_active_and_pinned_and_sweeps_leftovers() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    session_at(&store, 1, 3, Some(EndReason::CleanStop));
    session_at(&store, 2, 3, Some(EndReason::CleanStop));
    let active = session_at(&store, 3, 3, None).unwrap();
    store.pin(&sid(2)).unwrap();
    assert!(matches!(store.delete_session(&sid(3)), Err(StoreError::Active(_))));
    assert!(matches!(store.delete_session(&sid(2)), Err(StoreError::Pinned(_))));
    assert!(store.delete_session(&sid(1)).unwrap() > 0);
    assert!(matches!(store.delete_session(&sid(1)), Err(StoreError::NotFound(_))));
    assert_eq!(ids(&store), vec![2, 3]);

    // Leftover of an interrupted delete is cleaned and never listed.
    let junk = store.sessions_dir().join(format!(".deleting-{}", sid(9).as_str()));
    std::fs::create_dir_all(&junk).unwrap();
    std::fs::write(junk.join("seg-000001.hyc"), b"x").unwrap();
    assert_eq!(ids(&store), vec![2, 3]);
    store.retention_sweep_at(&policy(None, None), T0, &CancelToken::new()).unwrap();
    assert!(!junk.exists());
    drop(active);
    // The sweep honoured cancellation tokens.
    let t = CancelToken::new();
    t.cancel();
    assert!(matches!(
        store.retention_sweep_at(&policy(Some(1), None), hypsicare_core::Timestamp::now().wall_ms + 1000 * DAY, &t),
        Err(StoreError::Cancelled(_))
    ));
}

#[test]
fn a_writer_applies_retention_at_rotation_without_touching_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    for n in 1..=3 {
        session_at(&store, n, 50, Some(EndReason::CleanStop));
    }
    let c = hypsicare_store::WriterConfig { segment_bytes: 4096, retention: Some(policy(None, Some(30_000))), ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(8), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    for i in 0..400 {
        w.append(&metrics(T0 + i, &[(0, 1.0)])).unwrap();
    }
    w.wait_for_retention();
    let kept = ids(&store);
    assert!(kept.contains(&8), "the active session is never removed");
    assert!(!kept.contains(&1), "oldest finished session was removed to respect the cap: {kept:?}");
    drop(w);
}

#[test]
fn an_overlay_of_saved_results_is_listed_and_read_but_never_swept() {
    let tmp = tempfile::tempdir().unwrap();
    let recorded = Store::at(tmp.path().join("sessions"));
    let saved = Store::at(tmp.path().join("results"));
    session_at(&recorded, 1, 5, Some(EndReason::CleanStop));
    session_at(&saved, 2, 5, Some(EndReason::CleanStop));
    let both = recorded.clone().with_overlay(tmp.path().join("results"));
    // Without the overlay the recorded store knows nothing of the saved result (the finding's blind spot).
    assert_eq!(ids(&recorded), vec![1]);
    assert_eq!(ids(&both), vec![1, 2]);
    assert!(both.open_session(&sid(2)).is_ok(), "a saved result opens through the combined store");
    assert!(both.session_info(&sid(2)).is_ok());
    // A sweep that would remove everything leaves the saved results alone and removes only the recorded one.
    let rep = both
        .retention_sweep_at(
            &policy(Some(1), None),
            hypsicare_core::Timestamp::now().wall_ms + 400 * DAY,
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(rep.removed.len(), 1, "{rep:?}");
    assert_eq!(ids(&saved), vec![2], "saved results are never retention-swept");
    assert_eq!(ids(&both), vec![2]);
}
