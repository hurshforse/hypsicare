//! Read throughput and latency measurement ([`hypsicare_core::TestKind::StorageIo`]), read-only.
//!
//! Phases: sequential reads of `seq_bytes` in `block_bytes` units, then random reads of
//! `random_block_bytes` at aligned random offsets. For each phase the engine reports throughput and
//! latency percentiles (p50/p95/p99/p99.9/max). `O_DIRECT` is used where supported; otherwise the
//! page cache is dropped with `posix_fadvise` before each phase and the fallback is noted, because
//! buffered numbers can include cache hits.

use super::target::{AlignedBuf, OpenError, ReadOnlyTarget, percentile};
use crate::common::{FaultGate, RunCtx, early_result, parse_params};
use crate::rng::XorShift64Star;
use hypsicare_core::{CancelToken, Coverage, DiagnosticTest, Reading, Score, TestResult, TestSink, TestSpec, Verdict};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Parameters of [`StorageIo`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageIoParams {
    /// File or block device (required).
    pub path: PathBuf,
    /// Prefer `O_DIRECT`.
    pub direct: bool,
    /// Run the sequential phase.
    pub sequential: bool,
    /// Run the random phase.
    pub random: bool,
    /// Sequential block size.
    pub block_bytes: usize,
    /// Bytes read by the sequential phase (`None`: the whole target up to 256 MiB).
    pub seq_bytes: Option<u64>,
    /// Random block size.
    pub random_block_bytes: usize,
    /// Number of random reads.
    pub random_ops: u32,
    /// Seed of the random offsets.
    pub seed: u64,
    /// Time cap per phase in milliseconds (`None` = no cap besides the amounts above).
    pub phase_time_cap_ms: Option<u64>,
}

impl Default for StorageIoParams {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            direct: true,
            sequential: true,
            random: true,
            block_bytes: 1 << 20,
            seq_bytes: None,
            random_block_bytes: 4096,
            random_ops: 2048,
            seed: 0x10_5EED,
            phase_time_cap_ms: None,
        }
    }
}

/// Test hook that makes the read at the given offset fail with `EIO`.
pub type IoReadErrorHook = Box<dyn FnMut(u64) -> bool + Send>;

/// The read throughput / latency engine.
pub struct StorageIo {
    spec: TestSpec,
    gate: FaultGate,
    error_hook: Option<IoReadErrorHook>,
}

impl std::fmt::Debug for StorageIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageIo").field("spec", &self.spec).finish_non_exhaustive()
    }
}

impl StorageIo {
    /// A test for `spec`.
    #[must_use]
    pub fn new(spec: TestSpec) -> Self {
        Self { spec, gate: FaultGate::default(), error_hook: None }
    }

    /// Installs the simulated read-error test hook.
    #[must_use]
    pub fn with_read_error_hook(mut self, hook: IoReadErrorHook) -> Self {
        self.error_hook = Some(hook);
        self
    }

    /// Overrides the fault-injection gate.
    #[must_use]
    pub fn with_fault_gate(mut self, gate: FaultGate) -> Self {
        self.gate = gate;
        self
    }
}

fn latency_scores(prefix: &str, lat_ns: &mut [u64], scores: &mut Vec<Score>) {
    lat_ns.sort_unstable();
    for (label, p) in [("p50", 50.0), ("p95", 95.0), ("p99", 99.0), ("p99_9", 99.9)] {
        if let Some(v) = percentile(lat_ns, p) {
            scores.push(Score {
                name: format!("{prefix}_latency_{label}"),
                value: v as f64 / 1000.0,
                unit: "µs".into(),
                higher_is_better: false,
            });
        }
    }
    if let Some(v) = lat_ns.last() {
        scores.push(Score {
            name: format!("{prefix}_latency_max"),
            value: *v as f64 / 1000.0,
            unit: "µs".into(),
            higher_is_better: false,
        });
    }
}

impl DiagnosticTest for StorageIo {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let params: StorageIoParams = match parse_params(&self.spec) {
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
        if params.path.as_os_str().is_empty() {
            return ctx.failed("parameter `path` is required");
        }
        if !params.sequential && !params.random {
            return ctx.failed("no phase selected");
        }
        let (target, notes) = match ReadOnlyTarget::open(&params.path, params.direct) {
            Ok(t) => t,
            Err(OpenError::Unsupported(m)) => return ctx.unsupported(m.detail),
            Err(OpenError::Failed(e)) => return ctx.failed(e),
        };
        for n in notes {
            ctx.note(n);
        }
        let block = params.block_bytes.clamp(4096, 64 << 20) / 4096 * 4096;
        let rblock = params.random_block_bytes.clamp(512, 16 << 20).next_multiple_of(4096);
        let size = target.size();
        if size < rblock as u64 || size < 4096 {
            return ctx.unsupported(format!("target is too small ({size} bytes) for the selected block sizes"));
        }
        let mut buf = match AlignedBuf::new(block.max(rblock)) {
            Ok(b) => b,
            Err(e) => return ctx.failed(e),
        };
        let cap = params.phase_time_cap_ms.map(Duration::from_millis);
        let mut scores = Vec::new();
        let mut covered = 0u64;
        let mut natural_end = true;
        let mut short_read_ops = 0u64;
        // What this run planned to sample (the device is far larger; the rest was never attempted).
        let mut planned = 0u64;
        let mut unreadable = 0u64;
        let mut random_done = 0u64;
        let mut seq_ok_bytes = 0u64;
        let mut random_ok = 0u64;

        if params.sequential && natural_end {
            let want = params.seq_bytes.unwrap_or_else(|| size.min(256 << 20)).min(size);
            planned += want;
            target.drop_cache(0, want);
            let mut lat = Vec::with_capacity((want / block as u64 + 1) as usize);
            let (mut pos, t0) = (0u64, Instant::now());
            let mut ok_bytes = 0u64;
            let mut last = Instant::now();
            while pos < want {
                if ctx.should_stop(cancel) || cap.is_some_and(|c| t0.elapsed() >= c) {
                    natural_end = cap.is_some_and(|c| t0.elapsed() >= c) && !ctx.should_stop(cancel);
                    break;
                }
                let n = ((want - pos).min(block as u64)) as usize;
                let rn = n.next_multiple_of(4096);
                let t = Instant::now();
                let r = if self.error_hook.as_mut().is_some_and(|h| h(pos)) {
                    Err(std::io::Error::from_raw_os_error(5))
                } else {
                    target.read_at(&mut buf.as_mut_slice()[..rn], pos)
                };
                let dt = t.elapsed();
                match r {
                    Ok(mut got) => {
                        if ctx.fault().is_some() {
                            got = got.saturating_sub(512);
                        }
                        let got = got.min(n);
                        ok_bytes += got as u64;
                        lat.push(u64::try_from(dt.as_nanos()).unwrap_or(u64::MAX));
                        if got < n && pos + (got as u64) < size {
                            short_read_ops += 1;
                            ctx.report(
                                0,
                                format!("offset {:#x}", pos + got as u64),
                                format!("{n} bytes"),
                                format!("{got} bytes"),
                                format!(
                                    "sequential read returned fewer bytes than the file holds (short read){}",
                                    if ctx.fault_configured() { "; FAULT INJECTION ACTIVE" } else { "" }
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        unreadable += n as u64;
                        ctx.report(
                            0,
                            format!("offset {pos:#x}"),
                            "readable".into(),
                            "read error".into(),
                            format!("read failed: {e}"),
                        );
                    }
                }
                // Failed reads carry no data: they are reported as errors above and kept out of the rate and the
                // latency samples (a fast EIO must not improve the numbers).
                pos += n as u64;
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    ctx.progress(
                        "sequential read",
                        Some(0.5 * pos as f32 / want as f32),
                        vec![("bytes".into(), pos as f64)],
                    );
                }
            }
            let secs = t0.elapsed().as_secs_f64().max(1e-9);
            covered = covered.max(pos);
            seq_ok_bytes = ok_bytes;
            if ok_bytes > 0 {
                scores.push(Score {
                    name: "storage_seq_read_throughput".into(),
                    value: ok_bytes as f64 / 1_000_000.0 / secs,
                    unit: "MB/s".into(),
                    higher_is_better: true,
                });
                latency_scores("storage_seq_read", &mut lat, &mut scores);
            }
        }

        if params.random && natural_end && !ctx.should_stop(cancel) {
            target.drop_cache(0, size);
            let mut rng = XorShift64Star::new(params.seed);
            let slots = (size / rblock as u64).max(1);
            let ops = params.random_ops.max(1);
            planned += u64::from(ops) * rblock as u64;
            let mut lat = Vec::with_capacity(ops as usize);
            let t0 = Instant::now();
            let mut done = 0u32;
            let mut last = Instant::now();
            while done < ops {
                if ctx.should_stop(cancel) {
                    natural_end = false;
                    break;
                }
                if cap.is_some_and(|c| t0.elapsed() >= c) {
                    break;
                }
                let off = rng.below(slots) * rblock as u64;
                let want = ((size - off).min(rblock as u64)) as usize;
                let t = Instant::now();
                let r = if self.error_hook.as_mut().is_some_and(|h| h(off)) {
                    Err(std::io::Error::from_raw_os_error(5))
                } else {
                    target.read_at(&mut buf.as_mut_slice()[..rblock], off)
                };
                let dt = t.elapsed();
                match r {
                    Ok(mut got) => {
                        if ctx.fault().is_some() {
                            got = got.saturating_sub(512);
                        }
                        random_ok += 1;
                        lat.push(u64::try_from(dt.as_nanos()).unwrap_or(u64::MAX));
                        if got < want {
                            short_read_ops += 1;
                            ctx.report(
                                0,
                                format!("offset {off:#x}"),
                                format!("{want} bytes"),
                                format!("{got} bytes"),
                                format!(
                                    "random read returned fewer bytes than requested (short read){}",
                                    if ctx.fault_configured() { "; FAULT INJECTION ACTIVE" } else { "" }
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        unreadable += want as u64;
                        ctx.report(
                            0,
                            format!("offset {off:#x}"),
                            "readable".into(),
                            "read error".into(),
                            format!("read failed: {e}"),
                        );
                    }
                }
                done += 1;
                random_done += 1;
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    ctx.progress(
                        "random read",
                        Some(0.5 + 0.5 * done as f32 / ops as f32),
                        vec![("ops".into(), f64::from(done))],
                    );
                }
            }
            let secs = t0.elapsed().as_secs_f64().max(1e-9);
            if random_ok > 0 {
                scores.push(Score {
                    name: "storage_random_read_iops".into(),
                    value: random_ok as f64 / secs,
                    unit: "IOPS".into(),
                    higher_is_better: true,
                });
                scores.push(Score {
                    name: "storage_random_read_throughput".into(),
                    value: random_ok as f64 * rblock as f64 / 1_000_000.0 / secs,
                    unit: "MB/s".into(),
                    higher_is_better: true,
                });
                latency_scores("storage_random_read", &mut lat, &mut scores);
            }
        }
        if seq_ok_bytes == 0 && random_ok == 0 && unreadable == 0 {
            // Nothing was read (a phase time cap reached before the first read, or stopped at once): there is
            // no measurement, so this cannot be a completed run.
            natural_end = false;
            ctx.request_stop("no read completed before the run ended, so nothing was measured");
        }
        if !target.is_direct() {
            ctx.result_note("buffered fallback: the page cache was dropped before each phase, but results can still contain cache hits");
        }
        ctx.result_note(format!(
            "read-only measurement of {} ({size} bytes); nothing was written",
            target.path().display()
        ));
        if short_read_ops > 0 {
            ctx.result_note(format!(
                "{} observed",
                crate::common::counted(short_read_ops, "short read", "short reads")
            ));
        }
        // Coverage is about what this run sampled, not about the device: `requested` is the planned
        // sample, `inaccessible` only counts reads that failed. Bytes never attempted are explained
        // in the note, they are not "inaccessible".
        let sampled = covered.saturating_add(random_done * rblock as u64).saturating_sub(unreadable);
        let coverage = Coverage {
            requested_bytes: planned,
            covered_bytes: sampled.min(planned),
            inaccessible_bytes: Reading::new(unreadable),
            note: format!(
                "throughput and latency sample the target; they do not read all of it: sampled {sampled} of {planned} planned bytes (sequential {covered} bytes, {random_done} random reads of {rblock} bytes) of a {size}-byte target; {unreadable} bytes failed to read"
            ),
        };
        ctx.finish(cancel, natural_end, Some(coverage), scores)
    }
}
