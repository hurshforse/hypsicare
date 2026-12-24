//! The data provider of the Hypsi Bench view: everything it needs from the GPU side, behind one trait.
//!
//! The real implementation ([`super::real::GpuBackend`]) builds `hypsicare-gpu` tests on the window's own
//! wgpu device. The demo implementation ([`super::demo::DemoBackend`]) runs a synthetic test with
//! deterministic numbers and every outcome, for `--demo` and the tests. Both hand the view a prepared
//! test; the view starts it through the shared test runner so that the top-bar chip, *Stop all*, the
//! finished-results list and the recorder stream see it like any other test.

use super::model::Mode;
use super::tap::RunTap;
use hypsicare_core::{DiagnosticTest, Missing, Reading, TestSpec};
use hypsicare_gpu::bench::{BenchConfig, PreviewHandle};
use hypsicare_gpu::moose::settings::BenchPreset;
use std::sync::Arc;

/// What the user asked for, after the confirmation.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRequest {
    /// What the run does.
    pub mode: Mode,
    /// The configuration (for an integrity pass only the quality settings' mesh/size matter).
    pub config: BenchConfig,
    /// The test's name as shown in the chip and in Results.
    pub name: String,
    /// The preset, when the settings equal one exactly.
    pub preset: Option<BenchPreset>,
}

impl RunRequest {
    /// The exact action as one line, shown in the confirmation and recorded by the demo backend.
    #[must_use]
    pub fn action_line(&self) -> String {
        let s = &self.config.settings;
        match self.mode {
            Mode::Benchmark => format!(
                "hypsicare-gpu Hypsi Bench benchmark: {}x{}, {} strands, {} frames, {} warm-up frames, integrity pass after timing, offscreen",
                s.width,
                s.height,
                s.density.name(),
                self.config.frames,
                self.config.warmup_frames
            ),
            Mode::Stress => {
                let t = self.config.stress.and_then(|x| x.transitions);
                format!(
                    "hypsicare-gpu Hypsi Bench stress: {}x{}, {} strands, until stopped (at most {} min, stops at {:.0} \u{b0}C){}, offscreen",
                    s.width,
                    s.height,
                    s.density.name(),
                    hypsicare_gpu::bench::DEFAULT_STRESS_MAX_DURATION.as_secs() / 60,
                    hypsicare_gpu::bench::DEFAULT_TEMP_LIMIT_C,
                    match t {
                        Some(t) => format!(", {} s load / {} s idle", t.load_seconds, t.idle_seconds),
                        None => String::new(),
                    }
                )
            }
            Mode::Integrity => {
                "hypsicare-gpu integrity pass: one 480x270 frame rendered twice, compared bit for bit".to_string()
            }
        }
    }
}

/// Adapter and driver facts for the line under the title. Missing facts stay readings.
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterFacts {
    /// Adapter name.
    pub name: String,
    /// Graphics API backend (`Vulkan`).
    pub backend: String,
    /// `DiscreteGpu`, `IntegratedGpu`, `Cpu` ...
    pub device_type: String,
    /// Driver name as the API reports it.
    pub driver: Reading<String>,
    /// Driver version / info string.
    pub driver_info: Reading<String>,
    /// Vulkan API version.
    pub api_version: Reading<String>,
    /// A CPU rasteriser: numbers say nothing about a GPU.
    pub is_software: bool,
}

/// A test ready to start.
pub struct PreparedRun {
    /// The test, already wrapped in the HUD tap.
    pub test: Box<dyn DiagnosticTest>,
    /// Its spec (for the confirmation and the tests).
    pub spec: TestSpec,
    /// Where the running benchmark publishes its frames (`None` when there is nothing to show).
    pub preview: Option<PreviewHandle>,
}

impl std::fmt::Debug for PreparedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRun").field("spec", &self.spec.name).finish_non_exhaustive()
    }
}

/// The GPU side of the view. Methods may block; the view calls them from jobs.
pub trait MooseBackend: Send + Sync {
    /// Short name for the footer and tests (`hypsicare-gpu`, `demo`).
    fn label(&self) -> &'static str;

    /// `true` when runs render on a real graphics device, `false` for synthetic runs.
    fn synthetic(&self) -> bool;

    /// The adapter and driver, or why they are unknown.
    fn adapter(&self) -> Reading<AdapterFacts>;

    /// Why a run cannot start at all (no graphics device in this build), or `None`.
    fn blocked(&self) -> Option<Missing>;

    /// Builds the test for `req`. Frames must reach `tap` through the test's sink.
    ///
    /// # Errors
    /// The test cannot be built (no device, unsupported settings).
    fn prepare(&self, req: &RunRequest, tap: Arc<RunTap>) -> Result<PreparedRun, Missing>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::moose_bench::model::UiSettings;

    #[test]
    fn the_action_line_names_what_will_run() {
        let mut s = UiSettings::default();
        let req = RunRequest { mode: s.mode, config: s.to_config(2), name: s.test_name(), preset: s.reported_preset() };
        let line = req.action_line();
        assert!(line.contains("1920x1080") && line.contains("1800 frames"), "{line}");
        s.mode = Mode::Stress;
        s.transitions = true;
        let req = RunRequest { mode: s.mode, config: s.to_config(2), name: s.test_name(), preset: None };
        assert!(req.action_line().contains("20 s load / 10 s idle"));
    }
}
