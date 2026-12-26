//! `hypsicare-collect`: live metric collectors and the process tree (`docs/ARCHITECTURE.md` section 6).
//!
//! Every collector reads kernel interfaces through a [`hypsicare_core::SysRoot`], so the same code runs
//! against `/` in production and against fixture trees in tests. Missing data is always a
//! [`hypsicare_core::Reading::Unavailable`] with the right reason; no collector ever substitutes `0`.
//!
//! # Module map
//!
//! | module | contents |
//! |---|---|
//! | [`collector`] | the [`Collector`] trait (`name` / `describe` / `sample`) |
//! | [`delta`] | [`DeltaTracker`]: counter to rate conversion with first-sample, reset, wrap and unplug handling |
//! | [`cpu`] | [`CpuCollector`]: utilisation, frequency, temperatures, throttle counters, RAPL watts, load, ctxt/intr |
//! | [`memory`] | [`MemoryCollector`]: meminfo, zram, hugepages, PSI |
//! | [`hwmon`] | [`HwmonCollector`] and the shared hwmon scanner |
//! | [`gpu`] | [`GpuCollector`]: NVML (dlopen), amdgpu, i915/xe, DRM fdinfo, [`GpuDriverInfo`] |
//! | [`disk`] | [`DiskCollector`]: per-device I/O rates and filesystem usage |
//! | [`net`] | [`NetCollector`]: per-interface rates, carrier, speed/duplex |
//! | [`process`] | [`ProcessCollector`], [`ProcessSnapshot`] (tree, filters, cgroup to unit mapping) |
//! | [`sampler`] | [`Sampler`]: runs collectors on their own threads, panic-safe, with overhead accounting |
//!
//! # Threading and cost
//!
//! Collectors are `Send` but not `Sync`; each is driven by exactly one thread (the [`Sampler`] gives
//! each its own). Reads are plain file reads; the potentially slow calls are `statvfs` on local mounts
//! (network and FUSE filesystems are excluded by default) and NVML. A read that never returns cannot be
//! interrupted: the [`Sampler`] bounds shutdown (stuck threads are detached and counted, see
//! [`sampler`]) rather than promising instant cancellation of a read in progress.

#![deny(unsafe_code)]

pub mod collector;
pub mod cpu;
pub mod delta;
pub mod disk;
pub mod gpu;
pub mod hwmon;
pub mod memory;
pub mod net;
pub mod process;
pub(crate) mod procfs;
pub mod sampler;
#[cfg(test)]
pub(crate) mod testutil;
pub(crate) mod util;

pub use collector::Collector;
pub use cpu::{CpuCollector, CpuFreqInfo};
pub use delta::{CounterWidth, Delta, DeltaTracker};
pub use disk::{DiskCollector, DiskFilter, DiskInfo, MountInfo};
pub use gpu::{GpuCollector, GpuDriverInfo, GpuInfo, GpuUsageShare, GpuVendor, NvidiaModuleFlavour, ProcessGpuUsage};
pub use hwmon::{HwmonChip, HwmonCollector, HwmonInput, HwmonKind};
pub use memory::MemoryCollector;
pub use net::{NetCollector, NetIfInfo};
pub use process::{
    CgroupInfo, CgroupKind, ProcessCollector, ProcessFilter, ProcessInfo, ProcessOptions, ProcessSnapshot,
};
pub use procfs::raise_open_file_limit;
pub use sampler::{Batch, CollectorOverhead, OverheadSnapshot, Sampler, SamplerConfig, SamplerHandle};
