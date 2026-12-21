//! Repeatable CPU benchmark: fixed work, deterministic checksum, thread-count independent.
//!
//! The work is a fixed number of *chunks*. Chunk `i` runs a fixed mix of verified kernels seeded by
//! `i`; its digest depends only on `i`. The run checksum is the wrapping sum of per-chunk digests,
//! so it does not depend on which thread ran which chunk or on the thread count. The score is
//! `total kernel operations / wall time`. Every pass of every mode must reproduce the same checksum;
//! a different checksum is a verified mismatch (the computation was wrong somewhere).

use super::kernels::{Kernel, KernelKind};
use crate::common::{
    FaultGate, RunCtx, allowed_cpu_count, allowed_cpus, early_result, hex64, parse_params, pin_current_thread,
    run_workers, worker_plan,
};
use crate::rng::mix64;
use hypsicare_core::testing::FaultKind;
use hypsicare_core::{CancelToken, DiagnosticTest, Score, TestResult, TestSink, TestSpec, Verdict};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Chunk count of the standard benchmark.
pub const DEFAULT_CHUNKS: u32 = 64;
/// Checksum of the standard benchmark (`chunks = 64`); identical on every machine and thread count.
pub const EXPECTED_CHECKSUM_DEFAULT: u64 = 0x8e46_3c74_be89_d58d;

/// The fixed per-chunk work plan: kernel and working-set bytes.
pub const CHUNK_PLAN: [(KernelKind, usize); 6] = [
    (KernelKind::IntMix, 256 * 1024),
    (KernelKind::Sha256, 64 * 1024),
    (KernelKind::Crc, 64 * 1024),
    (KernelKind::FpMatrix, 96 * 1024),
    (KernelKind::NttMul, 144 * 1024),
    (KernelKind::MersenneLl, 64 * 1024),
];

/// Which thread configurations to benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchMode {
    /// One thread.
    Single,
    /// All selected threads.
    Multi,
    /// Single then multi (also reports scaling).
    #[default]
    Both,
}

/// Parameters of [`CpuBench`] (`TestSpec::params`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CpuBenchParams {
    /// Thread configurations to run.
    pub mode: BenchMode,
    /// Threads for the multi-core pass (`None`: budget workers, else all allowed CPUs).
    pub threads: Option<usize>,
    /// Number of work chunks (the amount of work). Changing it changes the checksum.
    pub chunks: u32,
    /// Timed repetitions per mode (the score uses the median).
    pub repeats: u32,
    /// Run one untimed warm-up pass first.
    pub warmup: bool,
    /// Pin worker `i` of the multi-core pass to the `i`-th allowed CPU.
    pub pin: bool,
    /// Checksum to expect (hex string, `0x` optional). `None` uses the built-in value when
    /// `chunks == 64`, otherwise only cross-pass consistency is checked.
    pub expected_checksum: Option<String>,
}

impl Default for CpuBenchParams {
    fn default() -> Self {
        Self {
            mode: BenchMode::Both,
            threads: None,
            chunks: DEFAULT_CHUNKS,
            repeats: 3,
            warmup: true,
            pin: false,
            expected_checksum: None,
        }
    }
}

/// Digest, operation count and failed intrinsic checks of one chunk.
type ChunkOutput = (u64, u64, Vec<(KernelKind, super::kernels::IntrinsicFailure)>);

/// Runs chunk `index`, returning its digest and operation count, or `None` if stopped. The `bool`
/// is `true` when an intrinsic known-answer check failed (the digest is then still returned).
fn run_chunk(kernels: &mut [Kernel], index: u64, stop: &dyn Fn() -> bool) -> Option<ChunkOutput> {
    let mut digest = mix64(index ^ 0x4348_554E_4B00);
    let mut ops = 0u64;
    let mut fails = Vec::new();
    for (k, kernel) in kernels.iter_mut().enumerate() {
        let out = kernel.run(index.wrapping_mul(0x1_0001).wrapping_add(k as u64), stop)?;
        digest = mix64(digest ^ out.digest).rotate_left(7 + k as u32);
        ops += out.ops;
        if let Some(f) = out.intrinsic {
            fails.push((kernel.kind(), f));
        }
    }
    Some((digest, ops, fails))
}

/// Builds the kernels of one chunk worker. `corrupt` is the test hook that damages one kernel's
/// internal state (ignored outside unit tests).
fn chunk_kernels(corrupt: Option<KernelKind>) -> Result<Vec<Kernel>, String> {
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut kernels: Vec<Kernel> = CHUNK_PLAN.iter().map(|&(k, ws)| Kernel::new(k, ws)).collect::<Result<_, _>>()?;
    #[cfg(test)]
    for k in &mut kernels {
        if Some(k.kind()) == corrupt {
            k.corrupt_internals();
        }
    }
    let _ = corrupt;
    Ok(kernels)
}

/// Checksum plus the intrinsic known-answer failures seen while computing it single-threaded.
struct ReferenceRun {
    checksum: u64,
    failures: Vec<(u64, KernelKind, super::kernels::IntrinsicFailure)>,
}

/// Computes every chunk on the calling thread without timing. `None` when `stop` fired.
fn reference_run(chunks: u32, stop: &dyn Fn() -> bool) -> Result<Option<ReferenceRun>, String> {
    let mut kernels = chunk_kernels(None)?;
    let mut checksum = 0u64;
    let mut failures = Vec::new();
    for i in 0..u64::from(chunks) {
        let Some((d, _, fails)) = run_chunk(&mut kernels, i, stop) else { return Ok(None) };
        checksum = checksum.wrapping_add(mix64(d ^ i.rotate_left(32)));
        failures.extend(fails.into_iter().map(|(k, f)| (i, k, f)));
    }
    Ok(Some(ReferenceRun { checksum, failures }))
}

/// Result of computing every chunk on the calling thread (no timing); used by tests and by tools
/// that need the reference checksum.
///
/// # Errors
/// Allocation failure text.
pub fn reference_checksum(chunks: u32) -> Result<u64, String> {
    reference_run(chunks, &|| false)?.map(|r| r.checksum).ok_or_else(|| "stopped".to_owned())
}

/// Outcome of establishing the reference checksum of a benchmark without a known answer.
enum Reference {
    /// Two runs (or two of three) agree.
    Agreed(ReferenceRun),
    /// No two of three independent single-threaded runs agree: nothing can be called correct.
    Unstable([u64; 3]),
    /// Stopped while computing.
    Stopped,
}

/// Computes the reference twice, a third time on disagreement, and takes the majority.
fn establish_reference(chunks: u32, stop: &dyn Fn() -> bool) -> Result<Reference, String> {
    let Some(a) = reference_run(chunks, stop)? else { return Ok(Reference::Stopped) };
    let Some(b) = reference_run(chunks, stop)? else { return Ok(Reference::Stopped) };
    if a.checksum == b.checksum {
        return Ok(Reference::Agreed(a));
    }
    let Some(c) = reference_run(chunks, stop)? else { return Ok(Reference::Stopped) };
    let sums = [a.checksum, b.checksum, c.checksum];
    if c.checksum == a.checksum {
        Ok(Reference::Agreed(a))
    } else if c.checksum == b.checksum {
        Ok(Reference::Agreed(b))
    } else {
        Ok(Reference::Unstable(sums))
    }
}

fn parse_hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

/// The CPU benchmark engine ([`hypsicare_core::TestKind::CpuBench`]).
#[derive(Debug)]
pub struct CpuBench {
    spec: TestSpec,
    gate: FaultGate,
    /// Unit-test hook (see `Kernel::corrupt_internals`); always `None` in production.
    corrupt: Option<KernelKind>,
}

impl CpuBench {
    /// A benchmark for `spec` (parameters are parsed in `run`).
    #[must_use]
    pub fn new(spec: TestSpec) -> Self {
        Self { spec, gate: FaultGate::default(), corrupt: None }
    }

    /// Unit-test hook: damage the internal state of one kernel in the timed passes.
    #[cfg(test)]
    pub(crate) fn with_internal_corruption(mut self, kind: KernelKind) -> Self {
        self.corrupt = Some(kind);
        self
    }

    /// Overrides the fault-injection gate (test harness flag / environment).
    #[must_use]
    pub fn with_fault_gate(mut self, gate: FaultGate) -> Self {
        self.gate = gate;
        self
    }
}

struct PassOutcome {
    checksum: u64,
    ops: u64,
    elapsed: Duration,
}

impl DiagnosticTest for CpuBench {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let params: CpuBenchParams = match parse_params(&self.spec) {
            Ok(p) => p,
            Err(e) => return early_result(&self.spec, Verdict::Failed { reason: e }, vec![]),
        };
        let fault = match self.gate.extract(&self.spec.params) {
            Ok(f) => f,
            Err(e) => {
                return early_result(
                    &self.spec,
                    Verdict::Unsupported { reason: format!("fault injection refused: {e}") },
                    vec![],
                );
            }
        };
        let ctx = RunCtx::new(&self.spec, sink, fault);
        if params.chunks == 0 {
            return ctx.failed("chunks must be at least 1");
        }
        let cpus = allowed_cpu_count();
        let (planned_threads, thread_note) = worker_plan(&self.spec, params.threads, cpus);
        if let Some(n) = thread_note {
            ctx.note(n);
        }
        let multi_threads = planned_threads.min(params.chunks as usize).max(1);
        let modes: Vec<(&str, usize)> = match params.mode {
            BenchMode::Single => vec![("single", 1)],
            BenchMode::Multi => vec![("multi", multi_threads)],
            BenchMode::Both => vec![("single", 1), ("multi", multi_threads)],
        };
        let expected = params
            .expected_checksum
            .as_deref()
            .and_then(parse_hex)
            .or_else(|| (params.chunks == DEFAULT_CHUNKS).then_some(EXPECTED_CHECKSUM_DEFAULT));
        if params.expected_checksum.is_some() && expected.is_none() {
            return ctx.failed("expected_checksum is not a hexadecimal number");
        }
        let repeats = params.repeats.clamp(1, 100) as usize;
        let total_passes = modes.len() * (repeats + usize::from(params.warmup));
        let mut done_passes = 0usize;
        let halt = || ctx.should_stop(cancel);
        // The reference is never taken from a timed pass: a deterministic fault on the first pass
        // would otherwise define "correct". Without a known answer it is computed up front,
        // single-threaded, and must be reproduced by a second independent run.
        let reference: u64 = if let Some(e) = expected {
            e
        } else {
            ctx.progress("computing the reference checksum".to_owned(), Some(0.0), vec![]);
            match establish_reference(params.chunks, &halt) {
                Err(e) => return ctx.failed(format!("benchmark allocation failed: {e}")),
                Ok(Reference::Stopped) => {
                    if let Some(msg) = ctx.failure() {
                        return ctx.failed(msg);
                    }
                    return ctx.finish(cancel, false, None, vec![]);
                }
                Ok(Reference::Unstable(sums)) => {
                    ctx.report(
                        0,
                        "reference checksum (three single-threaded runs)".to_owned(),
                        "two runs that agree".to_owned(),
                        format!("{}, {}, {}", hex64(sums[0]), hex64(sums[1]), hex64(sums[2])),
                        "the reference computation is not repeatable, so no result can be called correct; the passes were not run"
                            .to_owned(),
                    );
                    return ctx.finish(cancel, false, None, vec![]);
                }
                Ok(Reference::Agreed(r)) => {
                    for (chunk, kind, f) in r.failures {
                        ctx.report(
                            0,
                            format!("reference pass, chunk {chunk}, kernel {}", kind.name()),
                            f.expected,
                            f.actual,
                            f.detail,
                        );
                    }
                    r.checksum
                }
            }
        };
        let mut scores: Vec<Score> = Vec::new();
        let mut medians: Vec<(&str, f64)> = Vec::new();
        let mut natural_end = true;

        'modes: for (mode_name, threads) in &modes {
            let mut rates: Vec<f64> = Vec::new();
            for rep in 0..(repeats + usize::from(params.warmup)) {
                let is_warmup = params.warmup && rep == 0;
                ctx.progress(
                    format!("{mode_name}: {} {rep}", if is_warmup { "warm-up" } else { "timed pass" }),
                    Some(done_passes as f32 / total_passes as f32),
                    vec![("threads".into(), *threads as f64)],
                );
                let Some(out) =
                    self.run_pass(&ctx, cancel, params.chunks, *threads, params.pin && *mode_name == "multi")
                else {
                    if let Some(msg) = ctx.failure() {
                        return ctx.failed(msg);
                    }
                    natural_end = false;
                    break 'modes;
                };
                done_passes += 1;
                if reference != out.checksum {
                    ctx.report(
                        0,
                        format!(
                            "benchmark checksum, mode {mode_name} ({threads} threads), pass {}{}",
                            rep + 1,
                            if is_warmup { " (warm-up)" } else { "" }
                        ),
                        hex64(reference),
                        hex64(out.checksum),
                        "the fixed-work checksum differs from the reference: a computation produced a wrong result"
                            .into(),
                    );
                }
                if !is_warmup {
                    rates.push(out.ops as f64 / out.elapsed.as_secs_f64().max(1e-9) / 1e6);
                }
            }
            rates.sort_by(f64::total_cmp);
            if !rates.is_empty() {
                let median = rates[rates.len() / 2];
                medians.push((mode_name, median));
                scores.push(Score {
                    name: format!("cpu_{mode_name}_core_score"),
                    value: median,
                    unit: "Mops/s".into(),
                    higher_is_better: true,
                });
                scores.push(Score {
                    name: format!("cpu_{mode_name}_core_best"),
                    value: rates.last().copied().unwrap_or(median),
                    unit: "Mops/s".into(),
                    higher_is_better: true,
                });
            }
        }
        if natural_end {
            if let (Some((_, s)), Some((_, m))) =
                (medians.iter().find(|(n, _)| *n == "single"), medians.iter().find(|(n, _)| *n == "multi"))
                && *s > 0.0
            {
                scores.push(Score {
                    name: "cpu_multi_scaling".into(),
                    value: m / s,
                    unit: "x".into(),
                    higher_is_better: true,
                });
            }
            ctx.result_note(format!(
                "work: {} chunks; checksum {} (identical across passes and thread counts when no errors are reported)",
                params.chunks,
                hex64(reference)
            ));
        }
        ctx.result_note(
            "score unit: millions of verified kernel operations per second; checksums are reproducible, scores are not",
        );
        ctx.finish(cancel, natural_end, None, scores)
    }
}

impl CpuBench {
    /// One timed pass over all chunks with `threads` workers. `None` when stopped or failed.
    fn run_pass(
        &self,
        ctx: &RunCtx<'_>,
        cancel: &CancelToken,
        chunks: u32,
        threads: usize,
        pin: bool,
    ) -> Option<PassOutcome> {
        let mut sets: Vec<Mutex<Option<Vec<Kernel>>>> = Vec::with_capacity(threads);
        for _ in 0..threads {
            match chunk_kernels(self.corrupt) {
                Ok(k) => sets.push(Mutex::new(Some(k))),
                Err(e) => {
                    ctx.fail(format!("benchmark allocation failed: {e}"));
                    return None;
                }
            }
        }
        let next = AtomicUsize::new(0);
        let checksum = AtomicU64::new(0);
        let ops = AtomicU64::new(0);
        let aborted = std::sync::atomic::AtomicBool::new(false);
        let cpus = allowed_cpus();
        let t0 = Instant::now();
        run_workers(
            ctx,
            threads,
            |idx| {
                if pin
                    && let Some(&cpu) = cpus.get(idx % cpus.len().max(1))
                    && let Err(e) = pin_current_thread(cpu)
                {
                    ctx.note(format!("worker {idx}: pinning failed: {e}"));
                }
                let Some(mut kernels) = sets[idx].lock().take() else { return };
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    if i >= chunks as usize {
                        break;
                    }
                    let halt = || ctx.should_stop(cancel);
                    let Some((mut digest, n_ops, fails)) = run_chunk(&mut kernels, i as u64, &halt) else {
                        aborted.store(true, Ordering::SeqCst);
                        break;
                    };
                    if let Some(kind) = ctx.fault() {
                        digest = match kind {
                            FaultKind::BitFlip => digest ^ (1 << 13),
                            _ => digest.wrapping_add(1),
                        };
                    }
                    for (kind, f) in fails {
                        ctx.report(
                            idx as u32,
                            format!("chunk {i}, kernel {}", kind.name()),
                            f.expected,
                            f.actual,
                            f.detail,
                        );
                    }
                    checksum.fetch_add(mix64(digest ^ (i as u64).rotate_left(32)), Ordering::SeqCst);
                    ops.fetch_add(n_ops, Ordering::SeqCst);
                }
            },
            || {},
        );
        let elapsed = t0.elapsed();
        if aborted.load(Ordering::SeqCst)
            || ctx.should_stop(cancel) && next.load(Ordering::SeqCst) < chunks as usize
            || cancel.is_cancelled()
        {
            return None;
        }
        Some(PassOutcome { checksum: checksum.load(Ordering::SeqCst), ops: ops.load(Ordering::SeqCst), elapsed })
    }
}
