//! Bounded smoke run against the real machine: reads `/proc` read-only, runs tiny engine
//! instances (at most 2 threads, 16 MiB of RAM, 4 MiB temporary file) and prints what they report.
//!
//! `cargo run -p hypsicare-engines --example smoke`

use hypsicare_core::{CancelToken, DiagnosticTest, NullSink, ResourceBudget, SysRoot, TestKind, TestResult, TestSpec};
use hypsicare_engines::cpu::{CpuBench, CpuStress};
use hypsicare_engines::ram::RamTest;
use hypsicare_engines::storage::{StorageIo, StorageVerify, StorageWriteTest};
use hypsicare_engines::{HostFacts, Preset, PresetOptions, estimate_all, preset_specs};
use serde_json::json;
use std::time::Duration;

fn show(title: &str, r: &TestResult) {
    println!("\n== {title}");
    println!("verdict: {:?} ({})", r.verdict, r.verdict.label());
    if let Some(t) = r.time_to_first_error {
        println!("time to first error: {t:?}");
    }
    for s in &r.scores {
        println!("score {:<40} {:>14.3} {}", s.name, s.value, s.unit);
    }
    if let Some(c) = &r.coverage {
        println!(
            "coverage: requested {} covered {} inaccessible {:?}",
            c.requested_bytes, c.covered_bytes, c.inaccessible_bytes
        );
        println!("coverage note: {}", c.note);
    }
    for m in r.mismatches.iter().take(3) {
        println!("mismatch: {} expected {} actual {} ({})", m.location, m.expected, m.actual, m.detail);
    }
    for n in &r.notes {
        println!("note: {n}");
    }
}

fn spec(kind: TestKind, params: serde_json::Value, workers: usize) -> TestSpec {
    let mut s = TestSpec::new(kind, "smoke");
    s.params = params;
    s.budget = ResourceBudget {
        workers: Some(workers),
        memory_bytes: Some(16 << 20),
        disk_bytes: Some(4 << 20),
        intensity: 1.0,
    };
    s
}

fn main() {
    let host = HostFacts::probe(&SysRoot::real());
    println!("host facts (real /proc): {host:?}");
    let opts = PresetOptions::new(host.clone());
    for p in Preset::ALL {
        let specs = preset_specs(p, &opts);
        println!("preset {:<26} -> {} test(s); estimate {:?}", p.label(), specs.len(), estimate_all(&specs, &host));
    }
    let cancel = CancelToken::new();

    let mut bench = CpuBench::new(spec(TestKind::CpuBench, json!({"chunks": 16, "repeats": 2, "threads": 2}), 2));
    show("cpu benchmark (16 chunks, 1 and 2 threads)", &bench.run(&cancel, &NullSink));

    let mut stress = spec(TestKind::CpuStress, json!({"working_set": "blend", "ws_bytes": {"large": 8388608}}), 2);
    stress.duration_limit = Some(Duration::from_secs(2));
    show("cpu stress (2 threads, 2 s)", &CpuStress::new(stress).run(&cancel, &NullSink));

    let mut ram = spec(
        TestKind::Ram,
        json!({"walking_steps": 4, "modulo_n": 4, "patterns": ["solid_0", "checkerboard", "address_in_address", "random", "block_moves"]}),
        1,
    );
    ram.budget.memory_bytes = Some(16 << 20);
    show("ram (16 MiB, real meminfo)", &RamTest::new(ram).run(&cancel, &NullSink));

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("sample.bin");
    std::fs::write(&file, vec![0x5Au8; 8 << 20]).expect("write sample");
    show(
        "storage read verification (8 MiB temp file)",
        &StorageVerify::new(spec(TestKind::StorageRead, json!({"path": file}), 1)).run(&cancel, &NullSink),
    );
    show(
        "storage throughput/latency (8 MiB temp file)",
        &StorageIo::new(spec(TestKind::StorageIo, json!({"path": file, "random_ops": 256}), 1)).run(&cancel, &NullSink),
    );
    show(
        "storage write test (4 MiB temp file in a temp dir)",
        &StorageWriteTest::new(spec(TestKind::StorageWrite, json!({"dir": dir.path(), "free_reserve_bytes": 0}), 1))
            .run(&cancel, &NullSink),
    );

    // A real block device, opened read-only: normally refused for an unprivileged user.
    let first_disk = std::fs::read_dir("/sys/block").ok().and_then(|rd| {
        rd.flatten().find(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            !n.starts_with("loop") && !n.starts_with("zram")
        })
    });
    if let Some(e) = first_disk {
        let dev = std::path::Path::new("/dev").join(e.file_name());
        show(
            &format!("storage read verification of {}", dev.display()),
            &StorageVerify::new(spec(TestKind::StorageRead, json!({"path": dev, "max_bytes": 4 << 20}), 1))
                .run(&cancel, &NullSink),
        );
    }
}
