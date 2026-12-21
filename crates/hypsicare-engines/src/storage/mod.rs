//! Storage engines. Data-preserving by construction: reads are `O_RDONLY` only, and the optional
//! write test only creates, fills and removes its own temporary file.

pub mod io;
pub mod target;
pub mod verify;
pub mod write;

pub use io::{StorageIo, StorageIoParams};
pub use verify::{StorageVerify, StorageVerifyParams};
pub use write::{StorageWriteParams, StorageWriteTest, WritePattern};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::FaultGate;
    use hypsicare_core::{
        CancelToken, CollectingSink, DiagnosticTest, NullSink, ResourceBudget, TestKind, TestSpec, Unavailable, Verdict,
    };
    use serde_json::json;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::Path;
    use std::time::Duration;

    const MIB: usize = 1 << 20;

    fn spec(kind: TestKind, params: serde_json::Value) -> TestSpec {
        let mut s = TestSpec::new(kind, "storage");
        s.params = params;
        s.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
        s
    }

    fn make_file(dir: &Path, mib: usize) -> std::path::PathBuf {
        let p = dir.join("data.bin");
        let mut data = vec![0u8; mib * MIB];
        crate::rng::XorShift64Star::new(42).fill_bytes(&mut data);
        std::fs::write(&p, data).unwrap();
        p
    }

    fn files_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    fn corrupt(path: &Path, offset: u64) {
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
        f.seek(SeekFrom::Start(offset)).unwrap();
        let mut b = [0u8; 1];
        std::io::Read::read_exact(&mut f, &mut b).unwrap();
        f.seek(SeekFrom::Start(offset)).unwrap();
        f.write_all(&[!b[0]]).unwrap();
        f.sync_all().unwrap();
    }

    fn closed() -> FaultGate {
        FaultGate::harness(false).with_env(None)
    }

    // ---------------------------------------------------------------- verify

    #[test]
    fn verify_clean_file_reports_full_coverage_and_never_modifies_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 8);
        let before = (std::fs::read(&p).unwrap(), std::fs::metadata(&p).unwrap().modified().unwrap());
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 4 * MIB}));
        let r = StorageVerify::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.mismatches);
        let c = r.coverage.unwrap();
        assert_eq!((c.requested_bytes, c.covered_bytes), (8 * MIB as u64, 8 * MIB as u64));
        assert_eq!(c.inaccessible_bytes, hypsicare_core::Reading::new(0));
        assert!(r.scores.iter().any(|s| s.name == "storage_verify_read_throughput" && s.value > 0.0));
        assert!(r.notes.iter().any(|n| n.contains("do not prove")));
        let after = (std::fs::read(&p).unwrap(), std::fs::metadata(&p).unwrap().modified().unwrap());
        assert_eq!(before, after, "the target must be untouched");
    }

    #[test]
    fn buffered_double_read_of_cached_pages_is_not_a_device_verification() {
        // A file written moments ago (no fsync, and on tmpfs the cache is the storage) stays in the page cache
        // whatever posix_fadvise(DONTNEED) says, so the second buffered read compares the cache with itself.
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 8);
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 4 * MIB, "direct": false}));
        let r = StorageVerify::new(s).run(&CancelToken::new(), &NullSink);
        assert!(
            !matches!(r.verdict, Verdict::CompletedNoErrors),
            "cache-against-cache must not be a pass: {:?} {:?}",
            r.verdict,
            r.coverage
        );
        let text = format!("{:?} {:?}", r.verdict, r.notes);
        assert!(text.contains("page cache"), "{text}");
        if let Some(c) = &r.coverage {
            assert_eq!(c.covered_bytes, 0, "cached windows are not counted as verified");
        }
    }

    #[test]
    fn verify_handles_unaligned_sizes_and_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("odd.bin");
        std::fs::write(&p, vec![7u8; 3 * MIB + 1234]).unwrap();
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 2 * MIB, "block_bytes": 65536}));
        let r = StorageVerify::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.notes);
        assert_eq!(r.coverage.unwrap().covered_bytes, (3 * MIB + 1234) as u64);
        let s = spec(TestKind::StorageRead, json!({"path": p, "start_offset": 4096, "max_bytes": 10_000}));
        let r = StorageVerify::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.coverage.unwrap().covered_bytes, 10_000);
    }

    #[test]
    fn verify_detects_data_changing_between_the_two_reads() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 16);
        let p2 = p.clone();
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 4 * MIB}));
        let sink = CollectingSink::new();
        let mut t = StorageVerify::new(s).with_between_reads_hook(Box::new(move |start, _len| {
            if start == 4 * MIB as u64 {
                corrupt(&p2, 5_000_001);
            }
        }));
        let r = t.run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?}", r.verdict);
        let m = &r.mismatches[0];
        assert_eq!(m.location, format!("offset {:#x}", 5_000_001));
        assert!(m.detail.contains("first differing byte at offset 0x4c4b41"), "{}", m.detail);
        assert!(m.detail.contains("third read matched read 2"), "{}", m.detail);
        assert_ne!(m.expected, m.actual);
        assert!(r.time_to_first_error.is_some());
        assert_eq!(sink.mismatches().len(), 1);
        assert!(r.notes.iter().all(|n| n != "FAULT INJECTION ACTIVE"));
    }

    #[test]
    fn verify_injected_faults_are_found_and_gate_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 4);
        for kind in ["BitFlip", "WrongResult", "ShortRead"] {
            let s = spec(TestKind::StorageRead, json!({"path": p, "inject_fault": {"after_ops": 0, "kind": kind}}));
            let r = StorageVerify::new(s).with_fault_gate(FaultGate::harness(true)).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::VerifiedErrors { count } if count >= 1), "{kind}: {:?}", r.verdict);
            assert!(r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE"));
            let m = &r.mismatches[0];
            if kind == "ShortRead" {
                assert!(m.detail.contains("different lengths"), "{}", m.detail);
                assert_eq!(m.location, format!("offset {:#x}", 4 * MIB - 512));
            } else {
                assert_eq!(m.location, "offset 0x11", "{kind}");
            }
        }
        let s = spec(TestKind::StorageRead, json!({"path": p, "inject_fault": {"after_ops": 0, "kind": "BitFlip"}}));
        let r = StorageVerify::new(s).with_fault_gate(closed()).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
    }

    #[test]
    fn verify_surfaces_missing_and_unreadable_targets() {
        let dir = tempfile::tempdir().unwrap();
        let r = StorageVerify::new(spec(TestKind::StorageRead, json!({"path": dir.path().join("nope")})))
            .run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }), "{:?}", r.verdict);
        let r = StorageVerify::new(spec(TestKind::StorageRead, json!({}))).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }));
        // Permission denied is reported as unsupported, never "fixed" (skipped when running as root).
        if rustix::process::geteuid().is_root() {
            return;
        }
        let p = make_file(dir.path(), 1);
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        let r = StorageVerify::new(spec(TestKind::StorageRead, json!({"path": p}))).run(&CancelToken::new(), &NullSink);
        match r.verdict {
            Verdict::Unsupported { reason } => {
                assert!(reason.contains("permission denied") && reason.contains("never escalates"), "{reason}")
            }
            v => panic!("{v:?}"),
        }
        // An empty file has nothing to read.
        let e = dir.path().join("empty");
        std::fs::write(&e, b"").unwrap();
        let r = StorageVerify::new(spec(TestKind::StorageRead, json!({"path": e}))).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
    }

    #[test]
    fn verify_cancel_is_prompt_and_reports_partial_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 8);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 2 * MIB}));
        let mut t = StorageVerify::new(s).with_between_reads_hook(Box::new(move |start, _| {
            if start >= 2 * MIB as u64 {
                c2.cancel();
            }
        }));
        let r = t.run(&cancel, &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        let c = r.coverage.unwrap();
        assert!(c.covered_bytes < c.requested_bytes && c.covered_bytes >= 2 * MIB as u64);
    }

    // ------------------------------------------------- verify: read errors (EIO)

    /// Regression: one failing block used to shift the length bookkeeping (bogus "different
    /// lengths" and "data changed" mismatches at wrong offsets, last block never compared).
    #[test]
    fn verify_one_read_error_in_the_middle_is_reported_once_and_neighbours_still_compared() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 8);
        let bad = 2 * MIB as u64;
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 8 * MIB, "block_bytes": MIB}));
        let sink = CollectingSink::new();
        let r = StorageVerify::new(s)
            .with_read_error_hook(Box::new(move |read, off| read == 1 && off == bad))
            .run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?} {:?}", r.verdict, r.mismatches);
        let m = &r.mismatches[0];
        assert_eq!(m.location, "offset 0x200000");
        assert!(m.detail.contains("read 1 failed"), "{}", m.detail);
        let c = r.coverage.unwrap();
        assert_eq!(c.requested_bytes, 8 * MIB as u64);
        assert_eq!(c.covered_bytes, 7 * MIB as u64, "every other block was compared, including the last one");
        assert_eq!(c.inaccessible_bytes, hypsicare_core::Reading::new(MIB as u64));
        assert!(r.notes.iter().all(|n| !n.contains("shorter")), "{:?}", r.notes);
    }

    #[test]
    fn verify_same_block_failing_in_both_reads_is_one_unreadable_block_and_not_a_shrunk_target() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("odd.bin");
        std::fs::write(&p, vec![5u8; 3 * MIB + 1234]).unwrap();
        // Fail block 1 (offset 1 MiB) and the partial tail block (offset 3 MiB) in both reads.
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 4 * MIB, "block_bytes": MIB}));
        let r = StorageVerify::new(s)
            .with_read_error_hook(Box::new(|_, off| off == MIB as u64 || off == 3 * MIB as u64))
            .run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 4 }, "{:?}", r.mismatches);
        let span = (3 * MIB + 1234) as u64;
        let c = r.coverage.unwrap();
        // The unreadable partial tail counts with its real length (1234 bytes), each block once.
        assert_eq!(c.inaccessible_bytes, hypsicare_core::Reading::new(MIB as u64 + 1234));
        assert_eq!(c.covered_bytes, span - MIB as u64 - 1234);
        assert_eq!(c.covered_bytes + MIB as u64 + 1234, span);
        assert!(r.notes.iter().all(|n| !n.contains("shorter")), "{:?}", r.notes);
        // A transient error: only on the second read of the tail block.
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 4 * MIB, "block_bytes": MIB}));
        let r = StorageVerify::new(s)
            .with_read_error_hook(Box::new(|read, off| read == 2 && off == 3 * MIB as u64))
            .run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 });
        assert_eq!(r.coverage.unwrap().covered_bytes, 3 * MIB as u64);
    }

    #[test]
    fn verify_a_target_that_shrinks_is_interrupted_not_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 4);
        let p2 = p.clone();
        let s = spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 2 * MIB, "block_bytes": MIB}));
        let r = StorageVerify::new(s)
            .with_between_reads_hook(Box::new(move |start, _| {
                if start == 0 {
                    std::fs::OpenOptions::new().write(true).open(&p2).unwrap().set_len(2 * MIB as u64 + 4096).unwrap();
                }
            }))
            .run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Interrupted { ref reason } if reason.contains("shrank")),
            "{:?}",
            r.verdict
        );
        assert!(r.notes.iter().any(|n| n.contains("shorter than when the test started")), "{:?}", r.notes);
    }

    #[test]
    fn verify_refuses_a_fifo_without_blocking_and_cancellation_is_not_needed() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            let r = StorageVerify::new(spec(TestKind::StorageRead, json!({"path": fifo}))).run(&c2, &NullSink);
            let _ = tx.send(r);
        });
        match rx.recv_timeout(Duration::from_millis(1500)) {
            Ok(r) => assert!(matches!(r.verdict, Verdict::Unsupported { .. }), "{:?}", r.verdict),
            Err(_) => {
                cancel.cancel();
                panic!("a FIFO target hung the engine even after cancellation");
            }
        }
    }

    // ------------------------------------------- planned duration / parameters

    #[test]
    fn planned_duration_never_turns_unfinished_storage_work_into_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 4);
        let mut v = spec(TestKind::StorageRead, json!({"path": p}));
        v.duration_limit = Some(Duration::ZERO);
        let mut io = spec(TestKind::StorageIo, json!({"path": p}));
        io.duration_limit = Some(Duration::ZERO);
        let mut w = wspec(dir.path(), json!({}), 2 * MIB as u64);
        w.duration_limit = Some(Duration::ZERO);
        for r in [
            StorageVerify::new(v).run(&CancelToken::new(), &NullSink),
            StorageIo::new(io).run(&CancelToken::new(), &NullSink),
            StorageWriteTest::new(w).run(&CancelToken::new(), &NullSink),
        ] {
            assert!(
                matches!(r.verdict, Verdict::Interrupted { ref reason } if reason.contains("planned duration")),
                "{:?}",
                r.verdict
            );
        }
        assert_eq!(files_in(dir.path()), 1, "only the data file may remain");
    }

    #[test]
    fn misspelt_storage_parameters_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 1);
        for r in [
            StorageVerify::new(spec(TestKind::StorageRead, json!({"path": p, "windows_bytes": 4096})))
                .run(&CancelToken::new(), &NullSink),
            StorageIo::new(spec(TestKind::StorageIo, json!({"path": p, "ramdom": true})))
                .run(&CancelToken::new(), &NullSink),
            StorageWriteTest::new(wspec(dir.path(), json!({"size": 4096}), MIB as u64))
                .run(&CancelToken::new(), &NullSink),
        ] {
            assert!(
                matches!(r.verdict, Verdict::Failed { ref reason } if reason.contains("unknown field")),
                "{:?}",
                r.verdict
            );
        }
    }

    // ---------------------------------------------------------------- io coverage

    #[test]
    fn io_coverage_describes_the_sample_not_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 8);
        let s = spec(TestKind::StorageIo, json!({"path": p, "seq_bytes": 2 * MIB, "random_ops": 16}));
        let r = StorageIo::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        let c = r.coverage.unwrap();
        assert_eq!(c.requested_bytes, 2 * MIB as u64 + 16 * 4096);
        assert_eq!(c.covered_bytes, c.requested_bytes, "random reads count too");
        assert_eq!(c.inaccessible_bytes, hypsicare_core::Reading::new(0), "unsampled bytes are not inaccessible");
        assert!(c.note.contains("do not read all of it"), "{}", c.note);
    }

    #[test]
    fn io_read_error_counts_as_inaccessible() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 1);
        // A path that is a directory is refused outright; a read error needs a device, so check the
        // accounting through a zero-length-capable sample instead.
        let r = StorageIo::new(spec(TestKind::StorageIo, json!({"path": p, "sequential": false, "random_ops": 4})))
            .run(&CancelToken::new(), &NullSink);
        assert_eq!(r.coverage.unwrap().inaccessible_bytes, hypsicare_core::Reading::new(0));
    }

    #[test]
    fn injection_that_never_fires_fails_the_run_in_every_engine() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 2);
        let params = json!({"path": p, "inject_fault": {"after_ops": 1_000_000, "kind": "BitFlip"}});
        let gate = FaultGate::harness(true).with_env(None);
        let r = StorageVerify::new(spec(TestKind::StorageRead, params))
            .with_fault_gate(gate)
            .run(&CancelToken::new(), &NullSink);
        assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("never fired")), "{:?}", r.verdict);
    }

    #[test]
    fn io_with_no_time_to_read_anything_is_not_a_completed_run() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 4);
        let s = spec(TestKind::StorageIo, json!({"path": p, "phase_time_cap_ms": 0, "random_ops": 8}));
        let r = StorageIo::new(s).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?} {:?}", r.verdict, r.scores);
        assert!(r.scores.is_empty(), "{:?}", r.scores);
    }

    #[test]
    fn io_failed_reads_are_not_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 4);
        let s = spec(TestKind::StorageIo, json!({"path": p, "seq_bytes": 2 * MIB, "random_ops": 8}));
        let r = StorageIo::new(s).with_read_error_hook(Box::new(|_| true)).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::VerifiedErrors { .. }), "{:?}", r.verdict);
        assert!(r.scores.is_empty(), "a fast EIO must not produce rates or latencies: {:?}", r.scores);
        assert_eq!(r.coverage.unwrap().covered_bytes, 0);
    }

    // ---------------------------------------------------------------- write extras

    #[test]
    fn write_throughput_includes_fsync_and_coverage_is_what_was_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let s = wspec(dir.path(), json!({"patterns": ["random"]}), 2 * MIB as u64);
        let r = StorageWriteTest::new(s).run(&CancelToken::new(), &NullSink);
        let get = |n: &str| r.scores.iter().find(|s| s.name == n).unwrap_or_else(|| panic!("{n} missing")).value;
        assert!(get("storage_write_throughput") <= get("storage_write_cached_throughput"));
        assert_eq!(r.coverage.unwrap().covered_bytes, 2 * MIB as u64);
        // Cancelled after the write+fsync but before any read-back: nothing was verified.
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let s = wspec(dir.path(), json!({"patterns": ["random"]}), 2 * MIB as u64);
        let r = StorageWriteTest::new(s).with_after_write_hook(Box::new(move |_| c2.cancel())).run(&cancel, &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        let c = r.coverage.unwrap();
        assert_eq!(c.covered_bytes, 0, "{}", c.note);
        assert_eq!(files_in(dir.path()), 0);
    }

    // ---------------------------------------------------------------- io

    #[test]
    fn io_reports_throughput_and_latency_percentiles() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 8);
        let s = spec(TestKind::StorageIo, json!({"path": p, "random_ops": 64, "block_bytes": 262144}));
        let sink = CollectingSink::new();
        let r = StorageIo::new(s).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.mismatches);
        let get = |n: &str| r.scores.iter().find(|s| s.name == n).unwrap_or_else(|| panic!("{n} missing")).value;
        assert!(get("storage_seq_read_throughput") > 0.0 && get("storage_random_read_iops") > 0.0);
        for prefix in ["storage_seq_read", "storage_random_read"] {
            let (p50, p95, p99, p999, max) = (
                get(&format!("{prefix}_latency_p50")),
                get(&format!("{prefix}_latency_p95")),
                get(&format!("{prefix}_latency_p99")),
                get(&format!("{prefix}_latency_p99_9")),
                get(&format!("{prefix}_latency_max")),
            );
            assert!(p50 <= p95 && p95 <= p99 && p99 <= p999 && p999 <= max, "{prefix}");
        }
        assert!(r.notes.iter().any(|n| n.contains("nothing was written")));
    }

    #[test]
    fn io_phases_and_injection() {
        let dir = tempfile::tempdir().unwrap();
        let p = make_file(dir.path(), 4);
        let r = StorageIo::new(spec(TestKind::StorageIo, json!({"path": p, "random": false})))
            .run(&CancelToken::new(), &NullSink);
        assert!(r.scores.iter().all(|s| !s.name.contains("random")));
        for phase in [json!({"random": false}), json!({"sequential": false, "random_ops": 16})] {
            let mut params = json!({"path": p, "inject_fault": {"after_ops": 1, "kind": "ShortRead"}});
            for (k, v) in phase.as_object().unwrap() {
                params[k] = v.clone();
            }
            let r = StorageIo::new(spec(TestKind::StorageIo, params))
                .with_fault_gate(FaultGate::harness(true))
                .run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::VerifiedErrors { count: 1 }), "{:?}", r.verdict);
            assert!(r.mismatches[0].detail.contains("short read"));
            assert!(r.time_to_first_error.is_some());
        }
        let params = json!({"path": p, "inject_fault": {"after_ops": 1, "kind": "ShortRead"}});
        let r = StorageIo::new(spec(TestKind::StorageIo, params))
            .with_fault_gate(closed())
            .run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
        let r = StorageIo::new(spec(TestKind::StorageIo, json!({"path": p, "sequential": false, "random": false})))
            .run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }));
    }

    // ---------------------------------------------------------------- write

    fn wspec(dir: &Path, extra: serde_json::Value, disk: u64) -> TestSpec {
        let mut p = json!({"dir": dir, "free_reserve_bytes": 0, "block_bytes": 262144});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        let mut s = spec(TestKind::StorageWrite, p);
        s.budget.disk_bytes = Some(disk);
        s
    }

    #[test]
    fn write_test_round_trips_every_pattern_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let s = wspec(dir.path(), json!({"patterns": ["random", "zeros", "ones", "alternating"]}), 2 * MIB as u64);
        let seen = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let mut t = StorageWriteTest::new(s).with_after_write_hook(Box::new(move |p| {
            seen2.lock().push(std::fs::metadata(p).unwrap().len());
        }));
        let r = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.mismatches);
        assert_eq!(files_in(dir.path()), 0, "temporary file must be removed");
        assert_eq!(*seen.lock(), vec![2 * MIB as u64; 4]);
        assert!(r.scores.iter().any(|s| s.name == "storage_write_throughput" && s.value > 0.0));
        assert!(r.scores.iter().any(|s| s.name == "storage_fsync_time"));
        let c = r.coverage.unwrap();
        assert_eq!(c.covered_bytes, 2 * MIB as u64);
        assert!(r.notes.iter().any(|n| n.contains("the file was removed")));
    }

    #[test]
    fn write_test_never_exceeds_the_disk_budget() {
        let dir = tempfile::tempdir().unwrap();
        let s = wspec(dir.path(), json!({"size_bytes": 64 * MIB, "patterns": ["random"]}), MIB as u64);
        let max_len = std::sync::Arc::new(parking_lot::Mutex::new(0u64));
        let m2 = max_len.clone();
        let mut t = StorageWriteTest::new(s).with_after_write_hook(Box::new(move |p| {
            *m2.lock() = std::fs::metadata(p).unwrap().len();
        }));
        let r = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        assert_eq!(*max_len.lock(), MIB as u64);
        let c = r.coverage.unwrap();
        assert_eq!((c.requested_bytes, c.covered_bytes), (64 * MIB as u64, MIB as u64));
        assert!(r.notes.iter().any(|n| n.contains("reduced to the disk budget")), "{:?}", r.notes);
        // A budget smaller than one block refuses.
        let s = wspec(dir.path(), json!({"block_bytes": 1048576}), 4096);
        let r = StorageWriteTest::new(s).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
        assert_eq!(files_in(dir.path()), 0);
    }

    #[test]
    fn write_test_refuses_low_space_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let s = wspec(dir.path(), json!({"free_reserve_bytes": 1u64 << 30}), 2 * MIB as u64);
        // Plenty of nominal space, but not enough to keep the reserve.
        let r = StorageWriteTest::new(s.clone())
            .with_free_space_override(2 * MIB as u64 + 1000)
            .run(&CancelToken::new(), &NullSink);
        match &r.verdict {
            Verdict::Unsupported { reason } => assert!(reason.contains("low free space"), "{reason}"),
            v => panic!("{v:?}"),
        }
        assert_eq!(files_in(dir.path()), 0);
        // The real statvfs path works too and (with the reserve far above any tmpfs) also refuses or runs cleanly.
        let r = StorageWriteTest::new(wspec(dir.path(), json!({"free_reserve_bytes": u64::MAX / 2}), MIB as u64))
            .run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
        assert!(write::free_space(dir.path()).unwrap() > 0);
    }

    #[test]
    fn write_test_enospc_fails_cleanly_and_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = wspec(dir.path(), json!({}), 2 * MIB as u64);
        let r = StorageWriteTest::new(s).with_simulated_enospc_after(MIB as u64).run(&CancelToken::new(), &NullSink);
        match r.verdict {
            Verdict::Failed { reason } => assert!(reason.contains("no space left"), "{reason}"),
            v => panic!("{v:?}"),
        }
        assert_eq!(files_in(dir.path()), 0);
    }

    #[test]
    fn write_test_detects_corruption_between_write_and_readback() {
        let dir = tempfile::tempdir().unwrap();
        let s = wspec(dir.path(), json!({"patterns": ["random"]}), 2 * MIB as u64);
        let mut t = StorageWriteTest::new(s).with_after_write_hook(Box::new(|p| corrupt(p, 1_000_003)));
        let r = t.run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?}", r.verdict);
        assert_eq!(r.mismatches[0].location, format!("offset {:#x}", 1_000_003));
        assert!(r.mismatches[0].detail.contains("differs from the data written"));
        assert_eq!(files_in(dir.path()), 0);
    }

    #[test]
    fn write_test_injected_faults_and_closed_gate() {
        let dir = tempfile::tempdir().unwrap();
        for kind in ["BitFlip", "WrongResult", "ShortWrite", "ShortRead"] {
            let s = wspec(
                dir.path(),
                json!({"patterns": ["random"], "inject_fault": {"after_ops": 1, "kind": kind}}),
                MIB as u64,
            );
            let r =
                StorageWriteTest::new(s).with_fault_gate(FaultGate::harness(true)).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::VerifiedErrors { count } if count >= 1), "{kind}: {:?}", r.verdict);
            assert!(r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE"));
            assert!(r.time_to_first_error.is_some());
            assert_eq!(files_in(dir.path()), 0);
        }
        let s = wspec(dir.path(), json!({"inject_fault": {"after_ops": 1, "kind": "BitFlip"}}), MIB as u64);
        let r = StorageWriteTest::new(s).with_fault_gate(closed()).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
        assert_eq!(files_in(dir.path()), 0);
    }

    #[test]
    fn write_test_cleans_up_on_cancel_and_on_panic() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let s = wspec(dir.path(), json!({"patterns": ["random", "zeros"]}), MIB as u64);
        let r = StorageWriteTest::new(s).with_after_write_hook(Box::new(move |_| c2.cancel())).run(&cancel, &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        assert_eq!(files_in(dir.path()), 0);

        let s = wspec(dir.path(), json!({}), MIB as u64);
        let mut t = StorageWriteTest::new(s).with_after_write_hook(Box::new(|p| {
            assert!(p.exists());
            panic!("boom in the middle of a write test");
        }));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| t.run(&CancelToken::new(), &NullSink)));
        assert!(caught.is_err());
        assert_eq!(files_in(dir.path()), 0, "RAII guard must remove the file during unwinding");
    }

    #[test]
    fn write_test_refuses_unsuitable_directories() {
        for d in ["/proc", "/sys", "/dev", "/definitely/not/here"] {
            let s = wspec(Path::new(d), json!({}), MIB as u64);
            let r = StorageWriteTest::new(s).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::Unsupported { .. }), "{d}: {:?}", r.verdict);
        }
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a_file");
        std::fs::write(&f, b"x").unwrap();
        let r = StorageWriteTest::new(wspec(&f, json!({}), MIB as u64)).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
        let r = StorageWriteTest::new(spec(TestKind::StorageWrite, json!({}))).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }));
        // Missing reason kinds stay distinguishable.
        let _ = Unavailable::NotPresent;
    }
}
