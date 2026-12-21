//! GPU compute test (`TestKind::GpuCompute`): integer workloads whose results are compared
//! bit-exactly against a CPU reference, plus an independent FP32 heat stress mode.
//!
//! Verified workloads (all `u32`, wrapping, no floats): an integer hash chain, a modular-arithmetic chain
//! (`acc <- acc^2 + c mod 65521`) and a wrapping fixed-point matrix multiply. The GPU result is
//! checked on the GPU against an expected buffer uploaded from the CPU reference
//! ([`crate::verify`]), so a sustained run never has to read big buffers back.
//!
//! * **Burst**: every selected workload once, with several salts.
//! * **Sustained**: the selected workloads repeated until the duration limit or cancellation. The
//!   expected data does not change, so any mismatch in any iteration is a hardware or driver fault.
//!
//! A mismatch makes the verdict `VerifiedErrors` (a deterministic known-answer failure), never a
//! guess. Fault injection corrupts one word of the GPU output between compute and verify so that
//! the detection path itself is testable.

mod heat;
use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::util::{shader_module, wait_submission, with_error_scope};
use crate::verify::{Verifier, dispatch_2d};
use hypsicare_core::Missing;
use hypsicare_core::{
    CancelToken, Coverage, DiagnosticTest, FaultInjection, FaultInjector, FaultKind, Reading, Score, TestKind,
    TestMismatch, TestProgress, TestResult, TestRunId, TestSink, TestSpec, Timestamp, Unavailable, Verdict,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use wgpu::util::DeviceExt;

// ------------------------------------------------------------------------------------------------
// CPU reference (must match shaders/compute_workloads.wgsl exactly)
// ------------------------------------------------------------------------------------------------

/// The integer hash used by the shaders ("lowbias32").
#[must_use]
pub fn mix32(x: u32) -> u32 {
    let mut h = x;
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    h
}

/// Reference for `hash_main`.
#[must_use]
pub fn cpu_hash(count: usize, rounds: u32, salt: u32) -> Vec<u32> {
    cpu_hash_while(count, rounds, salt, &mut || true).unwrap_or_default()
}

/// Like [`cpu_hash`] but calls `keep_going` about every 64 Ki round-steps and stops with `None` when it
/// returns `false`, so a huge reference stays cancellable.
pub fn cpu_hash_while(count: usize, rounds: u32, salt: u32, keep_going: &mut dyn FnMut() -> bool) -> Option<Vec<u32>> {
    let per_check = (65_536 / rounds.max(1) as usize).max(1);
    let mut out = Vec::with_capacity(count);
    for i in 0..count as u32 {
        if (i as usize).is_multiple_of(per_check) && !keep_going() {
            return None;
        }
        let mut acc = i ^ salt;
        for r in 0..rounds {
            acc = mix32(acc.wrapping_add(r.wrapping_mul(0x9e37_79b9))) ^ acc.rotate_left(5);
        }
        out.push(acc);
    }
    Some(out)
}

/// Reference for `modmul_main`.
#[must_use]
pub fn cpu_modmul(count: usize, rounds: u32, salt: u32) -> Vec<u32> {
    cpu_modmul_while(count, rounds, salt, &mut || true).unwrap_or_default()
}

/// Cancellable variant of [`cpu_modmul`] (see [`cpu_hash_while`]).
pub fn cpu_modmul_while(
    count: usize,
    rounds: u32,
    salt: u32,
    keep_going: &mut dyn FnMut() -> bool,
) -> Option<Vec<u32>> {
    let per_check = (65_536 / rounds.max(1) as usize).max(1);
    let mut out = Vec::with_capacity(count);
    for i in 0..count as u32 {
        if (i as usize).is_multiple_of(per_check) && !keep_going() {
            return None;
        }
        let mut acc = (i ^ salt) % 65_521;
        for r in 0..rounds {
            let c = (r.wrapping_mul(40_503).wrapping_add(1)) % 65_521;
            acc = (acc * acc + c) % 65_521;
        }
        out.push(acc);
    }
    Some(out)
}

/// Reference for `fill_main` + `matmul_main`: returns the `n*n` product matrix.
#[must_use]
pub fn cpu_matmul(n: u32, salt: u32) -> Vec<u32> {
    cpu_matmul_while(n, salt, &mut || true).unwrap_or_default()
}

/// Cancellable variant of [`cpu_matmul`]: `keep_going` is called once per output row.
pub fn cpu_matmul_while(n: u32, salt: u32, keep_going: &mut dyn FnMut() -> bool) -> Option<Vec<u32>> {
    let nn = (u64::from(n) * u64::from(n)) as usize;
    let a: Vec<u32> = (0..nn as u32).map(|i| mix32(i ^ salt)).collect();
    let b: Vec<u32> =
        (0..nn as u32).map(|i| mix32((i.wrapping_mul(3).wrapping_add(1)) ^ salt.wrapping_mul(0x85eb_ca6b))).collect();
    let n = n as usize;
    let mut c = vec![0u32; nn];
    for row in 0..n {
        if !keep_going() {
            return None;
        }
        for k in 0..n {
            let av = a[row * n + k];
            for col in 0..n {
                c[row * n + col] = c[row * n + col].wrapping_add(av.wrapping_mul(b[k * n + col]));
            }
        }
    }
    Some(c)
}

// ------------------------------------------------------------------------------------------------
// Parameters
// ------------------------------------------------------------------------------------------------

/// Verified computation or a dedicated thermal workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeMode {
    /// Each workload once per salt.
    Burst,
    /// Repeat until the duration limit or cancellation.
    Sustained,
    /// Continuous FP32 arithmetic without CPU reference comparisons.
    Heat,
}

/// Which workload(s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeWorkload {
    /// Integer hash chain.
    Hash,
    /// Modular arithmetic chain.
    ModMul,
    /// Wrapping u32 matrix multiply.
    MatMul,
    /// All three.
    All,
}

/// Tunable parameters, read from `TestSpec::params` (missing keys take the defaults).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ComputeParams {
    /// Burst, sustained or thermal load.
    pub mode: ComputeMode,
    /// Workload selection.
    pub workload: ComputeWorkload,
    /// Output elements of the hash / modmul workloads.
    pub elements: u32,
    /// Rounds of the hash / modmul chains.
    pub rounds: u32,
    /// Matrix dimension.
    pub matrix_n: u32,
    /// Base salt.
    pub salt: u32,
    /// Number of salts in burst mode.
    pub burst_salts: u32,
    /// Sustained duration in milliseconds when the spec has no `duration_limit`.
    pub duration_ms: u64,
    /// Test hook: from this execution on, skip the compute dispatch (simulating a GPU that silently drops
    /// its writes) so the detection of stale output buffers can be exercised.
    pub simulate_dropped_dispatch_after: Option<u64>,
}

/// Largest `elements` accepted (64 MiB of output per hash/modmul job).
pub const MAX_ELEMENTS: u32 = 1 << 24;
/// Largest `rounds` accepted.
pub const MAX_ROUNDS: u32 = 4096;
/// Largest `matrix_n` accepted (the CPU reference costs `n^3` multiply-adds).
pub const MAX_MATRIX_N: u32 = 1024;
/// Largest `burst_salts` accepted.
pub const MAX_BURST_SALTS: u32 = 16;
/// Upper bound of `elements * rounds` (the CPU reference cost of the hash workloads).
pub const MAX_HASH_WORK: u64 = 1 << 28;

impl Default for ComputeParams {
    fn default() -> Self {
        Self {
            mode: ComputeMode::Burst,
            workload: ComputeWorkload::All,
            elements: 1 << 16,
            rounds: 64,
            matrix_n: 64,
            salt: 0x4d4f_4f53,
            burst_salts: 2,
            duration_ms: 5_000,
            simulate_dropped_dispatch_after: None,
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Engine
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Hash,
    ModMul,
    MatMul,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Hash => "hash",
            Self::ModMul => "modmul",
            Self::MatMul => "matmul",
        }
    }
}

struct Job {
    kind: Kind,
    count: u32,
    rounds: u32,
    n: u32,
    salt: u32,
    expected: wgpu::Buffer,
    /// Integer operations per execution (for the throughput score).
    ops: u64,
}

/// What a run executes: `(workload, salt)` pairs plus the clamped sizes.
struct Plan {
    items: Vec<(Kind, u32)>,
    elements: u64,
    rounds: u32,
    n: u32,
    kinds: Vec<Kind>,
    notes: Vec<String>,
}

struct Pipelines {
    layout: wgpu::BindGroupLayout,
    hash: wgpu::ComputePipeline,
    modmul: wgpu::ComputePipeline,
    fill: wgpu::ComputePipeline,
    matmul: wgpu::ComputePipeline,
}

fn build_pipelines(device: &wgpu::Device) -> Result<Pipelines, GpuError> {
    let module = shader_module(device, "compute workloads", include_str!("../shaders/compute_workloads.wgsl"))?;
    let (p, err) = with_error_scope(device, || {
        let entry = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer { ty, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let rw = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compute bgl"),
            entries: &[entry(0, wgpu::BufferBindingType::Uniform), entry(1, rw), entry(2, rw), entry(3, rw)],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compute pl"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let mk = |entry_point: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry_point),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry_point),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        Pipelines {
            hash: mk("hash_main"),
            modmul: mk("modmul_main"),
            fill: mk("fill_main"),
            matmul: mk("matmul_main"),
            layout,
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(p),
    }
}

/// The GPU compute test engine.
pub struct GpuComputeTest {
    gpu: GpuHandle,
    spec: TestSpec,
    params: ComputeParams,
    injector: Option<FaultInjector>,
    injection_configured: bool,
    setup_error: Option<String>,
}

impl std::fmt::Debug for GpuComputeTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuComputeTest").field("spec", &self.spec).field("params", &self.params).finish_non_exhaustive()
    }
}

impl GpuComputeTest {
    /// Builds the test from a spec. `params` are read from `spec.params`; an `inject_fault` entry
    /// is honoured only if `harness_flag` is true or `HYPSICARE_ALLOW_FAULT_INJECTION=1`. A refused
    /// or malformed injection makes the run end `Failed` instead of silently running without it.
    #[must_use]
    pub fn new(gpu: GpuHandle, spec: TestSpec, harness_flag: bool) -> Self {
        let mut setup_error = None;
        let params = match crate::util::parse_params_strict::<ComputeParams>(&spec.params) {
            Ok(p) => p,
            Err(e) => {
                setup_error = Some(format!("invalid GPU compute parameters: {e}"));
                ComputeParams::default()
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
        if params.simulate_dropped_dispatch_after.is_some() {
            if FaultInjection::allowed(harness_flag) {
                configured = true;
            } else {
                setup_error.get_or_insert_with(|| {
                    "simulate_dropped_dispatch_after is a test hook and needs the fault-injection gate".to_owned()
                });
            }
        }
        if configured && params.mode == ComputeMode::Heat {
            setup_error = Some("Heat stress does not support verification fault injection".into());
        }
        Self { gpu, spec, params, injector, injection_configured: configured, setup_error }
    }

    /// A ready-made GPU compute spec.
    #[must_use]
    pub fn default_spec(mode: ComputeMode) -> TestSpec {
        let p = ComputeParams { mode, ..ComputeParams::default() };
        let mut s = TestSpec::new(TestKind::GpuCompute, format!("GPU compute ({mode:?})"));
        s.params = serde_json::to_value(p).unwrap_or(serde_json::Value::Null);
        s
    }

    /// Validates and clamps the parameters into the list of `(workload, salt)` executions.
    fn plan(&self, limits: &wgpu::Limits) -> Plan {
        let p = &self.params;
        let mut notes = Vec::new();
        let max_words = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size).min(u64::from(u32::MAX)) / 4;
        let mut elements = u64::from(p.elements.clamp(64, MAX_ELEMENTS));
        if elements != u64::from(p.elements) {
            notes.push(format!("elements clamped to {elements} (allowed 64..={MAX_ELEMENTS})"));
        }
        let rounds = p.rounds.clamp(1, MAX_ROUNDS);
        if rounds != p.rounds {
            notes.push(format!("rounds clamped to {rounds} (allowed 1..={MAX_ROUNDS})"));
        }
        if elements > max_words {
            elements = max_words;
            notes.push(format!("elements clamped to {elements} by the device storage-binding limit"));
        }
        if elements * u64::from(rounds) > MAX_HASH_WORK {
            elements = (MAX_HASH_WORK / u64::from(rounds)).max(64);
            notes
                .push(format!("elements clamped to {elements} so that elements x rounds stays within {MAX_HASH_WORK}"));
        }
        let mut n = p.matrix_n.clamp(2, MAX_MATRIX_N);
        if n != p.matrix_n {
            notes.push(format!("matrix_n clamped to {n} (allowed 2..={MAX_MATRIX_N})"));
        }
        while u64::from(n) * u64::from(n) > max_words {
            n /= 2;
        }
        let salts: Vec<u32> = match p.mode {
            ComputeMode::Burst => {
                let count = p.burst_salts.clamp(1, MAX_BURST_SALTS);
                if count != p.burst_salts {
                    notes.push(format!("burst_salts clamped to {count} (allowed 1..={MAX_BURST_SALTS})"));
                }
                (0..count).map(|k| p.salt.wrapping_add(k.wrapping_mul(0x9e37_79b9))).collect()
            }
            ComputeMode::Sustained | ComputeMode::Heat => vec![p.salt],
        };
        let kinds: Vec<Kind> = match p.workload {
            ComputeWorkload::Hash => vec![Kind::Hash],
            ComputeWorkload::ModMul => vec![Kind::ModMul],
            ComputeWorkload::MatMul => vec![Kind::MatMul],
            ComputeWorkload::All => vec![Kind::Hash, Kind::ModMul, Kind::MatMul],
        };
        let items = salts.iter().flat_map(|&salt| kinds.iter().map(move |&kind| (kind, salt))).collect();
        Plan { items, elements, rounds, n, kinds, notes }
    }

    /// Generates the CPU reference for one execution (polling `cancel`) and uploads it.
    fn make_job(&self, plan: &Plan, kind: Kind, salt: u32, cancel: &CancelToken) -> Result<Job, GpuError> {
        let mut keep_going = || !cancel.is_cancelled();
        let elements = plan.elements;
        let (count, expected, ops) = match kind {
            Kind::Hash => (
                elements as u32,
                cpu_hash_while(elements as usize, plan.rounds, salt, &mut keep_going),
                elements * u64::from(plan.rounds) * 8,
            ),
            Kind::ModMul => (
                elements as u32,
                cpu_modmul_while(elements as usize, plan.rounds, salt, &mut keep_going),
                elements * u64::from(plan.rounds) * 4,
            ),
            Kind::MatMul => {
                (plan.n * plan.n, cpu_matmul_while(plan.n, salt, &mut keep_going), u64::from(plan.n).pow(3) * 2)
            }
        };
        let expected = expected.ok_or(GpuError::Cancelled)?;
        let (buf, err) = with_error_scope(&self.gpu.device, || {
            self.gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("expected"),
                contents: bytemuck::cast_slice(&expected),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            })
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(Job { kind, count, rounds: plan.rounds, n: plan.n, salt, expected: buf, ops })
    }

    fn progress(
        &self,
        run: &TestRunId,
        sink: &dyn TestSink,
        fraction: Option<f32>,
        phase: &str,
        errors: u64,
        m: Vec<(String, f64)>,
    ) {
        sink.progress(TestProgress {
            run: run.clone(),
            ts: Timestamp::now(),
            fraction,
            phase: phase.to_string(),
            errors,
            metrics: m,
        });
    }
}

struct RunOutcome {
    verdict: Verdict,
    mismatches: Vec<TestMismatch>,
    total_mismatched_words: u64,
    first_error_at: Option<Duration>,
    scores: Vec<Score>,
    coverage: Option<Coverage>,
    notes: Vec<String>,
}

const MAX_REPORTED: usize = 32;

impl DiagnosticTest for GpuComputeTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        let outcome = if let Some(reason) = self.setup_error.clone() {
            RunOutcome {
                verdict: Verdict::Failed { reason },
                mismatches: vec![],
                total_mismatched_words: 0,
                first_error_at: None,
                scores: vec![],
                coverage: None,
                notes: vec![],
            }
        } else {
            self.execute(&run, cancel, sink)
        };
        let mut result = TestResult::with_verdict(run, self.spec.clone(), started, Timestamp::now(), outcome.verdict);
        result.mismatches = outcome.mismatches;
        result.time_to_first_error = outcome.first_error_at;
        result.scores = outcome.scores;
        result.coverage = outcome.coverage;
        result.notes = outcome.notes;
        if outcome.total_mismatched_words > result.mismatches.len() as u64 {
            result.notes.push(format!(
                "{} mismatching words in total; only the first {} are listed",
                outcome.total_mismatched_words,
                result.mismatches.len()
            ));
        }
        if self.injection_configured {
            FaultInjection::mark_result(&mut result);
        }
        result
    }
}

impl GpuComputeTest {
    fn execute(&mut self, run: &TestRunId, cancel: &CancelToken, sink: &dyn TestSink) -> RunOutcome {
        let mut out = RunOutcome {
            verdict: Verdict::CompletedNoErrors,
            mismatches: vec![],
            total_mismatched_words: 0,
            first_error_at: None,
            scores: vec![],
            coverage: None,
            notes: vec![],
        };
        let fail = |mut out: RunOutcome, e: GpuError| {
            out.verdict = match e {
                GpuError::Cancelled => Verdict::Interrupted { reason: "cancelled".into() },
                GpuError::Unsupported(r) => Verdict::Unsupported { reason: r },
                other => Verdict::Failed { reason: other.to_string() },
            };
            out
        };
        if self.params.mode == ComputeMode::Heat {
            return match self.heat(run, cancel, sink, &mut out) {
                Ok(()) => out,
                Err(e) => fail(out, e),
            };
        }
        let device = self.gpu.device.clone();
        let queue = self.gpu.queue.clone();
        let pipes = match build_pipelines(&device) {
            Ok(p) => p,
            Err(e) => return fail(out, e),
        };
        let verifier = match Verifier::new(&device) {
            Ok(v) => v,
            Err(e) => return fail(out, e),
        };
        let limits = device.limits();
        let plan = self.plan(&limits);
        out.notes.extend(plan.notes.iter().cloned());
        // Scratch buffers sized for the largest job.
        let max_words = plan
            .kinds
            .iter()
            .map(|k| if *k == Kind::MatMul { u64::from(plan.n) * u64::from(plan.n) } else { plan.elements })
            .max()
            .unwrap_or(1)
            .max(1);
        let mat_words = if plan.kinds.contains(&Kind::MatMul) { u64::from(plan.n) * u64::from(plan.n) } else { 1 };
        let (bufs, err) = with_error_scope(&device, || {
            let mk = |label: &str, words: u64, extra: wgpu::BufferUsages| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: words.max(1) * 4,
                    usage: wgpu::BufferUsages::STORAGE | extra,
                    mapped_at_creation: false,
                })
            };
            (
                mk("compute out", max_words, wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC),
                mk("mat a", mat_words, wgpu::BufferUsages::empty()),
                mk("mat b", mat_words, wgpu::BufferUsages::empty()),
            )
        });
        if let Some(e) = err {
            out.verdict = Verdict::Failed { reason: format!("GPU allocation failed: {e}") };
            return out;
        }
        let (out_buf, a_buf, b_buf) = bufs;
        let scratch_bytes = (max_words + 2 * mat_words) * 4;
        out.coverage = Some(Coverage {
            requested_bytes: scratch_bytes,
            covered_bytes: scratch_bytes,
            inaccessible_bytes: Reading::Unavailable(Missing {
                kind: Unavailable::NotSampled,
                detail: "compute test exercises ALUs and a few MiB of buffers, not VRAM capacity".into(),
            }),
            note: "Compute test: coverage counts only its scratch buffers; use the VRAM test for memory.".into(),
        });

        let sustained = self.params.mode == ComputeMode::Sustained;
        let limit = if sustained {
            Some(self.spec.duration_limit.unwrap_or(Duration::from_millis(self.params.duration_ms)))
        } else {
            None
        };
        let t0 = Instant::now();
        let mut executions = 0u64;
        let mut total_ops = 0u64;
        let mut gpu_busy = Duration::ZERO;
        let mut last_progress = Instant::now();
        let mut errors = 0u64;
        let mut iteration = 0u64;
        let mut cache: Vec<Option<Job>> = plan.items.iter().map(|_| None).collect();
        'outer: loop {
            for (pi, &(kind, salt)) in plan.items.iter().enumerate() {
                if cancel.is_cancelled() {
                    out.verdict = Verdict::Interrupted { reason: "cancelled by user".into() };
                    break 'outer;
                }
                // The sustained window may only close once every workload of the plan has been executed and
                // verified at least once. Otherwise a loaded machine could spend the whole window building CPU
                // references and report a clean pass for a run that verified (almost) nothing.
                let first_pass_done = executions >= plan.items.len() as u64;
                if first_pass_done && limit.is_some_and(|l| t0.elapsed() >= l) {
                    break 'outer;
                }
                if self.spec.stop.max_duration.is_some_and(|d| t0.elapsed() >= d) {
                    out.verdict = Verdict::Interrupted { reason: "maximum duration reached".into() };
                    break 'outer;
                }
                // Reference generation is cancellable; sustained runs keep their jobs, burst runs build each
                // reference just before use and drop it afterwards so memory stays bounded.
                if cache[pi].is_none() {
                    match self.make_job(&plan, kind, salt, cancel) {
                        Ok(j) => cache[pi] = Some(j),
                        Err(e) => return fail(out, e),
                    }
                }
                let Some(job) = cache[pi].as_ref() else { continue };
                let drop_writes = self.params.simulate_dropped_dispatch_after.is_some_and(|n| executions >= n);
                let step = (|| -> Result<(Duration, crate::verify::VerifyReport), GpuError> {
                    let started = Instant::now();
                    let (idx, err) = with_error_scope(&device, || {
                        self.dispatch_job(&device, &queue, &pipes, job, &out_buf, &a_buf, &b_buf, drop_writes)
                    });
                    if let Some(e) = err {
                        return Err(e);
                    }
                    wait_submission(&device, Some(idx), Some(cancel), Some(&self.gpu.faults))?;
                    let busy = started.elapsed();
                    // Test-only fault: corrupt one output word after compute, before verify.
                    if let Some(inj) = self.injector.as_mut()
                        && let Some(kind) = inj.on_op()
                    {
                        let word = u64::from(job.count / 2);
                        let bytes = crate::util::read_buffer(
                            &device,
                            &queue,
                            &out_buf,
                            word * 4,
                            4,
                            Some(cancel),
                            Some(&self.gpu.faults),
                        )?;
                        let v = crate::util::bytes_to_words(&bytes)[0];
                        let bad = match kind {
                            FaultKind::BitFlip => v ^ 0x0000_0100,
                            _ => v.wrapping_add(1),
                        };
                        queue.write_buffer(&out_buf, word * 4, &bad.to_le_bytes());
                    }
                    let rep = verifier.compare(
                        &self.gpu,
                        &out_buf,
                        0,
                        &job.expected,
                        0,
                        u64::from(job.count),
                        0,
                        Some(cancel),
                    )?;
                    Ok((busy, rep))
                })();
                match step {
                    Ok((busy, rep)) => {
                        executions += 1;
                        total_ops += job.ops;
                        gpu_busy += busy;
                        if rep.mismatches > 0 {
                            if out.first_error_at.is_none() {
                                out.first_error_at = Some(t0.elapsed());
                            }
                            errors += rep.mismatches;
                            out.total_mismatched_words += rep.mismatches;
                            // Running total for the runner's global `max_errors` stop (also counts mismatches
                            // beyond the reported-detail cap).
                            sink.errors_total(out.total_mismatched_words);
                            for m in &rep.samples {
                                if out.mismatches.len() < MAX_REPORTED {
                                    let tm = TestMismatch {
                                        ts: Timestamp::now(),
                                        worker: 0,
                                        location: format!(
                                            "{}[{}] salt={:#x} iteration={iteration}",
                                            job.kind.name(),
                                            m.index,
                                            job.salt
                                        ),
                                        expected: format!("{:#010x}", m.expected),
                                        actual: format!("{:#010x}", m.got),
                                        detail: format!("xor={:#010x}", m.expected ^ m.got),
                                    };
                                    sink.mismatch(tm.clone());
                                    out.mismatches.push(tm);
                                }
                            }
                            if self.spec.stop.on_first_error || self.spec.stop.errors_exceeded(errors) {
                                break 'outer;
                            }
                        }
                    }
                    Err(e) => {
                        return fail(out, e);
                    }
                }
                if last_progress.elapsed() >= Duration::from_millis(250) {
                    last_progress = Instant::now();
                    let frac = limit.map(|l| (t0.elapsed().as_secs_f32() / l.as_secs_f32().max(1e-3)).min(1.0));
                    self.progress(
                        run,
                        sink,
                        frac,
                        kind.name(),
                        errors,
                        vec![("gops".into(), total_ops as f64 / t0.elapsed().as_secs_f64().max(1e-6) / 1e9)],
                    );
                }
                if !sustained {
                    cache[pi] = None;
                }
            }
            iteration += 1;
            if !sustained && iteration >= 1 {
                break;
            }
        }
        let wall = t0.elapsed().as_secs_f64().max(1e-9);
        if out.total_mismatched_words > 0 && !matches!(out.verdict, Verdict::Interrupted { .. }) {
            out.verdict = Verdict::VerifiedErrors { count: out.total_mismatched_words };
        } else if out.total_mismatched_words > 0 {
            // Cancelled after seeing errors: errors are still verified facts.
            out.verdict = Verdict::VerifiedErrors { count: out.total_mismatched_words };
            out.notes.push("run was interrupted after errors were already verified".into());
        }
        if matches!(out.verdict, Verdict::CompletedNoErrors) && self.injector.as_ref().is_some_and(|i| !i.has_fired()) {
            out.verdict = Verdict::Failed {
                reason: "fault injection was requested but never fired (after_ops is beyond the operations this \
                         run performs), so the detection path was not exercised"
                    .into(),
            };
        }
        out.scores.push(Score {
            name: "integer throughput".into(),
            value: total_ops as f64 / wall / 1e9,
            unit: "Gop/s".into(),
            higher_is_better: true,
        });
        out.scores.push(Score {
            name: "verified executions".into(),
            value: executions as f64,
            unit: "runs".into(),
            higher_is_better: true,
        });
        out.scores.push(Score {
            name: "gpu busy fraction".into(),
            value: gpu_busy.as_secs_f64() / wall,
            unit: "ratio".into(),
            higher_is_better: true,
        });
        self.progress(run, sink, Some(1.0), "done", errors, vec![]);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_job(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipes: &Pipelines,
        job: &Job,
        out_buf: &wgpu::Buffer,
        a_buf: &wgpu::Buffer,
        b_buf: &wgpu::Buffer,
        drop_writes: bool,
    ) -> wgpu::SubmissionIndex {
        let (gx, gy, stride) = dispatch_2d(u64::from(job.count));
        let params: [u32; 8] = [job.count, job.rounds, job.salt, job.n, stride, 0, 0, 0];
        let pbuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("compute params"),
            contents: bytemuck::cast_slice(&params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compute bg"),
            layout: &pipes.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: pbuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: out_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: a_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: b_buf.as_entire_binding() },
            ],
        });
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("compute job") });
        // Poison the output region so a dispatch that silently drops its writes cannot pass by finding the
        // previous iteration's (identical, correct) data.
        enc.clear_buffer(out_buf, 0, Some(u64::from(job.count) * 4));
        if drop_writes {
            return queue.submit([enc.finish()]);
        }
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("compute job"),
                timestamp_writes: None,
            });
            pass.set_bind_group(0, &bind, &[]);
            match job.kind {
                Kind::Hash => {
                    pass.set_pipeline(&pipes.hash);
                    pass.dispatch_workgroups(gx, gy, 1);
                }
                Kind::ModMul => {
                    pass.set_pipeline(&pipes.modmul);
                    pass.dispatch_workgroups(gx, gy, 1);
                }
                Kind::MatMul => {
                    pass.set_pipeline(&pipes.fill);
                    pass.dispatch_workgroups(gx, gy, 1);
                }
            }
        }
        if job.kind == Kind::MatMul {
            // Separate pass so the fill is visible to the multiply.
            let mut pass =
                enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("matmul"), timestamp_writes: None });
            pass.set_bind_group(0, &bind, &[]);
            pass.set_pipeline(&pipes.matmul);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        queue.submit([enc.finish()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::software_gpu;
    use hypsicare_core::CollectingSink;
    use serde_json::json;

    fn small_spec(mode: &str, extra: serde_json::Value) -> TestSpec {
        let mut spec = TestSpec::new(TestKind::GpuCompute, "test");
        let mut p = json!({"mode": mode, "elements": 4096, "rounds": 16, "matrix_n": 16, "duration_ms": 300});
        if let (Some(po), Some(eo)) = (p.as_object_mut(), extra.as_object()) {
            for (k, v) in eo {
                po.insert(k.clone(), v.clone());
            }
        }
        spec.params = p;
        spec
    }

    #[test]
    fn injection_that_never_fires_is_a_failure() {
        let Some(g) = software_gpu() else { return };
        let spec =
            small_spec("burst", json!({"workload": "hash", "inject_fault": {"after_ops": 100_000, "kind": "BitFlip"}}));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("never fired")), "{r:?}");
    }

    #[test]
    fn misspelt_keys_and_ungated_simulation_hooks_are_refused() {
        let Some(g) = software_gpu() else { return };
        let spec = small_spec("burst", json!({"workload": "hash", "elemnts": 4}));
        let r = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true)
            .run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("elemnts")), "{r:?}");
        let spec = small_spec("sustained", json!({"workload": "hash", "simulate_dropped_dispatch_after": 2}));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec.clone(), false);
        if std::env::var(hypsicare_core::testing::FAULT_INJECTION_ENV).as_deref() != Ok("1") {
            let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
            assert!(matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("gate")), "{r:?}");
        }
        // With the gate open the hook runs and the result carries the injection marker.
        let r = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true)
            .run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.notes.iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE), "{:?}", r.notes);
    }

    #[test]
    fn cpu_reference_known_answers() {
        // Golden vectors of the reference implementation (lowbias32 test vectors are well known).
        assert_eq!(mix32(0), 0);
        // Independent Python implementation of the same algorithm.
        assert_eq!(mix32(1), 0x6889_90c0);
        assert_eq!(mix32(0xdead_beef), 0xe628_c683);
        let h = cpu_hash(4, 3, 0x1234);
        assert_eq!(h.len(), 4);
        assert_eq!(h, cpu_hash(4, 3, 0x1234));
        // modmul stays below the modulus; one round from acc=0, c=1 gives 1.
        assert_eq!(cpu_modmul(1, 1, 0), vec![1]);
        assert!(cpu_modmul(100, 7, 9).iter().all(|&v| v < 65_521));
        // 1x1 matmul is the product of the two hashed entries.
        let a = mix32(0);
        let b = mix32(1);
        assert_eq!(cpu_matmul(1, 0), vec![a.wrapping_mul(b)]);
    }

    #[test]
    fn golden_values_are_stable() {
        assert_eq!(cpu_hash(3, 4, 7), vec![0xc989_719f, 0xe878_fdf2, 0xe4f2_2db9]);
        assert_eq!(cpu_modmul(3, 4, 7), vec![52_996, 61_217, 62_373]);
        assert_eq!(cpu_matmul(2, 7), vec![0xcf9c_ec1e, 0xf365_edff, 0x6eeb_444a, 0x0542_b045]);
    }

    #[test]
    fn burst_matches_cpu_reference_for_all_workloads() {
        let Some(g) = software_gpu() else { return };
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), small_spec("burst", json!({})), true);
        let sink = CollectingSink::new();
        let r = t.run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
        assert!(r.mismatches.is_empty());
        assert!(r.scores.iter().any(|s| s.name == "integer throughput" && s.value > 0.0));
        assert!(!sink.progress_events().is_empty());
        assert!(!r.notes.iter().any(|n| n.contains("FAULT")));
        assert_eq!(r.spec.kind, TestKind::GpuCompute);
    }

    #[test]
    fn sustained_runs_for_its_duration() {
        let Some(g) = software_gpu() else { return };
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), small_spec("sustained", json!({})), true);
        let t0 = Instant::now();
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
        assert!(t0.elapsed() >= Duration::from_millis(250));
        let runs = r.scores.iter().find(|s| s.name == "verified executions").map(|s| s.value);
        assert!(runs.is_some_and(|v| v >= 3.0), "{runs:?}");
    }

    #[test]
    fn injected_corruption_is_detected_as_verified_errors() {
        let Some(g) = software_gpu() else { return };
        for kind in ["BitFlip", "WrongResult"] {
            let spec = small_spec("burst", json!({"inject_fault": {"after_ops": 1, "kind": kind}}));
            let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
            let sink = CollectingSink::new();
            let r = t.run(&CancelToken::new(), &sink);
            assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{kind}: {r:?}");
            assert_eq!(r.mismatches.len(), 1);
            assert_eq!(sink.mismatches().len(), 1);
            assert_eq!(sink.errors_totals().last(), Some(&1), "{kind}: {:?}", sink.errors_totals());
            assert!(r.time_to_first_error.is_some());
            assert!(r.notes.iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE));
            assert_ne!(r.mismatches[0].expected, r.mismatches[0].actual);
        }
    }

    #[test]
    fn malformed_params_fail_instead_of_defaulting() {
        let Some(g) = software_gpu() else { return };
        for params in [json!({"mode": "turbo"}), json!({"elements": "many"})] {
            let mut spec = TestSpec::new(TestKind::GpuCompute, "bad");
            spec.params = params;
            let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
            let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
            assert!(
                matches!(&r.verdict, Verdict::Failed { reason } if reason.contains("invalid GPU compute parameters")),
                "{r:?}"
            );
        }
    }

    #[test]
    fn reference_generation_is_cancellable_and_params_are_clamped() {
        let mut calls = 0;
        assert!(
            cpu_matmul_while(256, 1, &mut || {
                calls += 1;
                calls < 3
            })
            .is_none()
        );
        assert!(cpu_hash_while(1 << 20, 64, 1, &mut || false).is_none());
        assert!(cpu_modmul_while(1 << 20, 64, 1, &mut || false).is_none());
        let Some(g) = software_gpu() else { return };
        // Cancelled before the run: returns at once, even though the unclamped matrix would take hours.
        let spec = small_spec("burst", json!({"workload": "mat_mul", "matrix_n": 100_000, "burst_salts": 1_000_000}));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
        let c = CancelToken::new();
        c.cancel();
        let t0 = Instant::now();
        let r = t.run(&c, &hypsicare_core::NullSink);
        // The unclamped reference would take hours; the bound only has to separate "returned at once" from that,
        // so it is generous enough for a heavily loaded machine.
        assert!(t0.elapsed() < Duration::from_secs(20), "{:?}", t0.elapsed());
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
        assert!(r.notes.iter().any(|n| n.contains("matrix_n clamped to 1024")), "{:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.contains("burst_salts clamped")), "{:?}", r.notes);
    }

    #[test]
    fn cancel_during_a_huge_cpu_reference_returns_promptly() {
        let Some(g) = software_gpu() else { return };
        let spec = small_spec("burst", json!({"workload": "mat_mul", "matrix_n": 1024, "burst_salts": 1}));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        // Latency is measured from the moment cancel() was called, not from the start of the run, so a slow
        // start on a loaded machine cannot fail the test.
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.cancel();
            Instant::now()
        });
        let r = t.run(&cancel, &hypsicare_core::NullSink);
        let returned = Instant::now();
        let cancelled_at = h.join().expect("canceller");
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
        let latency = returned.saturating_duration_since(cancelled_at);
        assert!(latency < Duration::from_secs(5), "{latency:?}");
    }

    #[test]
    fn dropped_writes_on_a_later_sustained_iteration_are_detected() {
        let Some(g) = software_gpu() else { return };
        let spec = small_spec("sustained", json!({"workload": "hash", "simulate_dropped_dispatch_after": 2}));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::VerifiedErrors { count } if count > 0), "{r:?}");
    }

    #[test]
    fn refused_injection_fails_instead_of_running_clean() {
        let Some(g) = software_gpu() else { return };
        if std::env::var(hypsicare_core::testing::FAULT_INJECTION_ENV).as_deref() == Ok("1") {
            return;
        }
        let spec = small_spec("burst", json!({"inject_fault": {"after_ops": 0, "kind": "BitFlip"}}));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, false);
        let r = t.run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }), "{r:?}");
    }

    #[test]
    fn cancellation_stops_a_sustained_run_promptly() {
        check_cancellation("sustained");
    }

    #[test]
    fn cancellation_stops_a_heat_run_promptly() {
        check_cancellation("heat");
    }

    fn check_cancellation(mode: &str) {
        let Some(g) = software_gpu() else { return };
        let mut spec = small_spec(mode, json!({"duration_ms": 60_000}));
        spec.duration_limit = Some(Duration::from_secs(60));
        let mut t = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, true);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            c2.cancel();
            Instant::now()
        });
        let r = t.run(&cancel, &hypsicare_core::NullSink);
        let returned = Instant::now();
        let cancelled_at = h.join().expect("canceller thread");
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{r:?}");
        // Bound the latency from cancel() to return; the run itself was allowed 60 s.
        let latency = returned.saturating_duration_since(cancelled_at);
        assert!(latency < Duration::from_secs(5), "{latency:?}");
    }
}
