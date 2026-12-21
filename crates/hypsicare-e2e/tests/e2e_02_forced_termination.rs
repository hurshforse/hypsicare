//! CRITERION: "Forced termination and interrupted writes never lose checkpointed data and never panic: a
//! recording that is killed (SIGKILL) at any point, with or without a torn or corrupted tail, reopens, is
//! reported honestly (torn bytes, a Gap on reopen) and the session list stays consistent. A full or nearly
//! full disk degrades the recording visibly and recovers."
//!
//! The kill loop runs the real `hypsicared` (25 iterations, seeded), floods it with numbered annotations,
//! kills it with SIGKILL at a seeded random moment (a quarter of the runs outlive a checkpoint period), sometimes
//! damages the newest segment (a cut inside the last frame, a cut anywhere, tail garbage, a flipped byte), then
//! opens the session with the store reader and writer.
//!
//! What "checkpointed data survives" means here, and what it cannot mean: a SIGKILL leaves the page cache
//! intact, so a killed process cannot show whether `fdatasync` ran. The suite therefore checks the contract the
//! checkpoint makes with the reader: (1) a `Checkpoint` record is written on schedule (within one period of the
//! kill), (2) every annotation the daemon acknowledged before that record is readable and precedes it in the
//! stream, and (3) in `a_failed_fdatasync_never_produces_a_checkpoint_record` that a failing `fdatasync` never
//! yields a `Checkpoint` record, i.e. the record is only ever written after a successful sync.
//! Run: `cargo test -p hypsicare-e2e --test e2e_02_forced_termination -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_core::{BootId, EndReason, Record, SessionId};
use hypsicare_store::io::testing::LimitedIo;
use hypsicare_store::{
    KindSet, NewSession, SessionReader, SessionState, SessionWriter, Store, WriterConfig, WriterMode,
};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const ITERATIONS: u64 = 25;
const SEED: u64 = 0xE2E0_0002;
/// `DaemonOpts::default()`: checkpoint every second.
const CHECKPOINT_MS: i64 = 1_000;
/// Scheduling slack on top of the period.
const SLACK_MS: i64 = 500;

fn newest_segment(dir: &Path) -> PathBuf {
    let mut segs: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "hyc"))
        .collect();
    segs.sort();
    segs.pop().expect("a segment")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    None,
    /// A cut of 1..=3 bytes: always inside the last frame, so a torn tail MUST be reported.
    CutInLastFrame(u64),
    /// A cut of up to 400 bytes: may land on a frame boundary, then nothing is torn.
    Truncate(u64),
    Garbage(u64),
    FlipByte,
}

fn damage(path: &Path, how: Damage, rng: &mut Rng) {
    let len = std::fs::metadata(path).unwrap().len();
    match how {
        Damage::None => {}
        Damage::Truncate(n) | Damage::CutInLastFrame(n) => {
            let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            f.set_len(len.saturating_sub(n).max(16)).unwrap();
        }
        Damage::Garbage(n) => {
            let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            f.write_all(&junk).unwrap();
        }
        Damage::FlipByte => {
            // somewhere in the last third of the file (past the segment header)
            let at = (len * 2 / 3).max(32) + rng.range(0, (len / 3).max(1));
            let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
            f.seek(SeekFrom::Start(at.min(len - 1))).unwrap();
            let mut b = [0u8; 1];
            std::io::Read::read_exact(&mut f, &mut b).unwrap();
            f.seek(SeekFrom::Start(at.min(len - 1))).unwrap();
            f.write_all(&[b[0] ^ 0x5A]).unwrap();
        }
    }
}

/// `(annotation numbers found in order, Gap reasons)` of a session.
fn annotation_numbers(r: &SessionReader) -> Vec<u64> {
    let mut v = Vec::new();
    for rec in r.records(None, KindSet::ALL) {
        let Ok(rec) = rec else { continue };
        if let Record::Event(e) = rec.record
            && let Some(n) = e.message.strip_prefix("note-")
            && let Ok(n) = n.parse::<u64>()
        {
            v.push(n);
        }
    }
    v
}

#[test]
fn killing_the_real_daemon_25_times_with_torn_tails_always_recovers() {
    let home = Home::new();
    let store = home.store();
    let sys = SysFixture::new("aaaaaaaabbbbbbbbccccccccdddddddd");
    let mut rng = Rng(SEED);
    let mut sessions: Vec<(SessionId, bool)> = Vec::new(); // (id, closed by us)
    let mut damaged_count = 0;
    let mut torn_reported = 0;
    let mut gaps_seen = 0;
    let mut max_lag_ms = 0i64;
    let mut total_acked = 0u64;
    let mut covered_total = 0u64;
    let mut checkpointed_runs = 0;
    let mut cut_in_frame = 0;

    for i in 0..ITERATIONS {
        let t_iter = std::time::Instant::now();
        let mut d = Daemon::spawn(
            &home,
            &DaemonOpts { sysroot: Some(sys.path()), collectors: "cpu,memory,hwmon", ..DaemonOpts::default() },
        );
        let session = d.status().session.expect("session").id;
        let t_spawn = t_iter.elapsed();
        // flood numbered annotations from a thread until the kill
        let stop = Arc::new(AtomicBool::new(false));
        let acked = Arc::new(AtomicU64::new(0));
        let acked_by_t = Arc::new(parking_lot_free_vec());
        let flooder = {
            let (stop, acked, acked_by_t) = (stop.clone(), acked.clone(), acked_by_t.clone());
            let mut c = d.client();
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    n += 1;
                    if c.annotate(format!("note-{n}")).is_err() {
                        break;
                    }
                    acked.store(n, Ordering::SeqCst);
                    acked_by_t.push(now_ms());
                    std::thread::sleep(Duration::from_millis(3));
                }
            })
        };
        // every fourth run outlives a checkpoint period (1 s) by a margin, so a checkpoint must exist
        let outlives_checkpoint = i % 4 == 3;
        let run_ms = if outlives_checkpoint { rng.range(1700, 2500) } else { rng.range(60, 1400) };
        std::thread::sleep(Duration::from_millis(run_ms));
        let killed_at = d.kill9();
        wait_writer_released(&store, &session);
        stop.store(true, Ordering::SeqCst);
        flooder.join().unwrap();
        let acked_n = acked.load(Ordering::SeqCst);
        total_acked += acked_n;
        let ack_times = acked_by_t.snapshot();

        // optional damage to the newest segment
        let dir = store.session_dir(&session);
        let seg = newest_segment(&dir);
        // what the undamaged recording says about checkpoints (read before any damage is done)
        let (last_ckpt, ckpt_count) = {
            let r = store.open_session(&session).expect("opens");
            let mut last = None;
            let mut n = 0;
            for rec in r.records(None, KindSet::ALL).filter_map(Result::ok) {
                if let Record::Checkpoint { ts, .. } = rec.record {
                    last = Some(ts.wall_ms);
                    n += 1;
                }
            }
            (last, n)
        };
        let how = match rng.range(0, 10) {
            0 => Damage::CutInLastFrame(rng.range(1, 4)),
            1 => Damage::Truncate(rng.range(1, 400)),
            2 | 3 => Damage::Garbage(rng.range(1, 64)),
            4 => Damage::FlipByte,
            5 => Damage::CutInLastFrame(rng.range(1, 4)),
            _ => Damage::None,
        };
        damage(&seg, how, &mut rng);
        if how != Damage::None {
            damaged_count += 1;
        }

        // reader: never panics, reports what it found, hands out a gapless prefix of what was written
        let reader = store.open_session(&session).expect("the damaged session opens");
        let notes = annotation_numbers(&reader);
        // after the read: for data covered by a sidecar index the damage is only noticed by reading it
        let rec = reader.recovery();
        if how == Damage::FlipByte {
            // damage in the middle: frames are skipped, but never duplicated or reordered, and holes are reported
            assert!(notes.windows(2).all(|w| w[0] < w[1]), "iteration {i}: annotations reordered or duplicated");
            let holes = notes.last().is_some_and(|l| *l != notes.len() as u64);
            if holes {
                assert!(
                    rec.corrupt_regions > 0 || rec.skipped_frames > 0 || rec.torn_bytes > 0,
                    "iteration {i}: frames are missing from the middle but nothing is reported: {rec:?}"
                );
            }
        } else {
            assert!(
                notes.iter().enumerate().all(|(k, n)| *n == k as u64 + 1),
                "iteration {i} ({how:?}): the readable annotations are not a gapless prefix: {:?}",
                &notes[..notes.len().min(20)]
            );
        }
        assert!(notes.len() as u64 <= acked_n + 1, "iteration {i}: more annotations readable than were ever sent");
        // the checkpoint contract (only where the damage did not cut into checkpointed data itself)
        if matches!(how, Damage::None | Damage::Garbage(_)) {
            if outlives_checkpoint {
                let c = last_ckpt.unwrap_or_else(|| {
                    panic!("iteration {i}: the daemon ran {run_ms} ms but wrote no Checkpoint record")
                });
                assert!(
                    killed_at - c <= CHECKPOINT_MS + SLACK_MS,
                    "iteration {i}: the newest checkpoint is {} ms older than the kill (period {CHECKPOINT_MS} ms)",
                    killed_at - c
                );
            }
            if let Some(c) = last_ckpt {
                // every annotation acknowledged before the checkpoint record was written is behind it in the
                // stream, so it must be readable
                let covered = ack_times.iter().filter(|t| **t <= c - 200).count() as u64;
                assert!(
                    notes.len() as u64 >= covered,
                    "iteration {i}: {} readable < {covered} acknowledged before the checkpoint at {c} (minus 200 ms for the hand-over from the daemon's queue to its writer; checkpointed data lost)",
                    notes.len()
                );
                covered_total += covered;
            }
        }
        if how == Damage::None && ckpt_count > 0 {
            checkpointed_runs += 1;
        }
        match how {
            Damage::None => {
                assert_eq!(rec.corrupt_regions, 0, "iteration {i}: {rec:?}");
                assert!(rec.torn_bytes < 16 * 1024, "iteration {i}: {rec:?}");
            }
            Damage::CutInLastFrame(n) => {
                // 1..=3 bytes off the end can only cut a frame (each is longer): the torn tail must be reported
                assert!(
                    rec.torn_bytes > 0,
                    "iteration {i}: {n} bytes cut off the last frame, but no torn bytes are reported: {rec:?}"
                );
                torn_reported += 1;
                cut_in_frame += 1;
            }
            Damage::Truncate(_) => {
                // the cut may land on a frame boundary (then nothing is torn)
                if rec.torn_bytes > 0 {
                    torn_reported += 1;
                }
            }
            Damage::Garbage(_) => {
                assert!(
                    rec.torn_bytes > 0 || rec.corrupt_regions > 0,
                    "iteration {i}: garbage tail not reported: {rec:?}"
                );
                torn_reported += 1;
            }
            Damage::FlipByte => {
                // a flipped byte either hit a frame (corrupt region / torn tail reported) or padding
                if rec.torn_bytes > 0 || rec.corrupt_regions > 0 || rec.skipped_frames > 0 {
                    torn_reported += 1;
                }
            }
        }
        if let Some(last) = reader.last_sample_time() {
            let lag = killed_at - last.wall_ms;
            max_lag_ms = max_lag_ms.max(lag);
            if how == Damage::None {
                assert!(lag <= 1_000 + 250 + 750, "iteration {i}: last sample {lag} ms before the kill");
            }
        }
        // the damaged-or-not session is listed as unterminated
        let info = store.session_info(&session).unwrap();
        assert_eq!(info.state(), SessionState::Unterminated, "iteration {i}");
        drop(reader);

        // writer reopen on every other iteration: truncates the torn tail, records a Gap, ends cleanly
        let mut closed = false;
        if i % 2 == 1 {
            let before = store.open_session(&session).unwrap().recovery();
            let boot = BootId("aaaaaaaabbbbbbbbccccccccdddddddd".into());
            let w = SessionWriter::open_append(&store, &session, boot, WriterConfig::default())
                .unwrap_or_else(|e| panic!("iteration {i}: reopening for append failed: {e}"));
            let fin = w.finish(EndReason::CleanStop).expect("finish");
            assert!(fin.session_end_written);
            wait_writer_released(&store, &session);
            let r = store.open_session(&session).unwrap();
            let gaps = r.gaps(None, &hypsicare_core::CancelToken::new()).unwrap();
            assert!(!gaps.is_empty(), "iteration {i}: reopening an unterminated session must record a Gap");
            gaps_seen += gaps.len();
            assert!(
                gaps.iter().any(|g| {
                    let t = g.reason.to_lowercase();
                    t.contains("reopen") || t.contains("unterminated") || t.contains("torn")
                }),
                "iteration {i}: gap reasons do not say why: {:?}",
                gaps.iter().map(|g| &g.reason).collect::<Vec<_>>()
            );
            assert!(r.recovery().torn_bytes == 0, "iteration {i}: the torn tail was not cleaned up ({before:?})");
            assert_eq!(store.session_info(&session).unwrap().state(), SessionState::EndedCleanly(EndReason::CleanStop));
            closed = true;
        }
        sessions.push((session, closed));
        println!("iter {i}: spawn {t_spawn:?} total {:?}", t_iter.elapsed());
    }

    // the session list is consistent with what happened
    let list = store.list_sessions().unwrap();
    assert_eq!(list.len(), ITERATIONS as usize, "one session per daemon start");
    let ids: std::collections::BTreeSet<_> = list.iter().map(|s| s.id.clone()).collect();
    assert_eq!(ids.len(), list.len(), "duplicate sessions in the list");
    for (id, closed) in &sessions {
        let info = list.iter().find(|s| &s.id == id).expect("listed");
        let want = if *closed { SessionState::EndedCleanly(EndReason::CleanStop) } else { SessionState::Unterminated };
        assert_eq!(info.state(), want, "{id}");
        assert!(!info.writer_active, "{id}: no writer is alive");
    }
    assert!(damaged_count >= 5, "the seed must exercise damage ({damaged_count})");
    assert!(cut_in_frame >= 3, "the seed must cut inside frames ({cut_in_frame})");
    assert!(
        covered_total >= 50,
        "the checkpoint assertion must have covered acknowledged annotations ({covered_total})"
    );
    assert!(checkpointed_runs >= 3, "undamaged runs with a checkpoint: {checkpointed_runs}");
    evidence!(
        "forced-termination/kill-loop",
        "{ITERATIONS} SIGKILLs of the real daemon ({total_acked} annotations acked, {covered_total} of them behind a Checkpoint record and read back, {damaged_count} damaged tails of which {cut_in_frame} cut inside the last frame, {torn_reported} reported torn/corrupt, {gaps_seen} gaps on reopen), max last-sample lag {max_lag_ms} ms, session list consistent ({} listed)",
        list.len()
    );
}

/// A tiny lock-protected vector, so the test needs no extra dependency.
struct SharedVec(std::sync::Mutex<Vec<i64>>);
impl SharedVec {
    fn push(&self, v: i64) {
        self.0.lock().unwrap().push(v);
    }
    fn snapshot(&self) -> Vec<i64> {
        self.0.lock().unwrap().clone()
    }
}
fn parking_lot_free_vec() -> SharedVec {
    SharedVec(std::sync::Mutex::new(Vec::new()))
}

/// Restart recovery with a (simulated) full and nearly full disk, through the store's public injection hook.
#[test]
fn restart_recovery_with_low_disk_degrades_visibly_and_recovers() {
    let home = Home::new();
    let (io, limits) = LimitedIo::new();
    let store = Store::new(&home.paths).with_io(io);
    let cfg = WriterConfig {
        checkpoint_interval: Duration::from_millis(50),
        limits_check_interval: Duration::from_millis(1),
        min_free_bytes: 10 * 1024 * 1024,
        ..WriterConfig::default()
    };
    let sid_ = SessionId::new(T0, 7);
    let mut w = SessionWriter::create(
        &store,
        NewSession {
            session: Some(sid_.clone()),
            boot_id: boot('a'),
            ts: ts(T0),
            app_version: "e2e".into(),
            host: host_named("lowdisk"),
            recorder_config: hypsicare_core::RecorderConfig::default(),
        },
        cfg.clone(),
    )
    .unwrap();
    let metric =
        |n: i64| Record::Metrics { ts: ts(T0 + n), values: vec![(0, hypsicare_core::Reading::Value(n as f64))] };
    w.append(&Record::MetricTable {
        index: 0,
        desc: hypsicare_core::MetricDesc {
            id: "cpu.total.util".into(),
            unit: hypsicare_core::Unit::Percent,
            label: "cpu".into(),
            source: "fixture".into(),
            mapping_confidence: hypsicare_core::Confidence::Verified,
        },
    })
    .unwrap();
    for n in 0..20 {
        w.append(&metric(n)).unwrap();
    }
    assert_eq!(w.mode(), WriterMode::Normal);
    // the disk fills up below the reserve: metrics stop, events continue, and it says so
    limits.set_free(6 * 1024 * 1024); // reserve is 10 MiB: events-only between reserve/4 and reserve
    std::thread::sleep(Duration::from_millis(10));
    let mut mode_seen = w.mode();
    for n in 20..60 {
        let _ = w.append(&metric(n));
        mode_seen = w.mode();
    }
    assert!(
        matches!(mode_seen, WriterMode::EventsOnly(hypsicare_store::DegradeReason::LowDisk)),
        "low free space must degrade to events-only visibly: {mode_seen:?}"
    );
    let ev = Record::Event(hypsicare_core::Event::new(
        ts(T0 + 100),
        hypsicare_core::Severity::Warning,
        hypsicare_core::EventSource::Journal,
        "kept while degraded",
        hypsicare_core::EventOrigin::new("journal", "e2e-1"),
    ));
    assert!(matches!(
        w.append(&ev).unwrap(),
        hypsicare_store::AppendOutcome::Written | hypsicare_store::AppendOutcome::Buffered(_)
    ));
    // below a quarter of the reserve the writer stops recording anything but gaps and the end marker
    limits.set_free(1024 * 1024);
    std::thread::sleep(Duration::from_millis(10));
    let _ = w.append(&metric(70));
    assert_eq!(
        w.mode(),
        WriterMode::Stopped(hypsicare_store::DegradeReason::LowDisk),
        "critically low disk must stop recording"
    );
    // then writes would fail outright; the writer is already stopped, so nothing is cut (ENOSPC while the writer
    // is still active is the next test) and the process dies
    limits.set_budget(40);
    for n in 60..80 {
        let _ = w.append(&metric(n));
    }
    drop(w); // no SessionEnd: the "process" is gone
    wait_writer_released(&store, &sid_);

    // the next start (the disk is still nearly full): the session reopens, the torn tail is reported
    let r = store.open_session(&sid_).expect("opens after ENOSPC");
    let first = r.recovery();
    assert_eq!(store.session_info(&sid_).unwrap().state(), SessionState::Unterminated);
    let readable_before: usize = r.records(None, KindSet::ALL).filter(Result::is_ok).count();
    assert!(readable_before >= 20, "the data written before the disk filled up is readable ({readable_before})");
    drop(r);
    limits.set_budget(u64::MAX);
    limits.set_free(1024 * 1024); // still below the reserve
    let mut w = SessionWriter::open_append(&store, &sid_, boot('a'), cfg.clone()).expect("reopen with low disk");
    std::thread::sleep(Duration::from_millis(10));
    let _ = w.append(&metric(100));
    assert!(matches!(w.mode(), WriterMode::EventsOnly(_) | WriterMode::Stopped(_)), "still degraded: {:?}", w.mode());
    // the disk recovers: the writer returns to normal (with hysteresis) and says what was lost
    limits.set_free(u64::MAX);
    let mut recovered = false;
    for n in 101..400 {
        std::thread::sleep(Duration::from_millis(5));
        let _ = w.append(&metric(n));
        if w.mode() == WriterMode::Normal {
            recovered = true;
            break;
        }
    }
    assert!(recovered, "the writer never returned to normal after the disk recovered: {:?}", w.mode());
    w.finish(EndReason::CleanStop).unwrap();
    wait_writer_released(&store, &sid_);
    let r = store.open_session(&sid_).unwrap();
    let gaps = r.gaps(None, &hypsicare_core::CancelToken::new()).unwrap();
    assert!(
        gaps.iter().any(|g| g.reason.to_lowercase().contains("disk") || g.reason.to_lowercase().contains("space")),
        "a Gap must say that records were dropped for lack of disk space: {:?}",
        gaps.iter().map(|g| &g.reason).collect::<Vec<_>>()
    );
    assert_eq!(store.session_info(&sid_).unwrap().state(), SessionState::EndedCleanly(EndReason::CleanStop));
    evidence!(
        "forced-termination/low-disk",
        "free space below reserve -> {mode_seen:?}, below a quarter of it -> Stopped; the stopped session reopens ({} torn bytes: nothing was cut, the writer had already stopped), {} gaps recorded, writer back to Normal after recovery; ENOSPC itself is exercised in enospc_in_the_middle_of_a_frame_...",
        first.torn_bytes,
        gaps.len()
    );
}

fn checkpoint_count(store: &Store, id: &SessionId) -> usize {
    let r = store.open_session(id).expect("opens");
    r.records(None, KindSet::ALL)
        .filter_map(Result::ok)
        .filter(|rec| matches!(rec.record, Record::Checkpoint { .. }))
        .count()
}

fn metric_table() -> Record {
    Record::MetricTable {
        index: 0,
        desc: hypsicare_core::MetricDesc {
            id: "cpu.total.util".into(),
            unit: hypsicare_core::Unit::Percent,
            label: "cpu".into(),
            source: "fixture".into(),
            mapping_confidence: hypsicare_core::Confidence::Verified,
        },
    }
}

fn metric_at(n: i64) -> Record {
    Record::Metrics { ts: ts(T0 + n), values: vec![(0, hypsicare_core::Reading::Value(n as f64))] }
}

fn new_writer(store: &Store, n: u32, cfg: WriterConfig) -> (SessionWriter, SessionId) {
    let id = SessionId::new(T0, n);
    let w = SessionWriter::create(
        store,
        NewSession {
            session: Some(id.clone()),
            boot_id: boot('a'),
            ts: ts(T0),
            app_version: "e2e".into(),
            host: host_named("e2e-host"),
            recorder_config: hypsicare_core::RecorderConfig::default(),
        },
        cfg,
    )
    .unwrap();
    (w, id)
}

/// A Checkpoint record is the store's promise that everything before it was `fdatasync`ed. Killing a process
/// cannot test that promise (the page cache survives), so the failing `fdatasync` is injected: no Checkpoint
/// record may appear while the sync fails, and the data written meanwhile must still be there afterwards.
#[test]
fn a_failed_fdatasync_never_produces_a_checkpoint_record() {
    let home = Home::new();
    let (io, limits) = LimitedIo::new();
    let store = Store::new(&home.paths).with_io(io);
    let cfg = WriterConfig {
        checkpoint_interval: Duration::from_secs(3600),
        limits_check_interval: Duration::from_millis(1),
        ..WriterConfig::default()
    };
    let (mut w, id) = new_writer(&store, 11, cfg);
    w.append(&metric_table()).unwrap();
    for n in 0..10 {
        w.append(&metric_at(n)).unwrap();
    }
    w.checkpoint().unwrap();
    let c1 = checkpoint_count(&store, &id);
    assert!(c1 >= 1, "a healthy checkpoint writes a Checkpoint record");
    limits.set_fail_sync(true);
    for n in 10..20 {
        w.append(&metric_at(n)).unwrap();
    }
    for _ in 0..3 {
        w.checkpoint().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(checkpoint_count(&store, &id), c1, "a Checkpoint record was written although fdatasync failed");
    // the sync works again: checkpoints resume (the writer may back off for a moment first)
    limits.set_fail_sync(false);
    let mut resumed = false;
    for _ in 0..60 {
        w.checkpoint().unwrap();
        if checkpoint_count(&store, &id) > c1 {
            resumed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(resumed, "checkpoints never resumed after fdatasync recovered");
    w.finish(EndReason::CleanStop).unwrap();
    wait_writer_released(&store, &id);
    let r = store.open_session(&id).unwrap();
    let metrics = r
        .records(None, KindSet::ALL)
        .filter_map(Result::ok)
        .filter(|x| matches!(x.record, Record::Metrics { .. }))
        .count();
    assert_eq!(metrics, 20, "data written while the sync failed must still be readable");
    evidence!(
        "forced-termination/fsync-failure",
        "with fdatasync failing, 3 checkpoint attempts wrote no Checkpoint record (count stayed {c1}); after recovery checkpoints resumed; all 20 metric records readable"
    );
}

/// ENOSPC in the middle of a frame while the writer is still in normal mode: the write is refused visibly
/// (never reported as stored), no half frame is left behind for the reader, everything before it stays
/// readable, and the writer that reopens the session records a Gap. (A torn tail after a crash is covered by
/// the kill loop's `CutInLastFrame` damage; this test shows that a live writer does not create one itself.)
#[test]
fn enospc_in_the_middle_of_a_frame_is_refused_visibly_and_leaves_no_half_frame() {
    let home = Home::new();
    let (io, limits) = LimitedIo::new();
    let store = Store::new(&home.paths).with_io(io);
    let cfg = WriterConfig {
        checkpoint_interval: Duration::from_secs(3600),
        limits_check_interval: Duration::from_millis(1),
        ..WriterConfig::default()
    };
    let (mut w, id) = new_writer(&store, 12, cfg.clone());
    w.append(&metric_table()).unwrap();
    for n in 0..20 {
        w.append(&metric_at(n)).unwrap();
    }
    w.checkpoint().unwrap();
    assert_eq!(w.mode(), WriterMode::Normal);
    // the disk accepts five more bytes and then fails: the next frame would be cut inside its header
    limits.set_budget(5);
    let outcome = w.append(&metric_at(20)).unwrap();
    assert!(
        matches!(outcome, hypsicare_store::AppendOutcome::Buffered(_) | hypsicare_store::AppendOutcome::Dropped(_)),
        "an append that hits ENOSPC must say it did not reach the disk: {outcome:?}"
    );
    let mode = w.mode();
    drop(w); // the process dies here, with no SessionEnd
    wait_writer_released(&store, &id);
    let r = store.open_session(&id).expect("opens after ENOSPC");
    let rec = r.recovery();
    assert_eq!((rec.corrupt_regions, rec.skipped_frames), (0, 0), "{rec:?}");
    let readable = r.records(None, KindSet::ALL).filter(Result::is_ok).count();
    assert!(readable >= 22, "everything written before the disk filled up is readable ({readable})");
    assert_eq!(store.session_info(&id).unwrap().state(), SessionState::Unterminated);
    drop(r);
    // space is back: the next writer says that something was lost
    limits.set_budget(u64::MAX);
    let w = SessionWriter::open_append(&store, &id, boot('a'), cfg).expect("reopen");
    w.finish(EndReason::CleanStop).unwrap();
    wait_writer_released(&store, &id);
    let r = store.open_session(&id).unwrap();
    assert_eq!(r.recovery().torn_bytes, 0, "{:?}", r.recovery());
    let gaps = r.gaps(None, &hypsicare_core::CancelToken::new()).unwrap();
    assert!(!gaps.is_empty(), "reopening an unterminated session records a Gap");
    evidence!(
        "forced-termination/enospc-mid-frame",
        "ENOSPC inside a frame: the append was reported as {outcome:?} and the writer as {mode:?}; {} torn bytes left for the reader, {readable} records readable; reopen recorded {} gap(s): {:?}",
        rec.torn_bytes,
        gaps.len(),
        gaps.iter().map(|g| g.reason.chars().take(50).collect::<String>()).collect::<Vec<_>>()
    );
}
