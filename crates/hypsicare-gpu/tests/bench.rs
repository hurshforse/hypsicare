//! Hypsi Bench engine tests (benchmark, stress, integrity, cancellation) on the software adapter.

use hypsicare_core::{
    CancelToken, CollectingSink, DiagnosticTest, TestKind, Verdict,
    testing::{FAULT_INJECTION_NOTE, FAULT_INJECTION_PARAM},
};
use hypsicare_gpu::bench::{BenchConfig, LoadTransitions, MooseBench, StressConfig};
use hypsicare_gpu::device::GpuHandle;
use hypsicare_gpu::testutil::{shared_assets, software_gpu};
use std::time::{Duration, Instant};

fn bench(gpu: &GpuHandle, cfg: &BenchConfig, extra: Option<(&str, serde_json::Value)>) -> MooseBench {
    let mut spec = MooseBench::spec_for(cfg, "test".into());
    if let Some((k, v)) = extra
        && let Some(o) = spec.params.as_object_mut()
    {
        o.insert(k.to_string(), v);
    }
    let mut b = MooseBench::new(gpu.clone(), spec, true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(20));
    b
}

/// Cancels the run as soon as a progress update of the timed phase reports two finished frames, so a test never
/// races the scene build.
struct CancelOnPhase {
    cancel: CancelToken,
    phase: &'static str,
}

impl hypsicare_core::TestSink for CancelOnPhase {
    fn progress(&self, p: hypsicare_core::TestProgress) {
        let frames = p.metrics.iter().find(|(k, _)| k == "frames").map_or(0.0, |(_, v)| *v);
        if p.phase == self.phase && frames >= 2.0 {
            self.cancel.cancel();
        }
    }
    fn mismatch(&self, _m: hypsicare_core::TestMismatch) {}
    fn note(&self, _s: String) {}
}

fn score(r: &hypsicare_core::TestResult, name: &str) -> f64 {
    r.scores.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no score {name}: {:?}", r.scores)).value
}

#[test]
fn benchmark_runs_measures_and_reports_progress() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 12;
    let mut b = bench(&gpu, &cfg, None);
    let sink = CollectingSink::new();
    let preview = b.preview();
    let r = b.run(&CancelToken::new(), &sink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert_eq!(r.spec.kind, TestKind::GpuMooseBench);
    assert_eq!(score(&r, "Frames rendered") as u32, 12);
    let avg = score(&r, "Average FPS");
    assert!(avg > 0.0 && avg.is_finite());
    assert!(score(&r, "1% low FPS") <= avg + 1e-9);
    assert!(score(&r, "0.1% low FPS") <= score(&r, "1% low FPS") + 1e-9);
    assert!(score(&r, "Worst frame time") >= score(&r, "Average frame time"));
    assert_eq!(b.last_frame_times().len(), 12);
    assert!(b.last_frame_times().iter().all(|t| *t > 0.0));
    let p = sink.progress_events();
    assert!(p.len() >= 2, "{} progress events", p.len());
    assert!(p.iter().any(|p| p.phase == "finished"));
    assert!(p.iter().any(|p| p.phase == "integrity pass"));
    assert!(p.iter().any(|p| p.metrics.iter().any(|(k, _)| k == "faults.device_lost")));
    assert!(p.iter().filter_map(|p| p.fraction).all(|f| (0.0..=1.0).contains(&f)));
    // Integrity pass ran and matched.
    assert_eq!(score(&r, "Integrity pass mismatching pixels"), 0.0);
    assert!(r.notes.iter().any(|n| n.contains("bit-identical")), "{:?}", r.notes);
    assert!(b.last_integrity().is_some_and(hypsicare_gpu::bench::IntegrityReport::is_match));
    assert!(r.notes.iter().any(|n| n.contains("Software rasteriser")));
    // The preview texture is released when the run ends, and counted the frames.
    assert!(preview.texture().is_none());
    assert!(preview.generation() >= 12);
}

#[test]
fn integrity_mismatch_is_suspected_never_verified() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 4;
    let fault = serde_json::json!({"after_ops": 0, "kind": "BitFlip"});
    let mut b = bench(&gpu, &cfg, Some((FAULT_INJECTION_PARAM, fault)));
    let sink = CollectingSink::new();
    let r = b.run(&CancelToken::new(), &sink);
    assert_eq!(
        r.verdict,
        Verdict::ProblemsDetected { count: 1 },
        "a suspected fault is a problem, never VerifiedErrors: {r:?}"
    );
    assert!(r.findings.iter().any(|f| f.id == "gpu.moose.integrity_mismatch"), "{:?}", r.findings);
    assert!(r.verdict.headline().contains("Problems detected"), "{}", r.verdict.headline());
    assert!(r.notes.iter().any(|n| n == FAULT_INJECTION_NOTE));
    assert!(r.notes.iter().any(|n| n.contains("SUSPECTED GPU/VRAM FAULT")), "{:?}", r.notes);
    assert!(sink.notes().iter().any(|n| n.contains("SUSPECTED")));
    assert!(score(&r, "Integrity pass mismatching pixels") >= 1.0);
    let rep = b.last_integrity().expect("report");
    assert!(rep.injected && !rep.is_match());
    let f = rep.to_finding(Some(r.run.clone())).expect("finding");
    assert_eq!(f.confidence, hypsicare_core::Confidence::Suspected);
}

#[test]
fn fault_injection_is_refused_without_the_gate() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let cfg = BenchConfig::tiny_test();
    let mut spec = MooseBench::spec_for(&cfg, "gate".into());
    if let Some(o) = spec.params.as_object_mut() {
        o.insert(FAULT_INJECTION_PARAM.into(), serde_json::json!({"after_ops": 0, "kind": "BitFlip"}));
    }
    // harness flag false; the environment gate is not set by this crate's tests.
    if std::env::var(hypsicare_core::testing::FAULT_INJECTION_ENV).as_deref() == Ok("1") {
        return;
    }
    let mut b = MooseBench::new(gpu, spec, false);
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(matches!(r.verdict, Verdict::Failed { .. }), "{:?}", r.verdict);
}

#[test]
fn malformed_params_fail_instead_of_defaulting() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut spec = hypsicare_core::TestSpec::new(TestKind::GpuMooseBench, "bad");
    spec.params = serde_json::json!({"frames": "many"});
    let mut b = MooseBench::new(gpu, spec, true);
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(matches!(r.verdict, Verdict::Failed { .. }));
}

#[test]
fn cancelling_a_benchmark_interrupts_promptly_and_keeps_partial_scores() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 100_000;
    cfg.integrity_pass = false;
    let mut b = bench(&gpu, &cfg, None);
    let cancel = CancelToken::new();
    let sink = CancelOnPhase { cancel: cancel.clone(), phase: "benchmark" };
    let t0 = Instant::now();
    let r = b.run(&cancel, &sink);
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
    assert!(t0.elapsed() < Duration::from_secs(60), "took {:?}", t0.elapsed());
    assert!(r.scores.iter().any(|s| s.name == "Average FPS"), "partial scores are kept");
    // Cancelled before start.
    let c = CancelToken::new();
    c.cancel();
    let r = b.run(&c, &CollectingSink::new());
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }));
}

#[test]
fn stress_runs_until_its_limit_with_load_transitions() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig { transitions: Some(LoadTransitions { load_seconds: 0.3, idle_seconds: 0.3 }) });
    cfg.integrity_pass = false;
    let mut spec = MooseBench::spec_for(&cfg, "stress".into());
    spec.duration_limit = Some(Duration::from_millis(1300));
    let mut b = MooseBench::new(gpu, spec, true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(50));
    let sink = CollectingSink::new();
    let t0 = Instant::now();
    let r = b.run(&CancelToken::new(), &sink);
    assert_eq!(r.spec.kind, TestKind::GpuStress);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(120));
    let phases: std::collections::HashSet<String> = sink.progress_events().into_iter().map(|p| p.phase).collect();
    assert!(phases.contains("stress") && phases.contains("idle"), "{phases:?}");
    assert!(score(&r, "Frames rendered") > 3.0);
    assert!(r.notes.iter().any(|n| n.contains("idle")));
    // Frames drained when entering idle are timed too: the statistics cover every rendered frame.
    assert_eq!(score(&r, "Frames rendered") as usize, b.last_frame_times().len());
}

#[test]
fn stress_stopped_by_the_user_is_interrupted() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    let mut b = bench(&gpu, &cfg, None);
    let cancel = CancelToken::new();
    let sink = CancelOnPhase { cancel: cancel.clone(), phase: "stress" };
    let r = b.run(&cancel, &sink);
    match r.verdict {
        Verdict::Interrupted { reason } => assert_eq!(reason, "stopped by user"),
        other => panic!("{other:?}"),
    }
}

/// Flags the device as lost the moment the integrity pass starts.
struct LoseDeviceOnIntegrity {
    faults: std::sync::Arc<hypsicare_gpu::device::FaultIndicators>,
}

impl hypsicare_core::TestSink for LoseDeviceOnIntegrity {
    fn progress(&self, p: hypsicare_core::TestProgress) {
        if p.phase == "integrity pass" {
            self.faults.record_device_lost("simulated driver reset");
        }
    }
    fn mismatch(&self, _m: hypsicare_core::TestMismatch) {}
    fn note(&self, _s: String) {}
}

#[test]
fn device_loss_during_the_integrity_pass_fails_the_run() {
    let Some(g) = software_gpu() else { return };
    let mut gpu = GpuHandle::from_context(g.ctx);
    // A private indicator set so the shared device is not poisoned for other tests.
    gpu.faults = hypsicare_gpu::device::FaultIndicators::new();
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 4;
    let mut b = bench(&gpu, &cfg, None);
    let sink = LoseDeviceOnIntegrity { faults: std::sync::Arc::clone(&gpu.faults) };
    let r = b.run(&CancelToken::new(), &sink);
    assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("lost")), "{r:?}");
}

#[test]
fn absurd_or_zero_parameters_fail_cleanly_instead_of_panicking_or_passing_vacuously() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    // idle_seconds = 1e20 used to panic in Duration::from_secs_f64.
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig { transitions: Some(LoadTransitions { load_seconds: 0.05, idle_seconds: 1e20 }) });
    let mut spec = MooseBench::spec_for(&cfg, "idle".into());
    spec.duration_limit = Some(Duration::from_millis(300));
    let mut b = MooseBench::new(gpu.clone(), spec, true);
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("idle_seconds")), "{r:?}");
    // The largest accepted phase length works (idle phase is cut by the duration limit).
    cfg.stress =
        Some(StressConfig { transitions: Some(LoadTransitions { load_seconds: 0.05, idle_seconds: 86_400.0 }) });
    cfg.integrity_pass = false;
    let mut spec = MooseBench::spec_for(&cfg, "idle".into());
    spec.duration_limit = Some(Duration::from_millis(600));
    let mut b = MooseBench::new(gpu.clone(), spec, true);
    b.set_assets(shared_assets());
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    // Zero-sized integrity frame: previously "bit-identical" over zero pixels.
    let mut cfg = BenchConfig::tiny_test();
    if let Some(i) = cfg.integrity_settings.as_mut() {
        i.width = 0;
    }
    let mut b = bench(&gpu, &cfg, None);
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("integrity-pass size")), "{r:?}");
    // Zero-sized main frame.
    let mut cfg = BenchConfig::tiny_test();
    cfg.settings.height = 0;
    let mut b = bench(&gpu, &cfg, None);
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("render size")), "{r:?}");
}

struct FakeSensors;

impl hypsicare_gpu::bench::GpuTelemetry for FakeSensors {
    fn sample(&self) -> Vec<(String, f64)> {
        vec![("gpu.utilization_percent".into(), 91.0), ("gpu.temp_c".into(), 64.0)]
    }
}

#[test]
fn stress_records_sensor_readings_itself_and_says_so_when_there_is_no_source() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    cfg.integrity_pass = false;
    let mk = |gpu: &GpuHandle| {
        let mut spec = MooseBench::spec_for(&cfg, "stress".into());
        spec.duration_limit = Some(Duration::from_millis(700));
        let mut b = MooseBench::new(gpu.clone(), spec, true);
        b.set_assets(shared_assets());
        b.set_progress_interval(Duration::from_millis(40));
        b
    };
    let mut b = mk(&gpu);
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(r.notes.iter().any(|n| n.contains("No GPU sensor source")), "{:?}", r.notes);
    assert!(!r.scores.iter().any(|s| s.name.starts_with("GPU ")));
    assert!(b.last_telemetry().is_empty());
    let mut b = mk(&gpu);
    b.set_telemetry(std::sync::Arc::new(FakeSensors));
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert_eq!(score(&r, "GPU utilisation (avg)"), 91.0);
    assert_eq!(score(&r, "GPU temperature (max)"), 64.0);
    assert!(b.last_telemetry().len() >= 3);
}

struct HotSensors;

impl hypsicare_gpu::bench::GpuTelemetry for HotSensors {
    fn sample(&self) -> Vec<(String, f64)> {
        vec![("gpu.temp_c".into(), 97.0)]
    }
}

#[test]
fn bench_specs_carry_a_gpu_temperature_limit_and_stress_a_time_cap() {
    use hypsicare_gpu::bench::{DEFAULT_STRESS_MAX_DURATION, DEFAULT_TEMP_LIMIT_C};
    let stress = MooseBench::stress_spec(hypsicare_gpu::moose::settings::BenchPreset::Calf, None);
    assert_eq!(stress.kind, TestKind::GpuStress);
    assert_eq!(stress.stop.max_temp_c, Some(DEFAULT_TEMP_LIMIT_C));
    assert_eq!(stress.stop.max_duration, Some(DEFAULT_STRESS_MAX_DURATION));
    let bench = MooseBench::preset_spec(hypsicare_gpu::moose::settings::BenchPreset::Calf);
    assert_eq!(bench.stop.max_temp_c, Some(DEFAULT_TEMP_LIMIT_C));
}

#[test]
fn stress_stops_itself_when_the_gpu_sensor_exceeds_the_limit() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    cfg.integrity_pass = false;
    let spec = MooseBench::spec_for(&cfg, "hot".into());
    assert!(spec.duration_limit.is_none(), "no duration limit: only the thermal stop can end this run");
    let mut b = MooseBench::new(gpu.clone(), spec, true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(20));
    b.set_telemetry(std::sync::Arc::new(HotSensors));
    let t = Instant::now();
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(t.elapsed() < Duration::from_secs(60), "ran far too long");
    assert!(
        matches!(&r.verdict, Verdict::Interrupted { reason } if reason.contains("temperature limit exceeded")),
        "{r:?}"
    );
    // A cool sensor does not trip it (bounded by an explicit time limit here).
    let mut spec = MooseBench::spec_for(&cfg, "cool".into());
    spec.stop.max_duration = Some(Duration::from_millis(400));
    let mut b = MooseBench::new(gpu, spec, true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(20));
    b.set_telemetry(std::sync::Arc::new(FakeSensors));
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
}

#[test]
fn stress_without_a_temperature_sensor_says_the_limit_was_not_enforced() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    cfg.integrity_pass = false;
    let mut spec = MooseBench::spec_for(&cfg, "blind".into());
    spec.stop.max_duration = Some(Duration::from_millis(300));
    let mut b = MooseBench::new(gpu, spec, true);
    b.set_assets(shared_assets());
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(r.notes.iter().any(|n| n.contains("NOT enforced")), "{:?}", r.notes);
}
