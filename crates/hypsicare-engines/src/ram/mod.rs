//! The dedicated RAM test engine ([`hypsicare_core::TestKind::Ram`]): usable without any CPU stress
//! workload, honest about how much memory it could actually reach.

pub mod patterns;
pub mod region;

pub use patterns::{PatternKind, pagemap_frame, physical_address};
pub use region::Region;

use crate::common::{
    FaultGate, RunCtx, allowed_cpu_count, early_result, meminfo_bytes, parse_params, run_workers, worker_plan,
};
use hypsicare_core::{
    CancelToken, Coverage, DiagnosticTest, Reading, Score, SysRoot, TestResult, TestSink, TestSpec, Unavailable,
    Verdict,
};
use parking_lot::Mutex;
use patterns::{PatternConfig, Sweeper};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Constant guidance shown next to every RAM result (the UI quotes it verbatim).
pub const OFFLINE_TESTING_GUIDANCE: &str = "A RAM test that runs inside Linux can only test the memory the kernel hands to this \
process. Memory used by the kernel, by other processes and by firmware or hardware reservations cannot be reached, and physical \
addresses cannot be chosen from user space, so some cells are never exercised. For exhaustive coverage boot a dedicated offline \
memory tester (for example MemTest86+ from its own boot medium) with the system otherwise idle, and run several passes.";

/// Why memory is inaccessible to an in-OS test (used in [`Coverage::note`]).
pub const INACCESSIBLE_EXPLANATION: &str = "inaccessible = MemTotal minus the bytes this test covered: it includes memory held by the \
kernel, by other processes, firmware/hardware reservations and the safety margin; physical addresses are not controllable from user space";

/// Parameters of [`RamTest`] (`TestSpec::params`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RamParams {
    /// Bytes to test. `None`: `budget.memory_bytes`, else `fraction_of_available` of `MemAvailable`.
    pub size_bytes: Option<u64>,
    /// Share of `MemAvailable` used when no size is given.
    pub fraction_of_available: f64,
    /// Memory that must stay free (default: the larger of 256 MiB and 5% of `MemTotal`).
    pub safety_margin_bytes: Option<u64>,
    /// Allow exceeding `MemAvailable - margin` (the caller accepts swapping/OOM risk).
    pub allow_exceed_margin: bool,
    /// Worker threads (each tests its own region). Default: budget workers, else CPUs scaled by intensity.
    pub threads: Option<usize>,
    /// Patterns, run in order on every region.
    pub patterns: Vec<PatternKind>,
    /// Number of passes. `None`: repeat until the planned duration ends, or one pass without a duration.
    pub passes: Option<u32>,
    /// Seed of the random patterns.
    pub seed: u64,
    /// Walking-bit shifts (64 covers every bit position).
    pub walking_steps: u32,
    /// `N` of the modulo-N pattern.
    pub modulo_n: usize,
    /// Bit-fade wait in milliseconds.
    pub fade_ms: u64,
    /// Try to `mlock` the regions.
    pub mlock: bool,
    /// Progress interval in milliseconds.
    pub progress_interval_ms: u64,
}

impl Default for RamParams {
    fn default() -> Self {
        Self {
            size_bytes: None,
            fraction_of_available: 0.5,
            safety_margin_bytes: None,
            allow_exceed_margin: false,
            threads: None,
            patterns: PatternKind::standard_set(),
            passes: None,
            seed: 0x5EED_F00D,
            walking_steps: 64,
            modulo_n: 20,
            fade_ms: 10_000,
            mlock: true,
            progress_interval_ms: 250,
        }
    }
}

/// The RAM test engine.
#[derive(Debug)]
pub struct RamTest {
    spec: TestSpec,
    gate: FaultGate,
    sysroot: SysRoot,
    pagemap: PathBuf,
}

impl RamTest {
    /// A RAM test for `spec`, reading `/proc/meminfo` from the real system.
    #[must_use]
    pub fn new(spec: TestSpec) -> Self {
        Self {
            spec,
            gate: FaultGate::default(),
            sysroot: SysRoot::real(),
            pagemap: PathBuf::from("/proc/self/pagemap"),
        }
    }

    /// Overrides the fault-injection gate.
    #[must_use]
    pub fn with_fault_gate(mut self, gate: FaultGate) -> Self {
        self.gate = gate;
        self
    }

    /// Reads `meminfo` through `root` (fixture trees in tests).
    #[must_use]
    pub fn with_sysroot(mut self, root: SysRoot) -> Self {
        self.sysroot = root;
        self
    }

    /// Overrides the pagemap file used for physical-address lookups (tests).
    #[must_use]
    pub fn with_pagemap_path(mut self, path: PathBuf) -> Self {
        self.pagemap = path;
        self
    }
}

/// How much memory a test of `requested` bytes may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPlan {
    /// Bytes the caller asked for after applying the resource budget (the budget is an upper bound,
    /// never exceeded), before the safety margin is applied.
    pub requested: u64,
    /// Bytes to allocate.
    pub bytes: u64,
    /// Explanations (clamping, refused override, missing meminfo).
    pub notes: Vec<String>,
}

/// Applies the safety rules to a request. `Err` means the test must not run (the text says why).
///
/// # Errors
/// When memory cannot be sized safely.
pub fn plan_memory(
    params: &RamParams,
    budget_memory: Option<u64>,
    mem_total: &Reading<u64>,
    mem_available: &Reading<u64>,
) -> Result<MemoryPlan, String> {
    let mut notes = Vec::new();
    // The budget is an upper bound: an explicit size can lower the amount below it, never raise it.
    let explicit = match (params.size_bytes, budget_memory) {
        (Some(s), Some(b)) if s > b => {
            notes.push(format!("requested {} MiB reduced to the memory budget of {} MiB", s >> 20, b >> 20));
            Some(b)
        }
        (Some(s), _) => Some(s),
        (None, b) => b,
    };
    let margin =
        params.safety_margin_bytes.unwrap_or_else(|| (256u64 << 20).max(mem_total.value().map_or(0, |t| t / 20)));
    let requested = match (explicit, mem_available.value()) {
        (Some(r), _) => r,
        (None, Some(avail)) => {
            let f = if params.fraction_of_available.is_finite() {
                params.fraction_of_available.clamp(0.0, 1.0)
            } else {
                0.0
            };
            (*avail as f64 * f) as u64
        }
        (None, None) => return Err("cannot size the test: no size given and MemAvailable is unreadable".into()),
    };
    let Some(&avail) = mem_available.value() else {
        return if params.allow_exceed_margin {
            notes.push(
                "MemAvailable is unreadable; running the requested size because the safety override is set".into(),
            );
            Ok(MemoryPlan { requested, bytes: requested, notes })
        } else {
            Err("MemAvailable is unreadable, so the safety margin cannot be verified (set allow_exceed_margin to override)".into())
        };
    };
    let usable = avail.saturating_sub(margin);
    if requested <= usable {
        return Ok(MemoryPlan { requested, bytes: requested, notes });
    }
    if params.allow_exceed_margin {
        notes.push(format!(
            "requested {} MiB exceeds MemAvailable minus the safety margin ({} MiB); running anyway because the override is set: the system may swap or invoke the OOM killer",
            requested >> 20,
            usable >> 20
        ));
        return Ok(MemoryPlan { requested, bytes: requested, notes });
    }
    if usable == 0 {
        return Err(format!(
            "not enough free memory: MemAvailable {} MiB is within the {} MiB safety margin",
            avail >> 20,
            margin >> 20
        ));
    }
    notes.push(format!(
        "requested {} MiB reduced to {} MiB (MemAvailable {} MiB minus safety margin {} MiB)",
        requested >> 20,
        usable >> 20,
        avail >> 20,
        margin >> 20
    ));
    Ok(MemoryPlan { requested, bytes: usable, notes })
}

impl DiagnosticTest for RamTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let params: RamParams = match parse_params(&self.spec) {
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
        if params.patterns.is_empty() {
            return ctx.failed("no patterns selected");
        }
        if params.passes == Some(0) {
            return ctx.failed("passes must be at least 1");
        }
        let mem_total = meminfo_bytes(&self.sysroot, "MemTotal");
        let mem_avail = meminfo_bytes(&self.sysroot, "MemAvailable");
        let plan = match plan_memory(&params, self.spec.budget.memory_bytes, &mem_total, &mem_avail) {
            Ok(p) => p,
            Err(reason) => return ctx.unsupported(reason),
        };
        for n in &plan.notes {
            ctx.note(n.clone());
        }
        let requested_bytes = plan.requested;
        let ps = region::page_size();
        let (mut workers, worker_note) = worker_plan(&self.spec, params.threads, allowed_cpu_count());
        if let Some(n) = worker_note {
            ctx.note(n);
        }
        let per_worker_cap = (plan.bytes / ps as u64 / 4).max(1) as usize; // at least 4 pages each
        workers = workers.min(per_worker_cap).max(1);
        let per_worker = usize::try_from(plan.bytes / workers as u64).unwrap_or(usize::MAX) / ps * ps;
        if per_worker == 0 {
            return ctx.unsupported("the memory plan is smaller than one page");
        }

        // Allocate every region up front so coverage is exact before any pattern runs.
        let mut regions: Vec<Mutex<Option<Region>>> = Vec::new();
        let mut alloc_error = None;
        for _ in 0..workers {
            match Region::map(per_worker) {
                Ok(r) => regions.push(Mutex::new(Some(r))),
                Err(e) => {
                    alloc_error = Some(e.to_string());
                    break;
                }
            }
        }
        if regions.is_empty() {
            return ctx.failed(format!("could not allocate test memory: {}", alloc_error.unwrap_or_default()));
        }
        if let Some(e) = alloc_error {
            ctx.note(format!(
                "allocation stopped after {} of {workers} regions ({e}); coverage is reduced accordingly",
                regions.len()
            ));
        }
        let workers = regions.len();
        let mut locked = 0usize;
        let mut lock_err = None;
        if params.mlock {
            for r in &regions {
                if let Some(reg) = r.lock().as_mut() {
                    match reg.try_lock() {
                        Ok(()) => locked += 1,
                        Err(e) => {
                            lock_err = Some(e.to_string());
                            break;
                        }
                    }
                }
            }
        }
        let allocated: u64 = regions.iter().map(|r| r.lock().as_ref().map_or(0, |g| g.len_bytes() as u64)).sum();
        let lock_note = if !params.mlock {
            "pages were not locked (mlock disabled): the kernel may swap tested pages out, which reduces what was physically exercised".to_owned()
        } else if locked == workers {
            "all regions were locked in RAM (mlock): tested pages cannot be swapped out".to_owned()
        } else {
            format!(
                "mlock was not permitted ({}); pages may be swapped out during the test, which reduces what was physically exercised",
                lock_err.unwrap_or_default()
            )
        };
        ctx.note(lock_note);

        let cfg = PatternConfig {
            seed: params.seed,
            walking_steps: params.walking_steps,
            modulo_n: params.modulo_n,
            fade: Duration::from_millis(params.fade_ms),
        };
        let patterns = params.patterns.clone();
        let time_bounded = params.passes.is_none() && self.spec.duration_limit.is_some();
        let passes = if time_bounded { u32::MAX } else { params.passes.unwrap_or(1) };
        let verified = AtomicU64::new(0);
        let steps_done = AtomicU64::new(0);
        // Per worker: finished every planned pass / complete passes / completed at least one full
        // pattern sweep of its region (the only thing that makes its bytes "covered").
        let finished_all: Vec<AtomicBool> = (0..workers).map(|_| AtomicBool::new(false)).collect();
        let worker_passes: Vec<AtomicU32> = (0..workers).map(|_| AtomicU32::new(0)).collect();
        let swept: Vec<AtomicBool> = (0..workers).map(|_| AtomicBool::new(false)).collect();
        let region_bytes: Vec<u64> =
            regions.iter().map(|r| r.lock().as_ref().map_or(0, |g| g.len_bytes() as u64)).collect();
        let covered_now = || -> u64 {
            swept.iter().zip(&region_bytes).filter(|(f, _)| f.load(Ordering::SeqCst)).map(|(_, b)| *b).sum()
        };
        let phase = Mutex::new(String::from("starting"));
        let total_steps = (workers as u64) * (patterns.len() as u64) * u64::from(if time_bounded { 1 } else { passes });
        let progress_every = Duration::from_millis(params.progress_interval_ms.max(20));
        let mut last = Instant::now();
        let mut last_bytes = 0u64;
        let pagemap = self.pagemap.clone();

        run_workers(
            &ctx,
            workers,
            |idx| {
                let Some(mut region) = regions[idx].lock().take() else { return };
                let buf = region.as_mut_slice();
                let base = buf.as_ptr() as usize;
                let mut pfn_lookups = 0usize;
                let mut pass = 0u32;
                let mut all_done = true;
                'passes: while pass < passes {
                    pass += 1;
                    for &kind in &patterns {
                        if idx == 0 {
                            *phase.lock() = format!("pass {pass}: {}", kind.name());
                        }
                        let mut sw = Sweeper {
                            buf: &mut *buf,
                            base,
                            worker: idx as u32,
                            ctx: &ctx,
                            cancel,
                            pass,
                            pagemap: &pagemap,
                            pfn_lookups,
                            verified_bytes: &verified,
                            cfg: &cfg,
                        };
                        let ok = sw.run(kind);
                        pfn_lookups = sw.pfn_lookups;
                        if !ok {
                            all_done = false;
                            break 'passes;
                        }
                        swept[idx].store(true, Ordering::SeqCst);
                        steps_done.fetch_add(1, Ordering::Relaxed);
                    }
                    worker_passes[idx].fetch_add(1, Ordering::SeqCst);
                    if time_bounded && ctx.should_stop(cancel) {
                        all_done = false;
                        break;
                    }
                }
                finished_all[idx].store(all_done && !time_bounded, Ordering::SeqCst);
            },
            || {
                if ctx.should_stop(cancel) || last.elapsed() < progress_every {
                    return;
                }
                let bytes = verified.load(Ordering::Relaxed);
                let rate = (bytes - last_bytes) as f64 / last.elapsed().as_secs_f64().max(1e-6);
                last = Instant::now();
                last_bytes = bytes;
                let fraction = if time_bounded {
                    ctx.duration_fraction()
                } else {
                    Some((steps_done.load(Ordering::Relaxed) as f64 / total_steps.max(1) as f64).min(1.0) as f32)
                };
                ctx.progress(
                    phase.lock().clone(),
                    fraction,
                    vec![
                        ("verified_mib".into(), bytes as f64 / 1_048_576.0),
                        ("verify_mib_per_s".into(), rate / 1_048_576.0),
                        ("covered_mib".into(), covered_now() as f64 / 1_048_576.0),
                    ],
                );
            },
        );

        // Completion: every worker finished all planned passes; or, for a time-bounded run that
        // ended by its planned duration, every region completed at least one full pass.
        let no_failure = ctx.failure().is_none();
        let natural_end = no_failure
            && if time_bounded {
                ctx.duration_reached() && worker_passes.iter().all(|p| p.load(Ordering::SeqCst) >= 1)
            } else {
                finished_all.iter().all(|f| f.load(Ordering::SeqCst))
            };
        let covered = covered_now();
        let min_passes = worker_passes.iter().map(|p| p.load(Ordering::SeqCst)).min().unwrap_or(0);
        let inaccessible = match &mem_total {
            Reading::Value(t) => Reading::new(t.saturating_sub(covered)),
            Reading::Unavailable(m) => Reading::missing_with(m.kind, format!("MemTotal unavailable: {}", m.detail)),
        };
        if let Reading::Unavailable(m) = &inaccessible
            && m.kind == Unavailable::NotPresent
        {
            ctx.result_note("MemTotal could not be read; inaccessible memory is unknown");
        }
        let coverage_text = if covered == 0 {
            "The run ended before any region completed one full pattern sweep: no memory was covered.".to_owned()
        } else if covered < allocated {
            format!(
                "Only {} of the {} allocated bytes completed a full pattern sweep before the run ended.",
                covered, allocated
            )
        } else if covered < requested_bytes {
            "Covered is less than requested (see notes).".to_owned()
        } else if min_passes == 0 {
            "Every region completed at least one pattern sweep, but at least one region did not finish a pass of all patterns, so some patterns never ran over some memory."
                .to_owned()
        } else {
            "The requested amount was covered.".to_owned()
        };
        let coverage = Coverage {
            requested_bytes,
            covered_bytes: covered,
            inaccessible_bytes: inaccessible,
            note: format!(
                "{INACCESSIBLE_EXPLANATION}. {} of {} KiB, {}, {} in the least advanced region. {coverage_text}",
                crate::common::counted(workers, "region", "regions"),
                per_worker / 1024,
                crate::common::counted(patterns.len(), "pattern", "patterns"),
                crate::common::counted(min_passes, "complete pass", "complete passes"),
            ),
        };
        ctx.result_note(OFFLINE_TESTING_GUIDANCE);
        let secs = ctx.elapsed().as_secs_f64().max(1e-9);
        let scores = vec![Score {
            name: "ram_verify_throughput".into(),
            value: verified.load(Ordering::Relaxed) as f64 / secs / 1_048_576.0,
            unit: "MiB/s".into(),
            higher_is_better: true,
        }];
        ctx.finish(cancel, natural_end, Some(coverage), scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{CollectingSink, NullSink, ResourceBudget, TestKind};
    use serde_json::json;
    use std::time::Instant;

    const MIB: u64 = 1 << 20;

    fn fixture(total_mib: u64, avail_mib: u64) -> (tempfile::TempDir, SysRoot) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("proc")).unwrap();
        std::fs::write(
            dir.path().join("proc/meminfo"),
            format!(
                "MemTotal:       {} kB\nMemFree: 1 kB\nMemAvailable:   {} kB\n",
                total_mib * 1024,
                avail_mib * 1024
            ),
        )
        .unwrap();
        let root = SysRoot::new(dir.path());
        (dir, root)
    }

    fn spec(params: serde_json::Value, size: u64) -> TestSpec {
        let mut s = TestSpec::new(TestKind::Ram, "ram");
        s.params = params;
        s.budget = ResourceBudget { workers: Some(1), memory_bytes: Some(size), disk_bytes: None, intensity: 1.0 };
        s
    }

    fn light(extra: serde_json::Value) -> serde_json::Value {
        let mut p = json!({"walking_steps": 3, "modulo_n": 3, "mlock": false, "progress_interval_ms": 30});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    }

    #[test]
    fn full_pattern_suite_is_clean_and_coverage_is_exact() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let s = spec(light(json!({})), 2 * MIB);
        let sink = CollectingSink::new();
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", r.verdict, r.mismatches);
        let c = r.coverage.expect("coverage");
        assert_eq!(c.requested_bytes, 2 * MIB);
        assert_eq!(c.covered_bytes, 2 * MIB);
        assert_eq!(c.inaccessible_bytes, Reading::new(16 * 1024 * MIB - 2 * MIB));
        assert!(c.note.contains("kernel") && c.note.contains("physical addresses"), "{}", c.note);
        assert!(r.notes.iter().any(|n| n == OFFLINE_TESTING_GUIDANCE));
        assert!(r.notes.iter().any(|n| n.contains("mlock") || n.contains("locked")), "{:?}", r.notes);
        assert!(r.scores.iter().any(|s| s.name == "ram_verify_throughput" && s.value > 0.0));
        assert!(!sink.progress_events().is_empty() || r.ended.wall_ms - r.started.wall_ms < 100);
    }

    #[test]
    fn coverage_accounting_at_32_mib_two_regions() {
        let (_d, root) = fixture(8 * 1024, 4 * 1024);
        let mut s = spec(light(json!({"patterns": ["solid_0"]})), 32 * MIB);
        s.budget.workers = Some(2);
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.verdict);
        let c = r.coverage.unwrap();
        assert_eq!(c.covered_bytes, 32 * MIB);
        assert_eq!(c.requested_bytes, 32 * MIB);
        assert_eq!(c.inaccessible_bytes, Reading::new((8 * 1024 - 32) * MIB));
        assert_eq!(c.fraction(), Some(1.0));
    }

    #[test]
    fn request_above_safety_margin_is_clamped_and_reported() {
        let (_d, root) = fixture(1024, 300); // margin = max(256 MiB, 51 MiB) -> 44 MiB usable
        let r = RamTest::new(spec(light(json!({"patterns": ["solid_1"]})), 200 * MIB))
            .with_sysroot(root)
            .run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        let c = r.coverage.unwrap();
        assert_eq!(c.requested_bytes, 200 * MIB);
        assert_eq!(c.covered_bytes, 44 * MIB);
        assert!(c.covered_bytes < c.requested_bytes);
        assert!(c.note.contains("less than requested"));
        assert!(r.notes.iter().any(|n| n.contains("reduced to 44 MiB")), "{:?}", r.notes);
    }

    #[test]
    fn plan_memory_rules() {
        let p = RamParams::default();
        let total = Reading::new(16 * 1024 * MIB);
        let avail = Reading::new(4 * 1024 * MIB);
        // Default size: half of available, margin = 5% of total (819 MiB) is below it.
        let plan = plan_memory(&p, None, &total, &avail).unwrap();
        assert_eq!(plan.bytes, 2 * 1024 * MIB);
        // Exceeding: clamped.
        let plan = plan_memory(&p, Some(8 * 1024 * MIB), &total, &avail).unwrap();
        assert_eq!(plan.bytes, 4 * 1024 * MIB - (16 * 1024 * MIB / 20));
        assert!(!plan.notes.is_empty());
        // Explicit override.
        let o = RamParams { allow_exceed_margin: true, ..RamParams::default() };
        assert_eq!(plan_memory(&o, Some(8 * 1024 * MIB), &total, &avail).unwrap().bytes, 8 * 1024 * MIB);
        // Free memory inside the margin: refuse.
        assert!(plan_memory(&p, Some(MIB), &total, &Reading::new(100 * MIB)).is_err());
        // Unreadable meminfo: refuse unless overridden; never guess.
        let missing = Reading::missing(Unavailable::PermissionDenied);
        assert!(plan_memory(&p, Some(MIB), &missing, &missing).is_err());
        assert_eq!(plan_memory(&o, Some(MIB), &missing, &missing).unwrap().bytes, MIB);
        assert!(plan_memory(&p, None, &total, &missing).is_err());
    }

    #[test]
    fn unreadable_meminfo_is_unsupported_not_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let r = RamTest::new(spec(light(json!({})), 2 * MIB))
            .with_sysroot(SysRoot::new(dir.path()))
            .run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }), "{:?}", r.verdict);
        assert!(r.coverage.is_none());
    }

    #[test]
    fn injected_fault_reports_address_and_time_to_first_error() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        // 4 MiB single region = 4 verification chunks per pass over solid_0; after_ops 2 hits chunk 2.
        let mut s =
            spec(light(json!({"patterns": ["solid_0"], "inject_fault": {"after_ops": 2, "kind": "BitFlip"}})), 4 * MIB);
        s.stop.on_first_error = true;
        let sink = CollectingSink::new();
        let r = RamTest::new(s)
            .with_sysroot(root)
            .with_fault_gate(FaultGate::harness(true))
            .run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?}", r.verdict);
        let m = &r.mismatches[0];
        let va = usize::from_str_radix(m.location.trim_start_matches("0x"), 16).unwrap();
        assert_eq!(va % 4096, 0x38, "{}", m.location); // word 7 of the chunk
        assert_eq!(m.expected, "0x0000000000000000");
        assert_eq!(m.actual, "0x0000000000000020");
        assert!(m.detail.contains("persistent") && m.detail.contains("solid_0"));
        assert!(r.time_to_first_error.is_some());
        assert!(r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE"));
        assert_eq!(sink.mismatches().len(), 1);
    }

    #[test]
    fn injection_is_detected_by_every_pattern() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        for kind in PatternKind::standard_set().into_iter().chain([PatternKind::BitFade]) {
            let mut s = spec(
                light(
                    json!({"patterns": [kind], "fade_ms": 20, "inject_fault": {"after_ops": 0, "kind": "WrongResult"}}),
                ),
                MIB,
            );
            s.stop.on_first_error = true;
            let r = RamTest::new(s)
                .with_sysroot(root.clone())
                .with_fault_gate(FaultGate::harness(true))
                .run(&CancelToken::new(), &NullSink);
            assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{kind:?}: {:?}", r.verdict);
            let m = &r.mismatches[0];
            assert!(m.detail.contains(kind.name()), "{kind:?}: {}", m.detail);
            let va = usize::from_str_radix(m.location.trim_start_matches("0x"), 16).unwrap();
            // Every pattern verifies chunk/block starts at a 64 KiB multiple, so the injected word 7 sits at +56.
            assert_eq!(va % 4096, 56, "{kind:?}: {}", m.location);
            assert!(m.detail.contains("flipped bits"));
        }
    }

    #[test]
    fn closed_gate_refuses_injection() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let s = spec(light(json!({"inject_fault": {"after_ops": 0, "kind": "BitFlip"}})), MIB);
        let r = RamTest::new(s)
            .with_sysroot(root)
            .with_fault_gate(FaultGate::harness(false).with_env(None))
            .run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Unsupported { ref reason } if reason.contains("fault injection")),
            "{:?}",
            r.verdict
        );
        assert!(r.mismatches.is_empty());
    }

    #[test]
    fn ram_test_cancels_within_100ms_and_coverage_counts_only_swept_regions() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let s = spec(light(json!({"passes": 100_000})), 32 * MIB);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let t = Instant::now();
            c2.cancel();
            t
        });
        let r = RamTest::new(s).with_sysroot(root).run(&cancel, &NullSink);
        let latency = h.join().unwrap().elapsed();
        assert!(latency < Duration::from_millis(100), "{latency:?}");
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        // Coverage is still reported for an interrupted test; this single region finished at least one
        // full pattern sweep within 400 ms, so it counts.
        let c = r.coverage.unwrap();
        assert!(c.covered_bytes == 32 * MIB || c.covered_bytes == 0, "{}", c.covered_bytes);
    }

    /// Regression: coverage used to be the allocated size even when nothing was verified.
    #[test]
    fn interrupted_before_any_sweep_covers_nothing_and_says_so() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let cancel = CancelToken::new();
        cancel.cancel();
        let r = RamTest::new(spec(light(json!({})), 2 * MIB)).with_sysroot(root).run(&cancel, &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        let c = r.coverage.unwrap();
        assert_eq!(c.requested_bytes, 2 * MIB);
        assert_eq!(c.covered_bytes, 0);
        assert_eq!(c.inaccessible_bytes, Reading::new(16 * 1024 * MIB));
        assert!(c.note.contains("no memory was covered"), "{}", c.note);
        assert!(!c.note.contains("requested amount was covered"), "{}", c.note);
    }

    /// Regression: reaching the planned duration used to turn unfinished RAM work into a pass.
    #[test]
    fn planned_duration_before_a_full_pass_is_interrupted_not_a_pass() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        // Zero planned time: nothing ran.
        let mut s = spec(light(json!({})), 2 * MIB);
        s.duration_limit = Some(Duration::ZERO);
        let r = RamTest::new(s).with_sysroot(root.clone()).run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Interrupted { ref reason } if reason.contains("planned duration")),
            "{:?}",
            r.verdict
        );
        assert_eq!(r.coverage.as_ref().unwrap().covered_bytes, 0);
        // Time-bounded (no explicit passes) with a duration too short for even the first pass of the
        // heavy default pattern set.
        let mut s = spec(light(json!({"walking_steps": 64})), 16 * MIB);
        s.duration_limit = Some(Duration::from_millis(60));
        let r = RamTest::new(s).with_sysroot(root.clone()).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
        let c = r.coverage.unwrap();
        assert!(!c.note.contains("requested amount was covered"), "{}", c.note);
        // Explicit pass count that cannot finish in the planned time.
        let mut s = spec(light(json!({"walking_steps": 64, "passes": 3})), 16 * MIB);
        s.duration_limit = Some(Duration::from_millis(60));
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
    }

    #[test]
    fn time_bounded_run_needs_every_region_to_finish_a_pass() {
        // Two regions, one pass each completes quickly: the planned duration is then a normal end.
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let mut s = spec(light(json!({"patterns": ["solid_0"]})), 2 * MIB);
        s.budget.workers = Some(2);
        s.duration_limit = Some(Duration::from_millis(300));
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.verdict);
    }

    /// Regression: `size_bytes` used to override the budget instead of being capped by it.
    #[test]
    fn memory_budget_is_an_upper_bound() {
        let p = RamParams { size_bytes: Some(1024 * MIB), ..RamParams::default() };
        let total = Reading::new(64 * 1024 * MIB);
        let avail = Reading::new(32 * 1024 * MIB);
        let plan = plan_memory(&p, Some(16 * MIB), &total, &avail).unwrap();
        assert_eq!((plan.requested, plan.bytes), (16 * MIB, 16 * MIB));
        assert!(plan.notes.iter().any(|n| n.contains("memory budget")), "{:?}", plan.notes);
        // A smaller explicit size is honoured.
        let p = RamParams { size_bytes: Some(4 * MIB), ..RamParams::default() };
        assert_eq!(plan_memory(&p, Some(16 * MIB), &total, &avail).unwrap().bytes, 4 * MIB);
        // And the engine agrees: a 1 GiB parameter with a 2 MiB budget covers 2 MiB.
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let s = spec(light(json!({"size_bytes": 1024 * MIB, "patterns": ["solid_0"]})), 2 * MIB);
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        let c = r.coverage.unwrap();
        assert_eq!((c.requested_bytes, c.covered_bytes), (2 * MIB, 2 * MIB));
    }

    #[test]
    fn worker_parameter_cannot_exceed_the_budget() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let mut s = spec(light(json!({"threads": 4, "patterns": ["solid_0"]})), 4 * MIB);
        s.budget.workers = Some(1);
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        assert!(r.coverage.unwrap().note.contains("1 region of"), "one region means one worker");
        assert!(r.notes.iter().any(|n| n.contains("reduced to the resource budget")), "{:?}", r.notes);
    }

    #[test]
    fn misspelt_parameters_are_rejected() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let r =
            RamTest::new(spec(json!({"size": 16 * MIB}), MIB)).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        match r.verdict {
            Verdict::Failed { reason } => assert!(reason.contains("unknown field"), "{reason}"),
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn bit_fade_wait_is_cancellable() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let s = spec(light(json!({"patterns": ["bit_fade"], "fade_ms": 60_000})), MIB);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let t = Instant::now();
            c2.cancel();
            t
        });
        let r = RamTest::new(s).with_sysroot(root).run(&cancel, &NullSink);
        assert!(h.join().unwrap().elapsed() < Duration::from_millis(100));
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }));
    }

    #[test]
    fn time_bounded_run_repeats_passes_and_completes() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        let mut s = spec(light(json!({"patterns": ["solid_0", "address_in_address"]})), MIB);
        s.duration_limit = Some(Duration::from_millis(400));
        let r = RamTest::new(s).with_sysroot(root).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.verdict);
        assert!(r.coverage.unwrap().note.contains("complete pass"));
    }

    #[test]
    fn invalid_parameters() {
        let (_d, root) = fixture(16 * 1024, 8 * 1024);
        for p in [json!({"patterns": []}), json!({"passes": 0}), json!({"patterns": ["nope"]})] {
            let r = RamTest::new(spec(p, MIB)).with_sysroot(root.clone()).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::Failed { .. }), "{:?}", r.verdict);
        }
    }

    proptest::proptest! {
        #[test]
        fn plan_memory_never_exceeds_the_safe_amount_without_override(
            req in 0u64..(64u64 << 30), total in 1u64..(64u64 << 30), avail in 0u64..(64u64 << 30), margin in 0u64..(4u64 << 30), frac in -1.0f64..2.0,
        ) {
            let p = RamParams { safety_margin_bytes: Some(margin), fraction_of_available: frac, ..RamParams::default() };
            if let Ok(plan) = plan_memory(&p, Some(req), &Reading::new(total), &Reading::new(avail)) {
                proptest::prop_assert!(plan.bytes <= avail.saturating_sub(margin));
                proptest::prop_assert!(plan.bytes <= req);
            }
            if let Ok(plan) = plan_memory(&p, None, &Reading::new(total), &Reading::new(avail)) {
                proptest::prop_assert!(plan.bytes <= avail.saturating_sub(margin));
            }
        }
    }
}
