//! OS stability: boot timing, cross-boot findings with novelty, pressure, and the responsiveness probe.
//!
//! * [`boot`]: boot phases from D-Bus (`busctl`) or `systemd-analyze time`, `blame` and `critical-chain`
//!   parsed into [`BootAnalysis`].
//! * [`pressure`]: PSI snapshot from `/proc/pressure`.
//! * [`analysis`]: [`analyze_stability`] turns events from many boots plus the above into
//!   `hypsicare_core::Finding`s with evidence, gaps and a `Novelty`.
//! * [`probe`]: [`ResponsivenessProbe`], a tiny cancellable `DiagnosticTest` (`TestKind::OsResponsiveness`).

pub mod analysis;
pub mod boot;
pub mod pressure;
pub mod probe;

pub use analysis::{
    BootSummary, NoveltyInputs, StabilityConfig, StabilityInput, StabilityReport, analyze_stability,
    annotate_device_novelty, decide_novelty,
};
pub use boot::{
    BlameEntry, BootAnalysis, BootMemory, BootTiming, ChainEntry, TimingSource, fetch_boot_analysis,
    fetch_boot_timing_dbus, parse_analyze_blame, parse_analyze_time, parse_busctl_timestamps, parse_critical_chain,
    parse_timespan, timing_from_timestamps,
};
pub use pressure::{PressureSnapshot, PsiLine, ResourcePressure, parse_psi, read_pressure};
pub use probe::{LatencyStats, ResponsivenessConfig, ResponsivenessProbe, percentile_sorted};
