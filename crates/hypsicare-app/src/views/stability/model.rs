//! The test plan the user edits (checklist, options, presets, global controls) and its conversion into
//! engine test specs. One function builds the specs, so the estimate line and the Start action cannot
//! disagree.

// The module is private to the view; its items are documented but not exported.
#![allow(unreachable_pub)]

use hypsicare_core::{ResourceBudget, TestKind, TestSpec};
use hypsicare_engines::cpu::KernelKind;
use hypsicare_engines::cpu::stress::{CpuStressParams, StressMode, WorkingSet};
use hypsicare_engines::ram::{PatternKind, RamParams};
use hypsicare_engines::storage::{StorageVerifyParams, StorageWriteParams, WritePattern};
use hypsicare_engines::{HostFacts, ResourceEstimate, estimate_resources};
use hypsicare_gpu::compute::{ComputeMode, ComputeParams, ComputeWorkload};
use hypsicare_gpu::vram::VramParams;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

/// A testable component of the checklist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Component {
    /// Processor stress.
    Cpu,
    /// System memory.
    Ram,
    /// Storage read verification or a bounded write test.
    Storage,
    /// GPU compute.
    Gpu,
    /// Video memory.
    Vram,
}

impl Component {
    /// Checklist order.
    pub const ALL: [Component; 5] = [Self::Cpu, Self::Ram, Self::Storage, Self::Gpu, Self::Vram];

    /// Checklist label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Ram => "RAM",
            Self::Storage => "Storage",
            Self::Gpu => "GPU compute",
            Self::Vram => "VRAM",
        }
    }

    /// One line under the label.
    #[must_use]
    pub fn blurb(self) -> &'static str {
        match self {
            Self::Cpu => "Verified-arithmetic stress on every selected thread",
            Self::Ram => "Pattern tests on memory Linux hands to the test",
            Self::Storage => "Read verification, or a bounded temporary-file write test",
            Self::Gpu => "Verified calculations or sustained GPU heat",
            Self::Vram => "Pattern tests on video memory",
        }
    }
}

/// The presets row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresetChoice {
    /// Five minutes of CPU stress with a RAM test beside it.
    Quick,
    /// One hour of the same.
    Sustained,
    /// Load and idle in turns.
    Alternating,
    /// The user's own mix.
    Custom,
}

impl PresetChoice {
    /// The order of the row.
    pub const ALL: [PresetChoice; 4] = [Self::Quick, Self::Sustained, Self::Alternating, Self::Custom];

    /// The engine preset this choice stands for (the engines own the preset wording).
    #[must_use]
    pub fn engine(self) -> hypsicare_engines::Preset {
        match self {
            Self::Quick => hypsicare_engines::Preset::QuickCheck,
            Self::Sustained => hypsicare_engines::Preset::Sustained,
            Self::Alternating => hypsicare_engines::Preset::AlternatingLoadIdle,
            Self::Custom => hypsicare_engines::Preset::Custom,
        }
    }

    /// Button text: the engines' own label (`Quick check (5 min)`), so a preset reads the same in the
    /// checklist, in the recorded test names and in Results.
    #[must_use]
    pub fn label(self) -> &'static str {
        self.engine().label()
    }

    /// Short name written into test names so Results can show the preset: the label without its duration.
    #[must_use]
    pub fn short(self) -> &'static str {
        match self {
            Self::Quick => "Quick check",
            Self::Sustained => "Sustained",
            Self::Alternating => "Alternating load / idle",
            Self::Custom => "Custom",
        }
    }

    /// What the preset does, for the tooltip.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Quick => "CPU stress and a RAM test side by side for five minutes.",
            Self::Sustained => "The same load for one hour: finds faults that only show when the machine is hot.",
            Self::Alternating => {
                "CPU load for 15 s, idle for 15 s, repeated for 20 minutes: catches boost and idle transition faults."
            }
            Self::Custom => "Your own selection. Editing any option switches to Custom.",
        }
    }
}

/// How the CPU load is shaped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuMode {
    /// Constant load.
    Sustained,
    /// Load and idle phases.
    Burst,
    /// One core at a time.
    PerCore,
}

impl CpuMode {
    /// All modes.
    pub const ALL: [CpuMode; 3] = [Self::Sustained, Self::Burst, Self::PerCore];

    /// Label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Sustained => "Sustained",
            Self::Burst => "Load / idle bursts",
            Self::PerCore => "One core at a time",
        }
    }
}

/// CPU options.
#[derive(Debug, Clone, PartialEq)]
pub struct CpuOpts {
    /// Kernels that run (never empty when started).
    pub kernels: BTreeSet<KernelKind>,
    /// Working set size class.
    pub working_set: WorkingSet,
    /// Load shape.
    pub mode: CpuMode,
    /// Burst: load phase in seconds.
    pub burst_load_s: u32,
    /// Burst: idle phase in seconds.
    pub burst_idle_s: u32,
    /// Threads (`None`: the configured default, or all).
    pub threads: Option<usize>,
}

impl Default for CpuOpts {
    fn default() -> Self {
        Self {
            kernels: KernelKind::ALL.into_iter().collect(),
            working_set: WorkingSet::Blend,
            mode: CpuMode::Sustained,
            burst_load_s: 15,
            burst_idle_s: 15,
            threads: None,
        }
    }
}

/// How much memory the RAM test takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RamAmount {
    /// A share of the memory available now, in percent.
    PercentOfAvailable(f64),
    /// An exact amount in GiB.
    Gib(f64),
}

/// RAM options.
#[derive(Debug, Clone, PartialEq)]
pub struct RamOpts {
    /// Amount.
    pub amount: RamAmount,
    /// Patterns that run (never empty when started).
    pub patterns: BTreeSet<usize>,
    /// Stop after this many passes (`None`: until the duration ends).
    pub passes: Option<u32>,
    /// Lock the pages in RAM so they cannot be swapped out.
    pub mlock: bool,
    /// Walking-bit shifts per address (64 is exhaustive; the quick check uses 8).
    pub walking_steps: u32,
}

/// The RAM patterns offered, in checklist order.
pub const RAM_PATTERNS: [PatternKind; 11] = [
    PatternKind::Solid0,
    PatternKind::Solid1,
    PatternKind::Checkerboard,
    PatternKind::WalkingOnes,
    PatternKind::WalkingZeros,
    PatternKind::AddressInAddress,
    PatternKind::InverseAddress,
    PatternKind::Random,
    PatternKind::BlockMoves,
    PatternKind::ModuloStride,
    PatternKind::BitFade,
];

/// The indexes into [`RAM_PATTERNS`] of the standard pattern set (everything but the slow bit-fade).
fn standard_patterns() -> BTreeSet<usize> {
    (0..RAM_PATTERNS.len() - 1).collect()
}

impl Default for RamOpts {
    fn default() -> Self {
        Self {
            amount: RamAmount::PercentOfAvailable(25.0),
            patterns: standard_patterns(),
            passes: None,
            mlock: true,
            walking_steps: RamParams::default().walking_steps,
        }
    }
}

/// What the storage test does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    /// Reads a file or device twice and compares; writes nothing.
    ReadVerify,
    /// Writes a bounded temporary file, reads it back, deletes it.
    WriteTest,
}

/// The write patterns offered.
pub const WRITE_PATTERNS: [WritePattern; 4] =
    [WritePattern::Random, WritePattern::Zeros, WritePattern::Ones, WritePattern::Alternating];

/// Storage options.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageOpts {
    /// Read verification or write test.
    pub mode: StorageMode,
    /// Read verification: the file or device to read.
    pub read_path: String,
    /// Read verification: examine at most this many MiB.
    pub read_limit_mib: u64,
    /// Write test: directory of the temporary file.
    pub write_dir: String,
    /// Write test: the explicit cap on the temporary file, in MiB.
    pub write_cap_mib: u64,
    /// Write test: indexes into [`WRITE_PATTERNS`].
    pub write_patterns: BTreeSet<usize>,
}

impl Default for StorageOpts {
    fn default() -> Self {
        Self {
            mode: StorageMode::ReadVerify,
            read_path: String::new(),
            read_limit_mib: 1024,
            write_dir: String::new(),
            write_cap_mib: 64,
            write_patterns: BTreeSet::from([0, 3]),
        }
    }
}

/// GPU compute options.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuOpts {
    /// Verification or continuous heat production.
    pub mode: ComputeMode,
    /// Which workload.
    pub workload: ComputeWorkload,
}

impl Default for GpuOpts {
    fn default() -> Self {
        Self { mode: ComputeMode::Burst, workload: ComputeWorkload::All }
    }
}

/// VRAM options.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VramOpts {
    /// Explicit amount in MiB (`None`: automatic, bounded by the engine's cap and 80 % of VRAM).
    pub mib: Option<u64>,
    /// Passes over the pattern set.
    pub passes: u32,
}

impl Default for VramOpts {
    fn default() -> Self {
        Self { mib: None, passes: 1 }
    }
}

/// The temperature limit a new plan starts with: heavy tests must not run into the thermal limit of the hardware
/// unless the user chooses so (the box is unticked explicitly).
pub const DEFAULT_TEMP_LIMIT_C: f64 = 90.0;

/// Controls that apply to every test of a run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Globals {
    /// Planned duration of the open-ended tests, in minutes.
    pub duration_min: u32,
    /// Stop a test at its first verified error.
    pub stop_on_first_error: bool,
    /// Stop a test when the temperature it watches exceeds this (`None`: no limit): the CPU sensor for CPU
    /// and RAM tests, the GPU core sensor for GPU compute and VRAM tests. Storage tests are not covered.
    pub temp_limit_c: Option<f64>,
    /// Stop a test after this many errors (`None`: no limit).
    pub max_errors: Option<u64>,
}

impl Default for Globals {
    fn default() -> Self {
        Self { duration_min: 5, stop_on_first_error: false, temp_limit_c: Some(DEFAULT_TEMP_LIMIT_C), max_errors: None }
    }
}

/// Everything the user can edit.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// The selected preset.
    pub preset: PresetChoice,
    /// Ticked checklist entries.
    pub enabled: BTreeSet<Component>,
    /// CPU options.
    pub cpu: CpuOpts,
    /// RAM options.
    pub ram: RamOpts,
    /// Storage options.
    pub storage: StorageOpts,
    /// GPU options.
    pub gpu: GpuOpts,
    /// VRAM options.
    pub vram: VramOpts,
    /// Global controls.
    pub globals: Globals,
}

impl Default for Plan {
    fn default() -> Self {
        Self::for_preset(PresetChoice::Quick)
    }
}

impl Plan {
    /// The plan a preset stands for. `Custom` is the quick check's selection, ready to be edited.
    #[must_use]
    pub fn for_preset(p: PresetChoice) -> Self {
        let mut plan = Self {
            preset: p,
            enabled: BTreeSet::from([Component::Cpu, Component::Ram]),
            cpu: CpuOpts::default(),
            ram: RamOpts::default(),
            storage: StorageOpts::default(),
            gpu: GpuOpts::default(),
            vram: VramOpts::default(),
            globals: Globals::default(),
        };
        match p {
            PresetChoice::Quick | PresetChoice::Custom => {
                plan.ram.walking_steps = 8;
                plan.globals.duration_min = 5;
            }
            PresetChoice::Sustained => plan.globals.duration_min = 60,
            PresetChoice::Alternating => {
                plan.enabled = BTreeSet::from([Component::Cpu]);
                plan.cpu.mode = CpuMode::Burst;
                plan.globals.duration_min = 20;
            }
        }
        plan
    }

    /// Applies `p`'s selection and options but keeps the user's global limits and storage entries.
    pub fn apply_preset(&mut self, p: PresetChoice) {
        if p == PresetChoice::Custom {
            self.preset = p;
            return;
        }
        let keep = (self.globals, self.storage.clone());
        *self = Self::for_preset(p);
        self.globals.stop_on_first_error = keep.0.stop_on_first_error;
        self.globals.temp_limit_c = keep.0.temp_limit_c;
        self.globals.max_errors = keep.0.max_errors;
        self.storage = keep.1;
    }

    /// The plan a suggested test stands for (the Incident view's hand-off): only the component of
    /// `spec.kind` is ticked, with the target, duration and stop conditions of `spec`; everything else is
    /// the quick check's default. `Err` names why the kind has no place in this checklist (it runs from
    /// another view), and the plan is then left as it was.
    pub fn for_suggestion(&self, spec: &TestSpec) -> Result<Self, String> {
        let component = match spec.kind {
            TestKind::CpuStress | TestKind::CpuBench => Component::Cpu,
            TestKind::Ram => Component::Ram,
            TestKind::StorageRead | TestKind::StorageWrite | TestKind::StorageIo => Component::Storage,
            TestKind::GpuCompute => Component::Gpu,
            TestKind::Vram => Component::Vram,
            TestKind::GpuStress | TestKind::GpuMooseBench => {
                return Err("This test runs from Hypsi Bench (stress mode), not from this checklist.".to_string());
            }
            other => {
                return Err(format!(
                    "The {} test is started from its own view, not from this checklist.",
                    other.name()
                ));
            }
        };
        let mut plan = Self::for_preset(PresetChoice::Custom);
        plan.enabled = BTreeSet::from([component]);
        plan.globals = self.globals;
        if let Some(d) = spec.duration_limit {
            plan.globals.duration_min = u32::try_from((d.as_secs() / 60).clamp(1, 24 * 60)).unwrap_or(5);
        }
        plan.globals.stop_on_first_error |= spec.stop.on_first_error;
        plan.globals.max_errors = spec.stop.max_errors.or(plan.globals.max_errors);
        plan.globals.temp_limit_c = spec.stop.max_temp_c.or(plan.globals.temp_limit_c);
        plan.storage = self.storage.clone();
        if component == Component::Gpu
            && let Ok(params) = serde_json::from_value::<ComputeParams>(spec.params.clone())
        {
            plan.gpu.mode = params.mode;
            plan.gpu.workload = params.workload;
        }
        if component == Component::Storage {
            let text = |k: &str| spec.params.get(k).and_then(|v| v.as_str()).map(str::to_string);
            if spec.kind == TestKind::StorageRead {
                plan.storage.mode = StorageMode::ReadVerify;
                if let Some(p) = text("path") {
                    plan.storage.read_path = p;
                }
            } else {
                plan.storage.mode = StorageMode::WriteTest;
                if let Some(d) = text("dir") {
                    plan.storage.write_dir = d;
                }
            }
        }
        Ok(plan)
    }

    /// Whether `c` is ticked.
    #[must_use]
    pub fn has(&self, c: Component) -> bool {
        self.enabled.contains(&c)
    }
}

/// What the plan is built against: the machine and the configured budgets.
#[derive(Debug, Clone)]
pub struct Env {
    /// Machine facts.
    pub host: HostFacts,
    /// `settings.test_default_workers`.
    pub default_workers: Option<usize>,
    /// `settings.test_memory_margin_percent`.
    pub memory_margin_percent: u8,
    /// Installed video memory, when known.
    pub vram_total: Option<u64>,
}

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

fn minutes(m: u32) -> Duration {
    Duration::from_secs(u64::from(m.clamp(1, 24 * 60)) * 60)
}

fn name(base: &str, plan: &Plan) -> String {
    format!("{base} \u{b7} {}", plan.preset.short())
}

fn apply_globals(spec: &mut TestSpec, g: &Globals) {
    spec.stop.on_first_error = g.stop_on_first_error;
    spec.stop.max_errors = g.max_errors.filter(|n| *n > 0);
    spec.stop.max_temp_c = g.temp_limit_c.filter(|t| t.is_finite());
}

/// The worker count the plan asks for before CPU and RAM share the machine.
fn workers(plan: &Plan, env: &Env) -> usize {
    plan.cpu.threads.or(env.default_workers).unwrap_or(env.host.logical_cpus).clamp(1, env.host.logical_cpus.max(1))
}

/// Worker threads of the RAM test.
fn ram_workers(plan: &Plan, env: &Env) -> usize {
    workers(plan, env).clamp(1, 8)
}

/// Worker threads of CPU stress. When nobody pinned a thread count and the RAM test runs alongside, the CPU
/// test leaves the RAM test's workers their share, so the default plan never asks for more threads than the
/// machine has. A count the user or the settings chose is kept as it is (the estimate line shows the sharing).
fn cpu_workers(plan: &Plan, env: &Env) -> usize {
    let base = workers(plan, env);
    if plan.cpu.threads.is_none() && env.default_workers.is_none() && plan.has(Component::Ram) {
        base.saturating_sub(ram_workers(plan, env)).max(1)
    } else {
        base
    }
}

fn cpu_spec(plan: &Plan, env: &Env) -> TestSpec {
    let o = &plan.cpu;
    let mode = match o.mode {
        CpuMode::Sustained => StressMode::Sustained,
        CpuMode::Burst => StressMode::Burst {
            load_ms: u64::from(o.burst_load_s.max(1)) * 1000,
            idle_ms: u64::from(o.burst_idle_s.max(1)) * 1000,
        },
        CpuMode::PerCore => StressMode::PerCore { dwell_ms: 5_000 },
    };
    let mut s = TestSpec::new(TestKind::CpuStress, name("CPU stress", plan));
    let params = CpuStressParams {
        kernels: o.kernels.iter().copied().collect(),
        working_set: o.working_set,
        mode,
        threads: Some(cpu_workers(plan, env)),
        ..CpuStressParams::default()
    };
    s.params = serde_json::to_value(params).unwrap_or_default();
    s.duration_limit = Some(minutes(plan.globals.duration_min));
    s.budget =
        ResourceBudget { workers: Some(cpu_workers(plan, env)), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
    apply_globals(&mut s, &plan.globals);
    s
}

fn ram_spec(plan: &Plan, env: &Env) -> TestSpec {
    let o = &plan.ram;
    let mut ram = RamParams {
        patterns: o.patterns.iter().filter_map(|i| RAM_PATTERNS.get(*i).copied()).collect(),
        passes: o.passes,
        mlock: o.mlock,
        walking_steps: o.walking_steps,
        ..RamParams::default()
    };
    match o.amount {
        RamAmount::PercentOfAvailable(p) => ram.fraction_of_available = (p / 100.0).clamp(0.0, 1.0),
        RamAmount::Gib(g) => ram.size_bytes = Some((g.max(0.0) * GIB as f64) as u64),
    }
    if let Some(total) = env.host.mem_total {
        ram.safety_margin_bytes = Some(total / 100 * u64::from(env.memory_margin_percent.clamp(5, 50)));
    }
    let mut s = TestSpec::new(TestKind::Ram, name("RAM test", plan));
    s.params = serde_json::to_value(ram).unwrap_or_default();
    s.duration_limit = Some(minutes(plan.globals.duration_min));
    s.budget =
        ResourceBudget { workers: Some(ram_workers(plan, env)), memory_bytes: None, disk_bytes: None, intensity: 1.0 };
    apply_globals(&mut s, &plan.globals);
    s
}

fn storage_spec(plan: &Plan) -> TestSpec {
    let o = &plan.storage;
    let mut s;
    match o.mode {
        StorageMode::ReadVerify => {
            s = TestSpec::new(TestKind::StorageRead, name("Storage read", plan));
            let p = StorageVerifyParams {
                path: PathBuf::from(o.read_path.trim()),
                max_bytes: Some(o.read_limit_mib.max(1) * MIB),
                ..StorageVerifyParams::default()
            };
            s.params = serde_json::to_value(p).unwrap_or_default();
            s.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: None, intensity: 0.2 };
        }
        StorageMode::WriteTest => {
            s = TestSpec::new(TestKind::StorageWrite, name("Storage write", plan));
            let cap = o.write_cap_mib.max(1) * MIB;
            let p = StorageWriteParams {
                dir: PathBuf::from(o.write_dir.trim()),
                size_bytes: Some(cap),
                patterns: o.write_patterns.iter().filter_map(|i| WRITE_PATTERNS.get(*i).copied()).collect(),
                ..StorageWriteParams::default()
            };
            s.params = serde_json::to_value(p).unwrap_or_default();
            s.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: Some(cap), intensity: 0.5 };
        }
    }
    // storage tests end when their bounded work is done; no CPU or GPU sensor describes a drive, so only the
    // global error limits apply
    let g = Globals { temp_limit_c: None, ..plan.globals };
    apply_globals(&mut s, &g);
    s
}

fn gpu_spec(plan: &Plan) -> TestSpec {
    let o = plan.gpu;
    let mode = o.mode;
    let title = if mode == ComputeMode::Heat { "GPU heat stress" } else { "GPU compute" };
    let mut s = TestSpec::new(TestKind::GpuCompute, name(title, plan));
    s.params = serde_json::to_value(ComputeParams { mode, workload: o.workload, ..ComputeParams::default() })
        .unwrap_or_default();
    if mode != ComputeMode::Burst {
        s.duration_limit = Some(minutes(plan.globals.duration_min));
    }
    s.budget = ResourceBudget::with_intensity(1.0);
    apply_globals(&mut s, &plan.globals);
    s
}

fn vram_spec(plan: &Plan, env: &Env) -> TestSpec {
    let o = plan.vram;
    let mut s = TestSpec::new(TestKind::Vram, name("VRAM test", plan));
    let p = VramParams {
        budget_bytes: o.mib.map(|m| m.max(1) * MIB),
        vram_total_bytes: env.vram_total,
        passes: o.passes.max(1),
        ..VramParams::default()
    };
    s.params = serde_json::to_value(p).unwrap_or_default();
    s.budget = ResourceBudget::with_intensity(1.0);
    apply_globals(&mut s, &plan.globals);
    s
}

/// Problems that stop the plan from starting.
#[must_use]
pub fn validate(plan: &Plan) -> Vec<String> {
    let mut e = Vec::new();
    if plan.enabled.is_empty() {
        e.push("Tick at least one component.".to_string());
    }
    if plan.has(Component::Cpu) && plan.cpu.kernels.is_empty() {
        e.push("CPU: choose at least one kernel.".into());
    }
    if plan.has(Component::Ram) {
        if plan.ram.patterns.is_empty() {
            e.push("RAM: choose at least one pattern.".into());
        }
        if matches!(plan.ram.amount, RamAmount::Gib(g) if !(g.is_finite() && g > 0.0))
            || matches!(plan.ram.amount, RamAmount::PercentOfAvailable(p) if !(p.is_finite() && p > 0.0))
        {
            e.push("RAM: the amount must be greater than zero.".into());
        }
    }
    if plan.has(Component::Storage) {
        let s = &plan.storage;
        match s.mode {
            StorageMode::ReadVerify if s.read_path.trim().is_empty() => {
                e.push("Storage: enter the file or device to read.".into());
            }
            StorageMode::WriteTest if s.write_dir.trim().is_empty() => {
                e.push("Storage: enter the directory for the temporary file.".into());
            }
            StorageMode::WriteTest if s.write_patterns.is_empty() => {
                e.push("Storage: choose at least one write pattern.".into());
            }
            _ => {}
        }
    }
    if plan.globals.duration_min == 0 {
        e.push("The duration must be at least one minute.".into());
    }
    e
}

/// The specs of the plan, one per ticked component, in checklist order.
///
/// # Errors
/// The problems of [`validate`].
pub fn build_specs(plan: &Plan, env: &Env) -> Result<Vec<TestSpec>, Vec<String>> {
    let problems = validate(plan);
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut v = Vec::new();
    for c in Component::ALL {
        if !plan.has(c) {
            continue;
        }
        v.push(match c {
            Component::Cpu => cpu_spec(plan, env),
            Component::Ram => ram_spec(plan, env),
            Component::Storage => storage_spec(plan),
            Component::Gpu => gpu_spec(plan),
            Component::Vram => vram_spec(plan, env),
        });
    }
    Ok(v)
}

/// What a run will use.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Estimate {
    /// CPU, RAM and storage, from the engines.
    pub engine: ResourceEstimate,
    /// Video memory the GPU tests will take at most, if any GPU test is in the plan and the amount is known.
    pub vram_bytes: Option<u64>,
    /// Number of GPU tests.
    pub gpu_tests: usize,
    /// Tests the engines say will not run (with the reason).
    pub blockers: Vec<String>,
}

/// The upper bound of the VRAM a VRAM spec will take.
fn vram_bound(spec: &TestSpec, vram_total: Option<u64>) -> Option<u64> {
    let p: VramParams = serde_json::from_value(spec.params.clone()).ok()?;
    match (p.budget_bytes, vram_total) {
        (Some(b), Some(t)) => Some(b.min(t)),
        (Some(b), None) => Some(b),
        (None, Some(t)) => Some(p.auto_cap_bytes.min(t / 10 * 8)),
        (None, None) => Some(p.auto_cap_bytes),
    }
}

/// The memory a spec will take, as lines for the start confirmation: what a RAM test locks (the amount it is
/// asked for, or the share of what is available, and the margin kept free) and the video memory of a VRAM test.
/// Empty for other kinds. Amounts that depend on a fact the host did not report say so instead of guessing.
#[must_use]
pub fn memory_lines(spec: &TestSpec, env: &Env) -> Vec<String> {
    use crate::units::format_bytes;
    let gib = |b: u64| format_bytes(b as f64);
    match spec.kind {
        TestKind::Ram => {
            let Ok(p) = serde_json::from_value::<RamParams>(spec.params.clone()) else {
                return vec!["    locks memory (the amount could not be read from the plan)".to_string()];
            };
            let lock = if p.mlock { "locks" } else { "fills" };
            let margin = p
                .safety_margin_bytes
                .map_or_else(|| "a default margin kept free".to_string(), |m| format!("{} kept free", gib(m)));
            let line = match (p.size_bytes, env.host.mem_available) {
                (Some(sz), Some(av)) => {
                    format!("    {lock} up to {} (of {} available; {margin})", gib(sz), gib(av))
                }
                (Some(sz), None) => format!("    {lock} up to {} (available memory unknown; {margin})", gib(sz)),
                (None, Some(av)) => {
                    let share = (p.fraction_of_available.clamp(0.0, 1.0) * av as f64) as u64;
                    format!(
                        "    {lock} up to {} ({:.0} % of the {} available; {margin})",
                        gib(share),
                        p.fraction_of_available.clamp(0.0, 1.0) * 100.0,
                        gib(av)
                    )
                }
                (None, None) => format!(
                    "    {lock} {:.0} % of the available memory (the amount available is unknown; {margin})",
                    p.fraction_of_available.clamp(0.0, 1.0) * 100.0
                ),
            };
            vec![line]
        }
        TestKind::Vram => match vram_bound(spec, env.vram_total) {
            Some(b) => vec![format!("    takes up to {} of video memory", gib(b))],
            None => vec!["    takes video memory (the amount could not be read from the plan)".to_string()],
        },
        _ => Vec::new(),
    }
}

/// The estimate for `specs` on `env`.
#[must_use]
pub fn estimate(specs: &[TestSpec], env: &Env) -> Estimate {
    let mut out = Estimate::default();
    for s in specs {
        match s.kind {
            TestKind::Vram => {
                out.gpu_tests += 1;
                out.vram_bytes =
                    Some(out.vram_bytes.unwrap_or(0).saturating_add(vram_bound(s, env.vram_total).unwrap_or(0)));
            }
            TestKind::GpuCompute => out.gpu_tests += 1,
            _ => {
                let e = estimate_resources(s, &env.host);
                out.blockers.extend(
                    e.notes.iter().filter(|n| n.starts_with("would not run")).map(|n| format!("{}: {n}", s.name)),
                );
                out.engine.add(&e);
            }
        }
    }
    out
}

/// The persistent estimate line: `Will use 16 of 32 threads, 8.0 GiB RAM, 0 B disk writes.`
#[must_use]
pub fn estimate_line(est: &Estimate, host: &HostFacts) -> String {
    use crate::units::format_bytes;
    let mut s = format!(
        "Will use {} of {} threads, {} RAM, {} disk writes",
        est.engine.threads,
        host.logical_cpus,
        format_bytes(est.engine.memory_bytes as f64),
        format_bytes(est.engine.disk_write_bytes as f64),
    );
    if let Some(v) = est.vram_bytes {
        s.push_str(&format!(", up to {} VRAM", format_bytes(v as f64)));
    }
    if est.gpu_tests > 0 && est.vram_bytes.is_none() {
        s.push_str(&format!(", {} GPU test{}", est.gpu_tests, if est.gpu_tests == 1 { "" } else { "s" }));
    }
    s.push('.');
    s
}

/// The preset a spec belongs to, from the name the plan gave it (`CPU stress · Quick check`).
#[must_use]
pub fn preset_of_name(name: &str) -> Option<&str> {
    let (_, p) = name.rsplit_once(" \u{b7} ")?;
    PresetChoice::ALL.iter().map(|c| c.short()).find(|s| *s == p.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_engines::{Preset, PresetOptions, preset_specs};

    fn env() -> Env {
        Env {
            host: HostFacts { logical_cpus: 16, mem_total: Some(32 * GIB), mem_available: Some(20 * GIB) },
            default_workers: None,
            memory_margin_percent: 15,
            vram_total: Some(12 * GIB),
        }
    }

    #[test]
    fn the_quick_check_matches_the_engine_preset() {
        let e = env();
        let mine = build_specs(&Plan::for_preset(PresetChoice::Quick), &e).expect("valid");
        let theirs = preset_specs(Preset::QuickCheck, &PresetOptions::new(e.host.clone()));
        assert_eq!(mine.len(), theirs.len());
        for (m, t) in mine.iter().zip(&theirs) {
            assert_eq!((m.kind, m.duration_limit), (t.kind, t.duration_limit));
            if m.kind == TestKind::CpuStress {
                // The view and the engine preset agree: CPU stress leaves the RAM workers their share of the
                // CPUs (see `cpu_and_ram_together_never_ask_for_more_threads_than_the_machine_has`) and never
                // asks for more threads than the machine has.
                assert!(t.budget.workers.is_some_and(|w| w <= e.host.logical_cpus));
            }
            assert_eq!(m.budget.workers, t.budget.workers, "{:?}", m.kind);
        }
        // the RAM test of the preset uses the same pattern count, share and walking steps
        let a: RamParams = serde_json::from_value(mine[1].params.clone()).expect("ram params");
        let b: RamParams = serde_json::from_value(theirs[1].params.clone()).expect("ram params");
        assert_eq!(a.patterns, b.patterns);
        assert_eq!(a.walking_steps, b.walking_steps);
        assert!((a.fraction_of_available - b.fraction_of_available).abs() < 1e-9);
    }

    #[test]
    fn preset_labels_are_the_engines_labels() {
        for c in PresetChoice::ALL {
            assert_eq!(c.label(), c.engine().label(), "one wording for the checklist and the engines");
            assert!(c.label().starts_with(c.short()), "{} / {}", c.label(), c.short());
        }
    }

    #[test]
    fn presets_choose_the_advertised_components_and_durations() {
        let e = env();
        let s = build_specs(&Plan::for_preset(PresetChoice::Sustained), &e).expect("valid");
        assert!(s.iter().all(|s| s.duration_limit == Some(Duration::from_secs(3600))));
        let a = build_specs(&Plan::for_preset(PresetChoice::Alternating), &e).expect("valid");
        assert_eq!(a.len(), 1);
        let p: CpuStressParams = serde_json::from_value(a[0].params.clone()).expect("params");
        assert_eq!(p.mode, StressMode::Burst { load_ms: 15_000, idle_ms: 15_000 });
        assert_eq!(a[0].duration_limit, Some(Duration::from_secs(1200)));
        assert_eq!(preset_of_name(&a[0].name), Some("Alternating load / idle"));
    }

    #[test]
    fn configured_budgets_and_global_limits_reach_every_spec() {
        let mut e = env();
        e.default_workers = Some(6);
        let mut plan = Plan::for_preset(PresetChoice::Quick);
        plan.globals.stop_on_first_error = true;
        plan.globals.max_errors = Some(3);
        plan.globals.temp_limit_c = Some(88.0);
        let specs = build_specs(&plan, &e).expect("valid");
        assert_eq!(specs[0].budget.workers, Some(6), "the configured default worker count");
        assert!(specs.iter().all(|s| s.stop.on_first_error && s.stop.max_errors == Some(3)));
        assert!(specs.iter().all(|s| s.stop.max_temp_c == Some(88.0)));
        let ram: RamParams = serde_json::from_value(specs[1].params.clone()).expect("ram params");
        assert_eq!(ram.safety_margin_bytes, Some(32 * GIB / 100 * 15), "15 % of installed memory stays free");
    }

    #[test]
    fn a_new_plan_has_a_temperature_stop_and_it_reaches_the_cpu_ram_gpu_and_vram_tests() {
        let e = env();
        assert_eq!(Plan::default().globals.temp_limit_c, Some(DEFAULT_TEMP_LIMIT_C));
        assert_eq!(Plan::for_preset(PresetChoice::Sustained).globals.temp_limit_c, Some(DEFAULT_TEMP_LIMIT_C));
        let mut plan = Plan::for_preset(PresetChoice::Custom);
        plan.enabled = BTreeSet::from([Component::Cpu, Component::Ram, Component::Gpu, Component::Vram]);
        let specs = build_specs(&plan, &e).expect("valid");
        assert_eq!(specs.len(), 4);
        for s in &specs {
            assert_eq!(s.stop.max_temp_c, Some(DEFAULT_TEMP_LIMIT_C), "{} has no temperature stop", s.name);
        }
        // the user can still switch it off, and then nothing carries one
        plan.globals.temp_limit_c = None;
        assert!(build_specs(&plan, &e).expect("valid").iter().all(|s| s.stop.max_temp_c.is_none()));
    }

    #[test]
    fn storage_specs_are_bounded_and_say_so() {
        let mut plan = Plan::for_preset(PresetChoice::Custom);
        plan.enabled = BTreeSet::from([Component::Storage]);
        plan.storage.mode = StorageMode::WriteTest;
        plan.storage.write_dir = "/var/tmp/x".into();
        plan.storage.write_cap_mib = 32;
        let e = env();
        let specs = build_specs(&plan, &e).expect("valid");
        assert_eq!(specs[0].kind, TestKind::StorageWrite);
        assert_eq!(specs[0].budget.disk_bytes, Some(32 * MIB));
        let est = estimate(&specs, &e);
        assert_eq!(est.engine.disk_write_bytes, 2 * 32 * MIB, "two patterns, one write pass each");
        assert!(estimate_line(&est, &e.host).contains("64.0 MiB disk writes"));
        plan.storage.mode = StorageMode::ReadVerify;
        plan.storage.read_path = "/dev/null".into();
        let specs = build_specs(&plan, &e).expect("valid");
        let p: StorageVerifyParams = serde_json::from_value(specs[0].params.clone()).expect("params");
        assert_eq!(p.max_bytes, Some(1024 * MIB), "reads are bounded");
        assert_eq!(estimate(&specs, &e).engine.disk_write_bytes, 0);
    }

    #[test]
    fn an_invalid_plan_is_refused_with_reasons() {
        let mut plan = Plan::for_preset(PresetChoice::Custom);
        plan.enabled.clear();
        assert!(build_specs(&plan, &env()).is_err());
        plan.enabled.insert(Component::Cpu);
        plan.cpu.kernels.clear();
        plan.enabled.insert(Component::Storage);
        let why = build_specs(&plan, &env()).expect_err("invalid");
        assert!(why.iter().any(|w| w.contains("kernel")));
        assert!(why.iter().any(|w| w.contains("file or device")));
        plan.enabled = BTreeSet::from([Component::Ram]);
        plan.ram.amount = RamAmount::Gib(f64::NAN);
        assert!(build_specs(&plan, &env()).is_err(), "NaN amounts never reach an engine");
    }

    #[test]
    fn cpu_and_ram_together_never_ask_for_more_threads_than_the_machine_has() {
        let e = env();
        let specs = build_specs(&Plan::for_preset(PresetChoice::Quick), &e).expect("valid");
        let total: usize = specs.iter().filter_map(|s| s.budget.workers).sum();
        assert_eq!(total, e.host.logical_cpus, "8 CPU + 8 RAM workers on 16 logical CPUs");
        // a thread count the user chose is respected, not silently reduced
        let mut plan = Plan::for_preset(PresetChoice::Quick);
        plan.cpu.threads = Some(16);
        let specs = build_specs(&plan, &e).expect("valid");
        assert_eq!(specs.iter().find(|s| s.kind == TestKind::CpuStress).and_then(|s| s.budget.workers), Some(16));
        // a small machine keeps one CPU worker
        let mut small = env();
        small.host.logical_cpus = 2;
        let specs = build_specs(&Plan::for_preset(PresetChoice::Quick), &small).expect("valid");
        assert_eq!(specs.iter().find(|s| s.kind == TestKind::CpuStress).and_then(|s| s.budget.workers), Some(1));
    }

    #[test]
    fn the_confirmation_names_the_memory_a_test_will_take() {
        let e = env();
        let ram = build_specs(&Plan::for_preset(PresetChoice::Quick), &e)
            .expect("valid")
            .into_iter()
            .find(|s| s.kind == TestKind::Ram)
            .expect("ram");
        let lines = memory_lines(&ram, &e).join("\n");
        assert!(lines.contains("locks up to"), "{lines}");
        assert!(lines.contains("available"), "{lines}");
        assert!(lines.contains("kept free"), "{lines}");
        let mut plan = Plan::for_preset(PresetChoice::Custom);
        plan.enabled = BTreeSet::from([Component::Vram]);
        let vram = build_specs(&plan, &e).expect("valid").remove(0);
        assert!(memory_lines(&vram, &e).join("\n").contains("video memory"));
        let cpu = build_specs(&Plan::for_preset(PresetChoice::Quick), &e)
            .expect("valid")
            .into_iter()
            .find(|s| s.kind == TestKind::CpuStress)
            .expect("cpu");
        assert!(memory_lines(&cpu, &e).is_empty());
        let mut unknown = env();
        unknown.host.mem_available = None;
        assert!(memory_lines(&ram, &unknown).join("\n").contains("unknown"));
    }

    #[test]
    fn the_estimate_line_has_the_design_wording_and_adds_vram() {
        let e = env();
        let specs = build_specs(&Plan::for_preset(PresetChoice::Quick), &e).expect("valid");
        let line = estimate_line(&estimate(&specs, &e), &e.host);
        assert!(line.starts_with("Will use 16 of 16 threads"), "{line}");
        assert!(line.ends_with("0 B disk writes."), "{line}");
        let mut plan = Plan::for_preset(PresetChoice::Custom);
        plan.enabled = BTreeSet::from([Component::Vram, Component::Gpu]);
        let specs = build_specs(&plan, &e).expect("valid");
        let est = estimate(&specs, &e);
        assert_eq!(est.gpu_tests, 2);
        assert_eq!(est.vram_bytes, Some(GIB), "automatic amount is capped at 1 GiB");
        assert!(estimate_line(&est, &e.host).contains("up to 1.0 GiB VRAM"));
    }

    #[test]
    fn a_ram_request_the_engine_would_refuse_is_a_blocker() {
        let mut e = env();
        e.host.mem_available = Some(GIB);
        let mut plan = Plan::for_preset(PresetChoice::Custom);
        plan.enabled = BTreeSet::from([Component::Ram]);
        plan.ram.amount = RamAmount::Gib(24.0);
        let specs = build_specs(&plan, &e).expect("valid");
        assert!(!estimate(&specs, &e).blockers.is_empty());
    }

    #[test]
    fn applying_a_preset_keeps_limits_and_storage_entries() {
        let mut plan = Plan::default();
        plan.globals.temp_limit_c = Some(90.0);
        plan.storage.read_path = "/tmp/a".into();
        plan.apply_preset(PresetChoice::Sustained);
        assert_eq!(plan.globals.duration_min, 60);
        assert_eq!(plan.globals.temp_limit_c, Some(90.0));
        assert_eq!(plan.storage.read_path, "/tmp/a");
        plan.apply_preset(PresetChoice::Custom);
        assert_eq!(plan.globals.duration_min, 60, "Custom keeps what was there");
    }
}
