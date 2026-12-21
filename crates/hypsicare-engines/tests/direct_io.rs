//! Storage engines on a *real* filesystem (the build directory, not tmpfs), so the `O_DIRECT` code
//! paths (aligned buffers, unaligned tails, the third disambiguating read) are exercised by the
//! routine test run. Files stay at 16 MiB or less and live under `CARGO_TARGET_TMPDIR`.

use hypsicare_core::{
    CancelToken, CollectingSink, DiagnosticTest, NullSink, ResourceBudget, TestKind, TestSpec, Verdict,
};
use hypsicare_engines::storage::{StorageIo, StorageVerify, StorageWriteTest};
use serde_json::json;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MIB: usize = 1 << 20;

fn scratch() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(&base).expect("create scratch base");
    tempfile::tempdir_in(base).expect("tempdir on the build disk")
}

/// Filesystems known to accept `O_DIRECT`: there the engine must really use it.
fn fs_supports_direct(dir: &Path) -> bool {
    let magic = u64::try_from(rustix::fs::statfs(dir).expect("statfs").f_type).unwrap_or(0);
    matches!(magic, 0x9123_683E /* btrfs */ | 0xEF53 /* ext4 */ | 0x5846_5342 /* xfs */)
}

fn spec(kind: TestKind, params: serde_json::Value) -> TestSpec {
    let mut s = TestSpec::new(kind, "direct");
    s.params = params;
    s.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
    s
}

fn odd_file(dir: &Path) -> PathBuf {
    let p = dir.join("odd.bin");
    let mut data = vec![0u8; 3 * MIB + 1234]; // deliberately not a multiple of 512 or 4096
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[2];
    }
    std::fs::write(&p, data).expect("write fixture");
    p
}

fn corrupt(path: &Path, offset: u64) {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).expect("open fixture");
    f.seek(SeekFrom::Start(offset)).expect("seek");
    let mut b = [0u8; 1];
    f.read_exact(&mut b).expect("read");
    f.seek(SeekFrom::Start(offset)).expect("seek");
    f.write_all(&[!b[0]]).expect("write");
    f.sync_all().expect("sync");
}

#[test]
fn verify_with_o_direct_handles_unaligned_tails_and_the_third_read() {
    let dir = scratch();
    let p = odd_file(dir.path());
    let must_be_direct = fs_supports_direct(dir.path());
    // Clean run over a file whose size is not a multiple of any alignment.
    let s =
        spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 2 * MIB, "block_bytes": MIB, "direct": true}));
    let r = StorageVerify::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.notes);
    let c = r.coverage.expect("coverage");
    assert_eq!((c.requested_bytes, c.covered_bytes), ((3 * MIB + 1234) as u64, (3 * MIB + 1234) as u64));
    if must_be_direct {
        assert!(r.notes.iter().any(|n| n.contains("O_DIRECT")), "O_DIRECT must be in use here: {:?}", r.notes);
    }

    // Corruption between the two reads, inside the unaligned tail block: the third read must work
    // under O_DIRECT (it used an unaligned stack buffer before) and say which read was right.
    let p2 = p.clone();
    let tail = (3 * MIB + 1000) as u64;
    let s =
        spec(TestKind::StorageRead, json!({"path": p, "window_bytes": 4 * MIB, "block_bytes": MIB, "direct": true}));
    let sink = CollectingSink::new();
    let r = StorageVerify::new(s)
        .with_between_reads_hook(Box::new(move |_, _| corrupt(&p2, tail)))
        .run(&CancelToken::new(), &sink);
    assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?} {:?}", r.verdict, r.mismatches);
    let m = &r.mismatches[0];
    assert_eq!(m.location, format!("offset {tail:#x}"));
    assert!(m.detail.contains("third read matched read 2"), "{}", m.detail);
    assert!(!m.detail.contains("third read failed"), "{}", m.detail);
}

#[test]
fn io_with_o_direct_on_a_real_filesystem() {
    let dir = scratch();
    let p = odd_file(dir.path());
    let s = spec(TestKind::StorageIo, json!({"path": p, "direct": true, "random_ops": 32, "block_bytes": MIB}));
    let r = StorageIo::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.mismatches);
    if fs_supports_direct(dir.path()) {
        assert!(
            !r.notes.iter().any(|n| n.contains("buffered fallback")),
            "direct I/O expected on this filesystem: {:?}",
            r.notes
        );
    }
    assert!(r.scores.iter().any(|s| s.name == "storage_random_read_iops" && s.value > 0.0));
}

#[test]
fn write_test_reads_back_with_o_direct_on_a_real_filesystem() {
    let dir = scratch();
    let mut s = spec(
        TestKind::StorageWrite,
        json!({"dir": dir.path(), "free_reserve_bytes": 0, "block_bytes": 262_144, "direct_readback": true}),
    );
    s.budget.disk_bytes = Some(4 * MIB as u64);
    let r = StorageWriteTest::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.notes);
    if fs_supports_direct(dir.path()) {
        assert!(r.notes.iter().any(|n| n.contains("read-back used O_DIRECT")), "{:?}", r.notes);
    }
    assert_eq!(r.coverage.expect("coverage").covered_bytes, 4 * MIB as u64);
    assert_eq!(std::fs::read_dir(dir.path()).expect("read dir").count(), 0);
}
