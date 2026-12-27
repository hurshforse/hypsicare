//! The synthetic backend of `--demo` and the tests.
//!
//! Nothing here renders. A [`DemoBench`] is a real [`DiagnosticTest`]: the shared runner starts it on its
//! own thread, feeds it a sink and a cancel token, and records its result exactly like the GPU engine.
//! Its numbers come from a deterministic formula (clearly labelled synthetic) and its outcome depends on
//! the request, so that every verdict the view can show is reachable:
//!
//! | request | outcome |
//! |---|---|
//! | benchmark, any preset except 4K and 8K | *No errors detected*, integrity pass identical |
//! | benchmark at 3840x2160 or larger with Ultra or Extreme strands | *Could not run* (not enough video memory) |
//! | integrity pass | *Problems detected* with a **Suspected** finding (12 pixels differ) |
//! | stress | runs until stopped: *Interrupted* with partial scores |
//! | stress with load transitions | the device is lost after about a second: *Could not run* with the device-lost fault |

use super::backend::{AdapterFacts, MooseBackend, PreparedRun, RunRequest};
use super::model::Mode;
use super::tap::{RunTap, TappedTest};
use hypsicare_core::{
    CancelToken, DiagnosticTest, Missing, Reading, SCENE_REVISION_NOTE, Score, TestKind, TestProgress, TestResult,
    TestRunId, TestSink, TestSpec, Timestamp, Verdict,
};
use hypsicare_gpu::bench::{FrameStats, IntegrityReport};
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::scene::SCENE_REVISION;
use hypsicare_gpu::moose::settings::BenchPreset;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

/// The adapter name the demo reports.
pub const DEMO_ADAPTER: &str = "Demo GPU (synthetic)";

/// The synthetic backend. Remembers every request it was asked to prepare.
#[derive(Debug)]
pub struct DemoBackend {
    calls: Mutex<Vec<RunRequest>>,
    tick: Duration,
}

impl Default for DemoBackend {
    fn default() -> Self {
        Self::with_tick(Duration::from_millis(25))
    }
}

impl DemoBackend {
    /// A backend whose runs advance one step every `tick` (a benchmark has 24 steps).
    #[must_use]
    pub fn with_tick(tick: Duration) -> Self {
        Self { calls: Mutex::new(Vec::new()), tick }
    }

    /// The requests that reached [`MooseBackend::prepare`], oldest first.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn calls(&self) -> Vec<RunRequest> {
        self.calls.lock().clone()
    }
}

impl MooseBackend for DemoBackend {
    fn label(&self) -> &'static str {
        "demo"
    }

    fn synthetic(&self) -> bool {
        true
    }

    fn adapter(&self) -> Reading<AdapterFacts> {
        Reading::Value(AdapterFacts {
            name: DEMO_ADAPTER.to_string(),
            backend: "Vulkan".to_string(),
            device_type: "DiscreteGpu".to_string(),
            driver: Reading::Value("demo-driver".to_string()),
            driver_info: Reading::Value("0.0 (synthetic)".to_string()),
            api_version: Reading::Unavailable(Missing::unsupported(
                "wgpu's safe API does not expose the Vulkan API version",
            )),
            is_software: false,
        })
    }

    fn blocked(&self) -> Option<Missing> {
        None
    }

    fn prepare(&self, req: &RunRequest, tap: Arc<RunTap>) -> Result<PreparedRun, Missing> {
        self.calls.lock().push(req.clone());
        let kind = if req.mode == Mode::Stress { TestKind::GpuStress } else { TestKind::GpuMooseBench };
        let mut spec = TestSpec::new(kind, req.name.clone());
        spec.params = serde_json::to_value(&req.config).unwrap_or(serde_json::Value::Null);
        let bench = DemoBench { spec: spec.clone(), req: req.clone(), tick: self.tick };
        Ok(PreparedRun { test: Box::new(TappedTest::new(Box::new(bench), tap)), spec, preview: None })
    }
}

/// Frames per second the synthetic GPU delivers at `preset` (a rounded-looking mid-range card).
fn base_fps(preset: Option<BenchPreset>) -> f64 {
    match preset {
        Some(BenchPreset::Calf) => 214.0,
        Some(BenchPreset::Yearling) => 126.0,
        Some(BenchPreset::Bull) => 71.0,
        Some(BenchPreset::Monarch) => 33.0,
        Some(BenchPreset::Colossus) => 9.0,
        None => 96.0,
    }
}

/// Synthetic frame time in seconds of frame `i`: a slow wave, a small jitter, a hitch every 97 frames and
/// a stall every 701 frames.
fn frame_seconds(base_fps: f64, i: u64) -> f64 {
    let base = 1.0 / base_fps;
    let wave = 1.0 + 0.06 * ((i as f64) / 37.0).sin();
    let jitter = 1.0 + 0.02 * (((i * 2_654_435_761) % 1000) as f64 / 1000.0 - 0.5);
    let hitch = if i % 701 == 700 {
        3.0
    } else if i % 97 == 96 {
        1.8
    } else {
        1.0
    };
    base * wave * jitter * hitch
}

fn score(name: &str, value: f64, unit: &str, higher: bool) -> Score {
    Score { name: name.to_string(), value, unit: unit.to_string(), higher_is_better: higher }
}

fn scores_from(times: &[f64]) -> Vec<Score> {
    let Some(st) = FrameStats::from_times(times) else { return Vec::new() };
    vec![
        score("Average FPS", st.avg_fps, "fps", true),
        score("1% low FPS", st.low_1pct_fps, "fps", true),
        score("0.1% low FPS", st.low_01pct_fps, "fps", true),
        score("Average frame time", st.avg_ms, "ms", false),
        score("Worst frame time", st.worst_ms, "ms", false),
        score("Frames rendered", st.frames as f64, "frames", true),
    ]
}

/// Memory the synthetic adapter has: the demo GPU of the sampler has 12 GiB.
const DEMO_VRAM: u64 = 12 << 30;

struct DemoBench {
    spec: TestSpec,
    req: RunRequest,
    tick: Duration,
}

impl DemoBench {
    fn progress(
        &self,
        sink: &dyn TestSink,
        run: &TestRunId,
        fraction: Option<f32>,
        phase: &str,
        metrics: Vec<(&str, f64)>,
    ) {
        sink.progress(TestProgress {
            run: run.clone(),
            ts: Timestamp::now(),
            fraction,
            phase: phase.to_string(),
            errors: 0,
            metrics: metrics.into_iter().map(|(n, v)| (n.to_string(), v)).collect(),
        });
    }

    fn result(&self, run: &TestRunId, started: Timestamp, verdict: Verdict) -> TestResult {
        let mut r = TestResult::with_verdict(run.clone(), self.spec.clone(), started, Timestamp::now(), verdict);
        r.notes.push(format!("Adapter: {DEMO_ADAPTER} - synthetic run, the numbers are not measurements."));
        r.notes.push(format!("{SCENE_REVISION_NOTE}{SCENE_REVISION}"));
        r
    }

    fn integrity(&self, run: &TestRunId, r: &mut TestResult, differing: u64) {
        let rep = IntegrityReport {
            width: 480,
            height: 270,
            hash_a: 0x5eed_0000_0000_0001,
            hash_b: if differing == 0 { 0x5eed_0000_0000_0001 } else { 0x5eed_0000_0000_00f3 },
            differing_pixels: differing,
            injected: false,
            adapter: DEMO_ADAPTER.to_string(),
        };
        r.notes.push(rep.note());
        if let Some(f) = rep.to_finding(Some(run.clone())) {
            r.findings.push(f);
            if matches!(r.verdict, Verdict::CompletedNoErrors) {
                r.verdict = Verdict::ProblemsDetected { count: 1 };
            }
        }
        r.scores.push(score("Integrity pass mismatching pixels", differing as f64, "pixels", false));
    }

    /// The frame loop shared by benchmark and stress. Returns the frame times and whether it was cancelled.
    fn frames(
        &self,
        sink: &dyn TestSink,
        run: &TestRunId,
        cancel: &CancelToken,
        total: Option<u64>,
        device_lost_after: Option<u32>,
    ) -> (Vec<f64>, bool, bool) {
        let fps0 = base_fps(self.req.preset);
        let steps: u64 = 24;
        let per_step = total.map_or(120, |t| (t / steps).max(1));
        let mut times: Vec<f64> = Vec::new();
        let mut step: u32 = 0;
        loop {
            if cancel.sleep(self.tick) {
                return (times, true, false);
            }
            if let Some(n) = device_lost_after
                && step >= n
            {
                self.progress(
                    sink,
                    run,
                    None,
                    "stress",
                    vec![("faults.device_lost", 1.0), ("faults.uncaptured_errors", 2.0)],
                );
                return (times, false, true);
            }
            let done = times.len() as u64;
            let n = per_step.min(total.map_or(per_step, |t| t.saturating_sub(done)));
            let start = times.len();
            times.extend((0..n).map(|k| frame_seconds(fps0, done + k)));
            let window = &times[start..];
            let secs: f64 = window.iter().sum::<f64>().max(1e-9);
            let last = window.last().copied().unwrap_or(0.0);
            let frac = total.map(|t| (times.len() as f32 / t as f32).clamp(0.0, 1.0));
            self.progress(
                sink,
                run,
                frac,
                if total.is_some() { "benchmark" } else { "stress" },
                vec![
                    ("fps", window.len() as f64 / secs),
                    ("frame_ms", last * 1000.0),
                    ("frames", times.len() as f64),
                    ("faults.device_lost", 0.0),
                    ("faults.uncaptured_errors", 0.0),
                ],
            );
            step += 1;
            if total.is_some_and(|t| times.len() as u64 >= t) {
                return (times, false, false);
            }
            if times.len() > 400_000 {
                return (times, false, false);
            }
        }
    }
}

impl DiagnosticTest for DemoBench {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        self.progress(sink, &run, Some(0.0), "building scene", Vec::new());
        if cancel.sleep(self.tick * 2) {
            return self.result(&run, started, Verdict::Interrupted { reason: "stopped by user".into() });
        }
        let s = &self.req.config.settings;
        if self.req.mode != Mode::Integrity
            && s.width >= 3840
            && matches!(s.density, DensityPreset::Ultra | DensityPreset::Extreme)
        {
            let need = hypsicare_gpu::moose::settings::memory_budget(s).total();
            return self.result(
                &run,
                started,
                Verdict::Failed {
                    reason: format!(
                        "not enough video memory: needs about {:.1} GiB, the adapter has {:.1} GiB",
                        need as f64 / f64::from(1u32 << 30),
                        DEMO_VRAM as f64 / f64::from(1u32 << 30)
                    ),
                },
            );
        }
        match self.req.mode {
            Mode::Integrity => {
                self.progress(sink, &run, Some(0.5), "integrity pass", Vec::new());
                if cancel.sleep(self.tick * 4) {
                    return self.result(&run, started, Verdict::Interrupted { reason: "stopped by user".into() });
                }
                self.progress(sink, &run, Some(1.0), "finished", Vec::new());
                let mut r = self.result(&run, started, Verdict::CompletedNoErrors);
                self.integrity(&run, &mut r, 12);
                r
            }
            Mode::Benchmark => {
                let total = u64::from(self.req.config.frames.max(1));
                let (times, cancelled, _) = self.frames(sink, &run, cancel, Some(total), None);
                let verdict = if cancelled {
                    Verdict::Interrupted { reason: "stopped by user".into() }
                } else {
                    Verdict::CompletedNoErrors
                };
                let mut r = self.result(&run, started, verdict);
                r.scores = scores_from(&times);
                if !cancelled {
                    self.progress(sink, &run, None, "integrity pass", Vec::new());
                    self.integrity(&run, &mut r, 0);
                }
                r
            }
            Mode::Stress => {
                let lost = self.req.config.stress.and_then(|x| x.transitions).map(|_| 40);
                let (times, cancelled, device_lost) = self.frames(sink, &run, cancel, None, lost);
                let verdict = if device_lost {
                    Verdict::Failed { reason: "the GPU device was lost during the run".into() }
                } else if cancelled {
                    Verdict::Interrupted { reason: "stopped by user".into() }
                } else {
                    Verdict::CompletedNoErrors
                };
                let mut r = self.result(&run, started, verdict);
                r.scores = scores_from(&times);
                r
            }
        }
    }
}

/// Run id of [`example_result`], which no store holds.
pub const EXAMPLE_RUN: &str = "demo-example";

/// The result the idle screen of `--demo` shows before anything was run: a finished, clean *Yearling*
/// benchmark of the synthetic GPU.
#[must_use]
pub fn example_result(now_ms: i64) -> TestResult {
    let preset = Some(BenchPreset::Yearling);
    let times: Vec<f64> = (0..1800u64).map(|i| frame_seconds(base_fps(preset), i)).collect();
    let secs: f64 = times.iter().sum();
    let ended = Timestamp::new(now_ms - 12 * 60_000, 0);
    let started = Timestamp::new(ended.wall_ms - (secs * 1000.0) as i64, 0);
    let mut spec = TestSpec::new(TestKind::GpuMooseBench, "Hypsi Bench: 1080p");
    spec.params = serde_json::json!({ "preset": "Yearling" });
    let mut r =
        TestResult::with_verdict(TestRunId(EXAMPLE_RUN.into()), spec, started, ended, Verdict::CompletedNoErrors);
    r.scores = scores_from(&times);
    r.scores.push(score("Integrity pass mismatching pixels", 0.0, "pixels", false));
    r.notes.push(format!("Adapter: {DEMO_ADAPTER} - synthetic result for the demo, not a measurement."));
    r.notes.push(format!("{SCENE_REVISION_NOTE}{SCENE_REVISION}"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::moose_bench::model::UiSettings;
    use hypsicare_core::Confidence;

    struct NullSink;
    impl TestSink for NullSink {
        fn progress(&self, _: TestProgress) {}
        fn mismatch(&self, _: hypsicare_core::TestMismatch) {}
        fn note(&self, _: String) {}
    }

    fn run_with(s: &UiSettings, cancel_after: Option<Duration>) -> TestResult {
        let backend = DemoBackend::with_tick(Duration::from_millis(2));
        let req = RunRequest { mode: s.mode, config: s.to_config(1), name: s.test_name(), preset: s.reported_preset() };
        let tap = Arc::new(RunTap::new());
        let mut prepared = backend.prepare(&req, tap).expect("prepared");
        let cancel = CancelToken::new();
        if let Some(d) = cancel_after {
            let c = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(d);
                c.cancel();
            });
        }
        prepared.test.run(&cancel, &NullSink)
    }

    #[test]
    fn a_benchmark_ends_clean_with_scores_and_an_identical_integrity_pass() {
        let s = UiSettings { frames: 480, ..UiSettings::default() };
        let r = run_with(&s, None);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        let get = |n: &str| r.scores.iter().find(|x| x.name == n).map(|x| x.value);
        assert!(get("Average FPS").is_some_and(|v| v > 50.0));
        assert!(get("1% low FPS").unwrap() < get("Average FPS").unwrap());
        assert_eq!(get("Frames rendered"), Some(480.0));
        assert_eq!(get("Integrity pass mismatching pixels"), Some(0.0));
    }

    #[test]
    fn the_integrity_pass_mismatch_is_a_suspected_finding_never_verified() {
        let s = UiSettings { mode: Mode::Integrity, ..UiSettings::default() };
        let r = run_with(&s, None);
        assert_eq!(r.verdict, Verdict::ProblemsDetected { count: 1 });
        assert_eq!(r.findings.len(), 1);
        assert_eq!(r.findings[0].confidence, Confidence::Suspected);
    }

    #[test]
    fn stress_runs_until_stopped_and_keeps_partial_scores() {
        let s = UiSettings { mode: Mode::Stress, ..UiSettings::default() };
        let r = run_with(&s, Some(Duration::from_millis(150)));
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        assert!(r.scores.iter().any(|x| x.name == "Average FPS"));
    }

    #[test]
    fn stress_with_transitions_loses_the_device() {
        let s = UiSettings { mode: Mode::Stress, transitions: true, ..UiSettings::default() };
        let r = run_with(&s, None);
        match r.verdict {
            Verdict::Failed { reason } => assert!(reason.contains("device was lost")),
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn a_monarch_sized_run_does_not_fit_the_demo_adapter() {
        let mut s = UiSettings::from_preset(BenchPreset::Monarch);
        s.frames = 300;
        let r = run_with(&s, None);
        assert!(
            matches!(r.verdict, Verdict::Failed { ref reason } if reason.contains("video memory")),
            "{:?}",
            r.verdict
        );
    }

    #[test]
    fn the_synthetic_frame_times_are_deterministic_and_positive() {
        for i in 0..5000 {
            let a = frame_seconds(100.0, i);
            assert!(a.is_finite() && a > 0.0);
            assert_eq!(a, frame_seconds(100.0, i));
        }
        let ex = example_result(1_700_000_000_000);
        assert!(ex.scores.iter().any(|s| s.name == "0.1% low FPS"));
    }
}
