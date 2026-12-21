//! CRITERION: "Every diagnostic engine is proven in both directions: a clean known-answer run ends
//! 'completed, no errors detected', and a run with an injected fault is detected (verified errors, or
//! problems detected for the network case) with a plausible location and a time to first error; with the
//! fault-injection gate closed the injection request is refused."
//!
//! Table-driven; prints a matrix (`MATRIX |` lines) that the release report quotes. Engines: every CPU
//! kernel, every RAM pattern, storage read-verify / io / bounded temp write, the OS responsiveness probe,
//! GPU compute and VRAM on the software adapter (in a re-executed child with `LP_NUM_THREADS=2`) and the
//! guided network test against 127.0.0.1 servers with an injected lossy UDP proxy.
//!
//! The gate is opened only inside the test process (the harness flag of each engine; the environment
//! variable itself is exercised by re-executing this binary with it set, so no process-wide environment is
//! ever mutated). Run: `cargo test -p hypsicare-e2e --test e2e_03_known_answer_matrix -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_core::{
    CancelToken, CollectingSink, DiagnosticTest, NullSink, ResourceBudget, ScriptedCommandRunner, SysRoot, TestKind,
    TestResult, TestSpec, Verdict,
};
use hypsicare_engines::cpu::kernels::KernelKind;
use hypsicare_engines::ram::PatternKind;
use hypsicare_engines::{FaultGate, build_test};
use hypsicare_sysmgmt::stability::{ResponsivenessConfig, ResponsivenessProbe};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
struct Row {
    engine: String,
    clean: String,
    injected: String,
    location: String,
    ttfe_ms: Option<u128>,
    gate_closed: String,
    problems: Vec<String>,
}

impl Row {
    fn line(&self) -> String {
        format!(
            "MATRIX | {:<26} | clean: {:<28} | injected: {:<26} | at: {:<34} | ttfe: {:>7} | gate closed: {:<12} | {}",
            self.engine,
            self.clean,
            self.injected,
            self.location.chars().take(34).collect::<String>(),
            self.ttfe_ms.map_or("none".into(), |m| format!("{m} ms")),
            self.gate_closed,
            if self.problems.is_empty() { "OK".to_string() } else { format!("FAIL: {}", self.problems.join("; ")) }
        )
    }
}

fn label(v: &Verdict) -> String {
    match v {
        Verdict::CompletedNoErrors => "CompletedNoErrors".into(),
        Verdict::VerifiedErrors { count } => format!("VerifiedErrors({count})"),
        Verdict::ProblemsDetected { count } => format!("ProblemsDetected({count})"),
        Verdict::Interrupted { reason } => format!("Interrupted({})", reason.chars().take(30).collect::<String>()),
        Verdict::Failed { reason } => format!("Failed({})", reason.chars().take(30).collect::<String>()),
        Verdict::Unsupported { reason } => format!("Unsupported({})", reason.chars().take(30).collect::<String>()),
        Verdict::Unknown { .. } => "Unknown".into(),
    }
}

fn assert_no_gate_in_env() {
    assert!(
        std::env::var_os(hypsicare_core::testing::FAULT_INJECTION_ENV).is_none(),
        "the fault gate variable must not be set in the environment of this test run"
    );
}

/// Runs one clean spec and one injected spec through `build` and checks the criterion.
/// `gate_open` builds the engine with the harness gate open, `gate_closed` with it closed.
fn pair(
    engine: &str,
    clean: TestSpec,
    injected: TestSpec,
    build: &dyn Fn(TestSpec, bool) -> Box<dyn DiagnosticTest>,
    expect_injected: fn(&Verdict) -> bool,
) -> Row {
    let mut row = Row {
        engine: engine.to_string(),
        clean: String::new(),
        injected: String::new(),
        location: String::new(),
        ttfe_ms: None,
        gate_closed: String::new(),
        problems: Vec::new(),
    };
    let cancel = CancelToken::new();
    let r: TestResult = build(clean, false).run(&cancel, &NullSink);
    let sink = CollectingSink::new();
    row.clean = label(&r.verdict);
    if r.verdict != Verdict::CompletedNoErrors {
        row.problems.push(format!("clean run ended {:?} {:?}", r.verdict, r.notes));
    }
    if !r.mismatches.is_empty() {
        row.problems.push("clean run reported mismatches".into());
    }
    let r = build(injected.clone(), true).run(&cancel, &sink);
    row.injected = label(&r.verdict);
    if !expect_injected(&r.verdict) {
        row.problems.push(format!("injected run ended {:?}", r.verdict));
    }
    let sink_only = r.mismatches.is_empty() && !sink.mismatches().is_empty();
    if sink_only {
        // The mismatch reached the sink (and so the recording) but not `TestResult::mismatches`.
        row.location = format!("[sink only] {}", sink.mismatches()[0].location);
    }
    if sink_only {
        row.problems.push("TestResult.mismatches is empty although the engine reported a mismatch to its sink".into());
    }
    let sink_first = sink.mismatches().first().cloned();
    if let Some(m) = r.mismatches.first().or(sink_first.as_ref()) {
        if row.location.is_empty() {
            row.location = m.location.clone();
        }
        if m.location.trim().is_empty() || m.expected == m.actual {
            row.problems.push(format!("implausible mismatch {m:?}"));
        }
    } else {
        row.problems.push("no mismatch location recorded".into());
    }
    row.ttfe_ms = r.time_to_first_error.map(|d| d.as_millis());
    match r.time_to_first_error {
        None => row.problems.push("no time_to_first_error".into()),
        Some(t) => {
            let total = r.ended.boot_delta_ns(&r.started).map_or(Duration::from_secs(3600), Duration::from_nanos);
            if t > total + Duration::from_millis(100) {
                row.problems.push(format!("time_to_first_error {t:?} beyond the run {total:?}"));
            }
        }
    }
    if !r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE") {
        row.problems.push("injected run is not marked FAULT INJECTION ACTIVE".into());
    }
    // Gate closed: the same injection request must be refused (nothing is injected, nothing is detected).
    let r = build(injected, false).run(&cancel, &NullSink);
    row.gate_closed = match &r.verdict {
        Verdict::Unsupported { reason } | Verdict::Failed { reason }
            if reason.contains("fault injection") || reason.contains("not allowed") =>
        {
            "refused".into()
        }
        v => {
            row.problems.push(format!("closed gate did not refuse: {v:?}"));
            label(v)
        }
    };
    if !r.mismatches.is_empty() {
        row.problems.push(format!("closed gate still injected: {} mismatches", r.mismatches.len()));
    }
    // a REFUSED request must not claim that injection is active
    let refused_note = r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE");
    if refused_note {
        row.problems
            .push(format!("the refused run (closed gate, {:?}) carries the note FAULT INJECTION ACTIVE", r.verdict));
    }
    row
}

fn engine_build(spec: TestSpec, open: bool) -> Box<dyn DiagnosticTest> {
    build_test(spec, FaultGate::harness(open)).expect("engine")
}

fn is_verified(v: &Verdict) -> bool {
    matches!(v, Verdict::VerifiedErrors { count } if *count >= 1)
}

fn with_inject(mut spec: TestSpec, kind: &str, after: u64) -> TestSpec {
    spec.params["inject_fault"] = json!({"after_ops": after, "kind": kind});
    spec.stop.on_first_error = true;
    spec
}

fn spec(kind: TestKind, name: &str, params: Value, workers: usize) -> TestSpec {
    let mut s = TestSpec::new(kind, name);
    s.params = params;
    s.budget = ResourceBudget { workers: Some(workers), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
    s
}

fn cpu_rows(rows: &mut Vec<Row>) {
    let mut s =
        spec(TestKind::CpuBench, "cpu bench", json!({"chunks": 4, "repeats": 1, "mode": "single", "warmup": false}), 1);
    s.stop.on_first_error = false;
    let inj = with_inject(s.clone(), "BitFlip", 0);
    rows.push(pair("cpu_bench", s, inj, &engine_build, is_verified));
    for k in KernelKind::ALL {
        let mut s = spec(
            TestKind::CpuStress,
            "cpu stress",
            json!({"kernels": [k.name()], "working_set": "small", "progress_interval_ms": 50}),
            1,
        );
        s.duration_limit = Some(Duration::from_millis(500));
        let inj = with_inject(s.clone(), "BitFlip", 0);
        rows.push(pair(&format!("cpu_stress/{}", k.name()), s, inj, &engine_build, is_verified));
    }
}

fn meminfo_root() -> (tempfile::TempDir, SysRoot) {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("proc")).unwrap();
    std::fs::write(
        d.path().join("proc/meminfo"),
        "MemTotal:       16777216 kB\nMemFree:         1000 kB\nMemAvailable:    8388608 kB\n",
    )
    .unwrap();
    let r = SysRoot::new(d.path());
    (d, r)
}

fn ram_rows(rows: &mut Vec<Row>) {
    let (_keep, root) = meminfo_root();
    let kinds: Vec<PatternKind> = PatternKind::standard_set().into_iter().chain([PatternKind::BitFade]).collect();
    for kind in kinds {
        let mut s = TestSpec::new(TestKind::Ram, "ram");
        s.params = json!({"patterns": [kind], "walking_steps": 3, "modulo_n": 3, "mlock": false, "fade_ms": 20,
                          "progress_interval_ms": 30});
        s.budget = ResourceBudget { workers: Some(1), memory_bytes: Some(MIB), disk_bytes: None, intensity: 1.0 };
        let inj = with_inject(s.clone(), "WrongResult", 0);
        let root = root.clone();
        let build = move |sp: TestSpec, open: bool| -> Box<dyn DiagnosticTest> {
            Box::new(
                hypsicare_engines::ram::RamTest::new(sp)
                    .with_sysroot(root.clone())
                    .with_fault_gate(FaultGate::harness(open)),
            )
        };
        let name = format!("ram/{}", serde_json::to_value(kind).unwrap().as_str().unwrap_or("pattern"));
        rows.push(pair(&name, s, inj, &build, is_verified));
    }
}

fn storage_rows(rows: &mut Vec<Row>) {
    // A buffered double-read is only a device read where the page cache can be dropped; /tmp is often tmpfs, where
    // the engine rightly says Unsupported. The cargo target directory lives on a real filesystem.
    let dir = tempfile::Builder::new().prefix("e3").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let file = dir.path().join("data.bin");
    let mut data = vec![0u8; 4 * MIB as usize];
    let mut x = 0x1234_5678_9abc_def0_u64;
    for b in data.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
    std::fs::write(&file, &data).unwrap();
    // Dirty pages are never dropped from the cache: make the file clean before it is read twice.
    std::fs::File::open(&file).unwrap().sync_all().unwrap();
    let verify = spec(
        TestKind::StorageRead,
        "verify",
        json!({"path": file, "direct": false, "block_bytes": 65536, "window_bytes": MIB}),
        1,
    );
    let inj = with_inject(verify.clone(), "BitFlip", 0);
    rows.push(pair("storage_read_verify", verify, inj, &engine_build, is_verified));
    let io = spec(
        TestKind::StorageIo,
        "io",
        json!({"path": file, "direct": false, "block_bytes": 65536, "seq_bytes": MIB, "random_ops": 32}),
        1,
    );
    let inj = with_inject(io.clone(), "ShortRead", 1);
    rows.push(pair("storage_io", io, inj, &engine_build, is_verified));
    let wdir = dir.path().join("w");
    std::fs::create_dir_all(&wdir).unwrap();
    let mut write = spec(
        TestKind::StorageWrite,
        "write",
        json!({"dir": wdir, "free_reserve_bytes": 0, "block_bytes": 262144, "patterns": ["random"], "direct_readback": false}),
        1,
    );
    write.budget.disk_bytes = Some(2 * MIB);
    let inj = with_inject(write.clone(), "BitFlip", 1);
    rows.push(pair("storage_write_tempfile", write, inj, &engine_build, is_verified));
    assert_eq!(std::fs::read_dir(&wdir).unwrap().count(), 0, "the temp write test left files behind");
}

fn responsiveness_rows(rows: &mut Vec<Row>) {
    let scratch = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("e3-resp-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let cfg = ResponsivenessConfig {
        wake_samples: 20,
        wake_interval: Duration::from_millis(2),
        fsync_samples: 6,
        fsync_block: 4096,
        spawn_samples: 4,
        // generous: on a busy host the phases (wake, fsync, spawn) run one after the other against this budget,
        // and a run that is cut off before the fsync phase never reaches the injected fault
        max_duration: Duration::from_secs(60),
        scratch_dir: Some(scratch.clone()),
        allow_ram_filesystem: true,
    };
    let clean = TestSpec::new(TestKind::OsResponsiveness, "responsiveness");
    let inj = with_inject(clean.clone(), "BitFlip", 1);
    let build = move |sp: TestSpec, open: bool| -> Box<dyn DiagnosticTest> {
        Box::new(ResponsivenessProbe::new(cfg.clone()).with_params(sp.params.clone()).harness(open))
    };
    rows.push(pair("os_responsiveness", clean, inj, &build, is_verified));
    let _ = std::fs::remove_dir_all(&scratch);
}

// ---------------------------------------------------------------------------------------------- network

struct Servers {
    gateway: SocketAddr,
    dns: SocketAddr,
    web: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn start_tcp(stop: &Arc<AtomicBool>, reply: &'static [u8]) -> SocketAddr {
    use std::io::{Read, Write};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    let stop = stop.clone();
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match l.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(reply);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    addr
}

/// A DNS server on 127.0.0.1 that answers every A query with 127.0.0.1.
fn start_dns(stop: &Arc<AtomicBool>) -> SocketAddr {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let addr = s.local_addr().unwrap();
    let stop = stop.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        while !stop.load(Ordering::SeqCst) {
            let Ok((n, from)) = s.recv_from(&mut buf) else { continue };
            if n < 12 {
                continue;
            }
            let mut resp = buf[..n].to_vec();
            resp[2] = 0x81;
            resp[3] = 0x80;
            resp[6] = 0;
            resp[7] = 1;
            resp.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
            let _ = s.send_to(&resp, from);
        }
    });
    addr
}

/// A UDP forwarder that drops a share of the datagrams in both directions (`drop_percent`: 0..=100).
fn start_lossy_udp_proxy(
    stop: &Arc<AtomicBool>,
    upstream: SocketAddr,
    drop_percent: u64,
) -> (SocketAddr, Arc<AtomicU64>) {
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    front.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let addr = front.local_addr().unwrap();
    let dropped = Arc::new(AtomicU64::new(0));
    let d2 = dropped.clone();
    let stop = stop.clone();
    std::thread::spawn(move || {
        let mut n = 0u64;
        let mut buf = [0u8; 512];
        while !stop.load(Ordering::SeqCst) {
            let Ok((len, from)) = front.recv_from(&mut buf) else { continue };
            n += 1;
            if (n * 37) % 100 < drop_percent {
                d2.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            let back = UdpSocket::bind("127.0.0.1:0").unwrap();
            back.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            if back.send_to(&buf[..len], upstream).is_ok() {
                let mut r = [0u8; 512];
                if let Ok((rl, _)) = back.recv_from(&mut r) {
                    let _ = front.send_to(&r[..rl], from);
                }
            }
        }
    });
    (addr, dropped)
}

fn servers() -> Servers {
    let stop = Arc::new(AtomicBool::new(false));
    let gateway = start_tcp(&stop, b"");
    let web = start_tcp(&stop, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let dns = start_dns(&stop);
    Servers { gateway, dns, web, stop }
}

fn guided(cfg: hypsicare_net::GuidedConfig) -> (TestResult, hypsicare_net::GuidedReport) {
    let root = tempfile::tempdir().unwrap();
    let runner = Arc::new(ScriptedCommandRunner::new());
    let mut t = hypsicare_net::NetGuidedTest::with_environment(cfg, SysRoot::new(root.path()), runner.clone());
    let r = t.run(&CancelToken::new(), &NullSink);
    let rep = t.last_report().expect("report").clone();
    (r, rep)
}

fn base_net_cfg(s: &Servers, dns: SocketAddr) -> hypsicare_net::GuidedConfig {
    hypsicare_net::GuidedConfig {
        destination: Some(format!("http://e2e.test:{}/", s.web.port())),
        duration_secs: 2.0,
        probe_interval_ms: 50,
        probe_timeout_ms: 200,
        probe_method: hypsicare_net::probe::ProbeMethod::Tcp,
        gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        gateway_tcp_port: s.gateway.port(),
        dns_servers: vec![dns],
        dns_interval_ms: 100,
        route_poll_ms: 200,
        trust: hypsicare_net::tls::TrustConfig { use_system_roots: false, extra_roots_pem: Vec::new() },
        ..hypsicare_net::GuidedConfig::default()
    }
}

fn net_row() -> Row {
    let s = servers();
    let mut row = Row {
        engine: "net_guided(127.0.0.1)".into(),
        clean: String::new(),
        injected: String::new(),
        location: String::new(),
        ttfe_ms: None,
        gate_closed: "n/a (no verified known answers)".into(),
        problems: Vec::new(),
    };
    // clean: a direct resolver and a lossless forwarder
    let (clean_dns, _) = start_lossy_udp_proxy(&s.stop, s.dns, 0);
    let (r, rep) = guided(base_net_cfg(&s, clean_dns));
    row.clean = label(&r.verdict);
    if r.verdict != Verdict::CompletedNoErrors {
        row.problems.push(format!(
            "clean net run ended {:?}; findings {:?}",
            r.verdict,
            rep.findings.iter().map(|f| f.id.clone()).collect::<Vec<_>>()
        ));
    }
    // injected: the resolver sits behind a proxy that drops most datagrams
    let (lossy, dropped) = start_lossy_udp_proxy(&s.stop, s.dns, 90);
    let (r, rep) = guided(base_net_cfg(&s, lossy));
    row.injected = label(&r.verdict);
    if !matches!(r.verdict, Verdict::ProblemsDetected { count } if count >= 1) {
        row.problems.push(format!("lossy proxy run ended {:?}", r.verdict));
    }
    if dropped.load(Ordering::SeqCst) == 0 {
        row.problems.push("the proxy dropped nothing".into());
    }
    let fault = hypsicare_net::conclude::fault_findings(&rep.findings);
    match fault.first() {
        Some(f) => row.location = format!("{} ({})", f.id, f.title),
        None => row.problems.push("no fault finding names where the problem is".into()),
    }
    if !fault.iter().any(|f| f.id.contains("dns")) {
        row.problems.push(format!(
            "the injected DNS loss is not localised to DNS: {:?}",
            fault.iter().map(|f| f.id.clone()).collect::<Vec<_>>()
        ));
    }
    if r.time_to_first_error.is_some() || !r.mismatches.is_empty() {
        row.problems.push("a network problem must not be reported as a verified known-answer mismatch".into());
    }
    row
}

// ---------------------------------------------------------------------------------------------- GPU (child)

fn gpu_rows() -> Vec<Row> {
    use hypsicare_gpu::compute::GpuComputeTest;
    use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
    use hypsicare_gpu::vram::VramTest;
    let ctx = match create_headless_device(&AdapterSelect::Software) {
        Ok(c) => c,
        Err(e) => {
            println!("GPU_UNAVAILABLE {e}");
            return Vec::new();
        }
    };
    let ctx = Arc::new(ctx);
    let mut rows = Vec::new();
    let c2 = ctx.clone();
    let compute = move |sp: TestSpec, open: bool| -> Box<dyn DiagnosticTest> {
        Box::new(GpuComputeTest::new(GpuHandle::from_context(&c2), sp, open))
    };
    let mut s = TestSpec::new(TestKind::GpuCompute, "compute");
    s.params = json!({"mode": "burst", "elements": 4096, "rounds": 16, "matrix_n": 16, "duration_ms": 300});
    let inj = with_inject(s.clone(), "BitFlip", 1);
    rows.push(pair("gpu_compute(software)", s, inj, &compute, is_verified));
    let c3 = ctx.clone();
    let vram = move |sp: TestSpec, open: bool| -> Box<dyn DiagnosticTest> {
        Box::new(VramTest::new(GpuHandle::from_context(&c3), sp, open))
    };
    let mut s = TestSpec::new(TestKind::Vram, "vram");
    s.params = json!({"budget_bytes": 8 * MIB, "chunk_bytes": 4 * MIB, "roundtrip_bytes": MIB, "roundtrips": 2});
    let inj = with_inject(s.clone(), "BitFlip", 3);
    rows.push(pair("gpu_vram(software)", s, inj, &vram, is_verified));
    rows
}

// ---------------------------------------------------------------------------------------------- tests

fn print_and_check(rows: &[Row]) {
    for r in rows {
        println!("{}", r.line());
    }
    let failed: Vec<&Row> = rows.iter().filter(|r| !r.problems.is_empty()).collect();
    assert!(
        failed.is_empty(),
        "{} matrix rows failed: {:#?}",
        failed.len(),
        failed.iter().map(|r| (&r.engine, &r.problems)).collect::<Vec<_>>()
    );
}

#[test]
fn cpu_ram_storage_and_responsiveness_matrix() {
    let _s = serial();
    assert_no_gate_in_env();
    let mut rows = Vec::new();
    cpu_rows(&mut rows);
    ram_rows(&mut rows);
    storage_rows(&mut rows);
    responsiveness_rows(&mut rows);
    print_and_check(&rows);
    let by: BTreeMap<_, _> = rows.iter().map(|r| (r.engine.clone(), r.injected.clone())).collect();
    evidence!(
        "known-answer-matrix/cpu-ram-storage-os",
        "{} engines/kernels/patterns: clean=CompletedNoErrors, injected=VerifiedErrors with location and time-to-first-error, closed gate refuses ({} rows)",
        rows.len(),
        by.len()
    );
}

#[test]
fn network_guided_test_with_a_lossy_proxy_reports_problems_not_verified_errors() {
    let _s = serial();
    assert_no_gate_in_env();
    let row = net_row();
    print_and_check(std::slice::from_ref(&row));
    evidence!(
        "known-answer-matrix/net-guided",
        "clean loopback run {}, lossy DNS proxy run {} localised to {}",
        row.clean,
        row.injected,
        row.location
    );
}

/// The GPU engines run in a child so that `LP_NUM_THREADS` (lavapipe's thread count) can be limited
/// without mutating this process's environment.
/// Runs the GPU rows in a child (see below) and returns `(status ok, stdout, stderr)`.
fn run_gpu_child() -> (bool, String, String) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--ignored", "--exact", "child_gpu_rows", "--nocapture", "--test-threads=1"])
        .env("E2E_GPU_CHILD", "1")
        .env("LP_NUM_THREADS", "2")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove(hypsicare_core::testing::FAULT_INJECTION_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("spawn gpu child");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn gpu_compute_and_vram_on_the_software_adapter() {
    let _s = serial();
    assert_no_gate_in_env();
    let (ok, stdout, stderr) = run_gpu_child();
    for l in stdout.lines().filter(|l| l.starts_with("MATRIX |")) {
        println!("{l}");
    }
    if stdout.contains("GPU_UNAVAILABLE") {
        // never a pass: say so loudly and fail unless the host genuinely has no software Vulkan adapter
        let why = stdout.lines().find(|l| l.starts_with("GPU_UNAVAILABLE")).unwrap_or("");
        panic!("no software Vulkan adapter on this machine, GPU rows are UNAVAILABLE (not passed): {why}");
    }
    assert!(ok, "gpu child failed:\n{stdout}\n{stderr}");
    assert!(stdout.matches("MATRIX |").count() >= 2, "gpu child printed no matrix rows:\n{stdout}");
    assert!(!stdout.contains("FAIL:"), "a GPU row failed:\n{stdout}");
    evidence!(
        "known-answer-matrix/gpu-software",
        "GPU compute and VRAM rows on the software adapter: clean passes, injected faults detected, closed gate refuses, a refused request is not labelled active"
    );
}

/// Entry point of the re-executed child, never a test of its own: `#[ignore]`d so that a normal run does not
/// count it as a pass, and it fails loudly if it is started without the parent's marker variable.
#[test]
#[ignore = "child entry point of gpu_compute_and_vram_on_the_software_adapter; started by its parent only"]
fn child_gpu_rows() {
    assert_eq!(
        std::env::var("E2E_GPU_CHILD").as_deref(),
        Ok("1"),
        "child entry point: run through its parent test only"
    );
    assert_no_gate_in_env();
    let rows = gpu_rows();
    for r in &rows {
        println!("{}", r.line());
    }
    assert!(rows.iter().all(|r| r.problems.is_empty()), "{rows:#?}");
}

/// The environment variable is the other way to open the gate. It is set on a re-executed copy of this
/// test binary only; this process's environment is never modified.
#[test]
fn the_environment_variable_opens_the_gate_only_inside_the_child_that_has_it() {
    let _s = serial();
    assert_no_gate_in_env();
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--ignored", "--exact", "child_env_gate", "--nocapture", "--test-threads=1"])
        .env("E2E_ENV_CHILD", "1")
        .env(hypsicare_core::testing::FAULT_INJECTION_ENV, "1")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let so = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && so.contains("ENV_GATE_OPEN_OK"), "{so}\n{}", String::from_utf8_lossy(&out.stderr));
    // and a child without it (and without the harness flag) refuses
    let spec = with_inject(
        spec(TestKind::CpuBench, "b", json!({"chunks": 2, "repeats": 1, "mode": "single", "warmup": false}), 1),
        "BitFlip",
        0,
    );
    let r = build_test(spec, FaultGate::default()).unwrap().run(&CancelToken::new(), &NullSink);
    assert!(matches!(r.verdict, Verdict::Unsupported { .. }), "{:?}", r.verdict);
    evidence!(
        "known-answer-matrix/gate",
        "HYPSICARE_ALLOW_FAULT_INJECTION=1 opens the gate only in a child that has it; the parent stays closed and refuses"
    );
}

/// Child entry point, see [`child_gpu_rows`].
#[test]
#[ignore = "child entry point of the_environment_variable_opens_the_gate_only_inside_the_child_that_has_it"]
fn child_env_gate() {
    assert_eq!(
        std::env::var("E2E_ENV_CHILD").as_deref(),
        Ok("1"),
        "child entry point: run through its parent test only"
    );
    let spec = with_inject(
        spec(TestKind::CpuBench, "b", json!({"chunks": 4, "repeats": 1, "mode": "single", "warmup": false}), 1),
        "BitFlip",
        0,
    );
    // no harness flag: only the environment variable can open the gate
    let r = build_test(spec, FaultGate::default()).unwrap().run(&CancelToken::new(), &NullSink);
    assert!(matches!(r.verdict, Verdict::VerifiedErrors { .. }), "{:?}", r.verdict);
    println!("ENV_GATE_OPEN_OK");
}

// ------------------------------------------------------------------------------------------ REGRESSIONS
// Former product bugs, kept as strict tests (the matrix rows above are strict as well).

/// Regression (hypsicare-sysmgmt, `stability/probe.rs`): the os_responsiveness probe counted the mismatch and
/// reported it to the sink but never put it into the returned `TestResult::mismatches`, unlike every other
/// engine. Consumers reading the result directly (not the recording) saw `VerifiedErrors` without a location.
#[test]
fn os_responsiveness_result_carries_its_mismatches() {
    let _s = serial();
    let mut rows = Vec::new();
    responsiveness_rows(&mut rows);
    let r = rows.iter().find(|r| r.engine == "os_responsiveness").expect("row");
    assert!(
        r.problems.is_empty(),
        "the row is broken (a result without its mismatches is a problem): {:?}",
        r.problems
    );
    assert!(!r.location.starts_with("[sink only]"), "{}", r.location);
}

/// Regression (hypsicare-gpu `compute.rs`, `vram.rs`, `bench.rs`): when the gate is closed,
/// `FaultInjection::from_params` fails and the engine treated the injection as configured, so `mark_result`
/// added the note `FAULT INJECTION ACTIVE` to a run that injected nothing. The matrix rows check this per
/// engine; here the child's output is checked as a whole.
#[test]
fn refused_gpu_injection_is_not_labelled_active() {
    let _s = serial();
    assert_no_gate_in_env();
    let (ok, stdout, stderr) = run_gpu_child();
    assert!(ok, "{stdout}\n{stderr}");
    assert!(!stdout.contains("FAIL:") && !stdout.contains("FAULT INJECTION ACTIVE"), "{stdout}");
}
