//! VRAM test (`TestKind::Vram`).
//!
//! Allocates storage buffers ("chunks") up to a budget, stopping gracefully at the first allocation
//! failure (checked with error scopes), then:
//!
//! 1. writes and verifies deterministic patterns on the GPU (zeros, ones, `0xAA..`, `0x55..`,
//!    checkerboard, address-in-address, seeded random, walking ones, and a parallel
//!    inversion test run in both thread orders). The expected word is a pure function of its index, so no reference copy
//!    occupies memory: the entire budget is test memory;
//! 2. copies every chunk to its neighbour with the copy engine and verifies the destination;
//! 3. round-trips a texture (buffer -> `R32Uint` texture -> buffer) to exercise texture memory;
//! 4. uploads host data, reads it back and compares on the CPU (PCIe round trip).
//!
//! Mismatches are counted on the GPU (atomic counter, first-mismatch records) and reported with the
//! chunk and byte offset. Coverage reports tested bytes against the requested budget and, when the
//! caller knows the adapter's VRAM size (wgpu does not report it), against that.
//! Memory held by the driver, compositor and other processes cannot be tested; the coverage note says so.

use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::util::{read_buffer, shader_module, wait_submission, with_error_scope};
use crate::verify::dispatch_2d;
use hypsicare_core::{
    CancelToken, Coverage, DiagnosticTest, FaultInjection, FaultInjector, Missing, Reading, Score, TestKind,
    TestMismatch, TestProgress, TestResult, TestRunId, TestSink, TestSpec, Timestamp, Unavailable, Verdict,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use wgpu::util::DeviceExt;

const MIB: u64 = 1024 * 1024;
const RESULT_BYTES: u64 = 16 + 16 * 16;

/// A data pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VramPattern {
    /// All bits 0.
    Zeros,
    /// All bits 1.
    Ones,
    /// `0xAAAAAAAA`.
    AltAa,
    /// `0x55555555`.
    Alt55,
    /// Neighbouring words and rows alternate between `0xAA..` and `0x55..`.
    Checkerboard,
    /// Each word holds its own index.
    Address,
    /// Seeded pseudo-random words.
    Random,
    /// One walking bit per word.
    WalkingOnes,
    /// Fill, invert every word twice in two parallel dispatches (the second maps threads to words in
    /// reverse), then verify. A parallel inversion test, not an address-ordered march: within a dispatch
    /// the GPU gives no ordering guarantee between words.
    MovingInversions,
}

impl VramPattern {
    /// Every pattern, in the order the test runs them.
    pub const ALL: [Self; 9] = [
        Self::Zeros,
        Self::Ones,
        Self::AltAa,
        Self::Alt55,
        Self::Checkerboard,
        Self::Address,
        Self::Random,
        Self::WalkingOnes,
        Self::MovingInversions,
    ];

    fn shader_id(self) -> u32 {
        match self {
            Self::Zeros => 0,
            Self::Ones => 1,
            Self::AltAa => 2,
            Self::Alt55 => 3,
            Self::Checkerboard => 4,
            Self::Address => 5,
            Self::Random | Self::MovingInversions => 6,
            Self::WalkingOnes => 7,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Zeros => "zeros",
            Self::Ones => "ones",
            Self::AltAa => "0xAA",
            Self::Alt55 => "0x55",
            Self::Checkerboard => "checkerboard",
            Self::Address => "address",
            Self::Random => "random",
            Self::WalkingOnes => "walking-ones",
            Self::MovingInversions => "parallel-inversions",
        }
    }
}

/// Parameters, read from `TestSpec::params`; missing keys take the defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VramParams {
    /// Bytes to test. `None` = auto: probe up to `auto_cap_bytes` (and 80 % of `vram_total_bytes` if known).
    pub budget_bytes: Option<u64>,
    /// Upper bound for the automatic budget.
    pub auto_cap_bytes: u64,
    /// Adapter VRAM size when the caller knows it (from NVML or sysfs). wgpu does not report it.
    pub vram_total_bytes: Option<u64>,
    /// Size of one allocation. Clamped to device limits.
    pub chunk_bytes: u64,
    /// Patterns to run (default: all).
    pub patterns: Vec<VramPattern>,
    /// Repeat the whole pattern set this many times (the random seed changes each pass).
    pub passes: u32,
    /// Base seed of the random pattern.
    pub seed: u32,
    /// Bytes per host round trip (0 disables the round-trip phase).
    pub roundtrip_bytes: u64,
    /// Number of host round trips per pass.
    pub roundtrips: u32,
    /// Test hook: behave as if the driver refused the allocation after this many chunks (exercises
    /// the graceful-stop path without exhausting the machine's memory).
    pub simulate_alloc_failure_after_chunks: Option<u32>,
}

impl Default for VramParams {
    fn default() -> Self {
        Self {
            budget_bytes: None,
            auto_cap_bytes: 1024 * MIB,
            vram_total_bytes: None,
            chunk_bytes: 64 * MIB,
            patterns: VramPattern::ALL.to_vec(),
            passes: 1,
            seed: 0x4d4f_4f53,
            roundtrip_bytes: 4 * MIB,
            roundtrips: 2,
            simulate_alloc_failure_after_chunks: None,
        }
    }
}

impl VramParams {
    /// Rejects parameter sets that cannot produce a meaningful test (an empty pattern list would
    /// otherwise "pass" without verifying anything).
    ///
    /// # Errors
    /// A description of the first invalid field.
    pub fn validate(&self) -> Result<(), String> {
        if self.patterns.is_empty() {
            return Err("`patterns` must list at least one pattern".into());
        }
        if self.budget_bytes == Some(0) {
            return Err("`budget_bytes` must be greater than zero".into());
        }
        Ok(())
    }
}

struct Chunk {
    buffer: wgpu::Buffer,
    bytes: u64,
    base_word: u64,
}

struct Kernels {
    layout: wgpu::BindGroupLayout,
    fill: wgpu::ComputePipeline,
    check: wgpu::ComputePipeline,
    flip: wgpu::ComputePipeline,
}

fn build_kernels(device: &wgpu::Device) -> Result<Kernels, GpuError> {
    let module = shader_module(device, "vram pattern", include_str!("../shaders/vram_pattern.wgsl"))?;
    let (k, err) = with_error_scope(device, || {
        let entry = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer { ty, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let rw = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vram bgl"),
            entries: &[entry(0, wgpu::BufferBindingType::Uniform), entry(1, rw), entry(2, rw)],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vram pl"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let mk = |ep: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(ep),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(ep),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        Kernels { fill: mk("fill_main"), check: mk("check_main"), flip: mk("flip_check_main"), layout }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(k),
    }
}

#[derive(Clone, Copy)]
enum Op {
    Fill,
    Check,
    Flip,
}

#[derive(Debug, Default, Clone)]
struct StepReport {
    count: u64,
    samples: Vec<(u64, u32, u32)>,
}

/// The VRAM test engine.
pub struct VramTest {
    gpu: GpuHandle,
    spec: TestSpec,
    params: VramParams,
    injector: Option<FaultInjector>,
    injection_configured: bool,
    setup_error: Option<String>,
}

impl std::fmt::Debug for VramTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VramTest").field("spec", &self.spec).field("params", &self.params).finish_non_exhaustive()
    }
}

struct Run<'a> {
    t: &'a mut VramTest,
    cancel: &'a CancelToken,
    sink: &'a dyn TestSink,
    run: TestRunId,
    kernels: Kernels,
    result_buf: wgpu::Buffer,
    chunks: Vec<Chunk>,
    t0: Instant,
    mismatch_words: u64,
    mismatches: Vec<TestMismatch>,
    first_error: Option<Duration>,
    bytes_pattern: u64,
    time_pattern: Duration,
    bytes_copy: u64,
    time_copy: Duration,
    bytes_up: u64,
    time_up: Duration,
    bytes_down: u64,
    time_down: Duration,
    notes: Vec<String>,
    total_steps: u64,
    done_steps: u64,
    last_progress: Instant,
    /// Bytes of each chunk that a verification step has covered at least once.
    verified: Vec<u64>,
    /// A stop condition (duration, error limit) ended the run before every phase ran.
    stopped: bool,
    /// Every planned pass, pattern and phase ran to its end (set once, at the end of `phases`).
    complete: bool,
}

const MAX_REPORTED: usize = 32;

impl VramTest {
    /// Builds the test from a spec. An `inject_fault` entry in `spec.params` is honoured only when
    /// `harness_flag` is true or `HYPSICARE_ALLOW_FAULT_INJECTION=1`; otherwise the run ends `Failed`.
    /// Every injection kind corrupts exactly one word of one chunk between write and verify.
    #[must_use]
    pub fn new(gpu: GpuHandle, spec: TestSpec, harness_flag: bool) -> Self {
        let mut setup_error = None;
        let params = match crate::util::parse_params_strict::<VramParams>(&spec.params) {
            Ok(p) => match p.validate() {
                Ok(()) => p,
                Err(e) => {
                    setup_error = Some(format!("invalid VRAM parameters: {e}"));
                    p
                }
            },
            Err(e) => {
                setup_error = Some(format!("invalid VRAM parameters: {e}"));
                VramParams::default()
            }
        };
        let (injector, configured) = match FaultInjection::from_params(&spec.params, harness_flag) {
            Ok(Some(f)) => (Some(f.injector()), true),
            Ok(None) => (None, false),
            Err(e) => {
                setup_error.get_or_insert_with(|| e.to_string());
                (None, false)
            }
        };
        // The simulation hook is a test hook like fault injection: it needs the same gate and is marked the same way.
        let mut configured = configured;
        if params.simulate_alloc_failure_after_chunks.is_some() {
            if FaultInjection::allowed(harness_flag) {
                configured = true;
            } else {
                setup_error.get_or_insert_with(|| {
                    "simulate_alloc_failure_after_chunks is a test hook and needs the fault-injection gate".to_owned()
                });
            }
        }
        Self { gpu, spec, params, injector, injection_configured: configured, setup_error }
    }

    /// A spec that tests `budget_bytes` (or auto when `None`).
    #[must_use]
    pub fn default_spec(budget_bytes: Option<u64>) -> TestSpec {
        let p = VramParams { budget_bytes, ..VramParams::default() };
        let mut s = TestSpec::new(TestKind::Vram, "VRAM test");
        s.params = serde_json::to_value(p).unwrap_or(serde_json::Value::Null);
        s
    }

    fn resolve_budget(&self) -> u64 {
        let p = &self.params;
        match p.budget_bytes {
            Some(b) => b,
            None => {
                let from_vram = p.vram_total_bytes.map(|v| v / 5 * 4);
                from_vram.map_or(p.auto_cap_bytes, |v| v.min(p.auto_cap_bytes))
            }
        }
    }
}

impl DiagnosticTest for VramTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        let budget = self.resolve_budget();
        let mut result =
            TestResult::with_verdict(run.clone(), self.spec.clone(), started, started, Verdict::CompletedNoErrors);
        if let Some(reason) = self.setup_error.clone() {
            result.verdict = Verdict::Failed { reason };
        } else {
            self.execute(run, cancel, sink, budget, &mut result);
        }
        result.ended = Timestamp::now();
        if self.injection_configured {
            FaultInjection::mark_result(&mut result);
        }
        result
    }
}

impl VramTest {
    fn execute(
        &mut self,
        run: TestRunId,
        cancel: &CancelToken,
        sink: &dyn TestSink,
        budget: u64,
        result: &mut TestResult,
    ) {
        let device = self.gpu.device.clone();
        let kernels = match build_kernels(&device) {
            Ok(k) => k,
            Err(e) => {
                result.verdict = Verdict::Failed { reason: e.to_string() };
                return;
            }
        };
        let limits = device.limits();
        let max_chunk =
            limits.max_storage_buffer_binding_size.min(limits.max_buffer_size).min(u64::from(u32::MAX) / 2) / 256 * 256;
        let chunk_bytes = (self.params.chunk_bytes.max(1024) / 256 * 256).min(max_chunk).max(1024);
        // Allocate chunks until the budget is met or the driver says no.
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut allocated = 0u64;
        let mut notes: Vec<String> = Vec::new();
        let mut alloc_failure: Option<String> = None;
        while allocated < budget {
            if cancel.is_cancelled() {
                result.verdict = Verdict::Interrupted { reason: "cancelled during allocation".into() };
                result.notes = notes;
                return;
            }
            let remaining = budget - allocated;
            let size = if remaining >= chunk_bytes { chunk_bytes } else { remaining.div_ceil(256).max(4) * 256 };
            if self.params.simulate_alloc_failure_after_chunks.is_some_and(|n| chunks.len() >= n as usize) {
                alloc_failure = Some("simulated allocation failure (test hook)".to_string());
                break;
            }
            let (buf, err) = with_error_scope(&device, || {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("vram chunk"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            });
            if let Some(e) = err {
                alloc_failure = Some(e.to_string());
                break;
            }
            // Word indices are u32 in the shaders: stop before overflowing them.
            let base_word = allocated / 4;
            if base_word + size / 4 > u64::from(u32::MAX) {
                notes.push("stopped at 16 GiB: the pattern shaders index words with u32".into());
                break;
            }
            chunks.push(Chunk { buffer: buf, bytes: size, base_word });
            allocated += size;
        }
        if let Some(e) = &alloc_failure {
            notes.push(format!("allocation stopped after {} of {} requested bytes: {e}", allocated, budget));
        }
        if chunks.is_empty() {
            result.verdict = Verdict::Failed {
                reason: format!("could not allocate any GPU memory ({})", alloc_failure.unwrap_or_default()),
            };
            result.notes = notes;
            return;
        }
        let (result_buf, err) = with_error_scope(&device, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("vram result"),
                size: RESULT_BYTES,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        if let Some(e) = err {
            result.verdict = Verdict::Failed { reason: e.to_string() };
            return;
        }
        let n_patterns = self.params.patterns.len() as u64;
        let passes = u64::from(self.params.passes.max(1));
        let nchunks = chunks.len() as u64;
        let injector_pending = self.injector.is_some();
        let total_steps = passes * (n_patterns * nchunks + nchunks + 1 + u64::from(self.params.roundtrips));
        let tested = allocated;
        let mut r = Run {
            t: self,
            cancel,
            sink,
            run,
            kernels,
            result_buf,
            chunks,
            t0: Instant::now(),
            mismatch_words: 0,
            mismatches: Vec::new(),
            first_error: None,
            bytes_pattern: 0,
            time_pattern: Duration::ZERO,
            bytes_copy: 0,
            time_copy: Duration::ZERO,
            bytes_up: 0,
            time_up: Duration::ZERO,
            bytes_down: 0,
            time_down: Duration::ZERO,
            notes,
            total_steps: total_steps.max(1),
            done_steps: 0,
            last_progress: Instant::now(),
            verified: vec![0; nchunks as usize],
            stopped: false,
            complete: false,
        };
        let outcome = r.phases();
        let vram_total = r.t.params.vram_total_bytes;
        let mut scores = Vec::new();
        let gib = 1024.0 * 1024.0 * 1024.0;
        let rate = |b: u64, t: Duration| (t.as_secs_f64() > 0.0 && b > 0).then(|| b as f64 / gib / t.as_secs_f64());
        if let Some(v) = rate(r.bytes_pattern, r.time_pattern) {
            scores.push(Score {
                name: "pattern write+verify bandwidth".into(),
                value: v,
                unit: "GiB/s".into(),
                higher_is_better: true,
            });
        }
        if let Some(v) = rate(r.bytes_copy, r.time_copy) {
            scores.push(Score {
                name: "GPU copy bandwidth".into(),
                value: v,
                unit: "GiB/s".into(),
                higher_is_better: true,
            });
        }
        if let Some(v) = rate(r.bytes_up, r.time_up) {
            scores.push(Score {
                name: "upload bandwidth".into(),
                value: v,
                unit: "GiB/s".into(),
                higher_is_better: true,
            });
        }
        if let Some(v) = rate(r.bytes_down, r.time_down) {
            scores.push(Score {
                name: "download bandwidth".into(),
                value: v,
                unit: "GiB/s".into(),
                higher_is_better: true,
            });
        }
        r.notes.push(
            "Memory held by the driver, the compositor and other processes cannot be tested from user space; \
             tested bytes are allocation offsets, not physical addresses."
                .into(),
        );
        let inaccessible = match vram_total {
            Some(total) => Reading::Value(total.saturating_sub(tested)),
            None => Reading::Unavailable(Missing {
                kind: Unavailable::Unsupported,
                detail: "wgpu does not report adapter VRAM size; pass vram_total_bytes (NVML/sysfs) to get a ratio"
                    .into(),
            }),
        };
        let verified: u64 = r.verified.iter().sum();
        let fully_verified = verified >= tested;
        // A run is only a pass when every planned pattern, the copy, texture and round-trip phases and every
        // pass ran; byte coverage alone (one pattern over every chunk) is not the whole test.
        let ran_all = r.complete && !r.stopped;
        result.coverage = Some(Coverage {
            requested_bytes: budget,
            covered_bytes: verified,
            inaccessible_bytes: inaccessible,
            note: if fully_verified && ran_all {
                "Buffers were allocated through wgpu and every allocated byte was written and verified at least once."
                    .into()
            } else if fully_verified {
                format!(
                    "Buffers were allocated through wgpu and every allocated byte ({tested} bytes) was verified at \
                     least once, but the run stopped before all planned patterns and phases had run."
                )
            } else {
                format!(
                    "Buffers were allocated through wgpu ({tested} bytes) but only {verified} bytes were verified \
                     before the run stopped."
                )
            },
        });
        if r.stopped && !fully_verified {
            r.notes.push(format!(
                "The run stopped early on a stop condition ({} of {} allocated bytes verified).",
                verified, tested
            ));
        } else if !ran_all && outcome.is_ok() {
            r.notes.push(
                "The run stopped early on a stop condition before every planned pattern and phase (copy, texture, \
                 host round trip, further passes) had run."
                    .into(),
            );
        }
        result.scores = scores;
        result.mismatches = std::mem::take(&mut r.mismatches);
        result.time_to_first_error = r.first_error;
        result.notes = std::mem::take(&mut r.notes);
        if r.mismatch_words > result.mismatches.len() as u64 {
            result.notes.push(format!(
                "{} mismatching words in total; the first {} are listed",
                r.mismatch_words,
                result.mismatches.len()
            ));
        }
        let fired = r.t.injector.as_ref().is_some_and(FaultInjector::has_fired);
        result.verdict = match (outcome, r.mismatch_words) {
            (_, n) if n > 0 => Verdict::VerifiedErrors { count: n },
            (Ok(()), _) if !fully_verified => Verdict::Interrupted {
                reason: format!(
                    "stopped by a stop condition after verifying {verified} of {tested} allocated bytes; \
                     the unverified remainder says nothing about the memory"
                ),
            },
            (Ok(()), _) if !ran_all => Verdict::Interrupted {
                reason: format!(
                    "stopped by a stop condition before every planned pattern and phase had run \
                     ({verified} of {tested} allocated bytes verified by the patterns that did run); \
                     the untested parts say nothing about the memory"
                ),
            },
            (Ok(()), _) if injector_pending && !fired => Verdict::Failed {
                reason: "fault injection was requested but never fired (after_ops is beyond the operations \
                         this run performs), so the detection path was not exercised"
                    .into(),
            },
            (Ok(()), _) => Verdict::CompletedNoErrors,
            (Err(GpuError::Cancelled), _) => Verdict::Interrupted { reason: "cancelled by user".into() },
            (Err(e), _) => Verdict::Failed { reason: e.to_string() },
        };
    }
}

impl Run<'_> {
    fn phases(&mut self) -> Result<(), GpuError> {
        let passes = self.t.params.passes.max(1);
        let patterns = self.t.params.patterns.clone();
        for pass in 0..passes {
            let seed = self.t.params.seed.wrapping_add(pass.wrapping_mul(0x9e37_79b9));
            for &p in &patterns {
                if self.stopped {
                    break;
                }
                self.pattern_phase(p, seed)?;
            }
            if !self.stopped {
                self.copy_phase(seed)?;
            }
            if !self.stopped {
                self.texture_phase(seed)?;
            }
            if !self.stopped {
                self.roundtrip_phase(seed)?;
            }
            if self.stopped {
                break;
            }
            // Only between passes: a limit that expires right after the last pass finished stops nothing.
            if pass + 1 < passes && self.should_stop() {
                break;
            }
        }
        self.complete = !self.stopped;
        self.emit_progress(
            if self.complete { "done" } else { "stopped" },
            if self.complete { Some(1.0) } else { None },
        );
        Ok(())
    }

    /// Evaluates the stop conditions and latches the result in `self.stopped`.
    fn should_stop(&mut self) -> bool {
        let stop = self.t.spec.stop.on_first_error && self.mismatch_words > 0
            || self.t.spec.stop.errors_exceeded(self.mismatch_words)
            || self.t.spec.stop.max_duration.is_some_and(|d| self.t0.elapsed() >= d)
            || self.t.spec.duration_limit.is_some_and(|d| self.t0.elapsed() >= d);
        self.stopped |= stop;
        self.stopped
    }

    fn mark_verified(&mut self, chunk: usize, bytes: u64) {
        let cap = self.chunks[chunk].bytes;
        self.verified[chunk] = self.verified[chunk].max(bytes.min(cap));
    }

    fn emit_progress(&mut self, phase: &str, fraction: Option<f32>) {
        self.last_progress = Instant::now();
        let tested: u64 = self.chunks.iter().map(|c| c.bytes).sum();
        self.sink.progress(TestProgress {
            run: self.run.clone(),
            ts: Timestamp::now(),
            fraction,
            phase: phase.to_string(),
            errors: self.mismatch_words,
            metrics: vec![("tested_mib".into(), tested as f64 / MIB as f64)],
        });
    }

    fn step_done(&mut self, phase: &str) {
        self.done_steps += 1;
        if self.last_progress.elapsed() >= Duration::from_millis(250) {
            let f = (self.done_steps as f32 / self.total_steps as f32).min(1.0);
            self.emit_progress(phase, Some(f));
        }
    }

    fn check_cancel(&self) -> Result<(), GpuError> {
        if self.cancel.is_cancelled() {
            Err(GpuError::Cancelled)
        } else if self.t.gpu.faults.is_device_lost() {
            Err(GpuError::DeviceLost(self.t.gpu.faults.snapshot().messages.join("; ")))
        } else {
            Ok(())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pass(
        &self,
        enc: &mut wgpu::CommandEncoder,
        op: Op,
        chunk: &Chunk,
        pattern: u32,
        seed: u32,
        invert: bool,
        descending: bool,
    ) {
        let device = &self.t.gpu.device;
        let words = chunk.bytes / 4;
        let (gx, gy, stride) = dispatch_2d(words);
        let params: [u32; 8] =
            [words as u32, stride, chunk.base_word as u32, pattern, seed, u32::from(invert), u32::from(descending), 0];
        let pbuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("vram params"),
            contents: bytemuck::cast_slice(&params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vram bg"),
            layout: &self.kernels.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: pbuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: chunk.buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: self.result_buf.as_entire_binding() },
            ],
        });
        let mut pass =
            enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("vram"), timestamp_writes: None });
        pass.set_pipeline(match op {
            Op::Fill => &self.kernels.fill,
            Op::Check => &self.kernels.check,
            Op::Flip => &self.kernels.flip,
        });
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(gx, gy, 1);
    }

    fn reset_result(&self) {
        let mut init = [0u32; (RESULT_BYTES / 4) as usize];
        init[2] = u32::MAX;
        self.t.gpu.queue.write_buffer(&self.result_buf, 0, bytemuck::cast_slice(&init));
    }

    fn submit_wait(&self, enc: wgpu::CommandEncoder) -> Result<(), GpuError> {
        let (idx, err) = with_error_scope(&self.t.gpu.device, || self.t.gpu.queue.submit([enc.finish()]));
        if let Some(e) = err {
            return Err(e);
        }
        wait_submission(&self.t.gpu.device, Some(idx), Some(self.cancel), Some(&self.t.gpu.faults))
    }

    fn read_result(&self) -> Result<StepReport, GpuError> {
        let raw = read_buffer(
            &self.t.gpu.device,
            &self.t.gpu.queue,
            &self.result_buf,
            0,
            RESULT_BYTES,
            Some(self.cancel),
            Some(&self.t.gpu.faults),
        )?;
        let w: Vec<u32> = crate::util::bytes_to_words(&raw);
        let n = w[1].min(16) as usize;
        let mut samples: Vec<(u64, u32, u32)> =
            (0..n).map(|s| (u64::from(w[4 + s * 4]), w[5 + s * 4], w[6 + s * 4])).collect();
        samples.sort_by_key(|s| s.0);
        Ok(StepReport { count: u64::from(w[0]), samples })
    }

    /// Records the mismatches of one step. `global_word` is relative to the chunk that was *written*;
    /// `dest` names the chunk that actually holds the bytes when they were verified elsewhere (the
    /// copy phase verifies the destination chunk).
    fn record(&mut self, what: &str, rep: &StepReport, dest: Option<usize>) {
        if rep.count == 0 {
            return;
        }
        self.mismatch_words += rep.count;
        // The runner enforces a global `max_errors` stop from this running total, including the words whose
        // detail is not kept because the reported-mismatch cap was reached.
        self.sink.errors_total(self.mismatch_words);
        if self.first_error.is_none() {
            self.first_error = Some(self.t0.elapsed());
        }
        for &(global_word, got, exp) in &rep.samples {
            if self.mismatches.len() >= MAX_REPORTED {
                break;
            }
            let src = self.chunks.iter().rposition(|c| c.base_word <= global_word).unwrap_or(0);
            let off = (global_word - self.chunks[src].base_word) * 4;
            let location = match dest {
                Some(d) => format!("{what}: destination chunk {d} byte offset {off:#x} (source chunk {src})"),
                None => format!("{what}: chunk {src} byte offset {off:#x} (allocation byte {:#x})", global_word * 4),
            };
            let m = TestMismatch {
                ts: Timestamp::now(),
                worker: 0,
                location,
                expected: format!("{exp:#010x}"),
                actual: format!("{got:#010x}"),
                detail: format!("xor={:#010x}", exp ^ got),
            };
            self.sink.mismatch(m.clone());
            self.mismatches.push(m);
        }
    }

    fn pattern_phase(&mut self, p: VramPattern, seed: u32) -> Result<(), GpuError> {
        for ci in 0..self.chunks.len() {
            self.check_cancel()?;
            let started = Instant::now();
            self.reset_result();
            // Pass 1: write.
            let mut enc =
                self.t.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("vram write") });
            self.encode_pass(&mut enc, Op::Fill, &self.chunks[ci], p.shader_id(), seed, false, false);
            self.submit_wait(enc)?;
            // Test-only fault injection: corrupt one word between write and verify.
            if let Some(inj) = self.t.injector.as_mut()
                && inj.on_op().is_some()
            {
                let c = &self.chunks[ci];
                let word = c.bytes / 8; // a word in the middle of the chunk
                let cur = read_buffer(
                    &self.t.gpu.device,
                    &self.t.gpu.queue,
                    &c.buffer,
                    word * 4,
                    4,
                    Some(self.cancel),
                    Some(&self.t.gpu.faults),
                )?;
                let v = crate::util::bytes_to_words(&cur)[0] ^ 0x0000_0400;
                self.t.gpu.queue.write_buffer(&c.buffer, word * 4, &v.to_le_bytes());
            }
            // Pass 2: verify (and, for the inversion pattern, flip twice first).
            let mut enc = self
                .t
                .gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("vram verify") });
            let ch = &self.chunks[ci];
            let id = p.shader_id();
            if p == VramPattern::MovingInversions {
                self.encode_pass(&mut enc, Op::Flip, ch, id, seed, false, false);
                self.encode_pass(&mut enc, Op::Flip, ch, id, seed, true, true);
                self.encode_pass(&mut enc, Op::Check, ch, id, seed, false, false);
            } else {
                self.encode_pass(&mut enc, Op::Check, ch, id, seed, false, false);
            }
            self.submit_wait(enc)?;
            let rep = self.read_result()?;
            // Passes over the chunk: fill + check = 2; the inversion walk adds two flip passes
            // (each a read and a write of every word) between them.
            let touched = if p == VramPattern::MovingInversions { 6 } else { 2 };
            self.bytes_pattern += self.chunks[ci].bytes * touched;
            self.time_pattern += started.elapsed();
            self.mark_verified(ci, self.chunks[ci].bytes);
            self.record(&format!("pattern {}", p.name()), &rep, None);
            self.step_done(p.name());
            if self.should_stop() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn copy_phase(&mut self, seed: u32) -> Result<(), GpuError> {
        let n = self.chunks.len();
        if n < 2 {
            if !self.notes.iter().any(|x| x.contains("copy phase")) {
                self.notes.push("copy phase skipped: only one chunk was allocated".into());
            }
            return Ok(());
        }
        for c in 0..n {
            self.check_cancel()?;
            let d = (c + 1) % n;
            let bytes = self.chunks[c].bytes.min(self.chunks[d].bytes);
            let started = Instant::now();
            self.reset_result();
            // Refill the source, copy it into the neighbour, verify the neighbour holds the source's pattern.
            let mut enc =
                self.t.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("vram copy") });
            self.encode_pass(&mut enc, Op::Fill, &self.chunks[c], 6, seed, false, false);
            enc.copy_buffer_to_buffer(&self.chunks[c].buffer, 0, &self.chunks[d].buffer, 0, bytes);
            self.submit_wait(enc)?;
            // Test-only fault: corrupt one word of the destination between copy and verify.
            if let Some(inj) = self.t.injector.as_mut()
                && inj.on_op().is_some()
            {
                let word = bytes / 8;
                let cur = read_buffer(
                    &self.t.gpu.device,
                    &self.t.gpu.queue,
                    &self.chunks[d].buffer,
                    word * 4,
                    4,
                    Some(self.cancel),
                    Some(&self.t.gpu.faults),
                )?;
                let v = crate::util::bytes_to_words(&cur)[0] ^ 0x0000_0400;
                self.t.gpu.queue.write_buffer(&self.chunks[d].buffer, word * 4, &v.to_le_bytes());
            }
            // Verify the destination as if it were chunk c (same word indices), limited to the copied bytes.
            let view = Chunk { buffer: self.chunks[d].buffer.clone(), bytes, base_word: self.chunks[c].base_word };
            let mut enc = self
                .t
                .gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("vram copy verify") });
            self.encode_pass(&mut enc, Op::Check, &view, 6, seed, false, false);
            self.submit_wait(enc)?;
            let rep = self.read_result()?;
            self.bytes_copy += bytes;
            self.time_copy += started.elapsed();
            self.mark_verified(d, bytes);
            self.record(&format!("GPU copy {c}->{d}"), &rep, Some(d));
            self.step_done("gpu copy");
            if self.should_stop() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn texture_phase(&mut self, seed: u32) -> Result<(), GpuError> {
        self.check_cancel()?;
        let device = self.t.gpu.device.clone();
        let limits = device.limits();
        let chunk0 = self.chunks[0].bytes;
        let width: u32 = 1024;
        let row_bytes = u64::from(width) * 4;
        let max_rows = u64::from(limits.max_texture_dimension_2d).min(chunk0 / row_bytes);
        let rows = max_rows.min(16 * MIB / row_bytes) as u32;
        if rows == 0 {
            self.notes.push("texture phase skipped: first chunk smaller than one texture row".into());
            return Ok(());
        }
        let tex_bytes = u64::from(rows) * row_bytes;
        let (tex, err) = with_error_scope(&device, || {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("vram texture"),
                size: wgpu::Extent3d { width, height: rows, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Uint,
                usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        });
        if let Some(e) = err {
            self.notes.push(format!("texture phase skipped: {e}"));
            return Ok(());
        }
        let started = Instant::now();
        self.reset_result();
        let layout =
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some(rows) };
        let extent = wgpu::Extent3d { width, height: rows, depth_or_array_layers: 1 };
        let c0 = &self.chunks[0];
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("vram texture") });
        self.encode_pass(&mut enc, Op::Fill, c0, 6, seed ^ 0x5555, false, false);
        enc.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo { buffer: &c0.buffer, layout },
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            extent,
        );
        // Poison the buffer with the complement so a failed copy back cannot pass by accident.
        self.encode_pass(&mut enc, Op::Fill, c0, 6, seed ^ 0x5555, true, false);
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo { buffer: &c0.buffer, layout },
            extent,
        );
        self.submit_wait(enc)?;
        let view = Chunk { buffer: c0.buffer.clone(), bytes: tex_bytes, base_word: c0.base_word };
        let mut enc =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("vram texture verify") });
        self.encode_pass(&mut enc, Op::Check, &view, 6, seed ^ 0x5555, false, false);
        self.submit_wait(enc)?;
        let rep = self.read_result()?;
        self.bytes_copy += tex_bytes * 2;
        self.time_copy += started.elapsed();
        self.mark_verified(0, tex_bytes);
        self.record("texture round trip (R32Uint)", &rep, None);
        self.step_done("texture");
        Ok(())
    }

    fn roundtrip_phase(&mut self, seed: u32) -> Result<(), GpuError> {
        let bytes = self.t.params.roundtrip_bytes / 4 * 4;
        if bytes == 0 || self.t.params.roundtrips == 0 {
            return Ok(());
        }
        let n = self.chunks.len();
        for k in 0..self.t.params.roundtrips as usize {
            self.check_cancel()?;
            let ci = k % n;
            let c_bytes = self.chunks[ci].bytes;
            let len = bytes.min(c_bytes);
            let words = (len / 4) as usize;
            let data: Vec<u32> = (0..words as u32)
                .map(|i| crate::compute::mix32(i ^ seed.wrapping_add(k as u32 * 0x1234_5679)))
                .collect();
            let t_up = Instant::now();
            self.t.gpu.queue.write_buffer(&self.chunks[ci].buffer, 0, bytemuck::cast_slice(&data));
            let (idx, err) = with_error_scope(&self.t.gpu.device, || self.t.gpu.queue.submit(std::iter::empty()));
            if let Some(e) = err {
                return Err(e);
            }
            wait_submission(&self.t.gpu.device, Some(idx), Some(self.cancel), Some(&self.t.gpu.faults))?;
            self.time_up += t_up.elapsed();
            self.bytes_up += len;
            let t_down = Instant::now();
            let back = read_buffer(
                &self.t.gpu.device,
                &self.t.gpu.queue,
                &self.chunks[ci].buffer,
                0,
                len,
                Some(self.cancel),
                Some(&self.t.gpu.faults),
            )?;
            self.time_down += t_down.elapsed();
            self.bytes_down += len;
            let mut rep = StepReport::default();
            for (i, (got, want)) in crate::util::bytes_to_words(&back).into_iter().zip(&data).enumerate() {
                if got != *want {
                    rep.count += 1;
                    if rep.samples.len() < 16 {
                        rep.samples.push((self.chunks[ci].base_word + i as u64, got, *want));
                    }
                }
            }
            self.mark_verified(ci, len);
            self.record(&format!("host round trip {k}"), &rep, None);
            self.step_done("host round trip");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::software_gpu;
    use hypsicare_core::CollectingSink;
    use serde_json::json;

    fn spec(budget: u64, extra: serde_json::Value) -> TestSpec {
        let mut s = TestSpec::new(TestKind::Vram, "vram test");
        let mut p = json!({"budget_bytes": budget, "chunk_bytes": 4 * MIB, "roundtrip_bytes": MIB, "roundtrips": 2});
        if let (Some(po), Some(eo)) = (p.as_object_mut(), extra.as_object()) {
            for (k, v) in eo {
                po.insert(k.clone(), v.clone());
            }
        }
        s.params = p;
        s
    }

    #[test]
    fn passes_at_8_mib_and_reports_coverage() {
        let Some(g) = software_gpu() else { return };
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), spec(8 * MIB, json!({})), true);
        let sink = CollectingSink::new();
        let r = t.run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
        let cov = r.coverage.expect("coverage");
        assert_eq!(cov.requested_bytes, 8 * MIB);
        assert_eq!(cov.covered_bytes, 8 * MIB);
        assert!(matches!(cov.inaccessible_bytes, Reading::Unavailable(_)));
        assert!(r.scores.iter().any(|s| s.name.contains("pattern")));
        assert!(r.scores.iter().any(|s| s.name.contains("download")));
        assert!(r.notes.iter().any(|n| n.contains("compositor")));
        assert!(!sink.progress_events().is_empty());
    }

    #[test]
    fn a_stop_after_the_first_pattern_is_interrupted_not_a_pass() {
        let Some(g) = software_gpu() else { return };
        // One chunk: the first pattern covers every byte, then the stop expires before the other patterns and
        // the copy / texture / round-trip phases.
        for which in ["duration_limit", "max_duration"] {
            let mut s = spec(4 * MIB, json!({}));
            if which == "duration_limit" {
                s.duration_limit = Some(Duration::from_nanos(1));
            } else {
                s.stop.max_duration = Some(Duration::from_nanos(1));
            }
            let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
            let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
            assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{which}: {r:?}");
            let cov = r.coverage.expect("coverage");
            assert!(!cov.note.contains("verified at least once.") || cov.note.contains("stopped"), "{}", cov.note);
            assert!(r.notes.iter().any(|n| n.contains("stopped early")), "{:?}", r.notes);
        }
    }

    #[test]
    fn misspelt_keys_and_ungated_simulation_hooks_are_refused() {
        let Some(g) = software_gpu() else { return };
        let mut s = spec(8 * MIB, json!({"budget_byte": 1}));
        let r = VramTest::new(GpuHandle::from_context(g.ctx), s.clone(), true)
            .run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("budget_byte")), "{r:?}");
        s = spec(16 * MIB, json!({"simulate_alloc_failure_after_chunks": 2, "patterns": ["address"]}));
        if std::env::var(hypsicare_core::testing::FAULT_INJECTION_ENV).as_deref() != Ok("1") {
            let r = VramTest::new(GpuHandle::from_context(g.ctx), s.clone(), false)
                .run(&CancelToken::new(), &hypsicare_core::NullSink);
            assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("gate")), "{r:?}");
        }
        let r =
            VramTest::new(GpuHandle::from_context(g.ctx), s, true).run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.notes.iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE), "{:?}", r.notes);
    }

    #[test]
    fn known_vram_size_gives_an_inaccessible_figure() {
        let Some(g) = software_gpu() else { return };
        let s = spec(8 * MIB, json!({"vram_total_bytes": 100 * MIB, "patterns": ["address"], "roundtrips": 0}));
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
        assert_eq!(r.coverage.expect("coverage").inaccessible_bytes, Reading::Value(92 * MIB));
    }

    #[test]
    fn detects_an_injected_corrupted_word() {
        let Some(g) = software_gpu() else { return };
        let s = spec(
            8 * MIB,
            json!({"inject_fault": {"after_ops": 3, "kind": "BitFlip"}, "patterns": ["random", "address"]}),
        );
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let sink = CollectingSink::new();
        let r = t.run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{r:?}");
        assert_eq!(r.mismatches.len(), 1);
        assert_eq!(sink.mismatches().len(), 1);
        // The running total reaches the runner (it enforces `max_errors` from it).
        assert_eq!(sink.errors_totals().last(), Some(&1), "{:?}", sink.errors_totals());
        assert!(r.mismatches[0].location.contains("chunk"));
        assert!(r.time_to_first_error.is_some());
        assert!(r.notes.iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE));
    }

    #[test]
    fn detects_injected_corruption_in_moving_inversions() {
        let Some(g) = software_gpu() else { return };
        let s = spec(
            4 * MIB,
            json!({"inject_fault": {"after_ops": 0, "kind": "WrongResult"}, "patterns": ["moving_inversions"]}),
        );
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::VerifiedErrors { count } if count >= 1), "{r:?}");
    }

    #[test]
    fn allocation_failure_stops_gracefully_with_partial_coverage() {
        let Some(g) = software_gpu() else { return };
        let s = spec(16 * MIB, json!({"simulate_alloc_failure_after_chunks": 2, "patterns": ["address"]}));
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
        let cov = r.coverage.expect("coverage");
        assert_eq!(cov.requested_bytes, 16 * MIB);
        assert_eq!(cov.covered_bytes, 8 * MIB);
        assert!(r.notes.iter().any(|n| n.contains("allocation stopped after")));
    }

    #[test]
    fn zero_allocation_is_a_failure_not_a_pass() {
        let Some(g) = software_gpu() else { return };
        let s = spec(16 * MIB, json!({"simulate_alloc_failure_after_chunks": 0}));
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }), "{r:?}");
    }

    #[test]
    fn cancel_before_start_is_interrupted() {
        let Some(g) = software_gpu() else { return };
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), spec(8 * MIB, json!({})), true);
        let c = CancelToken::new();
        c.cancel();
        let r = t.run(&c, &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
    }

    #[test]
    fn malformed_params_fail_instead_of_defaulting_to_a_big_auto_budget() {
        let Some(g) = software_gpu() else { return };
        let mut s = TestSpec::new(TestKind::Vram, "bad");
        s.params = json!({"budget_bytes": "8MiB"});
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(
            matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("invalid VRAM parameters")),
            "{r:?}"
        );
        assert!(r.coverage.is_none());
    }

    #[test]
    fn empty_pattern_list_is_rejected() {
        let Some(g) = software_gpu() else { return };
        let s = spec(32 * MIB, json!({"patterns": [], "chunk_bytes": 32 * MIB, "roundtrips": 0}));
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("patterns")), "{r:?}");
    }

    #[test]
    fn early_stop_is_not_a_pass_and_coverage_counts_verified_bytes() {
        let Some(g) = software_gpu() else { return };
        let mut s = spec(16 * MIB, json!({"patterns": ["address"], "roundtrips": 0}));
        s.duration_limit = Some(Duration::from_nanos(1));
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
        let cov = r.coverage.expect("coverage");
        assert_eq!(cov.requested_bytes, 16 * MIB);
        assert!(cov.covered_bytes > 0 && cov.covered_bytes < 16 * MIB, "{cov:?}");
        assert!(!cov.note.contains("every allocated byte"), "{}", cov.note);
    }

    #[test]
    fn injection_that_never_fires_is_a_failure() {
        let Some(g) = software_gpu() else { return };
        let s = spec(
            4 * MIB,
            json!({"inject_fault": {"after_ops": 100000, "kind": "BitFlip"}, "patterns": ["address"], "roundtrips": 0}),
        );
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("never fired")), "{r:?}");
    }

    #[test]
    fn copy_phase_mismatch_names_the_destination_chunk() {
        let Some(g) = software_gpu() else { return };
        // 2 chunks, 1 pattern: ops 0,1 are the pattern phase, op 2 is the first copy (chunk 0 -> 1).
        let s = spec(
            8 * MIB,
            json!({"inject_fault": {"after_ops": 2, "kind": "BitFlip"}, "patterns": ["address"], "roundtrips": 0}),
        );
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{r:?}");
        assert!(r.mismatches[0].location.contains("destination chunk 1"), "{}", r.mismatches[0].location);
    }

    #[test]
    fn refused_injection_fails() {
        let Some(g) = software_gpu() else { return };
        if std::env::var(hypsicare_core::testing::FAULT_INJECTION_ENV).as_deref() == Ok("1") {
            return;
        }
        let s = spec(4 * MIB, json!({"inject_fault": {"after_ops": 0, "kind": "BitFlip"}}));
        let mut t = VramTest::new(GpuHandle::from_context(g.ctx), s, false);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }), "{r:?}");
    }
}
