//! `hypsicare-engines`: CPU / RAM / storage test engines, presets, the test runner and resource
//! estimates.
//!
//! # Module map
//!
//! | module | contents |
//! |---|---|
//! | [`cpu`] | [`cpu::CpuBench`] (fixed-work benchmark), [`cpu::CpuStress`] (verified-arithmetic stress), [`cpu::kernels`] |
//! | [`ram`] | [`ram::RamTest`] (pattern tests on anonymous mappings, exact coverage accounting) |
//! | [`storage`] | [`storage::StorageVerify`] (double read), [`storage::StorageIo`] (throughput/latency), [`storage::StorageWriteTest`] (bounded temp-file write) |
//! | [`runner`] | [`runner::TestRunner`]: threads, child cancel tokens, queues, records, stop conditions, combined runs |
//! | [`presets`] | [`presets::Preset`], [`presets::preset_specs`], [`presets::estimate_resources`] |
//! | [`factory`] | [`factory::build_test`]: `TestSpec` to engine |
//! | [`common`] | fault gate, CPU affinity helpers, panic text |
//!
//! Every engine implements [`hypsicare_core::DiagnosticTest`], reads its parameters from
//! `TestSpec::params` (all parameter structs are public and serde-serialisable), honours the
//! [`hypsicare_core::CancelToken`] within 100 ms, the spec's [`hypsicare_core::StopConditions`] and
//! [`hypsicare_core::ResourceBudget`] (an upper bound: parameters may lower workers and memory below
//! it, never raise them), and supports gated fault injection (`params.inject_fault`). Parameter
//! structs reject unknown keys, and reaching the planned duration is only ever a completion for an
//! open-ended engine that did verified work (see `RunCtx::finish`).

#![deny(unsafe_code)]

pub mod common;
pub mod cpu;
pub mod factory;
pub mod hash;
pub mod presets;
pub mod ram;
pub mod rng;
pub mod runner;
pub mod storage;

pub use common::{FaultGate, MISMATCH_CAP};
pub use factory::{BuildError, SUPPORTED_KINDS, build_test};
pub use presets::{
    CustomOptions, HostFacts, Preset, PresetOptions, ResourceEstimate, estimate_all, estimate_resources, preset_specs,
};
pub use runner::{
    CombinedHandle, CombinedResult, MetricProbe, RecordSink, RunHandle, RunnerConfig, RunnerEvent, RunnerEvents,
    StartError, TestRunner,
};
