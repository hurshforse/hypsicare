//! Heavy, machine-dependent tests. All are `#[ignore]` and additionally require
//! `HYPSICARE_HW_TESTS=1`; they are never part of the routine run.
//!
//! `HYPSICARE_HW_TESTS=1 cargo test -p hypsicare-engines --test hardware -- --ignored --test-threads=1`

use hypsicare_core::{CancelToken, DiagnosticTest, NullSink, ResourceBudget, TestKind, TestSpec, Verdict};
use hypsicare_engines::cpu::{CpuBench, CpuStress};
use hypsicare_engines::ram::RamTest;
use hypsicare_engines::storage::StorageWriteTest;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

/// `statfs` magic numbers of memory-backed filesystems (a "disk" test on them tests RAM).
const TMPFS_MAGIC: u64 = 0x0102_1994;
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// A scratch directory on a real filesystem: `HYPSICARE_HW_DISK_DIR` if set, else the crate's
/// `CARGO_TARGET_TMPDIR` (inside the build tree, on the repository's disk). Refuses tmpfs/ramfs.
fn real_disk_dir() -> tempfile::TempDir {
    let base = std::env::var_os("HYPSICARE_HW_DISK_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
    std::fs::create_dir_all(&base).expect("create the scratch base directory");
    let magic = u64::try_from(rustix::fs::statfs(&base).expect("statfs").f_type).unwrap_or(0);
    assert!(
        magic != TMPFS_MAGIC && magic != RAMFS_MAGIC,
        "{} is on a memory-backed filesystem; point HYPSICARE_HW_DISK_DIR at a real disk",
        base.display()
    );
    tempfile::tempdir_in(base).expect("tempdir on the real disk")
}

fn enabled() -> bool {
    std::env::var("HYPSICARE_HW_TESTS").as_deref() == Ok("1")
}

fn spec(kind: TestKind, params: serde_json::Value) -> TestSpec {
    let mut s = TestSpec::new(kind, "hw");
    s.params = params;
    s.budget = ResourceBudget::with_intensity(1.0);
    s
}

#[test]
#[ignore = "full-thread CPU load; set HYPSICARE_HW_TESTS=1"]
fn hw_cpu_stress_all_cores_30s() {
    if !enabled() {
        return;
    }
    let mut s = spec(TestKind::CpuStress, json!({"working_set": "blend"}));
    s.duration_limit = Some(Duration::from_secs(30));
    let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.mismatches);
}

#[test]
#[ignore = "per-core cycling over all cores; set HYPSICARE_HW_TESTS=1"]
fn hw_cpu_stress_per_core_cycle() {
    if !enabled() {
        return;
    }
    let mut s = spec(TestKind::CpuStress, json!({"mode": {"per_core": {"dwell_ms": 500}}, "working_set": "small"}));
    s.duration_limit = Some(Duration::from_secs(40));
    let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.mismatches);
}

#[test]
#[ignore = "full benchmark on all cores; set HYPSICARE_HW_TESTS=1"]
fn hw_cpu_benchmark_default_checksum() {
    if !enabled() {
        return;
    }
    let r = CpuBench::new(spec(TestKind::CpuBench, json!({}))).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.mismatches);
    assert!(r.scores.iter().any(|s| s.name == "cpu_multi_scaling"));
}

#[test]
#[ignore = "allocates 1 GiB; set HYPSICARE_HW_TESTS=1"]
fn hw_ram_1gib_full_suite() {
    if !enabled() {
        return;
    }
    let mut s = spec(TestKind::Ram, json!({"size_bytes": 1u64 << 30, "walking_steps": 64}));
    s.budget.workers = Some(4);
    let r = RamTest::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.mismatches);
    assert!(r.coverage.expect("coverage").covered_bytes >= (1 << 30) - 4 * 4096);
}

#[test]
#[ignore = "writes 512 MiB to disk; set HYPSICARE_HW_TESTS=1"]
fn hw_storage_write_512mib_in_temp_dir() {
    if !enabled() {
        return;
    }
    let dir = real_disk_dir();
    let mut s = spec(TestKind::StorageWrite, json!({"dir": dir.path()}));
    s.budget.disk_bytes = Some(512 << 20);
    let r = StorageWriteTest::new(s).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
    assert_eq!(std::fs::read_dir(dir.path()).expect("read dir").count(), 0);
}
