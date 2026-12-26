//! Hypsi Bench engine tests (benchmark, stress, integrity, cancellation) on the software adapter.

use hypsicare_core::{
    CancelToken, CollectingSink, DiagnosticTest, TestKind, TestResult, VIEW_MOVED_NOTE, Verdict,
    testing::{FAULT_INJECTION_NOTE, FAULT_INJECTION_PARAM},
};
use hypsicare_gpu::bench::{BenchConfig, LoadTransitions, MooseBench, StressConfig};
use hypsicare_gpu::device::GpuHandle;
use hypsicare_gpu::moose::view::{ViewHandle, ViewTarget};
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
    // long enough for load, idle and load again where one frame takes a second (software drawing on a busy computer)
    spec.duration_limit = Some(Duration::from_secs(4));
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
    let frames = score(&r, "Frames rendered");
    assert!(frames >= 2.0, "{frames} frames");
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

// ---- The user's view ----

/// Moves the view from every progress update that `when` accepts (phase, finished frames), and can cancel then.
struct TouchView {
    view: ViewHandle,
    when: fn(&str, f64) -> bool,
    cancel: Option<CancelToken>,
    touches: std::sync::atomic::AtomicU32,
}

impl hypsicare_core::TestSink for TouchView {
    fn progress(&self, p: hypsicare_core::TestProgress) {
        let frames = p.metrics.iter().find(|(k, _)| k == "frames").map_or(0.0, |(_, v)| *v);
        if (self.when)(&p.phase, frames) {
            let n = self.touches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.view.set(ViewTarget { yaw: 0.5 + n as f32 * 0.01, ..ViewTarget::default() });
            if let Some(c) = &self.cancel
                && self.view.moved()
            {
                c.cancel();
            }
        }
    }
    fn mismatch(&self, _m: hypsicare_core::TestMismatch) {}
    fn note(&self, _s: String) {}
}

fn moved_notes(r: &hypsicare_core::TestResult) -> Vec<&String> {
    r.notes.iter().filter(|n| n.starts_with(VIEW_MOVED_NOTE)).collect()
}

#[test]
fn a_view_moved_during_the_timed_frames_is_noted_once() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 48;
    let mut b = bench(&gpu, &cfg, None);
    let view = b.preview().controls();
    let sink = TouchView {
        view: view.clone(),
        when: |phase, frames| phase == "benchmark" && frames >= 2.0,
        cancel: None,
        touches: Default::default(),
    };
    let r = b.run(&CancelToken::new(), &sink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert_eq!(score(&r, "Frames rendered") as u32, 48);
    let notes = moved_notes(&r);
    assert_eq!(notes.len(), 1, "{:?}", r.notes);
    assert!(notes[0].contains(&format!("{} of 48 frames", view.moved_frames())), "{}", notes[0]);
    assert!(view.moved() && view.moved_frames() <= 48 && !view.accepting());
    assert!(hypsicare_core::view_was_moved(&r.notes));

    // The same engine run again starts untouched.
    let again = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(moved_notes(&again).is_empty(), "{:?}", again.notes);
    assert!(!view.moved());
}

#[test]
fn an_interrupted_run_with_a_moved_view_still_says_so() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    let mut b = bench(&gpu, &cfg, None);
    let cancel = CancelToken::new();
    let sink = TouchView {
        view: b.preview().controls(),
        when: |phase, frames| phase == "stress" && frames >= 2.0,
        cancel: Some(cancel.clone()),
        touches: Default::default(),
    };
    let r = b.run(&cancel, &sink);
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
    assert_eq!(moved_notes(&r).len(), 1, "{:?}", r.notes);
}

#[test]
fn input_before_and_after_the_timed_frames_is_dropped() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let cfg = BenchConfig::tiny_test();
    let mut b = bench(&gpu, &cfg, None);
    let view = b.preview().controls();
    let sink = TouchView {
        view: view.clone(),
        when: |phase, _| phase == "building scene" || phase == "integrity pass",
        cancel: None,
        touches: Default::default(),
    };
    let r = b.run(&CancelToken::new(), &sink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert!(sink.touches.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    assert!(moved_notes(&r).is_empty(), "{:?}", r.notes);
    assert_eq!(view.epoch(), 0);
}

/// Answers as `script(call number, seconds since the second call)` says. The first call is made before the
/// scene is built, the second one is the first from the frame loop.
struct ScriptedSensor {
    state: std::sync::Mutex<(usize, Option<Instant>)>,
    script: fn(usize, f64) -> bool,
}

impl hypsicare_gpu::bench::GpuTelemetry for ScriptedSensor {
    fn sample(&self) -> Vec<(String, f64)> {
        let mut s = self.state.lock().expect("sensor state");
        let call = s.0;
        s.0 += 1;
        if call == 1 {
            s.1 = Some(Instant::now());
        }
        let secs = s.1.map_or(0.0, |t| t.elapsed().as_secs_f64());
        if (self.script)(call, secs) { vec![("gpu.temp_c".into(), 60.0)] } else { vec![] }
    }
}

/// The result of a stress run of `seconds` whose temperature sensor follows `script`, and the live notes.
fn stress_with_sensor(seconds: u64, script: fn(usize, f64) -> bool) -> Option<(TestResult, Vec<String>)> {
    let g = software_gpu()?;
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    cfg.integrity_pass = false;
    let mut spec = MooseBench::spec_for(&cfg, "sensor".into());
    spec.stop.max_duration = Some(Duration::from_secs(seconds));
    let mut b = MooseBench::new(gpu, spec, true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(50));
    b.set_telemetry(std::sync::Arc::new(ScriptedSensor { state: Default::default(), script }));
    let sink = CollectingSink::new();
    let r = b.run(&CancelToken::new(), &sink);
    Some((r, sink.notes()))
}

fn limit_notes(notes: &[String]) -> Vec<&String> {
    notes.iter().filter(|n| n.contains("NOT enforced")).collect()
}

#[test]
fn stress_says_when_the_temperature_sensor_stops_answering() {
    // One reading only, taken before the load starts.
    let Some((r, live)) = stress_with_sensor(5, |call, _| call == 0) else { return };
    let notes = limit_notes(&r.notes);
    assert!(notes.len() == 1 && notes[0].contains("from about 0 s"), "{:?}", r.notes);
    assert!(live.iter().any(|n| n.contains("stopped answering")), "{live:?}");
    // The limit only reports; the run itself goes on to its time limit.
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    // Readings for a while under load, then nothing.
    let Some((r, _)) = stress_with_sensor(6, |_, secs| secs < 1.5) else { return };
    let notes = limit_notes(&r.notes);
    assert!(notes.len() == 1 && notes[0].contains("s on"), "{:?}", r.notes);
    assert!(!notes[0].contains("from about 0 s"), "{notes:?}");
}

#[test]
fn stress_says_when_the_temperature_sensor_was_away_for_a_while() {
    let Some((r, _)) = stress_with_sensor(7, |_, secs| !(0.5..5.0).contains(&secs)) else { return };
    let notes = limit_notes(&r.notes);
    assert!(notes.len() == 1 && notes[0].contains("answered again"), "{:?}", r.notes);
}

#[test]
fn stress_with_a_working_sensor_reports_no_gap() {
    let Some((r, live)) = stress_with_sensor(5, |_, _| true) else { return };
    assert!(limit_notes(&r.notes).is_empty() && live.is_empty(), "{:?} {live:?}", r.notes);
}

#[test]
fn a_timed_benchmark_without_a_temperature_sensor_says_the_limit_was_not_enforced() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.integrity_pass = false;
    let r = bench(&gpu, &cfg, None).run(&CancelToken::new(), &CollectingSink::new());
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    let notes = limit_notes(&r.notes);
    assert!(notes.len() == 1 && notes[0].contains("no GPU temperature sensor was readable"), "{:?}", r.notes);
    // A sensor that only answers once the frames are over guarded none of them.
    let mut b = bench(&gpu, &cfg, None);
    b.set_progress_interval(Duration::from_secs(600));
    // calls 0 and 1 are before the frames; the next one comes after them
    let script: fn(usize, f64) -> bool = |call, _| call > 1;
    b.set_telemetry(std::sync::Arc::new(ScriptedSensor { state: Default::default(), script }));
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert_eq!(limit_notes(&r.notes).len(), 1, "{:?}", r.notes);
    // one with nothing to give at the very start, read again before the frames, did guard them
    let mut b = bench(&gpu, &cfg, None);
    b.set_progress_interval(Duration::from_secs(600));
    let script: fn(usize, f64) -> bool = |call, _| call > 0;
    b.set_telemetry(std::sync::Arc::new(ScriptedSensor { state: Default::default(), script }));
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(limit_notes(&r.notes).is_empty(), "{:?}", r.notes);
    // one that answers throughout leaves no note
    let mut b = bench(&gpu, &cfg, None);
    b.set_telemetry(std::sync::Arc::new(FakeSensors));
    let r = b.run(&CancelToken::new(), &CollectingSink::new());
    assert!(limit_notes(&r.notes).is_empty(), "{:?}", r.notes);
}

/// Holds the gate for good at the first progress report of `phase`, and notes when.
struct HoldAt<'a> {
    gate: &'a hypsicare_gpu::device::SubmitGate,
    phase: &'static str,
    since: std::sync::OnceLock<Instant>,
}

impl hypsicare_core::TestSink for HoldAt<'_> {
    fn progress(&self, p: hypsicare_core::TestProgress) {
        if p.phase == self.phase {
            self.since.get_or_init(|| {
                self.gate.hold(Duration::from_secs(60));
                Instant::now()
            });
        }
    }
    fn mismatch(&self, _m: hypsicare_core::TestMismatch) {}
    fn note(&self, _s: String) {}
}

/// Runs `cfg` with the gate held for good from `phase` on, as by a window that stopped drawing, and cancels
/// `cancel_after` later. The result, and how long the run went on after the cancel (without one: the hold).
fn run_held(cfg: &BenchConfig, phase: &'static str, cancel_after: Option<Duration>) -> Option<(TestResult, Duration)> {
    let g = software_gpu()?;
    let mut gpu = GpuHandle::from_context(g.ctx);
    gpu.faults = hypsicare_gpu::device::FaultIndicators::new();
    let mut spec = MooseBench::spec_for(cfg, "held".into());
    if cfg.stress.is_some() {
        spec.duration_limit = Some(Duration::from_secs(2));
    }
    let mut b = MooseBench::new(gpu.clone(), spec, true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(50));
    let cancel = CancelToken::new();
    let sink = HoldAt { gate: gpu.faults.gate(), phase, since: Default::default() };
    Some(std::thread::scope(|s| {
        let run = s.spawn(|| b.run(&cancel, &sink));
        let t = Instant::now();
        while sink.since.get().is_none() && !run.is_finished() && t.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut from = *sink.since.get().expect("the phase was reported");
        if let Some(after) = cancel_after {
            std::thread::sleep(after);
            from = Instant::now();
            cancel.cancel();
        }
        let r = run.join().expect("run");
        (r, from.elapsed())
    }))
}

#[test]
fn a_held_run_sees_a_cancel_and_its_time_limit_at_once() {
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    cfg.integrity_pass = false;
    let Some((r, after)) = run_held(&cfg, "stress", Some(Duration::from_millis(500))) else { return };
    assert!(after < Duration::from_secs(10), "{after:?} {r:?}");
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
    // the time limit of 2 s, with nobody cancelling
    let Some((r, after)) = run_held(&cfg, "stress", None) else { return };
    assert!(after < Duration::from_secs(20), "{after:?} {r:?}");
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
}

#[test]
fn a_held_integrity_pass_sees_a_cancel() {
    let cfg = BenchConfig::tiny_test();
    // long enough for the pass to have built its renderer and be waiting at the gate
    let Some((r, after)) = run_held(&cfg, "integrity pass", Some(Duration::from_secs(5))) else { return };
    assert!(after < Duration::from_secs(10), "{after:?} {r:?}");
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
}

#[test]
fn every_result_records_the_scene_revision_even_one_stopped_while_building() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let cfg = BenchConfig::tiny_test();
    let revision = Some(hypsicare_gpu::moose::scene::SCENE_REVISION);
    let done = bench(&gpu, &cfg, None).run(&CancelToken::new(), &CollectingSink::new());
    assert_eq!(hypsicare_core::scene_revision(&done.notes), revision, "{:?}", done.notes);
    let cancel = CancelToken::new();
    cancel.cancel();
    let stopped = bench(&gpu, &cfg, None).run(&cancel, &CollectingSink::new());
    assert!(matches!(stopped.verdict, Verdict::Interrupted { .. }), "{stopped:?}");
    assert_eq!(hypsicare_core::scene_revision(&stopped.notes), revision, "{:?}", stopped.notes);
}

fn fake_error() -> wgpu::Error {
    let description = "recorded by the test".to_string();
    wgpu::Error::Validation { source: Box::new(std::io::Error::other("x")), description }
}

/// Records an error at the first progress report of the timed frames.
struct FaultDuringRun<'a> {
    faults: &'a hypsicare_gpu::device::FaultIndicators,
    done: std::sync::atomic::AtomicBool,
}

impl hypsicare_core::TestSink for FaultDuringRun<'_> {
    fn progress(&self, p: hypsicare_core::TestProgress) {
        if p.phase == "finished" && !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.faults.record_error(&fake_error());
        }
    }
    fn mismatch(&self, _m: hypsicare_core::TestMismatch) {}
    fn note(&self, _s: String) {}
}

#[test]
fn gpu_errors_belong_to_the_run_they_happened_in() {
    let Some(g) = software_gpu() else { return };
    let mut gpu = GpuHandle::from_context(g.ctx);
    gpu.faults = hypsicare_gpu::device::FaultIndicators::new();
    let mut b = bench(&gpu, &BenchConfig::tiny_test(), None);
    // more than the message list holds, before any run
    for _ in 0..20 {
        gpu.faults.record_error(&fake_error());
    }
    let sink = CollectingSink::new();
    let r = b.run(&CancelToken::new(), &sink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert_eq!(score(&r, "Integrity pass mismatching pixels"), 0.0);
    assert!(!r.notes.iter().any(|n| n.contains("fault indicators")), "{:?}", r.notes);
    let live = sink.progress_events();
    let errors = live.iter().flat_map(|p| &p.metrics).filter(|(k, _)| k == "faults.uncaptured_errors");
    assert!(errors.map(|(_, v)| *v).all(|v| v == 0.0));
    // one of its own still fails a run, with its message
    let sink = FaultDuringRun { faults: &gpu.faults, done: Default::default() };
    let r = b.run(&CancelToken::new(), &sink);
    assert!(
        matches!(&r.verdict, Verdict::Failed { reason } if reason.starts_with("1 GPU error was reported")),
        "{r:?}"
    );
    assert!(r.notes.iter().any(|n| n.contains("uncaptured errors = 1") && n.contains("recorded by the test")), "{r:?}");
}

#[test]
fn nothing_is_submitted_while_the_window_holds_the_run_back() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut gpu = gpu;
    gpu.faults = hypsicare_gpu::device::FaultIndicators::new();
    let mut cfg = BenchConfig::tiny_test();
    cfg.stress = Some(StressConfig::default());
    cfg.integrity_pass = false;
    let mut b = bench(&gpu, &cfg, None);
    let cancel = CancelToken::new();
    let frames = std::sync::atomic::AtomicU64::new(0);
    struct Count<'a>(&'a std::sync::atomic::AtomicU64);
    impl hypsicare_core::TestSink for Count<'_> {
        fn progress(&self, p: hypsicare_core::TestProgress) {
            if let Some((_, v)) = p.metrics.iter().find(|(k, _)| k == "frames") {
                self.0.store(*v as u64, std::sync::atomic::Ordering::SeqCst);
            }
        }
        fn mismatch(&self, _m: hypsicare_core::TestMismatch) {}
        fn note(&self, _s: String) {}
    }
    let done = || frames.load(std::sync::atomic::Ordering::SeqCst);
    let mut submitted_meanwhile = Vec::new();
    let r = std::thread::scope(|s| {
        let run = s.spawn(|| b.run(&cancel, &Count(&frames)));
        let t = Instant::now();
        while done() < 2 && t.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(5));
        }
        // judged after the run is cancelled: a panic in here would leave it running
        for _ in 0..20 {
            gpu.faults.gate().hold(Duration::from_secs(30));
            // what wgpu does to configure a surface: wait, then find the queue still empty
            let waited = gpu.device.poll(wgpu::PollType::wait_indefinitely()).expect("wait");
            std::thread::sleep(Duration::from_millis(5));
            let after = gpu.device.poll(wgpu::PollType::Poll).expect("poll");
            gpu.faults.gate().release();
            if !(waited.wait_finished() && after.is_queue_empty()) {
                submitted_meanwhile.push((waited, after));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        cancel.cancel();
        run.join().expect("run")
    });
    assert!(submitted_meanwhile.is_empty(), "{submitted_meanwhile:?}");
    assert!(gpu.faults.gate().waited().0 > 0);
    assert!(r.notes.iter().any(|n| n.contains("resized during the run")), "{:?}", r.notes);
}
