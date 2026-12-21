//! A reader working while the writer appends, rotates and checkpoints.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason};
use hypsicare_store::{EventQuery, SessionWriter, WriterConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const N: i64 = 3000;

#[test]
fn readers_see_a_consistent_growing_prefix_while_the_writer_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let c = WriterConfig {
        segment_bytes: 16 * 1024,
        index_block_bytes: 2048,
        checkpoint_interval: Duration::from_millis(20),
        ..WriterConfig::default()
    };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    let done = AtomicBool::new(false);

    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 0..N {
                w.append(&event(T0 + i, &format!("{i}"))).unwrap();
                w.append(&metrics(T0 + i, &[(0, i as f64)])).unwrap();
                if i % 100 == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            w.finish(EndReason::CleanStop).unwrap();
            done.store(true, Ordering::SeqCst);
        });
        let mut last = 0;
        let mut live = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "reader starved");
            let finished = done.load(Ordering::SeqCst);
            // Both a fresh reader and a long-lived, refreshed one.
            let fresh = store.open_session(&sid(1)).unwrap();
            let r = live.get_or_insert_with(|| store.open_session(&sid(1)).unwrap());
            r.refresh().unwrap();
            for reader in [&fresh, &*r] {
                let page =
                    reader.events(&EventQuery { limit: 10_000, ..EventQuery::default() }, &CancelToken::new()).unwrap();
                let seqs: Vec<i64> = page.events.iter().map(|e| e.event.message.parse().unwrap()).collect();
                assert!(seqs.iter().enumerate().all(|(i, s)| *s == i as i64), "gapless prefix");
                assert_eq!(page.skipped_frames, 0);
                assert_eq!(reader.recovery().corrupt_regions, 0);
                if std::ptr::eq(reader, &fresh) {
                    assert!(seqs.len() >= last, "a later snapshot never shows less");
                    last = seqs.len();
                }
                let info = reader.info();
                if let Some(t) = info.last_sample {
                    assert!(t.wall_ms >= T0);
                }
            }
            if finished {
                assert_eq!(last as i64, N);
                break;
            }
        }
    });
    let r = store.open_session(&sid(1)).unwrap();
    assert!(r.recovery().is_clean());
    assert!(r.info().segments >= 3);
}
