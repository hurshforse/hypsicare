//! Verified-arithmetic CPU stress (in the spirit of torture tests such as Prime95, independently
//! implemented). Workers repeatedly run kernels whose results are known and compare them; any
//! deviation is a verified error.
//!
//! * Working-set classes: small (cache resident), medium (shared-cache sized), large (far beyond
//!   cache, memory-bus heavy) and blend (cycles through all three).
//! * Modes: sustained, burst (alternating load/idle), per-core cycling (one pinned core at a time).
//! * Every (kernel, working-set) digest is established once, before any load starts, on the
//!   portable scalar code path: two runs on two different pinned cores that must agree, a third
//!   run on a third core deciding by majority (no majority means the slot is unverifiable and is
//!   dropped). The cores used are recorded in the result. Every worker on every core is then
//!   compared against that one reference, and kernels additionally carry intrinsic known-answer
//!   checks (Lucas-Lehmer residues, NTT and FFT round trips). For the kernels without an intrinsic
//!   check (SHA-256, CRC, integer mix, matrix) the reference is the same code as the workers run, so
//!   it is only as trustworthy as the cores it was computed on: a deterministic fault shared by the
//!   reference cores would make healthy workers disagree, and the result then says so.

use super::kernels::{Kernel, KernelKind, KernelOutput};
use crate::common::{
    FaultGate, RunCtx, allowed_cpus, current_cpu, early_result, hex64, parse_params, pin_current_thread, run_workers,
    stress_worker_plan,
};
use hypsicare_core::testing::FaultKind;
use hypsicare_core::{CancelToken, DiagnosticTest, Reading, Score, SysRoot, TestResult, TestSink, TestSpec, Verdict};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Working-set class of a stress iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkingSet {
    /// Fits in L1/L2.
    Small,
    /// Sized for the shared L3.
    Medium,
    /// Far beyond cache: memory-bus heavy.
    Large,
    /// Cycles small, medium and large.
    #[default]
    Blend,
}

impl WorkingSet {
    /// Name used in locations and metrics.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::Blend => "blend",
        }
    }
}

/// Load shape of a stress run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StressMode {
    /// Constant load on all workers.
    #[default]
    Sustained,
    /// All workers alternate `load_ms` of work with `idle_ms` of sleep (synchronised phases).
    Burst {
        /// Load phase length.
        load_ms: u64,
        /// Idle phase length.
        idle_ms: u64,
    },
    /// Exactly one pinned core loads at a time, `dwell_ms` per core, to expose single-core
    /// instability under boost clocks.
    PerCore {
        /// Time each core is loaded before moving to the next.
        dwell_ms: u64,
    },
}

/// Per-class working-set sizes in bytes (per worker).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkingSetBytes {
    /// Small class size.
    pub small: usize,
    /// Medium class size.
    pub medium: usize,
    /// Large class size (further limited by the memory budget and available RAM).
    pub large: usize,
}

impl Default for WorkingSetBytes {
    fn default() -> Self {
        Self { small: 192 * 1024, medium: 8 * 1024 * 1024, large: 64 * 1024 * 1024 }
    }
}

/// Parameters of [`CpuStress`] (`TestSpec::params`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CpuStressParams {
    /// Kernels to cycle through (default: all).
    pub kernels: Vec<KernelKind>,
    /// Working-set class.
    pub working_set: WorkingSet,
    /// Class sizes.
    pub ws_bytes: WorkingSetBytes,
    /// Load shape.
    pub mode: StressMode,
    /// Explicit worker count (otherwise the budget, otherwise CPUs scaled by intensity).
    pub threads: Option<usize>,
    /// Pin worker `i` to the `i`-th allowed CPU. Always on in per-core mode, and applied automatically when
    /// there is at least one worker per allowed CPU (so a mismatch names the core that computed it).
    pub pin: bool,
    /// How long a worker stays on one (kernel, class) before moving on, in milliseconds.
    pub dwell_ms: u64,
    /// Progress report interval in milliseconds.
    pub progress_interval_ms: u64,
}

impl Default for CpuStressParams {
    fn default() -> Self {
        Self {
            kernels: KernelKind::ALL.to_vec(),
            working_set: WorkingSet::Blend,
            ws_bytes: WorkingSetBytes::default(),
            mode: StressMode::Sustained,
            threads: None,
            pin: false,
            dwell_ms: 400,
            progress_interval_ms: 250,
        }
    }
}

const SEED: u64 = 0x5EED_0001;

/// Longest accepted burst phase, per-core dwell and similar durations (24 h): anything larger is a
/// typo, and unbounded values would overflow the phase arithmetic.
const MAX_PHASE_MS: u64 = 24 * 60 * 60 * 1000;

/// The CPU stress engine ([`hypsicare_core::TestKind::CpuStress`]).
pub struct CpuStress {
    spec: TestSpec,
    gate: FaultGate,
    sysroot: SysRoot,
    /// Unit-test hook (see `Kernel::corrupt_internals`).
    #[cfg(test)]
    corrupt: Option<KernelKind>,
    /// Unit-test hook applied to every reference run (the core it ran on, its output).
    #[cfg(test)]
    reference_hook: Option<ReferenceHook>,
}

impl std::fmt::Debug for CpuStress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuStress").field("spec", &self.spec).finish_non_exhaustive()
    }
}

impl CpuStress {
    /// A stress test for `spec`.
    #[must_use]
    pub fn new(spec: TestSpec) -> Self {
        Self {
            spec,
            gate: FaultGate::default(),
            sysroot: SysRoot::real(),
            #[cfg(test)]
            corrupt: None,
            #[cfg(test)]
            reference_hook: None,
        }
    }

    /// Unit-test hook: damage the internal state of one kernel in the workers (not in the reference).
    #[cfg(test)]
    pub(crate) fn with_internal_corruption(mut self, kind: KernelKind) -> Self {
        self.corrupt = Some(kind);
        self
    }

    /// Unit-test hook: damage the result of reference runs (called with the core the run used).
    #[cfg(test)]
    pub(crate) fn with_reference_hook(mut self, hook: ReferenceHook) -> Self {
        self.reference_hook = Some(hook);
        self
    }

    /// Overrides the fault-injection gate.
    #[must_use]
    pub fn with_fault_gate(mut self, gate: FaultGate) -> Self {
        self.gate = gate;
        self
    }

    /// Reads `/proc/meminfo` through `root` (fixture trees in tests).
    #[must_use]
    pub fn with_sysroot(mut self, root: SysRoot) -> Self {
        self.sysroot = root;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Class {
    Small,
    Medium,
    Large,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }
}

struct Plan {
    /// (kernel, class, ws bytes) in schedule order.
    slots: Vec<(KernelKind, Class, usize)>,
}

fn build_plan(p: &CpuStressParams, sizes: [usize; 3]) -> Plan {
    let classes: Vec<Class> = match p.working_set {
        WorkingSet::Small => vec![Class::Small],
        WorkingSet::Medium => vec![Class::Medium],
        WorkingSet::Large => vec![Class::Large],
        WorkingSet::Blend => vec![Class::Small, Class::Medium, Class::Large],
    };
    let mut slots = Vec::new();
    for &c in &classes {
        for &k in &p.kernels {
            let ws = match c {
                Class::Small => sizes[0],
                Class::Medium => sizes[1],
                Class::Large => sizes[2],
            };
            slots.push((k, c, ws));
        }
    }
    Plan { slots }
}

/// Digest of one reference slot, or why it is unverifiable.
type Slot = (KernelKind, Class);

/// How the reference digest of one slot was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReferenceDecision {
    /// The first two runs agreed.
    Agreed(u64),
    /// The first two runs disagreed and the third matched one of them.
    Majority(u64),
    /// No two of three runs agree (or the third run never happened): nothing may be adopted.
    Unverifiable,
}

/// Decides the reference from two digests, calling `third` only when they differ. Neither of two
/// disagreeing digests is ever adopted without a matching third.
fn decide_reference(first: u64, second: u64, third: impl FnOnce() -> Option<u64>) -> ReferenceDecision {
    if first == second {
        return ReferenceDecision::Agreed(first);
    }
    match third() {
        Some(t) if t == first || t == second => ReferenceDecision::Majority(t),
        _ => ReferenceDecision::Unverifiable,
    }
}

/// Owned form of the test hook that damages reference runs.
#[cfg(test)]
type ReferenceHook = Box<dyn Fn(Option<usize>, &mut KernelOutput) + Send + Sync>;

/// Hook applied to every reference run (identity in production; unit tests use it to damage the result of
/// reference runs on chosen cores).
type RefFixup<'a> = &'a (dyn Fn(Option<usize>, &mut KernelOutput) + Sync);

/// The cores the reference runs use: two different ones that must agree and a third that breaks a tie.
/// With a single allowed CPU all three are that CPU (the caller says so).
fn reference_cpus(cpus: &[usize]) -> [Option<usize>; 3] {
    match cpus {
        [] => [None; 3],
        [only] => [Some(*only); 3],
        [first, .., last] if cpus.len() == 2 => [Some(*first), Some(*last), Some(*first)],
        _ => [Some(cpus[0]), Some(cpus[cpus.len() / 2]), Some(cpus[cpus.len() - 1])],
    }
}

/// One scalar reference run on its own thread pinned to `cpu` (when given and permitted). Returns the output
/// and the core the run really used (`None` when unpinned).
fn run_reference(
    cpu: Option<usize>,
    kernel: &mut Kernel,
    stop: &(dyn Fn() -> bool + Sync),
    fixup: RefFixup<'_>,
) -> Option<(KernelOutput, Option<usize>)> {
    let work = |kernel: &mut Kernel| {
        let used = cpu.filter(|&c| pin_current_thread(c).is_ok());
        kernel.run_scalar(SEED, stop).map(|mut o| {
            fixup(used, &mut o);
            (o, used)
        })
    };
    let spawned = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("hyp-cpu-ref".into())
            .spawn_scoped(scope, || work(&mut *kernel))
            .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
    });
    match spawned {
        Ok(r) => r,
        // No thread could be created: run unpinned on the caller rather than not at all.
        Err(_) => kernel.run_scalar(SEED, stop).map(|mut o| {
            fixup(None, &mut o);
            (o, None)
        }),
    }
}

fn cpu_name(c: Option<usize>) -> String {
    c.map_or_else(|| "an unpinned core".to_owned(), |c| format!("cpu {c}"))
}

/// Establishes the reference digest of every distinct (kernel, class) of the plan, before any load exists.
/// Returns the verified references and the cores they were computed on; slots whose reference could not be
/// established (no two of three scalar runs agree) are reported once and left out. `None` when stopped.
#[allow(clippy::type_complexity)]
fn establish_references(
    ctx: &RunCtx<'_>,
    plan: &Plan,
    cpus: &[usize],
    stop: &(dyn Fn() -> bool + Sync),
    fixup: RefFixup<'_>,
) -> Result<Option<(HashMap<Slot, u64>, Vec<usize>)>, String> {
    let mut refs: HashMap<Slot, u64> = HashMap::new();
    let mut seen: Vec<Slot> = Vec::new();
    let on = reference_cpus(cpus);
    let total = plan.slots.len().max(1);
    for (n, &(kind, class, ws)) in plan.slots.iter().enumerate() {
        let key = (kind, class);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        ctx.progress(format!("computing reference results ({}/{total})", n + 1), Some(n as f32 / total as f32), vec![]);
        let mut kernel = Kernel::new(kind, ws)?;
        let loc = || format!("reference computation kernel {} set {}", kind.name(), class.name());
        let Some((mut o1, c1)) = run_reference(on[0], &mut kernel, stop, fixup) else { return Ok(None) };
        let Some((mut o2, c2)) = run_reference(on[1], &mut kernel, stop, fixup) else { return Ok(None) };
        let mut o3: Option<(KernelOutput, Option<usize>)> = None;
        let mut stopped = false;
        let decision = decide_reference(o1.digest, o2.digest, || {
            o3 = run_reference(on[2], &mut kernel, stop, fixup);
            stopped = o3.is_none();
            o3.as_ref().map(|(o, _)| o.digest)
        });
        if stopped {
            return Ok(None);
        }
        for o in [Some(&mut o1), Some(&mut o2), o3.as_mut().map(|(o, _)| o)].into_iter().flatten() {
            if let Some(f) = o.intrinsic.take() {
                ctx.report(
                    0,
                    loc(),
                    f.expected,
                    f.actual,
                    format!("intrinsic check failed during the reference run: {}", f.detail),
                );
            }
        }
        if let Some((o3, c3)) = o3.as_ref() {
            let detail = match decision {
                ReferenceDecision::Unverifiable => format!(
                    "three scalar reference runs (on {}, {} and {}) gave three different results: this kernel/set \
                     cannot be verified and is skipped",
                    cpu_name(c1),
                    cpu_name(c2),
                    cpu_name(*c3)
                ),
                ReferenceDecision::Majority(d) => {
                    let dissent = if d == o1.digest { c2 } else { c1 };
                    format!(
                        "two scalar reference runs (on {} and {}) disagreed; a third on {} decided by majority. \
                         The dissenting core is {}: suspect it",
                        cpu_name(c1),
                        cpu_name(c2),
                        cpu_name(*c3),
                        cpu_name(dissent)
                    )
                }
                ReferenceDecision::Agreed(_) => String::new(),
            };
            ctx.report(
                0,
                loc(),
                "identical results from identical runs".into(),
                format!("{}, {}, {}", hex64(o1.digest), hex64(o2.digest), hex64(o3.digest)),
                detail,
            );
        }
        let majority = match decision {
            ReferenceDecision::Agreed(d) | ReferenceDecision::Majority(d) => Some(d),
            ReferenceDecision::Unverifiable => None,
        };
        if let Some(d) = majority {
            refs.insert(key, d);
        }
    }
    let mut used: Vec<usize> = on.iter().flatten().copied().collect();
    used.sort_unstable();
    used.dedup();
    Ok(Some((refs, used)))
}

impl DiagnosticTest for CpuStress {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let params: CpuStressParams = match parse_params(&self.spec) {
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
        if params.kernels.is_empty() {
            return ctx.failed("no kernels selected");
        }
        match params.mode {
            StressMode::Burst { load_ms, idle_ms } => {
                if load_ms == 0 || idle_ms == 0 {
                    return ctx.failed("burst mode needs load_ms and idle_ms greater than zero");
                }
                if load_ms > MAX_PHASE_MS || idle_ms > MAX_PHASE_MS {
                    return ctx.failed(format!("burst phases may not exceed {MAX_PHASE_MS} ms (24 h)"));
                }
            }
            StressMode::PerCore { dwell_ms } => {
                if dwell_ms == 0 {
                    return ctx.failed("per-core mode needs dwell_ms greater than zero");
                }
                if dwell_ms > MAX_PHASE_MS {
                    return ctx.failed(format!("per-core dwell_ms may not exceed {MAX_PHASE_MS} ms (24 h)"));
                }
            }
            StressMode::Sustained => {}
        }
        let cpus = allowed_cpus();
        let n_cpus = cpus.len().max(1);
        let per_core = matches!(params.mode, StressMode::PerCore { .. });
        let (mut workers, worker_note) = stress_worker_plan(&self.spec, params.threads, per_core, n_cpus);
        if let Some(n) = worker_note {
            ctx.result_note(n);
        }
        // One worker per core (or more): pin them, so the core named in a mismatch is where it was computed.
        let pin = params.pin || per_core || (workers >= n_cpus && !cpus.is_empty());

        // Memory sizing: per-worker class sizes, limited by the budget and by RAM actually available.
        // The cap is honoured by running fewer workers, never by exceeding it.
        let mut sizes = [params.ws_bytes.small, params.ws_bytes.medium, params.ws_bytes.large];
        let mut avail_note = None;
        let mut mem_cap = self.spec.budget.memory_bytes;
        match crate::common::meminfo_bytes(&self.sysroot, "MemAvailable") {
            Reading::Value(avail) => {
                let cap = avail / 4;
                mem_cap = Some(mem_cap.map_or(cap, |m| m.min(cap)));
            }
            Reading::Unavailable(m) => {
                avail_note = Some(format!(
                    "MemAvailable unreadable ({}); large working set capped at 32 MiB per worker",
                    m.detail
                ));
                sizes[2] = sizes[2].min(32 << 20);
            }
        }
        if let Some(total) = mem_cap {
            let max_workers = usize::try_from(total >> 20).unwrap_or(usize::MAX).max(1);
            if workers > max_workers {
                ctx.result_note(format!(
                    "{workers} workers reduced to {max_workers}: the memory budget of {} KiB leaves at least 1 MiB per worker",
                    total / 1024
                ));
                workers = max_workers;
            }
            let per_worker = usize::try_from(total / workers as u64).unwrap_or(usize::MAX).max(1);
            let before = sizes;
            for s in &mut sizes {
                *s = (*s).min(per_worker);
            }
            if sizes != before {
                ctx.result_note(format!(
                    "working sets limited by memory budget/availability: small {} KiB, medium {} KiB, large {} KiB per worker",
                    sizes[0] / 1024,
                    sizes[1] / 1024,
                    sizes[2] / 1024
                ));
            }
        }
        if let Some(n) = avail_note {
            ctx.result_note(n);
        }
        let mut plan = build_plan(&params, sizes);

        // References first, single-threaded, before any load exists.
        let halt_setup = || ctx.should_stop_setup(cancel);
        #[cfg(test)]
        let fixup = |cpu: Option<usize>, o: &mut KernelOutput| {
            if let Some(h) = &self.reference_hook {
                h(cpu, o);
            }
        };
        #[cfg(not(test))]
        let fixup = |_: Option<usize>, _: &mut KernelOutput| {};
        let (refs, ref_cpus) = match establish_references(&ctx, &plan, &cpus, &halt_setup, &fixup) {
            Err(e) => return ctx.failed(format!("could not allocate the reference kernels: {e}")),
            Ok(None) => {
                if let Some(msg) = ctx.failure() {
                    return ctx.failed(msg);
                }
                return ctx.finish(cancel, false, None, vec![]);
            }
            Ok(Some(r)) => r,
        };
        match ref_cpus.as_slice() {
            [] => ctx.result_note("reference results were computed on unpinned threads (no allowed-CPU list)"),
            [only] => ctx.result_note(format!(
                "only cpu {only} is available, so the reference results were computed on the same core that is tested: a fault of that core cannot be told apart from a correct reference"
            )),
            many => ctx.result_note(format!(
                "reference results were computed on cpus {} (two runs on different cores had to agree)",
                many.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
            )),
        }
        let planned_slots = plan.slots.len();
        plan.slots.retain(|(k, c, _)| refs.contains_key(&(*k, *c)));
        if plan.slots.is_empty() {
            ctx.result_note("no kernel produced a repeatable reference result, so nothing could be verified");
            return ctx.finish(cancel, false, None, vec![]);
        }
        if plan.slots.len() < planned_slots {
            ctx.result_note(format!(
                "{} of {planned_slots} kernel/working-set combinations were skipped because their reference was not repeatable",
                planned_slots - plan.slots.len()
            ));
        }
        ctx.start_planned_clock();

        let pin_failures = std::sync::atomic::AtomicUsize::new(0);
        let iterations = std::sync::atomic::AtomicU64::new(0);
        let ops_total = std::sync::atomic::AtomicU64::new(0);
        let active = std::sync::atomic::AtomicUsize::new(0);
        let verified_by: Vec<std::sync::atomic::AtomicU64> =
            (0..workers).map(|_| std::sync::atomic::AtomicU64::new(0)).collect();
        let mismatched: Vec<std::sync::atomic::AtomicBool> =
            (0..workers).map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
        let unpinned_mismatch = std::sync::atomic::AtomicBool::new(false);
        let pinned_cpu: Vec<std::sync::atomic::AtomicUsize> =
            (0..workers).map(|_| std::sync::atomic::AtomicUsize::new(usize::MAX)).collect();
        let dwell = Duration::from_millis(params.dwell_ms.max(1));
        let t0 = ctx.t0;

        // Phase helpers shared by all workers (pure functions of elapsed time).
        let load_phase = |idx: usize| -> bool {
            let ms = t0.elapsed().as_millis() as u64;
            match params.mode {
                StressMode::Sustained => true,
                // Both phases were validated to be in 1..=MAX_PHASE_MS, so the sum cannot overflow.
                StressMode::Burst { load_ms, idle_ms } => ms % (load_ms + idle_ms) < load_ms,
                StressMode::PerCore { dwell_ms } => (ms / dwell_ms) as usize % workers == idx,
            }
        };

        let mut last_progress = Instant::now();
        let mut last_iters = 0u64;
        let progress_every = Duration::from_millis(params.progress_interval_ms.max(20));
        run_workers(
            &ctx,
            workers,
            |idx| {
                let core = if pin {
                    let cpu = cpus.get(idx % n_cpus).copied();
                    match cpu {
                        Some(c) => match pin_current_thread(c) {
                            Ok(()) => {
                                pinned_cpu[idx].store(c, std::sync::atomic::Ordering::Relaxed);
                                Some(c)
                            }
                            Err(e) => {
                                pin_failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                ctx.note(format!("worker {idx}: could not pin to cpu {c}: {e}"));
                                None
                            }
                        },
                        None => None,
                    }
                } else {
                    None
                };
                let mut current: Option<(usize, Kernel, Instant)> = None;
                let mut slot_idx = idx % plan.slots.len();
                let mut iter = 0u64;
                loop {
                    if ctx.should_stop(cancel) {
                        break;
                    }
                    if !load_phase(idx) {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    active.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // Switch (kernel, class) after the dwell time (drops big buffers on the way).
                    let switch = match &current {
                        None => true,
                        Some((_, _, since)) => since.elapsed() >= dwell,
                    };
                    if switch {
                        if current.is_some() {
                            slot_idx = (slot_idx + 1) % plan.slots.len();
                        }
                        let (kind, _, ws) = plan.slots[slot_idx];
                        drop(current.take());
                        match Kernel::new(kind, ws) {
                            Ok(k) => {
                                #[cfg(test)]
                                let mut k = k;
                                #[cfg(test)]
                                if self.corrupt == Some(kind) {
                                    k.corrupt_internals();
                                }
                                current = Some((slot_idx, k, Instant::now()));
                            }
                            Err(e) => {
                                ctx.fail(format!("worker {idx}: {e}"));
                                active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    let Some((si, kernel, _)) = current.as_mut() else { break };
                    let (kind, class, _) = plan.slots[*si];
                    let halt = || ctx.should_stop(cancel);
                    let Some(out) = kernel.run(SEED, &halt) else {
                        active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        break;
                    };
                    iter += 1;
                    iterations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    ops_total.fetch_add(out.ops, std::sync::atomic::Ordering::Relaxed);
                    verified_by[idx].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let loc = |ctx_iter: u64| match core {
                        Some(c) => {
                            format!("worker {idx} core {c} kernel {} set {} iter {ctx_iter}", kind.name(), class.name())
                        }
                        // An unpinned thread may have moved since it computed the result: never name a core.
                        None => {
                            let last = current_cpu().map_or_else(|| "unknown".to_owned(), |c| c.to_string());
                            format!(
                                "worker {idx} core unknown (unpinned; last seen on cpu {last}, approximate) kernel {} set {} iter {ctx_iter}",
                                kind.name(),
                                class.name()
                            )
                        }
                    };
                    let want = refs[&(kind, class)];
                    let mut digest = out.digest;
                    let injected = ctx.fault();
                    if let Some(kind) = injected {
                        digest = match kind {
                            FaultKind::BitFlip => digest ^ (1 << 17),
                            _ => digest.wrapping_add(1),
                        };
                    }
                    if digest != want || out.intrinsic.is_some() {
                        // Re-run once to tell a persistent error from a transient one.
                        let rerun = kernel.run(SEED, &halt).map(|o| o.digest);
                        let class_txt = match rerun {
                            Some(d) if d == want => "transient: an immediate re-run matched the reference",
                            Some(_) => "persistent: an immediate re-run also deviated",
                            None => "re-run interrupted",
                        };
                        let mut detail = class_txt.to_owned();
                        if let Some(f) = &out.intrinsic {
                            detail.push_str(&format!(
                                "; intrinsic check failed: {} (expected {}, got {})",
                                f.detail, f.expected, f.actual
                            ));
                        }
                        if injected.is_some() {
                            detail.push_str("; FAULT INJECTION ACTIVE");
                        }
                        // An intrinsic failure with an intact digest reports the kernel's own known answer.
                        let (expected, actual) = match &out.intrinsic {
                            Some(f) if digest == want => (f.expected.clone(), f.actual.clone()),
                            _ => (hex64(want), hex64(digest)),
                        };
                        mismatched[idx].store(true, std::sync::atomic::Ordering::Relaxed);
                        if core.is_none() {
                            unpinned_mismatch.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        ctx.report(idx as u32, loc(iter), expected, actual, detail);
                    }
                    active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
            },
            || {
                if ctx.should_stop(cancel) {
                    return;
                }
                if last_progress.elapsed() >= progress_every {
                    let it = iterations.load(std::sync::atomic::Ordering::Relaxed);
                    let dt = last_progress.elapsed().as_secs_f64();
                    let rate = (it - last_iters) as f64 / dt.max(1e-6);
                    last_progress = Instant::now();
                    last_iters = it;
                    ctx.progress(
                        "stress running",
                        ctx.duration_fraction(),
                        vec![
                            ("iterations".into(), it as f64),
                            ("iterations_per_s".into(), rate),
                            ("workers".into(), workers as f64),
                            ("active_workers".into(), active.load(std::sync::atomic::Ordering::Relaxed) as f64),
                        ],
                    );
                }
            },
        );
        if pin_failures.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            ctx.result_note("thread pinning was not permitted for some workers; core attribution is best-effort");
        } else if pin {
            ctx.result_note("workers pinned with sched_setaffinity");
        }
        if pin && !params.pin && !per_core {
            // The parameter said unpinned; one worker per allowed CPU is pinned anyway so that a mismatch names the
            // core that computed it. Say so rather than silently overriding the setting.
            ctx.result_note(
                "pin was off in the parameters, but the workers cover every allowed CPU, so each was pinned to one core (exact core attribution)",
            );
        }
        if unpinned_mismatch.load(std::sync::atomic::Ordering::Relaxed) {
            ctx.result_note(
                "some mismatches came from unpinned workers: the core named for them is only where the thread was last seen, not necessarily where the result was computed (pin the workers for exact attribution)",
            );
        }
        let bad_workers = mismatched.iter().filter(|m| m.load(std::sync::atomic::Ordering::Relaxed)).count();
        if bad_workers >= 2 && bad_workers * 2 > workers {
            ctx.result_note(format!(
                "{bad_workers} of {workers} workers disagree with the reference result. That is more likely a wrong reference than {bad_workers} faulty cores: the reference was computed on {}; suspect those cores as well",
                ref_cpus.iter().map(|c| format!("cpu {c}")).collect::<Vec<_>>().join(", ")
            ));
        }
        if matches!(params.mode, StressMode::PerCore { .. }) && cpus.is_empty() {
            ctx.result_note("allowed CPU list unavailable; per-core cycling used worker indices only");
        }
        // An open-ended stress run that reached its planned duration is a completion only if every
        // worker (and so every pinned core) made at least one verified comparison.
        let starved: Vec<String> = (0..workers)
            .filter(|&i| verified_by[i].load(std::sync::atomic::Ordering::Relaxed) == 0)
            .map(|i| match pinned_cpu[i].load(std::sync::atomic::Ordering::Relaxed) {
                usize::MAX => format!("worker {i}"),
                c => format!("worker {i} (cpu {c})"),
            })
            .collect();
        if ctx.duration_reached() && !starved.is_empty() {
            ctx.result_note(format!(
                "the planned duration ended before {} completed a single verified comparison, so those cores were not tested",
                starved.join(", ")
            ));
        }
        let natural_end = ctx.duration_reached() && ctx.failure().is_none() && starved.is_empty();
        let secs = ctx.elapsed().as_secs_f64().max(1e-9);
        let scores = vec![
            Score {
                name: "stress_kernel_mops".into(),
                value: ops_total.load(std::sync::atomic::Ordering::Relaxed) as f64 / secs / 1e6,
                unit: "Mops/s".into(),
                higher_is_better: true,
            },
            Score {
                name: "stress_iterations".into(),
                value: iterations.load(std::sync::atomic::Ordering::Relaxed) as f64,
                unit: "iterations".into(),
                higher_is_better: true,
            },
        ];
        ctx.finish(cancel, natural_end, None, scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: when the two reference runs disagreed, the old code adopted the first digest and
    /// then reported every later *correct* iteration as a persistent mismatch.
    #[test]
    fn reference_decision_never_adopts_a_digest_without_a_matching_run() {
        assert_eq!(decide_reference(5, 5, || panic!("no third run needed")), ReferenceDecision::Agreed(5));
        // The odd one out may be the first run: the majority is the second digest.
        assert_eq!(decide_reference(9, 5, || Some(5)), ReferenceDecision::Majority(5));
        assert_eq!(decide_reference(5, 9, || Some(5)), ReferenceDecision::Majority(5));
        assert_eq!(decide_reference(5, 9, || Some(9)), ReferenceDecision::Majority(9));
        assert_eq!(decide_reference(5, 9, || Some(7)), ReferenceDecision::Unverifiable);
        assert_eq!(decide_reference(5, 9, || None), ReferenceDecision::Unverifiable);
    }
}
