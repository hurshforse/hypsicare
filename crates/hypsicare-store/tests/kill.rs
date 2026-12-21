//! A real kill test: a child process appends continuously, the parent SIGKILLs it, then reads the
//! session, reopens it for append and checks that nothing was lost or invented.
//!
//! The child is this very test binary re-executed with `--exact kill_child_entry`.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, Record};
use hypsicare_store::{EventQuery, SessionState, SessionWriter, WriterConfig};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DIR_ENV: &str = "HYPSICARE_STORE_KILL_DIR";

/// Child side. Without the environment variable (a normal test run) this is a no-op.
#[test]
fn kill_child_entry() {
    let Ok(root) = std::env::var(DIR_ENV) else { return };
    let store = store_in(std::path::Path::new(&root));
    let cfg = WriterConfig {
        segment_bytes: 48 * 1024,
        checkpoint_interval: Duration::from_millis(40),
        index_block_bytes: 4096,
        ..WriterConfig::default()
    };
    let mut w = SessionWriter::create(&store, new_session(7), cfg).unwrap();
    w.append(&table(0, "cpu.total.util")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut i: i64 = 0;
    // Hard limits so an orphaned child can never run away: time and bytes (< 6 MiB).
    while Instant::now() < deadline && w.stats().bytes_written < 6 * 1024 * 1024 {
        w.append(&event(T0 + i, &format!("seq {i}"))).unwrap();
        w.append(&metrics(T0 + i, &[(0, i as f64)])).unwrap();
        i += 1;
        if i % 64 == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    std::process::exit(0);
}

fn event_seqs(r: &hypsicare_store::SessionReader) -> Vec<i64> {
    let q = EventQuery { limit: 10_000, ..EventQuery::default() };
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = r.events(&EventQuery { cursor, ..q.clone() }, &CancelToken::new()).unwrap();
        for e in &page.events {
            if let Some(n) = e.event.message.strip_prefix("seq ") {
                out.push(n.parse().unwrap());
            }
        }
        match page.next {
            Some(c) => cursor = Some(c),
            None => return out,
        }
    }
}

#[test]
fn sigkilled_writer_leaves_a_readable_session_that_can_be_continued() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "kill_child_entry", "--nocapture", "--test-threads=1"])
        .env(DIR_ENV, tmp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // Wait until the child has rotated at least once and written plenty, while reading concurrently.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut seen_active = false;
    loop {
        assert!(Instant::now() < deadline, "child never produced enough data");
        if let Ok(mut r) = store.open_session(&sid(7)) {
            r.refresh().unwrap();
            let info = r.info();
            seen_active |= info.writer_active;
            if info.segments >= 3 && info.count(hypsicare_store::RecordKind::Event) > 400 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    child.kill().unwrap(); // SIGKILL on Unix
    let status = child.wait().unwrap();
    assert!(!status.success(), "child must have been killed, not exited");
    assert!(seen_active, "a live writer must be reported as active");

    let r = store.open_session(&sid(7)).unwrap();
    let info = r.info();
    assert_eq!(info.state(), SessionState::Unterminated, "killed writer: no SessionEnd, lock released");
    assert!(!info.writer_active);
    assert_eq!(r.recovery().corrupt_regions, 0, "a killed process only ever tears the tail");
    let seqs = event_seqs(&r);
    assert!(seqs.len() > 400);
    assert!(
        seqs.iter().enumerate().all(|(i, s)| *s == i as i64),
        "events must be a gapless prefix of what was written"
    );
    let last_seq = *seqs.last().unwrap();
    let before = r.records(None, hypsicare_store::KindSet::ALL).filter_map(Result::ok).count();
    drop(r);

    // Continue the session.
    let mut w = SessionWriter::open_append(&store, &sid(7), boot('a'), cfg()).unwrap();
    w.append(&event(T0 + last_seq + 1, &format!("seq {}", last_seq + 1))).unwrap();
    let report = w.finish(EndReason::CleanStop).unwrap();
    assert!(report.session_end_written);

    let r = store.open_session(&sid(7)).unwrap();
    assert_eq!(r.info().state(), SessionState::EndedCleanly(EndReason::CleanStop));
    let rep = r.verify_full(&CancelToken::new()).unwrap();
    assert!(rep.is_clean(), "{rep:?}");
    let seqs = event_seqs(&r);
    assert_eq!(seqs.len() as i64, last_seq + 2);
    assert!(seqs.iter().enumerate().all(|(i, s)| *s == i as i64));
    let gaps = r.gaps(None, &CancelToken::new()).unwrap();
    assert_eq!(gaps.len(), 1, "exactly one gap marks the unterminated stop");
    assert!(gaps[0].reason.contains("unterminated"));
    let after = r.records(None, hypsicare_store::KindSet::ALL).filter_map(Result::ok).count();
    assert!(after > before);
    assert!(matches!(
        r.records(None, hypsicare_store::KindSet::ALL).filter_map(Result::ok).last().map(|x| x.record),
        Some(Record::Checkpoint { .. })
    ));
}
