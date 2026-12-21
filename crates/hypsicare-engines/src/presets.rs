//! Presets (quick check, sustained, alternating load/idle, custom) and resource estimates for the UI.

use crate::common::{allowed_cpu_count, meminfo_bytes, stress_worker_plan, worker_count};
use crate::cpu::stress::{CpuStressParams, StressMode, WorkingSet};
use crate::cpu::{BenchMode, CpuBenchParams};
use crate::ram::{RamParams, plan_memory};
use crate::storage::write::DEFAULT_CAP_BYTES;
use crate::storage::{StorageIoParams, StorageVerifyParams, StorageWriteParams};
use hypsicare_core::{ResourceBudget, SysRoot, TestKind, TestSpec};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

/// Facts about the machine used for estimates and sizing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    /// Logical CPUs this process may use.
    pub logical_cpus: usize,
    /// `MemTotal` in bytes, when readable.
    pub mem_total: Option<u64>,
    /// `MemAvailable` in bytes, when readable.
    pub mem_available: Option<u64>,
}

impl HostFacts {
    /// Reads the facts through `root` (the real system or a fixture tree).
    #[must_use]
    pub fn probe(root: &SysRoot) -> Self {
        Self {
            logical_cpus: allowed_cpu_count(),
            mem_total: meminfo_bytes(root, "MemTotal").into_value(),
            mem_available: meminfo_bytes(root, "MemAvailable").into_value(),
        }
    }
}

/// What a test will use, for display before it starts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResourceEstimate {
    /// Worker threads.
    pub threads: usize,
    /// Peak memory in bytes.
    pub memory_bytes: u64,
    /// Peak disk space occupied (temporary file size).
    pub disk_space_bytes: u64,
    /// Total bytes written to disk over the test (wear indicator for flash storage).
    pub disk_write_bytes: u64,
    /// Caveats the UI should show.
    pub notes: Vec<String>,
}

impl ResourceEstimate {
    /// Adds `other` (concurrent tests run side by side).
    pub fn add(&mut self, other: &ResourceEstimate) {
        self.threads += other.threads;
        self.memory_bytes = self.memory_bytes.saturating_add(other.memory_bytes);
        self.disk_space_bytes = self.disk_space_bytes.saturating_add(other.disk_space_bytes);
        self.disk_write_bytes = self.disk_write_bytes.saturating_add(other.disk_write_bytes);
        self.notes.extend(other.notes.iter().cloned());
    }
}

fn params<T: serde::de::DeserializeOwned + Default>(spec: &TestSpec) -> T {
    if spec.params.is_null() { T::default() } else { serde_json::from_value(spec.params.clone()).unwrap_or_default() }
}

/// Estimates the resources `spec` will use on `host`. Unparsable parameters give the defaults'
/// estimate (the test itself will then end as `Failed` with the parse error).
#[must_use]
pub fn estimate_resources(spec: &TestSpec, host: &HostFacts) -> ResourceEstimate {
    let mut e = ResourceEstimate::default();
    match spec.kind {
        TestKind::CpuBench => {
            let p: CpuBenchParams = params(spec);
            let multi = worker_count(spec, p.threads, host.logical_cpus).min(p.chunks.max(1) as usize);
            e.threads = if p.mode == BenchMode::Single { 1 } else { multi };
            e.memory_bytes = e.threads as u64 * (2 << 20);
        }
        TestKind::CpuStress => {
            let p: CpuStressParams = params(spec);
            let per_core = matches!(p.mode, StressMode::PerCore { .. });
            let (mut workers, note) = stress_worker_plan(spec, p.threads, per_core, host.logical_cpus);
            e.notes.extend(note);
            // The engine runs fewer workers rather than exceed the memory cap (>= 1 MiB each).
            let cap = [spec.budget.memory_bytes, host.mem_available.map(|a| a / 4)].into_iter().flatten().min();
            if let Some(c) = cap {
                workers = workers.min(usize::try_from(c >> 20).unwrap_or(usize::MAX).max(1));
            }
            e.threads = workers;
            let per_worker = match p.working_set {
                WorkingSet::Small => p.ws_bytes.small,
                WorkingSet::Medium => p.ws_bytes.medium,
                WorkingSet::Large | WorkingSet::Blend => p.ws_bytes.large,
            } as u64;
            let mut mem = per_worker.saturating_mul(workers as u64);
            if let Some(c) = cap {
                mem = mem.min(c);
            }
            e.memory_bytes = mem;
            if per_core {
                e.notes.push("per-core cycling loads one core at a time".into());
            }
        }
        TestKind::Ram => {
            let p: RamParams = params(spec);
            let total = host.mem_total.map_or_else(
                || hypsicare_core::Reading::missing(hypsicare_core::Unavailable::NotSampled),
                hypsicare_core::Reading::new,
            );
            let avail = host.mem_available.map_or_else(
                || hypsicare_core::Reading::missing(hypsicare_core::Unavailable::NotSampled),
                hypsicare_core::Reading::new,
            );
            match plan_memory(&p, spec.budget.memory_bytes, &total, &avail) {
                Ok(plan) => {
                    e.memory_bytes = plan.bytes;
                    e.notes.extend(plan.notes);
                }
                Err(why) => {
                    e.notes.push(format!("would not run: {why}"));
                }
            }
            e.threads = worker_count(spec, p.threads, host.logical_cpus);
        }
        TestKind::StorageRead => {
            let p: StorageVerifyParams = params(spec);
            e.threads = 1;
            e.memory_bytes = 2 * p.window_bytes as u64;
            e.notes.push("read-only; nothing is written".into());
        }
        TestKind::StorageIo => {
            let p: StorageIoParams = params(spec);
            e.threads = 1;
            e.memory_bytes = p.block_bytes.max(p.random_block_bytes) as u64 + 8192;
            e.notes.push("read-only; nothing is written".into());
        }
        TestKind::StorageWrite => {
            let p: StorageWriteParams = params(spec);
            e.threads = 1;
            e.memory_bytes = 2 * p.block_bytes as u64;
            let cap = spec.budget.disk_bytes.unwrap_or(DEFAULT_CAP_BYTES);
            let size = p.size_bytes.unwrap_or(cap).min(cap);
            e.disk_space_bytes = size;
            e.disk_write_bytes = size.saturating_mul(p.patterns.len() as u64);
            e.notes.push(format!("writes {} MiB to a temporary file (removed afterwards)", e.disk_write_bytes >> 20));
        }
        _ => e.notes.push("no estimate available for this kind".into()),
    }
    e
}

/// Sum of the estimates of tests that run concurrently.
#[must_use]
pub fn estimate_all(specs: &[TestSpec], host: &HostFacts) -> ResourceEstimate {
    let mut total = ResourceEstimate::default();
    for s in specs {
        total.add(&estimate_resources(s, host));
    }
    total
}

/// A named test plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// About five minutes of blended CPU stress with a RAM test beside it.
    QuickCheck,
    /// One hour of the same load.
    Sustained,
    /// Bursts of load and idle (catches boost/idle transition instability).
    AlternatingLoadIdle,
    /// Built from [`CustomOptions`].
    Custom,
}

impl Preset {
    /// All presets.
    pub const ALL: [Preset; 4] = [Self::QuickCheck, Self::Sustained, Self::AlternatingLoadIdle, Self::Custom];

    /// Display name.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::QuickCheck => "Quick check (5 min)",
            Self::Sustained => "Sustained (1 h)",
            Self::AlternatingLoadIdle => "Alternating load / idle",
            Self::Custom => "Custom",
        }
    }

    /// Planned duration of the non-custom presets.
    #[must_use]
    pub fn duration(self) -> Option<Duration> {
        match self {
            Self::QuickCheck => Some(Duration::from_secs(5 * 60)),
            Self::Sustained => Some(Duration::from_secs(60 * 60)),
            Self::AlternatingLoadIdle => Some(Duration::from_secs(20 * 60)),
            Self::Custom => None,
        }
    }
}

/// Settings of the custom preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomOptions {
    /// Planned duration.
    pub duration: Duration,
    /// Include CPU stress.
    pub cpu: bool,
    /// CPU load shape.
    pub cpu_mode: StressMode,
    /// CPU working set.
    pub working_set: WorkingSet,
    /// Include the RAM test.
    pub ram: bool,
    /// RAM bytes (`None`: the preset fraction of available memory).
    pub ram_bytes: Option<u64>,
}

impl Default for CustomOptions {
    fn default() -> Self {
        Self {
            duration: Duration::from_secs(10 * 60),
            cpu: true,
            cpu_mode: StressMode::Sustained,
            working_set: WorkingSet::Blend,
            ram: true,
            ram_bytes: None,
        }
    }
}

/// Inputs of [`preset_specs`].
#[derive(Debug, Clone, PartialEq)]
pub struct PresetOptions {
    /// Machine facts.
    pub host: HostFacts,
    /// Worker threads for CPU stress (`None`: all CPUs).
    pub workers: Option<usize>,
    /// Share of `MemAvailable` given to the RAM test.
    pub ram_fraction: f64,
    /// Stop when the monitored temperature exceeds this (the runner needs a probe to enforce it).
    pub max_temp_c: Option<f64>,
    /// Also run a read-only double-read verification of this file or device.
    pub storage_read_path: Option<PathBuf>,
    /// Custom preset settings.
    pub custom: CustomOptions,
}

impl PresetOptions {
    /// Defaults for `host`: all CPUs, a quarter of available memory, no temperature limit.
    #[must_use]
    pub fn new(host: HostFacts) -> Self {
        Self {
            host,
            workers: None,
            ram_fraction: 0.25,
            max_temp_c: None,
            storage_read_path: None,
            custom: CustomOptions::default(),
        }
    }
}

fn cpu_spec(name: &str, mode: StressMode, ws: WorkingSet, duration: Duration, o: &PresetOptions) -> TestSpec {
    let mut s = TestSpec::new(TestKind::CpuStress, name);
    s.params = serde_json::to_value(CpuStressParams { working_set: ws, mode, ..CpuStressParams::default() })
        .unwrap_or_default();
    s.duration_limit = Some(duration);
    s.stop.max_temp_c = o.max_temp_c;
    s.budget = ResourceBudget {
        workers: Some(o.workers.unwrap_or(o.host.logical_cpus).max(1)),
        memory_bytes: None,
        disk_bytes: None,
        intensity: 1.0,
    };
    s
}

/// Walking-bit shifts of the quick check's RAM test: 8 of the 64 positions per address keep one full
/// pass of all patterns inside five minutes on large machines (a pass that cannot finish in the
/// planned time is reported as interrupted, never as a pass).
const QUICK_WALKING_STEPS: u32 = 8;

fn ram_spec(name: &str, duration: Duration, bytes: Option<u64>, quick: bool, o: &PresetOptions) -> TestSpec {
    let mut s = TestSpec::new(TestKind::Ram, name);
    let ram = RamParams {
        size_bytes: bytes,
        fraction_of_available: o.ram_fraction,
        walking_steps: if quick { QUICK_WALKING_STEPS } else { RamParams::default().walking_steps },
        ..RamParams::default()
    };
    s.params = serde_json::to_value(ram).unwrap_or_default();
    s.duration_limit = Some(duration);
    s.stop.max_temp_c = o.max_temp_c;
    s.budget = ResourceBudget {
        workers: Some(o.workers.unwrap_or(o.host.logical_cpus).clamp(1, 8)),
        memory_bytes: None,
        disk_bytes: None,
        intensity: 1.0,
    };
    s
}

/// The tests of a preset, meant to run concurrently as one combined run.
#[must_use]
pub fn preset_specs(preset: Preset, o: &PresetOptions) -> Vec<TestSpec> {
    let mut v = Vec::new();
    match preset {
        Preset::QuickCheck | Preset::Sustained => {
            let d = preset.duration().unwrap_or(Duration::from_secs(300));
            let mut cpu = cpu_spec(preset.label(), StressMode::Sustained, WorkingSet::Blend, d, o);
            if o.workers.is_none() {
                // CPU stress leaves the RAM test's workers their share, so the combined run never asks for
                // more threads than the machine has.
                let ram_workers = o.host.logical_cpus.clamp(1, 8);
                cpu.budget.workers = Some(o.host.logical_cpus.saturating_sub(ram_workers).max(1));
            }
            v.push(cpu);
            v.push(ram_spec(&format!("{} RAM", preset.label()), d, None, preset == Preset::QuickCheck, o));
        }
        Preset::AlternatingLoadIdle => {
            let d = preset.duration().unwrap_or(Duration::from_secs(1200));
            v.push(cpu_spec(
                preset.label(),
                StressMode::Burst { load_ms: 15_000, idle_ms: 15_000 },
                WorkingSet::Blend,
                d,
                o,
            ));
        }
        Preset::Custom => {
            let c = &o.custom;
            if c.cpu {
                v.push(cpu_spec("Custom CPU", c.cpu_mode.clone(), c.working_set, c.duration, o));
            }
            if c.ram {
                v.push(ram_spec("Custom RAM", c.duration, c.ram_bytes, false, o));
            }
        }
    }
    if let Some(p) = &o.storage_read_path {
        let mut s = TestSpec::new(TestKind::StorageRead, "Storage read verification");
        s.params = serde_json::to_value(StorageVerifyParams { path: p.clone(), ..StorageVerifyParams::default() })
            .unwrap_or_default();
        s.budget = ResourceBudget { workers: Some(1), memory_bytes: None, disk_bytes: None, intensity: 0.2 };
        v.push(s);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostFacts {
        HostFacts { logical_cpus: 8, mem_total: Some(16 << 30), mem_available: Some(8 << 30) }
    }

    #[test]
    fn presets_have_the_advertised_shape() {
        let o = PresetOptions::new(host());
        let q = preset_specs(Preset::QuickCheck, &o);
        assert_eq!(q.len(), 2);
        assert!(q.iter().all(|s| s.duration_limit == Some(Duration::from_secs(300))));
        assert_eq!(q[0].kind, TestKind::CpuStress);
        assert_eq!(q[1].kind, TestKind::Ram);
        let s = preset_specs(Preset::Sustained, &o);
        assert!(s.iter().all(|s| s.duration_limit == Some(Duration::from_secs(3600))));
        let a = preset_specs(Preset::AlternatingLoadIdle, &o);
        assert_eq!(a.len(), 1);
        let p: CpuStressParams = serde_json::from_value(a[0].params.clone()).unwrap();
        assert_eq!(p.mode, StressMode::Burst { load_ms: 15_000, idle_ms: 15_000 });
        let mut c = PresetOptions::new(host());
        c.custom.ram = false;
        c.custom.duration = Duration::from_secs(42);
        c.storage_read_path = Some("/tmp/x".into());
        let cs = preset_specs(Preset::Custom, &c);
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].duration_limit, Some(Duration::from_secs(42)));
        assert_eq!(cs[1].kind, TestKind::StorageRead);
        for p in Preset::ALL {
            assert!(!p.label().is_empty());
        }
    }

    #[test]
    fn the_quick_check_never_asks_for_more_threads_than_the_machine_has() {
        let mut h = host();
        h.logical_cpus = 16;
        let o = PresetOptions::new(h.clone());
        let q = preset_specs(Preset::QuickCheck, &o);
        assert_eq!(estimate_all(&q, &h).threads, 16);
        // A thread count the caller chose is kept as it is.
        let mut o = PresetOptions::new(h.clone());
        o.workers = Some(16);
        let q = preset_specs(Preset::QuickCheck, &o);
        assert_eq!(estimate_resources(&q[0], &h).threads, 16);
    }

    #[test]
    fn temperature_limit_is_applied_to_every_load_test() {
        let mut o = PresetOptions::new(host());
        o.max_temp_c = Some(88.0);
        assert!(preset_specs(Preset::QuickCheck, &o).iter().all(|s| s.stop.max_temp_c == Some(88.0)));
    }

    #[test]
    fn estimates_cover_threads_memory_and_disk() {
        let h = host();
        let o = PresetOptions::new(h.clone());
        let q = preset_specs(Preset::QuickCheck, &o);
        let cpu = estimate_resources(&q[0], &h);
        assert_eq!(cpu.threads, 1);
        assert!(cpu.memory_bytes > 0 && cpu.memory_bytes <= h.mem_available.unwrap() / 4);
        let ram = estimate_resources(&q[1], &h);
        assert_eq!(ram.memory_bytes, 2 << 30); // 25% of 8 GiB
        assert_eq!(estimate_all(&q, &h).threads, cpu.threads + ram.threads);

        let mut w = TestSpec::new(TestKind::StorageWrite, "w");
        w.budget.disk_bytes = Some(32 << 20);
        w.params = serde_json::json!({"dir": "/tmp", "size_bytes": 1u64 << 40, "patterns": ["random", "zeros"]});
        let e = estimate_resources(&w, &h);
        assert_eq!((e.disk_space_bytes, e.disk_write_bytes), (32 << 20, 64 << 20));
        let r = estimate_resources(&TestSpec::new(TestKind::StorageRead, "r"), &h);
        assert_eq!(r.disk_write_bytes, 0);
        assert!(estimate_resources(&TestSpec::new(TestKind::GpuStress, "g"), &h).notes[0].contains("no estimate"));
        let mut ram = TestSpec::new(TestKind::Ram, "r");
        ram.budget.memory_bytes = Some(1 << 30);
        let tiny = HostFacts { mem_available: Some(1 << 20), ..h.clone() };
        assert!(estimate_resources(&ram, &tiny).notes[0].contains("would not run"));
        let mut bench = TestSpec::new(TestKind::CpuBench, "b");
        bench.params = serde_json::json!({"mode": "single"});
        assert_eq!(estimate_resources(&bench, &h).threads, 1);
    }

    #[test]
    fn host_probe_reads_a_fixture() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("proc")).unwrap();
        std::fs::write(d.path().join("proc/meminfo"), "MemTotal: 2048 kB\nMemAvailable: 1024 kB\n").unwrap();
        let h = HostFacts::probe(&SysRoot::new(d.path()));
        assert_eq!((h.mem_total, h.mem_available), (Some(2 << 20), Some(1 << 20)));
        let none = HostFacts::probe(&SysRoot::new(d.path().join("nothing")));
        assert_eq!((none.mem_total, none.mem_available), (None, None));
    }
}
