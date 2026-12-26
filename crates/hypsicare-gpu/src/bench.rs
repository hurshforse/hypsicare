//! Hypsi Bench as a [`DiagnosticTest`]: fixed-frame benchmark, stress mode with load transitions, and the
//! integrity pass.
//!
//! * **Benchmark**: renders `frames` frames offscreen at the preset's resolution, independent of any
//!   window or vsync. Frame time is measured to *real GPU completion*: at most two frames are in flight and
//!   each completion is observed with `Device::poll`, so a frame's time is `completion(N) - completion(N-1)`,
//!   the GPU's sustained throughput, never just CPU submit time.
//! * **Stress**: the same scene looped until cancelled or until the duration limit, optionally alternating
//!   full load and idle.
//! * **Integrity pass**: the same small frame rendered twice on fresh resources and compared bit for bit.
//!   A mismatch is a *suspected* GPU/VRAM fault: the run ends `ProblemsDetected { count: 1 }` (it ran to completion
//!   and found a problem that is not a deterministic known-answer mismatch), carries a note and a [`Finding`] with
//!   [`Confidence::Suspected`] in `TestResult::findings`, and is never `VerifiedErrors`: verified GPU errors come
//!   only from the compute and VRAM tests.

use crate::device::FaultSnapshot;
use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::moose::coat::DensityPreset;
use crate::moose::mesh::MeshQuality;
use crate::moose::render::{MooseAssets, MooseRenderer, RendererInfo, RendererOptions, RgbaFrame};
use crate::moose::scene::{SCENE_REVISION, benchmark_segments, turntable_angle};
use crate::moose::settings::{BenchPreset, LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode};
use crate::moose::view::{ViewDriver, ViewHandle};
use crate::util::wait_submission;
use hypsicare_core::{
    CancelToken, Confidence, DiagnosticTest, Evidence, FaultInjection, FaultInjector, FaultKind, Finding,
    GPU_LIMIT_NOT_ENFORCED, Novelty, SCENE_REVISION_NOTE, Score, Severity, TestKind, TestProgress, TestResult,
    TestRunId, TestSink, TestSpec, Timestamp, VIEW_MOVED_NOTE, Verdict,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// GPU temperature (degrees C) above which a Hypsi Bench run stops itself. Every spec built by
/// [`MooseBench::spec_for`] carries it in `stop.max_temp_c`; the run enforces it from its own GPU sensor, so
/// the limit holds however the test is started.
pub const DEFAULT_TEMP_LIMIT_C: f64 = 90.0;
/// Longest a stress run lasts unless the caller sets its own `duration_limit` or `stop.max_duration`.
pub const DEFAULT_STRESS_MAX_DURATION: Duration = Duration::from_secs(3600);

/// Frames kept for the percentile statistics of a stress run (older frames are dropped).
const STRESS_WINDOW: usize = 1 << 19;
/// Frames between error-scope pops.
const SCOPE_BATCH: u32 = 32;

/// Alternating load/idle phases of a stress run.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoadTransitions {
    /// Seconds of full load per cycle.
    pub load_seconds: f64,
    /// Seconds of idle per cycle.
    pub idle_seconds: f64,
}

/// What a Hypsi Bench run does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchConfig {
    /// Name of the preset the settings came from, when they came from one.
    pub preset: Option<BenchPreset>,
    /// Scene quality.
    pub settings: QualitySettings,
    /// Frames of a benchmark run (ignored in stress mode).
    pub frames: u32,
    /// Untimed frames rendered first so pipelines, caches and clocks are warm.
    pub warmup_frames: u32,
    /// `Some` selects stress mode.
    pub stress: Option<StressConfig>,
    /// Run the integrity pass after the benchmark.
    pub integrity_pass: bool,
    /// Settings of the integrity frame; `None` uses [`integrity_settings`] (480x270). Tests use a
    /// smaller frame to keep the software rasteriser fast.
    #[serde(default)]
    pub integrity_settings: Option<QualitySettings>,
    /// Threads for strand generation and meshing.
    pub gen_threads: usize,
    /// Frames allowed in flight (1 or 2).
    pub frames_in_flight: u32,
}

/// Stress-mode options.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct StressConfig {
    /// Optional alternation of load and idle.
    pub transitions: Option<LoadTransitions>,
}

/// Longest load or idle phase accepted in [`LoadTransitions`] (24 hours).
pub const MAX_PHASE_SECONDS: f64 = 86_400.0;

impl BenchConfig {
    /// Rejects configurations that cannot be run meaningfully (zero-sized targets, non-finite or absurd phase
    /// lengths).
    ///
    /// # Errors
    /// A description of the first invalid field.
    pub fn validate(&self) -> Result<(), String> {
        let check = |what: &str, s: &QualitySettings| {
            if s.width == 0 || s.height == 0 || s.shadows.resolution == 0 {
                return Err(format!(
                    "{what} must be at least 1x1 with a non-empty shadow map (got {}x{}, shadow map {})",
                    s.width, s.height, s.shadows.resolution
                ));
            }
            if !matches!(s.msaa, 1 | 2 | 4 | 8) {
                return Err(format!("{what}: MSAA x{} is not one of 1, 2, 4, 8", s.msaa));
            }
            Ok(())
        };
        check("render size", &self.settings)?;
        if let Some(i) = &self.integrity_settings {
            check("integrity-pass size", i)?;
        }
        if let Some(StressConfig { transitions: Some(t) }) = &self.stress {
            for (name, v) in [("load_seconds", t.load_seconds), ("idle_seconds", t.idle_seconds)] {
                if !v.is_finite() || v <= 0.0 || v > MAX_PHASE_SECONDS {
                    return Err(format!(
                        "{name} must be a finite number of seconds in (0, {MAX_PHASE_SECONDS}], got {v}"
                    ));
                }
            }
        }
        Ok(())
    }

    /// The standard configuration of a preset.
    #[must_use]
    pub fn preset(preset: BenchPreset) -> Self {
        Self {
            preset: Some(preset),
            settings: preset.settings(),
            frames: preset.frames(),
            warmup_frames: 60,
            stress: None,
            integrity_pass: true,
            integrity_settings: None,
            gen_threads: std::thread::available_parallelism().map_or(2, |n| n.get().min(8)),
            frames_in_flight: 2,
        }
    }

    /// A tiny configuration for tests: 320x180, few strands, 24 frames.
    #[must_use]
    pub fn tiny_test() -> Self {
        Self {
            preset: None,
            settings: QualitySettings::tiny_test(),
            frames: 24,
            warmup_frames: 2,
            stress: None,
            integrity_pass: true,
            integrity_settings: Some(QualitySettings {
                width: 160,
                height: 90,
                strand_scale: 0.05,
                shadows: ShadowSettings { resolution: 256, key_and_rims: true },
                ..integrity_settings(MeshQuality::Low)
            }),
            gen_threads: 2,
            frames_in_flight: 2,
        }
    }
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self::preset(BenchPreset::Calf)
    }
}

/// Frame-time statistics.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FrameStats {
    /// Frames measured.
    pub frames: u64,
    /// Total measured seconds.
    pub seconds: f64,
    /// `frames / seconds`.
    pub avg_fps: f64,
    /// Mean frame time in milliseconds.
    pub avg_ms: f64,
    /// Average FPS of the slowest 1 % of frames.
    pub low_1pct_fps: f64,
    /// Average FPS of the slowest 0.1 % of frames (at least one frame).
    pub low_01pct_fps: f64,
    /// 99th percentile frame time (ms), nearest rank. With fewer than 100 frames this equals the worst frame.
    pub p99_ms: f64,
    /// Slowest frame (ms).
    pub worst_ms: f64,
}

impl FrameStats {
    /// Computes the statistics of frame times in seconds. Returns `None` for an empty series or when
    /// every time is zero or not finite.
    ///
    /// "1 % low" is the average FPS over the slowest 1 % of frames (rounded up to at least one frame);
    /// "0.1 % low" likewise. This is the usual definition and unlike a percentile it responds to every
    /// slow frame in the tail.
    #[must_use]
    pub fn from_times(times: &[f64]) -> Option<Self> {
        let mut t: Vec<f64> = times.iter().copied().filter(|x| x.is_finite() && *x > 0.0).collect();
        if t.is_empty() {
            return None;
        }
        let n = t.len();
        let seconds: f64 = t.iter().sum();
        t.sort_by(|a, b| b.total_cmp(a)); // slowest first
        let tail = |fraction: f64| {
            let k = ((n as f64 * fraction).ceil() as usize).clamp(1, n);
            let mean: f64 = t[..k].iter().sum::<f64>() / k as f64;
            1.0 / mean
        };
        // Nearest-rank 99th percentile on the ascending order: rank ceil(0.99 n); `t` is slowest first, so
        // that is index n - rank.
        let p99_rank = ((n as f64 * 0.99).ceil() as usize).clamp(1, n);
        let p99_idx = n - p99_rank;
        Some(Self {
            frames: n as u64,
            seconds,
            avg_fps: n as f64 / seconds,
            avg_ms: seconds / n as f64 * 1000.0,
            low_1pct_fps: tail(0.01),
            low_01pct_fps: tail(0.001),
            p99_ms: t[p99_idx] * 1000.0,
            worst_ms: t[0] * 1000.0,
        })
    }
}

/// Source of GPU sensor readings (utilisation, temperature, clocks, power, VRAM) that this crate cannot
/// read itself because they need vendor libraries or sysfs access owned by the collector crates.
pub trait GpuTelemetry: Send + Sync {
    /// Current readings as `(metric name, value)`. Sensors that are unavailable must be omitted, never
    /// reported as 0.
    fn sample(&self) -> Vec<(String, f64)>;
}

#[derive(Debug, Default)]
struct PreviewState {
    texture: Option<wgpu::Texture>,
    frames: u64,
    size: (u32, u32),
}

/// A handle through which the application previews the latest rendered frame without readback.
///
/// The benchmark publishes its `Rgba8UnormSrgb` output texture here when the run starts and clears it
/// when the run ends (so the renderer's memory is released). The application samples the texture
/// directly, for example by registering it with egui's wgpu renderer.
#[derive(Debug, Clone, Default)]
pub struct PreviewHandle {
    state: Arc<Mutex<PreviewState>>,
    view: ViewHandle,
}

impl PreviewHandle {
    /// The current output texture, if a run is active. Re-fetch it when [`PreviewHandle::generation`]
    /// changes size.
    #[must_use]
    pub fn texture(&self) -> Option<wgpu::Texture> {
        self.state.lock().texture.clone()
    }

    /// A view of the output texture, if a run is active.
    #[must_use]
    pub fn view(&self) -> Option<wgpu::TextureView> {
        self.state.lock().texture.as_ref().map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()))
    }

    /// Frames rendered since the handle was created (monotonic; use it to detect a new frame).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.state.lock().frames
    }

    /// Size of the texture, `(0, 0)` when none.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.state.lock().size
    }

    /// Where the interface puts the user's view of the running scene. Accepts input only while the timed
    /// frames are being drawn; a run whose view was moved says so in its notes.
    #[must_use]
    pub fn controls(&self) -> ViewHandle {
        self.view.clone()
    }

    fn publish(&self, t: &wgpu::Texture, size: (u32, u32)) {
        let mut s = self.state.lock();
        s.texture = Some(t.clone());
        s.size = size;
    }

    fn frame_done(&self, frames: u64) {
        self.state.lock().frames += frames;
    }

    fn clear(&self) {
        let mut s = self.state.lock();
        s.texture = None;
        s.size = (0, 0);
    }
}

/// Result of the integrity pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityReport {
    /// Frame width.
    pub width: u32,
    /// Frame height.
    pub height: u32,
    /// Hash of the first render.
    pub hash_a: u64,
    /// Hash of the second render.
    pub hash_b: u64,
    /// Pixels that differ.
    pub differing_pixels: u64,
    /// A fault was injected into the second image (self-test).
    pub injected: bool,
    /// Adapter name, for the finding text.
    pub adapter: String,
}

impl IntegrityReport {
    /// `true` when both renders are bit-identical.
    #[must_use]
    pub fn is_match(&self) -> bool {
        self.differing_pixels == 0 && self.hash_a == self.hash_b
    }

    /// A one-line note.
    #[must_use]
    pub fn note(&self) -> String {
        if self.is_match() {
            format!(
                "Integrity pass: two {}x{} renders were bit-identical (hash {:016x}).",
                self.width, self.height, self.hash_a
            )
        } else {
            format!(
                "SUSPECTED GPU/VRAM FAULT: the integrity pass rendered the same {}x{} frame twice on the same device and {} pixels differ (hashes {:016x} vs {:016x}). \
                 This is not a verified error; repeat it and run the VRAM and GPU compute tests.",
                self.width, self.height, self.differing_pixels, self.hash_a, self.hash_b
            )
        }
    }

    /// The finding to raise for a mismatch (confidence `Suspected`), `None` when the renders match.
    #[must_use]
    pub fn to_finding(&self, run: Option<TestRunId>) -> Option<Finding> {
        if self.is_match() {
            return None;
        }
        Some(Finding {
            id: "gpu.moose.integrity_mismatch".to_string(),
            title: "Repeated GPU render produced different pixels".to_string(),
            confidence: Confidence::Suspected,
            severity: Severity::Warning,
            summary: self.note(),
            evidence: vec![Evidence {
                description: format!(
                    "Hypsi Bench integrity pass on {}: {} of {} pixels differ between two identical renders.",
                    self.adapter,
                    self.differing_pixels,
                    u64::from(self.width) * u64::from(self.height)
                ),
                events: vec![],
                metrics: vec![],
                test: run,
            }],
            missing: vec![
                "A deterministic known-answer check: only the GPU compute and VRAM tests can verify an error."
                    .to_string(),
            ],
            next_tests: vec!["GPU compute test (bit-exact)".to_string(), "VRAM test".to_string()],
            novelty: Novelty::New,
        })
    }
}

/// Settings of the integrity frame.
#[must_use]
pub fn integrity_settings(mesh: MeshQuality) -> QualitySettings {
    QualitySettings {
        width: 480,
        height: 270,
        density: DensityPreset::Low,
        strand_scale: 0.15,
        sim: SimMode::Guard,
        shadows: ShadowSettings { resolution: 512, key_and_rims: true },
        reflection: ReflectionMode::BodyAndFur,
        msaa: 4,
        lighting: LightingQuality::Standard,
        mesh,
    }
}

fn render_integrity_frame(
    gpu: &GpuHandle,
    assets: &Arc<MooseAssets>,
    s: &QualitySettings,
    threads: usize,
    cancel: &CancelToken,
) -> Result<RgbaFrame, GpuError> {
    let mut r = MooseRenderer::new(gpu, s, assets, &RendererOptions { gen_threads: threads }, Some(cancel))?;
    for f in 0..4 {
        r.render_frame_blocking(f, Some(cancel))?;
    }
    r.read_output(Some(cancel))
}

/// Renders one small fixed frame twice on freshly allocated resources and compares the images bit for
/// bit. `inject` (self-test only) corrupts one byte of the second image to prove the comparison works.
///
/// # Errors
/// GPU setup, rendering, cancellation or device-loss errors.
pub fn run_integrity_pass(
    gpu: &GpuHandle,
    assets: &Arc<MooseAssets>,
    settings: Option<&QualitySettings>,
    threads: usize,
    cancel: &CancelToken,
    inject: Option<&mut FaultInjector>,
) -> Result<IntegrityReport, GpuError> {
    let s = settings.copied().unwrap_or_else(|| integrity_settings(assets.quality));
    let a = render_integrity_frame(gpu, assets, &s, threads, cancel)?;
    let mut b = render_integrity_frame(gpu, assets, &s, threads, cancel)?;
    let mut injected = false;
    if let Some(inj) = inject
        && let Some(kind) = inj.on_op()
    {
        let i = b.rgba.len() / 2;
        match kind {
            FaultKind::BitFlip | FaultKind::WrongResult | FaultKind::ShortRead | FaultKind::ShortWrite => {
                b.rgba[i] ^= 0x10;
            }
        }
        injected = true;
    }
    Ok(IntegrityReport {
        width: a.width,
        height: a.height,
        hash_a: a.hash(),
        hash_b: b.hash(),
        differing_pixels: a.differing_pixels(&b),
        injected,
        adapter: gpu.info.as_ref().map_or_else(|| "unknown adapter".to_string(), |i| i.name.clone()),
    })
}

/// The Hypsi Bench test engine.
pub struct MooseBench {
    gpu: GpuHandle,
    spec: TestSpec,
    config: BenchConfig,
    assets: Option<Arc<MooseAssets>>,
    preview: PreviewHandle,
    telemetry: Option<Arc<dyn GpuTelemetry>>,
    injector: Option<FaultInjector>,
    injection_configured: bool,
    setup_error: Option<String>,
    progress_interval: Duration,
    /// Frame times of the last run (seconds), for the GUI's frame graph.
    last_frame_times: Vec<f32>,
    /// Info of the last renderer.
    last_info: Option<RendererInfo>,
    /// Integrity report of the last run.
    last_integrity: Option<IntegrityReport>,
    /// Sensor samples of the current/last run: `(time of sample, readings)`.
    telemetry_log: Mutex<Vec<(Instant, crate::telemetry::Readings)>>,
    /// Set by `emit` when a sensor reading exceeded the spec's temperature limit; the frame loop stops on it.
    thermal_trip: Mutex<Option<String>>,
    /// When the sensors produced a temperature during the run (the limit is only enforced then).
    temp_watch: Mutex<TempWatch>,
    /// Sensor series of the last run as `(seconds since start, readings)`.
    last_telemetry: Vec<(f64, Vec<(String, f64)>)>,
    /// The fault counts when the current run started.
    fault_base: FaultSnapshot,
}

/// A run whose temperature sensor has been silent for this long was not guarded by the temperature
/// limit. Sensor sources may hand out a cached reading for a few seconds before they go silent.
const TEMP_SILENCE_LIMIT: Duration = Duration::from_secs(3);

/// Which parts of a run the temperature limit could be checked in.
#[derive(Debug, Default)]
pub struct TempWatch {
    /// The latest finite temperature reading (moved to the start of the frame loop when one came before it).
    last: Option<Instant>,
    /// Stretches without a reading: `(last reading before, first reading after)`, the second one `None`
    /// while the sensor is still silent.
    silences: Vec<(Instant, Option<Instant>)>,
}

impl TempWatch {
    /// Scene building and warm-up take no readings, so silence is counted from the start of the frame loop and
    /// what came before it is forgotten.
    fn start_load(&mut self, now: Instant) {
        self.silences.clear();
        if self.last.is_some() {
            self.last = Some(now);
        }
    }

    /// Records one sample of the sensor. `true` when this one shows that the sensor has gone silent.
    pub fn observe(&mut self, now: Instant, has_temp: bool) -> bool {
        let open = self.silences.last_mut().filter(|s| s.1.is_none());
        if has_temp {
            if let Some(s) = open {
                s.1 = Some(now);
            }
            self.last = Some(now);
        } else if open.is_none()
            && let Some(last) = self.last
            && now.duration_since(last) >= TEMP_SILENCE_LIMIT
        {
            self.silences.push((last, None));
            return true;
        }
        false
    }

    /// The result note about the silences, if there were any; times count from `start`.
    #[must_use]
    pub fn note(&self, limit: f64, start: Instant) -> Option<String> {
        let at = |t: Instant| t.saturating_duration_since(start).as_secs_f64();
        let (from, until) = *self.silences.last()?;
        let what = match until {
            None => format!("from about {:.0} s on: the temperature sensor stopped answering", at(from)),
            Some(until) => format!(
                "from about {:.0} s to {:.0} s: the temperature sensor stopped answering and answered again later",
                at(from),
                at(until)
            ),
        };
        let earlier = match self.silences.len() - 1 {
            0 => String::new(),
            n => format!(" It had also stopped answering {} before that.", crate::util::counted(n, "time", "times")),
        };
        Some(format!("The {limit:.0} \u{b0}C {GPU_LIMIT_NOT_ENFORCED} {what}.{earlier}"))
    }
}

/// Most sensor samples kept per run (older runs of hours stay bounded).
const MAX_TELEMETRY_SAMPLES: usize = 200_000;

impl std::fmt::Debug for MooseBench {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MooseBench").field("spec", &self.spec).field("config", &self.config).finish_non_exhaustive()
    }
}

impl MooseBench {
    /// Builds the engine from a spec. `spec.params` holds a serialised [`BenchConfig`]; missing or
    /// malformed params make the run end `Failed` instead of silently using defaults. `inject_fault`
    /// is honoured only when allowed (see [`FaultInjection::from_params`]) and then corrupts the integrity
    /// pass's second image.
    #[must_use]
    pub fn new(gpu: GpuHandle, spec: TestSpec, harness_flag: bool) -> Self {
        let mut setup_error = None;
        let config = match serde_json::from_value::<BenchConfig>(spec.params.clone()) {
            Ok(c) => {
                if let Err(e) = c.validate() {
                    setup_error = Some(format!("invalid Hypsi Bench parameters: {e}"));
                }
                c
            }
            Err(e) => {
                setup_error = Some(format!("invalid Hypsi Bench parameters: {e}"));
                BenchConfig::default()
            }
        };
        let (injector, configured) = match FaultInjection::from_params(&spec.params, harness_flag) {
            Ok(Some(f)) => (Some(f.injector()), true),
            Ok(None) => (None, false),
            Err(e) => {
                setup_error = Some(e.to_string());
                (None, false)
            }
        };
        Self {
            gpu,
            spec,
            config,
            assets: None,
            preview: PreviewHandle::default(),
            telemetry: None,
            injector,
            injection_configured: configured,
            setup_error,
            progress_interval: Duration::from_millis(250),
            last_frame_times: Vec::new(),
            last_info: None,
            last_integrity: None,
            telemetry_log: Mutex::new(Vec::new()),
            thermal_trip: Mutex::new(None),
            fault_base: FaultSnapshot::default(),
            temp_watch: Mutex::new(TempWatch::default()),
            last_telemetry: Vec::new(),
        }
    }

    /// A spec for the standard benchmark of `preset`.
    #[must_use]
    pub fn preset_spec(preset: BenchPreset) -> TestSpec {
        Self::spec_for(&BenchConfig::preset(preset), format!("Hypsi Bench: {}", preset.name()))
    }

    /// A stress-mode spec for `preset` (kind `GpuStress`).
    #[must_use]
    pub fn stress_spec(preset: BenchPreset, transitions: Option<LoadTransitions>) -> TestSpec {
        let mut c = BenchConfig::preset(preset);
        c.stress = Some(StressConfig { transitions });
        c.integrity_pass = false;
        Self::spec_for(&c, format!("Hypsi Bench stress: {}", preset.name()))
    }

    /// A spec carrying an arbitrary configuration.
    #[must_use]
    pub fn spec_for(config: &BenchConfig, name: String) -> TestSpec {
        let kind = if config.stress.is_some() { TestKind::GpuStress } else { TestKind::GpuMooseBench };
        let mut s = TestSpec::new(kind, name);
        s.params = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
        // Safe by default: a GPU temperature stop on every run, and a time cap on the open-ended stress mode.
        s.stop.max_temp_c = Some(DEFAULT_TEMP_LIMIT_C);
        if config.stress.is_some() {
            s.stop.max_duration = Some(DEFAULT_STRESS_MAX_DURATION);
        }
        s
    }

    /// Supplies pre-built assets (the meshes), so repeated runs skip the CPU meshing.
    pub fn set_assets(&mut self, assets: Arc<MooseAssets>) {
        self.assets = Some(assets);
    }

    /// Supplies a sensor source that is sampled with every progress update.
    pub fn set_telemetry(&mut self, t: Arc<dyn GpuTelemetry>) {
        self.telemetry = Some(t);
    }

    /// Picks a sensor source for this adapter (sysfs for AMD/Intel/nouveau, `nvidia-smi` for the proprietary
    /// NVIDIA driver) using the real `/sys` and real processes. Returns `false` and leaves the benchmark
    /// without sensors when the adapter has no matching source (software rasterisers, unknown driver).
    pub fn enable_default_telemetry(&mut self) -> bool {
        let Some(info) = &self.gpu.info else { return false };
        match crate::telemetry::autodetect(
            info,
            hypsicare_core::SysRoot::real(),
            Arc::new(hypsicare_core::RealCommandRunner::new()),
        ) {
            Some(t) => {
                self.telemetry = Some(t);
                true
            }
            None => false,
        }
    }

    /// Sensor readings of the last run as `(seconds since the run started, readings)`, one entry per
    /// progress update that produced readings.
    #[must_use]
    pub fn last_telemetry(&self) -> &[(f64, Vec<(String, f64)>)] {
        &self.last_telemetry
    }

    /// Aggregates the sensor log into scores and notes and keeps the series for the recorder.
    fn finish_telemetry(&mut self, out: &mut Outcome, t_start: Instant) {
        let log = std::mem::take(&mut *self.telemetry_log.lock());
        self.last_telemetry =
            log.iter().map(|(at, v)| (at.saturating_duration_since(t_start).as_secs_f64(), v.clone())).collect();
        if self.telemetry.is_none() {
            if self.config.stress.is_some() {
                out.notes.push(
                    "No GPU sensor source was configured, so utilisation, temperature, clocks, power and VRAM use                      were not recorded."
                        .into(),
                );
            }
            return;
        }
        if log.is_empty() {
            out.notes.push("The GPU sensor source returned no readings (sensors unavailable on this driver).".into());
            return;
        }
        let mut names: Vec<&str> = log.iter().flat_map(|(_, v)| v.iter().map(|(n, _)| n.as_str())).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let vals: Vec<f64> =
                log.iter().flat_map(|(_, v)| v.iter().filter(|(n, _)| n == name).map(|(_, x)| *x)).collect();
            if vals.is_empty() {
                continue;
            }
            let (label, unit, higher) = telemetry_label(name);
            let avg = vals.iter().sum::<f64>() / vals.len() as f64;
            let max = vals.iter().copied().fold(f64::MIN, f64::max);
            out.scores.push(score(&format!("GPU {label} (avg)"), avg, unit, higher));
            out.scores.push(score(&format!("GPU {label} (max)"), max, unit, higher));
        }
        out.notes.push(format!("GPU sensors: {} samples recorded during the run.", log.len()));
    }

    /// Changes the progress interval (default 250 ms).
    pub fn set_progress_interval(&mut self, d: Duration) {
        self.progress_interval = d.max(Duration::from_millis(10));
    }

    /// The preview handle for the latest frame (cheap to clone, usable from the UI thread).
    #[must_use]
    pub fn preview(&self) -> PreviewHandle {
        self.preview.clone()
    }

    /// The configuration in effect.
    #[must_use]
    pub fn config(&self) -> &BenchConfig {
        &self.config
    }

    /// Per-frame times (seconds) of the last run, oldest first.
    #[must_use]
    pub fn last_frame_times(&self) -> &[f32] {
        &self.last_frame_times
    }

    /// Renderer facts of the last run.
    #[must_use]
    pub fn last_renderer_info(&self) -> Option<&RendererInfo> {
        self.last_info.as_ref()
    }

    /// Integrity report of the last run, if it ran one.
    #[must_use]
    pub fn last_integrity(&self) -> Option<&IntegrityReport> {
        self.last_integrity.as_ref()
    }

    fn emit(
        &self,
        run: &TestRunId,
        sink: &dyn TestSink,
        fraction: Option<f32>,
        phase: &str,
        errors: u64,
        mut metrics: Vec<(String, f64)>,
    ) {
        if let Some(t) = &self.telemetry {
            let sample = t.sample();
            let limit = self.spec.stop.max_temp_c.filter(|l| l.is_finite());
            let temp = sample.iter().find(|(n, _)| n == "gpu.temp_c").map(|t| t.1).filter(|t| t.is_finite());
            // A first reading that only comes once the frames are over guarded nothing, so it does not count.
            let silent = phase != "finished" && self.temp_watch.lock().observe(Instant::now(), temp.is_some());
            if let Some(limit) = limit {
                if temp.is_some_and(|t| t > limit) {
                    let mut trip = self.thermal_trip.lock();
                    if trip.is_none() {
                        *trip = temp.map(|t| {
                            format!("temperature limit exceeded: GPU at {t:.1} \u{b0}C is above {limit:.1} \u{b0}C")
                        });
                    }
                }
                if silent {
                    sink.note(format!(
                        "The GPU temperature sensor stopped answering: the {limit:.0} \u{b0}C limit is NOT being enforced."
                    ));
                }
            }
            if !sample.is_empty() {
                let mut log = self.telemetry_log.lock();
                if log.len() < MAX_TELEMETRY_SAMPLES {
                    log.push((Instant::now(), sample.clone()));
                }
            }
            metrics.extend(sample);
        }
        let f = self.gpu.faults.since(&self.fault_base);
        metrics.push(("faults.uncaptured_errors".into(), f.uncaptured_errors as f64));
        metrics.push(("faults.device_lost".into(), if f.device_lost { 1.0 } else { 0.0 }));
        sink.progress(TestProgress {
            run: run.clone(),
            ts: Timestamp::now(),
            fraction,
            phase: phase.to_string(),
            errors,
            metrics,
        });
    }
}

/// Start of the note of a run that was paused while the window's surface was configured (see
/// [`crate::device::SubmitGate`]).
pub const PAUSED_NOTE: &str = "The window was resized during the run";

/// Display label, unit and orientation of a `gpu.*` sensor metric.
fn telemetry_label(name: &str) -> (&str, &'static str, bool) {
    match name {
        "gpu.utilization_percent" => ("utilisation", "%", true),
        "gpu.mem_utilization_percent" => ("memory-controller utilisation", "%", true),
        "gpu.temp_c" => ("temperature", "C", false),
        "gpu.power_w" => ("power", "W", false),
        "gpu.core_clock_mhz" => ("core clock", "MHz", true),
        "gpu.mem_clock_mhz" => ("memory clock", "MHz", true),
        "gpu.vram_used_mib" => ("VRAM used", "MiB", false),
        "gpu.vram_total_mib" => ("VRAM total", "MiB", true),
        other => (other.strip_prefix("gpu.").unwrap_or(other), "", true),
    }
}

struct Outcome {
    verdict: Verdict,
    scores: Vec<Score>,
    notes: Vec<String>,
    findings: Vec<Finding>,
}

fn score(name: &str, value: f64, unit: &str, higher: bool) -> Score {
    Score { name: name.to_string(), value, unit: unit.to_string(), higher_is_better: higher }
}

fn map_error(e: GpuError) -> Verdict {
    match e {
        GpuError::Cancelled => Verdict::Interrupted { reason: "cancelled".into() },
        GpuError::Unsupported(r) => Verdict::Unsupported { reason: r },
        other => Verdict::Failed { reason: other.to_string() },
    }
}

impl DiagnosticTest for MooseBench {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        self.last_telemetry.clear();
        let outcome = if let Some(reason) = self.setup_error.clone() {
            Outcome { verdict: Verdict::Failed { reason }, scores: vec![], notes: vec![], findings: vec![] }
        } else {
            self.execute(&run, cancel, sink)
        };
        self.preview.clear();
        let mut result = TestResult::with_verdict(run, self.spec.clone(), started, Timestamp::now(), outcome.verdict);
        result.scores = outcome.scores;
        result.notes = outcome.notes;
        result.notes.push(format!("{SCENE_REVISION_NOTE}{SCENE_REVISION}"));
        result.findings = outcome.findings;
        if self.injection_configured {
            FaultInjection::mark_result(&mut result);
        }
        result
    }
}

impl MooseBench {
    fn execute(&mut self, run: &TestRunId, cancel: &CancelToken, sink: &dyn TestSink) -> Outcome {
        let mut out = Outcome { verdict: Verdict::CompletedNoErrors, scores: vec![], notes: vec![], findings: vec![] };
        let t_start = Instant::now();
        // Errors are this run's own: the handle can outlive many runs.
        self.fault_base = self.gpu.faults.start_run();
        self.telemetry_log.lock().clear();
        *self.thermal_trip.lock() = None;
        *self.temp_watch.lock() = TempWatch::default();
        let cfg = self.config.clone();
        let adapter = self.gpu.info.clone();
        if let Some(i) = &adapter {
            out.notes.push(format!(
                "Adapter: {} - driver {} {} ({}, {})",
                i.name, i.driver, i.driver_info, i.backend, i.device_type
            ));
            if i.is_software {
                out.notes.push("Software rasteriser: numbers are not representative of a GPU.".into());
            }
        }
        self.emit(run, sink, Some(0.0), "building scene", 0, vec![]);
        let assets = match &self.assets {
            Some(a) => Arc::clone(a),
            None => match MooseAssets::build_cancellable(cfg.settings.mesh, cfg.gen_threads, cancel) {
                Ok(a) => {
                    self.assets = Some(Arc::clone(&a));
                    a
                }
                Err(e) => {
                    out.verdict = map_error(e);
                    self.finish_telemetry(&mut out, t_start);
                    return out;
                }
            },
        };
        if cancel.is_cancelled() {
            out.verdict = Verdict::Interrupted { reason: "cancelled".into() };
            return out;
        }
        let device = self.gpu.device.clone();
        let scope_oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let scope_val = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let renderer = MooseRenderer::new(
            &self.gpu,
            &cfg.settings,
            &assets,
            &RendererOptions { gen_threads: cfg.gen_threads },
            Some(cancel),
        );
        let setup_err = pollster::block_on(scope_val.pop()).or(pollster::block_on(scope_oom.pop()));
        let mut renderer = match (renderer, setup_err) {
            (Ok(_), Some(e)) => {
                out.verdict = Verdict::Failed { reason: GpuError::from(e).to_string() };
                return out;
            }
            (Ok(r), None) => r,
            (Err(e), _) => {
                out.verdict = map_error(e);
                return out;
            }
        };
        self.last_info = Some(renderer.info().clone());
        for n in &renderer.info().notes {
            out.notes.push(n.clone());
        }
        let info = renderer.info().clone();
        let drawn = benchmark_segments(&cfg.settings);
        out.notes.push(format!(
            "Scene: {}x{}, {} strands ({} guard + {} underfur, {} simulated / {} drawn segments, underfur {} drawn), {} guide hairs, {} triangles, MSAA x{}, {} MiB GPU memory. From the benchmark's own view, barbs facing away are skipped, and guard barbs much narrower than a pixel (at low resolution) are drawn shortened.",
            cfg.settings.width,
            cfg.settings.height,
            info.strands,
            info.guard_strands,
            info.underfur_strands,
            info.segments,
            drawn.0,
            drawn.1,
            info.guides,
            info.triangles,
            info.msaa,
            info.gpu_bytes / (1024 * 1024)
        ));
        self.preview.publish(renderer.output_texture(), (cfg.settings.width, cfg.settings.height));

        // Warm-up, untimed.
        for f in 0..cfg.warmup_frames {
            if let Err(e) = renderer.render_frame_blocking(f, Some(cancel)) {
                out.verdict = map_error(e);
                return out;
            }
        }
        renderer.reset();

        let stress = cfg.stress;
        let deadline = if stress.is_some() {
            [self.spec.duration_limit, self.spec.stop.max_duration].into_iter().flatten().min()
        } else {
            None
        };
        // Input during the scene build and the warm-up is dropped.
        let view = self.preview.controls();
        view.begin();
        // One more reading before the load: a sensor read in the background may have had nothing to give when the
        // run began, and a short run takes no other reading before its frames are over.
        if let Some(t) = &self.telemetry {
            let has_temp = t.sample().iter().any(|(n, v)| n == "gpu.temp_c" && v.is_finite());
            self.temp_watch.lock().observe(Instant::now(), has_temp);
        }
        self.temp_watch.lock().start_load(Instant::now());
        let load_start = Instant::now();
        let waited_before = self.gpu.faults.gate().waited();
        let loop_result = self.frame_loop(run, cancel, sink, &mut renderer, &cfg, stress.as_ref(), deadline);
        view.end();
        let waited = self.gpu.faults.gate().waited();
        if waited.0 > waited_before.0 {
            out.notes.push(format!(
                "{PAUSED_NOTE}: frames waited {}, {:.0} ms in total. The frame rates include these pauses.",
                crate::util::counted(waited.0 - waited_before.0, "time", "times"),
                (waited.1 - waited_before.1).as_secs_f64() * 1000.0
            ));
        }
        // A silence that no progress report has seen yet (slow frames) is found here.
        // Only for a sensor that had answered: a first reading here would not have guarded anything.
        if let Some(t) = &self.telemetry
            && self.temp_watch.lock().last.is_some()
        {
            let has_temp = t.sample().iter().any(|(n, v)| n == "gpu.temp_c" && v.is_finite());
            self.temp_watch.lock().observe(Instant::now(), has_temp);
        }
        let (times, idle_seconds, frames_done, loop_error) = match loop_result {
            Ok(v) => (v.0, v.1, v.2, None),
            Err((t, idle, n, e)) => (t, idle, n, Some(e)),
        };
        self.last_frame_times = times.iter().map(|&t| t as f32).collect();
        let moved = view.moved_frames();
        if moved > 0 {
            // Counted at submission; an interrupted run can have submitted more than it saw complete.
            let total = frames_done.max(moved);
            out.notes.push(format!(
                "{VIEW_MOVED_NOTE}: {moved} of {total} frames were drawn from a view the user moved, so the frame rates are not comparable with other runs."
            ));
        }
        let faults = self.gpu.faults.since(&self.fault_base);
        if faults.device_lost || faults.uncaptured_errors > 0 {
            out.notes.push(format!(
                "GPU fault indicators: device lost = {}, uncaptured errors = {} ({} validation, {} out-of-memory). {}",
                faults.device_lost,
                faults.uncaptured_errors,
                faults.validation_errors,
                faults.out_of_memory_errors,
                faults.messages.join("; ")
            ));
        }
        match loop_error {
            Some(GpuError::Cancelled) => {
                out.verdict = Verdict::Interrupted {
                    reason: if stress.is_some() { "stopped by user".into() } else { "cancelled".into() },
                };
            }
            Some(e) => out.verdict = map_error(e),
            None => {}
        }
        let trip = self.thermal_trip.lock().clone();
        if let Some(limit) = self.spec.stop.max_temp_c.filter(|l| l.is_finite())
            && let Some(note) = self.temp_watch.lock().note(limit, load_start)
        {
            out.notes.push(note);
        }
        if let Some(reason) = trip {
            if matches!(out.verdict, Verdict::CompletedNoErrors) {
                out.verdict = Verdict::Interrupted { reason };
            }
        } else if let Some(limit) = self.spec.stop.max_temp_c.filter(|l| l.is_finite())
            && self.temp_watch.lock().last.is_none()
        {
            out.notes.push(format!(
                "The {limit:.0} \u{b0}C {GPU_LIMIT_NOT_ENFORCED}: no GPU temperature sensor was readable during this run."
            ));
        }
        if let (Some(d), None, true) =
            (deadline, self.thermal_trip.lock().as_ref(), matches!(out.verdict, Verdict::CompletedNoErrors))
        {
            out.notes.push(format!("The stress run ended at its time limit of {} s.", d.as_secs()));
        }
        if faults.device_lost {
            out.verdict = Verdict::Failed { reason: "the GPU device was lost during the run".into() };
        } else if faults.uncaptured_errors > 0 && matches!(out.verdict, Verdict::CompletedNoErrors) {
            out.verdict = Verdict::Failed {
                reason: format!(
                    "{} reported during the run; the timing is not trustworthy",
                    crate::util::counted(faults.uncaptured_errors, "GPU error was", "GPU errors were")
                ),
            };
        }
        if let Some(stats) = FrameStats::from_times(&times) {
            out.scores.push(score("Average FPS", stats.avg_fps, "fps", true));
            out.scores.push(score("1% low FPS", stats.low_1pct_fps, "fps", true));
            out.scores.push(score("0.1% low FPS", stats.low_01pct_fps, "fps", true));
            out.scores.push(score("Average frame time", stats.avg_ms, "ms", false));
            if stats.frames >= 100 {
                out.scores.push(score("99th percentile frame time", stats.p99_ms, "ms", false));
            }
            out.scores.push(score("Worst frame time", stats.worst_ms, "ms", false));
            out.scores.push(score("Frames rendered", frames_done as f64, "frames", true));
            out.notes.push(format!(
                "{} frames in {:.2} s. 1% low = average FPS of the slowest 1% of frames.{}",
                stats.frames,
                stats.seconds,
                if stress.is_some() && times.len() >= STRESS_WINDOW {
                    format!(" Statistics cover the last {STRESS_WINDOW} frames of the run.")
                } else {
                    String::new()
                }
            ));
        } else if matches!(out.verdict, Verdict::CompletedNoErrors) {
            out.verdict = Verdict::Failed { reason: "no frame was timed".into() };
        }
        if idle_seconds > 0.0 {
            out.notes.push(format!("{idle_seconds:.1} s of the run were deliberate idle phases."));
        }
        drop(renderer);

        // Integrity pass (benchmark runs only, after timing).
        if cfg.integrity_pass
            && stress.is_none()
            && !matches!(out.verdict, Verdict::Interrupted { .. } | Verdict::Failed { .. })
        {
            self.emit(run, sink, None, "integrity pass", 0, vec![]);
            match run_integrity_pass(
                &self.gpu,
                &assets,
                cfg.integrity_settings.as_ref(),
                cfg.gen_threads,
                cancel,
                self.injector.as_mut(),
            ) {
                Ok(rep) => {
                    let note = rep.note();
                    if !rep.is_match() {
                        sink.note(note.clone());
                    }
                    out.notes.push(note);
                    if let Some(f) = rep.to_finding(Some(run.clone())) {
                        out.findings.push(f);
                        // A suspected (not verified) fault is a problem, not an error against a known answer.
                        if matches!(out.verdict, Verdict::CompletedNoErrors) {
                            out.verdict = Verdict::ProblemsDetected { count: 1 };
                        }
                    }
                    out.scores.push(score(
                        "Integrity pass mismatching pixels",
                        rep.differing_pixels as f64,
                        "pixels",
                        false,
                    ));
                    self.last_integrity = Some(rep);
                }
                Err(GpuError::Cancelled) => {
                    out.verdict = Verdict::Interrupted { reason: "cancelled".into() };
                }
                Err(GpuError::DeviceLost(m)) => {
                    out.verdict =
                        Verdict::Failed { reason: format!("the GPU device was lost during the integrity pass: {m}") };
                }
                Err(e) => out.notes.push(format!("Integrity pass could not run: {e}")),
            }
            // Faults that appeared while the integrity pass ran count exactly like faults during the frame loop.
            let after = self.gpu.faults.since(&self.fault_base);
            if after.device_lost && !matches!(out.verdict, Verdict::Failed { .. }) {
                out.verdict = Verdict::Failed { reason: "the GPU device was lost during the integrity pass".into() };
            } else if after.uncaptured_errors > faults.uncaptured_errors
                && matches!(out.verdict, Verdict::CompletedNoErrors)
            {
                out.verdict = Verdict::Failed {
                    reason: format!(
                        "{} reported during the integrity pass: {}",
                        crate::util::counted(
                            after.uncaptured_errors - faults.uncaptured_errors,
                            "GPU error was",
                            "GPU errors were"
                        ),
                        after.messages.join("; ")
                    ),
                };
            }
        }
        self.finish_telemetry(&mut out, t_start);
        out
    }

    #[allow(clippy::type_complexity)]
    #[allow(clippy::too_many_arguments)]
    fn frame_loop(
        &self,
        run: &TestRunId,
        cancel: &CancelToken,
        sink: &dyn TestSink,
        renderer: &mut MooseRenderer,
        cfg: &BenchConfig,
        stress: Option<&StressConfig>,
        deadline: Option<Duration>,
    ) -> Result<(Vec<f64>, f64, u64, ()), (Vec<f64>, f64, u64, GpuError)> {
        let device = self.gpu.device.clone();
        let depth = cfg.frames_in_flight.clamp(1, 2) as usize;
        let total = if stress.is_some() { None } else { Some(cfg.frames.max(1)) };
        let mut times: VecDeque<f64> = VecDeque::new();
        let mut pending: VecDeque<wgpu::SubmissionIndex> = VecDeque::new();
        let begin = Instant::now();
        let mut last_done = begin;
        let mut next_progress = begin + self.progress_interval;
        let mut win_frames = 0u32;
        let mut win_start = begin;
        let mut frame: u32 = 0;
        let mut done: u64 = 0;
        let mut idle_total = 0.0f64;
        let mut phase_start = begin;
        let mut in_idle = false;
        let mut scopes: Option<(wgpu::ErrorScopeGuard, wgpu::ErrorScopeGuard)> = None;
        let mut last_frame_ms = 0.0f64;
        let view = self.preview.controls();
        let mut driver = ViewDriver::default();
        let mut last_view_step: Option<Instant> = None;

        macro_rules! finish {
            ($err:expr) => {{
                let t: Vec<f64> = times.iter().copied().collect();
                return Err((t, idle_total, done, $err));
            }};
        }
        let check_scopes = |scopes: &mut Option<(wgpu::ErrorScopeGuard, wgpu::ErrorScopeGuard)>| -> Option<GpuError> {
            scopes.take().and_then(|(oom, val)| {
                pollster::block_on(val.pop()).or(pollster::block_on(oom.pop())).map(GpuError::from)
            })
        };

        loop {
            if cancel.is_cancelled() {
                // Drain so no GPU work outlives the test.
                let _ = wait_submission(&device, None, None, Some(&self.gpu.faults));
                let _ = check_scopes(&mut scopes);
                finish!(GpuError::Cancelled);
            }
            if let Some(limit) = deadline
                && begin.elapsed() >= limit
            {
                break;
            }
            if self.thermal_trip.lock().is_some() {
                break;
            }
            if let Some(n) = total
                && done + pending.len() as u64 >= u64::from(n)
            {
                break;
            }
            if self.gpu.faults.is_device_lost() {
                let _ = check_scopes(&mut scopes);
                finish!(GpuError::DeviceLost(self.gpu.faults.snapshot().messages.join("; ")));
            }
            // Load / idle alternation.
            if let Some(StressConfig { transitions: Some(t) }) = stress {
                let phase_len = if in_idle { t.idle_seconds } else { t.load_seconds };
                if phase_start.elapsed().as_secs_f64() >= phase_len.max(0.05) {
                    in_idle = !in_idle;
                    phase_start = Instant::now();
                    if in_idle {
                        // Let outstanding work finish before idling.
                        while let Some(idx) = pending.pop_front() {
                            if let Err(e) = wait_submission(&device, Some(idx), Some(cancel), Some(&self.gpu.faults)) {
                                finish!(e);
                            }
                            let now = Instant::now();
                            times.push_back(now.duration_since(last_done).as_secs_f64());
                            last_done = now;
                            if times.len() > STRESS_WINDOW {
                                times.pop_front();
                            }
                            done += 1;
                            self.preview.frame_done(1);
                        }
                        last_done = Instant::now();
                    } else {
                        last_done = Instant::now();
                    }
                }
                if in_idle {
                    self.emit(run, sink, None, "idle", 0, vec![("fps".into(), 0.0)]);
                    let left = (t.idle_seconds - phase_start.elapsed().as_secs_f64()).max(0.01);
                    let slice = Duration::from_millis(100)
                        .min(Duration::try_from_secs_f64(left).unwrap_or(Duration::from_millis(100)));
                    if cancel.sleep(slice) {
                        continue;
                    }
                    idle_total += slice.as_secs_f64();
                    continue;
                }
            }

            // Wait for the window here, where a cancel and the time limit are still seen.
            let over = || cancel.is_cancelled() || deadline.is_some_and(|limit| begin.elapsed() >= limit);
            self.gpu.faults.gate().wait_unless(over);
            if over() {
                continue;
            }
            if scopes.is_none() {
                let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
                let val = device.push_error_scope(wgpu::ErrorFilter::Validation);
                scopes = Some((oom, val));
            }
            if view.epoch() != 0 {
                let now = Instant::now();
                let dt = last_view_step.replace(now).map_or(1.0 / 120.0, |t| now.duration_since(t).as_secs_f32());
                let v = driver.step(&view, turntable_angle(frame), dt);
                if v.is_some() {
                    view.count_moved_frame();
                }
                renderer.set_view(v);
            }
            let idx = renderer.render_frame(frame);
            frame = frame.wrapping_add(1);
            pending.push_back(idx);
            if frame.is_multiple_of(SCOPE_BATCH)
                && let Some(e) = check_scopes(&mut scopes)
            {
                let _ = wait_submission(&device, None, None, None);
                finish!(e);
            }
            while pending.len() >= depth {
                let Some(idx) = pending.pop_front() else { break };
                if let Err(e) = wait_submission(&device, Some(idx), Some(cancel), Some(&self.gpu.faults)) {
                    let _ = check_scopes(&mut scopes);
                    finish!(e);
                }
                let now = Instant::now();
                let dt = now.duration_since(last_done).as_secs_f64();
                last_done = now;
                last_frame_ms = dt * 1000.0;
                times.push_back(dt);
                if times.len() > STRESS_WINDOW {
                    times.pop_front();
                }
                done += 1;
                win_frames += 1;
                self.preview.frame_done(1);
            }
            let now = Instant::now();
            if now >= next_progress {
                let dt = now.duration_since(win_start).as_secs_f64().max(1e-6);
                let fps = f64::from(win_frames) / dt;
                win_frames = 0;
                win_start = now;
                next_progress = now + self.progress_interval;
                let fraction = total.map(|n| (done as f32 / n as f32).clamp(0.0, 1.0));
                self.emit(
                    run,
                    sink,
                    fraction,
                    if stress.is_some() { "stress" } else { "benchmark" },
                    0,
                    vec![("fps".into(), fps), ("frame_ms".into(), last_frame_ms), ("frames".into(), done as f64)],
                );
            }
        }
        // Drain the tail.
        while let Some(idx) = pending.pop_front() {
            if let Err(e) = wait_submission(&device, Some(idx), Some(cancel), Some(&self.gpu.faults)) {
                let _ = check_scopes(&mut scopes);
                finish!(e);
            }
            let now = Instant::now();
            let dt = now.duration_since(last_done).as_secs_f64();
            last_done = now;
            times.push_back(dt);
            if times.len() > STRESS_WINDOW {
                times.pop_front();
            }
            done += 1;
            self.preview.frame_done(1);
        }
        if let Some(e) = check_scopes(&mut scopes) {
            finish!(e);
        }
        self.emit(run, sink, total.map(|_| 1.0), "finished", 0, vec![("frames".into(), done as f64)]);
        Ok((times.into_iter().collect(), idle_total, done, ()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sensor_silent_only_before_the_load_is_not_reported() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut watch = TempWatch::default();
        watch.observe(at(0), true);
        assert!(watch.observe(at(5), false), "silent while the scene is built");
        watch.start_load(at(6));
        watch.observe(at(7), true);
        assert_eq!(watch.note(90.0, at(6)), None);
        // Silence under load still counts, from the last reading on.
        assert!(watch.observe(at(12), false));
        assert!(watch.note(90.0, at(6)).is_some_and(|n| n.contains("from about 1 s on")));
    }

    #[test]
    fn frame_stats_known_answers() {
        // 99 frames at 10 ms and one at 100 ms.
        let mut t = vec![0.010; 99];
        t.push(0.100);
        let s = FrameStats::from_times(&t).expect("stats");
        assert_eq!(s.frames, 100);
        assert!((s.seconds - 1.09).abs() < 1e-9);
        assert!((s.avg_fps - 100.0 / 1.09).abs() < 1e-6);
        // Slowest 1 % of 100 frames is exactly the one 100 ms frame.
        assert!((s.low_1pct_fps - 10.0).abs() < 1e-9);
        assert!((s.low_01pct_fps - 10.0).abs() < 1e-9);
        assert!((s.worst_ms - 100.0).abs() < 1e-9);
        // Nearest rank 99 of 100 is the second slowest frame, not the worst one.
        assert!((s.p99_ms - 10.0).abs() < 1e-9, "{}", s.p99_ms);
        // Fewer than 100 frames: the 99th percentile is the maximum.
        let s = FrameStats::from_times(&[0.01, 0.02, 0.03]).expect("stats");
        assert!((s.p99_ms - 30.0).abs() < 1e-9);
    }

    #[test]
    fn frame_stats_rejects_empty_and_garbage() {
        assert!(FrameStats::from_times(&[]).is_none());
        assert!(FrameStats::from_times(&[0.0, f64::NAN, -1.0, f64::INFINITY]).is_none());
        let s = FrameStats::from_times(&[0.016, f64::NAN, 0.016]).expect("stats");
        assert_eq!(s.frames, 2);
    }

    #[test]
    fn lows_average_the_tail() {
        // 1000 frames: 990 at 5 ms, 10 at 50 ms. 1 % low = mean of the 10 slow frames = 20 fps;
        // 0.1 % low = the single slowest = 20 fps.
        let mut t = vec![0.005; 990];
        t.extend(vec![0.050; 10]);
        let s = FrameStats::from_times(&t).expect("stats");
        assert!((s.low_1pct_fps - 20.0).abs() < 1e-9);
        assert!((s.low_01pct_fps - 20.0).abs() < 1e-9);
        assert!(s.avg_fps > 100.0);
    }

    #[test]
    fn config_round_trips_through_spec_params() {
        let c = BenchConfig::tiny_test();
        let spec = MooseBench::spec_for(&c, "t".into());
        assert_eq!(spec.kind, TestKind::GpuMooseBench);
        let back: BenchConfig = serde_json::from_value(spec.params).expect("decode");
        assert_eq!(back, c);
        let mut stress = c;
        stress.stress = Some(StressConfig::default());
        assert_eq!(MooseBench::spec_for(&stress, "s".into()).kind, TestKind::GpuStress);
    }

    #[test]
    fn integrity_finding_is_suspected_not_verified() {
        let mut rep = IntegrityReport {
            width: 4,
            height: 4,
            hash_a: 1,
            hash_b: 1,
            differing_pixels: 0,
            injected: false,
            adapter: "x".into(),
        };
        assert!(rep.to_finding(None).is_none());
        rep.hash_b = 2;
        rep.differing_pixels = 3;
        let f = rep.to_finding(None).expect("finding");
        assert_eq!(f.confidence, Confidence::Suspected);
        assert!(rep.note().contains("SUSPECTED"));
    }
}
