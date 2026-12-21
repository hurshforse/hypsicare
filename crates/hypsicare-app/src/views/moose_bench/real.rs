//! The real backend: Hypsi Bench on the window's own wgpu device.
//!
//! A benchmark renders offscreen at its preset resolution on the device eframe created, through
//! `hypsicare-gpu`'s [`MooseBench`]. The test runs on the shared test runner's thread (never the UI
//! thread). Device loss on a device owned by the GUI toolkit is detected through the error scopes the
//! benchmark pushes around its frames; `FaultIndicators::attach` is deliberately not called because eframe
//! owns device loss handling. Only the surface reconfiguration race is recovered here.

use super::backend::{AdapterFacts, MooseBackend, PreparedRun, RunRequest};
use super::model::Mode;
use super::tap::{RunTap, TappedTest};
use eframe::egui_wgpu::RenderState;
use hypsicare_core::{
    CancelToken, DiagnosticTest, Missing, Reading, TestKind, TestResult, TestRunId, TestSink, TestSpec, Timestamp,
    Verdict,
};
use hypsicare_gpu::bench::{MooseBench, integrity_settings, run_integrity_pass};
use hypsicare_gpu::device::{FaultIndicators, GpuAdapterInfo, GpuHandle};
use hypsicare_gpu::error::GpuError;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::render::MooseAssets;
use std::sync::Arc;

/// Hypsi Bench on the graphics device of the window.
pub struct GpuBackend {
    state: RenderState,
    faults: Arc<FaultIndicators>,
}

// wgpu wraps the native configure error in a ContextError. Check its type
// instead of matching driver-dependent display strings.
fn surface_busy(error: &eframe::wgpu::Error) -> bool {
    use eframe::wgpu::wgc::present::ConfigureSurfaceError;
    let mut cause = std::error::Error::source(error);
    while let Some(e) = cause {
        if matches!(e.downcast_ref::<ConfigureSurfaceError>(), Some(ConfigureSurfaceError::GpuWaitTimeout)) {
            return true;
        }
        cause = e.source();
    }
    false
}

impl GpuBackend {
    /// A backend on `state`'s device and queue.
    #[must_use]
    pub fn new(state: RenderState) -> Self {
        let faults = FaultIndicators::new();
        let worker = Arc::clone(&faults);
        state.device.on_uncaptured_error(Arc::new(move |error| {
            if surface_busy(&error) {
                // eframe retries an outdated surface on the next repaint.
                // Do not wait or submit from inside the device callback.
                worker.request_surface_retry();
                eprintln!("Hypsi Bench: yielding the GPU queue for window reconfiguration");
            } else {
                // Surface loss during teardown is handled by the window loop.
                // Preserve all other failures in the diagnostic result too.
                worker.record_error(&error);
                eprintln!("Hypsi Bench: uncaptured window GPU error: {error}");
            }
        }));
        Self { state, faults }
    }

    fn handle(&self) -> GpuHandle {
        GpuHandle::from_device(
            self.state.device.clone(),
            self.state.queue.clone(),
            Some(self.state.adapter.clone()),
            Arc::clone(&self.faults),
        )
    }
}

/// Adapter facts from the info record of `hypsicare-gpu`.
#[must_use]
pub fn facts_from(info: &GpuAdapterInfo) -> AdapterFacts {
    let present = |s: &str, what: &str| {
        if s.trim().is_empty() {
            Reading::Unavailable(Missing::unsupported(format!("the driver does not report {what}")))
        } else {
            Reading::Value(s.trim().to_string())
        }
    };
    AdapterFacts {
        name: info.name.clone(),
        backend: info.backend.clone(),
        device_type: info.device_type.clone(),
        driver: present(&info.driver, "its name"),
        driver_info: present(&info.driver_info, "its version"),
        api_version: info.vulkan_api_version.clone(),
        is_software: info.is_software,
    }
}

impl MooseBackend for GpuBackend {
    fn label(&self) -> &'static str {
        "hypsicare-gpu"
    }

    fn synthetic(&self) -> bool {
        false
    }

    fn adapter(&self) -> Reading<AdapterFacts> {
        Reading::Value(facts_from(&GpuAdapterInfo::from_adapter(&self.state.adapter)))
    }

    fn blocked(&self) -> Option<Missing> {
        None
    }

    fn prepare(&self, req: &RunRequest, tap: Arc<RunTap>) -> Result<PreparedRun, Missing> {
        let gpu = self.handle();
        match req.mode {
            Mode::Benchmark | Mode::Stress => {
                let spec = MooseBench::spec_for(&req.config, req.name.clone());
                let mut bench = MooseBench::new(gpu, spec.clone(), false);
                // Sensors for the result card: sysfs or nvidia-smi, whichever matches this adapter.
                let _ = bench.enable_default_telemetry();
                let preview = bench.preview();
                Ok(PreparedRun { test: Box::new(TappedTest::new(Box::new(bench), tap)), spec, preview: Some(preview) })
            }
            Mode::Integrity => {
                let mut spec = TestSpec::new(TestKind::GpuMooseBench, req.name.clone());
                spec.params = serde_json::json!({ "mode": "integrity_pass" });
                let test = IntegrityTest { gpu, spec: spec.clone(), threads: req.config.gen_threads };
                Ok(PreparedRun { test: Box::new(TappedTest::new(Box::new(test), tap)), spec, preview: None })
            }
        }
    }
}

/// The integrity pass on its own: one small frame rendered twice and compared bit for bit.
struct IntegrityTest {
    gpu: GpuHandle,
    spec: TestSpec,
    threads: usize,
}

impl DiagnosticTest for IntegrityTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        let progress = |phase: &str, fraction: f32| {
            sink.progress(hypsicare_core::TestProgress {
                run: run.clone(),
                ts: Timestamp::now(),
                fraction: Some(fraction),
                phase: phase.to_string(),
                errors: 0,
                metrics: Vec::new(),
            });
        };
        progress("building scene", 0.0);
        let assets = match MooseAssets::build_cancellable(MeshQuality::High, self.threads, cancel) {
            Ok(a) => a,
            Err(e) => return finish(&run, &self.spec, started, map_error(e), Vec::new(), Vec::new()),
        };
        progress("integrity pass", 0.4);
        let settings = integrity_settings(MeshQuality::High);
        match run_integrity_pass(&self.gpu, &assets, Some(&settings), self.threads, cancel, None) {
            Ok(rep) => {
                let note = rep.note();
                let finding = rep.to_finding(Some(run.clone()));
                let verdict =
                    if finding.is_some() { Verdict::ProblemsDetected { count: 1 } } else { Verdict::CompletedNoErrors };
                progress("finished", 1.0);
                let mut r = finish(&run, &self.spec, started, verdict, vec![note], finding.into_iter().collect());
                r.scores.push(hypsicare_core::Score {
                    name: "Integrity pass mismatching pixels".into(),
                    value: rep.differing_pixels as f64,
                    unit: "pixels".into(),
                    higher_is_better: false,
                });
                r
            }
            Err(e) => finish(&run, &self.spec, started, map_error(e), Vec::new(), Vec::new()),
        }
    }
}

fn map_error(e: GpuError) -> Verdict {
    match e {
        GpuError::Cancelled => Verdict::Interrupted { reason: "stopped by user".into() },
        GpuError::Unsupported(r) => Verdict::Unsupported { reason: r },
        GpuError::DeviceLost(m) => Verdict::Failed { reason: format!("the GPU device was lost: {m}") },
        other => Verdict::Failed { reason: other.to_string() },
    }
}

fn finish(
    run: &TestRunId,
    spec: &TestSpec,
    started: Timestamp,
    verdict: Verdict,
    notes: Vec<String>,
    findings: Vec<hypsicare_core::Finding>,
) -> TestResult {
    let mut r = TestResult::with_verdict(run.clone(), spec.clone(), started, Timestamp::now(), verdict);
    r.notes = notes;
    r.findings = findings;
    r
}

/// The backend of a build or run without a window: nothing can be rendered, and it says so.
pub struct NoGpuBackend {
    reason: String,
}

impl NoGpuBackend {
    /// A backend that refuses to run, for `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

impl MooseBackend for NoGpuBackend {
    fn label(&self) -> &'static str {
        "no graphics device"
    }

    fn synthetic(&self) -> bool {
        false
    }

    fn adapter(&self) -> Reading<AdapterFacts> {
        Reading::Unavailable(Missing::unsupported(self.reason.clone()))
    }

    fn blocked(&self) -> Option<Missing> {
        Some(Missing::unsupported(self.reason.clone()))
    }

    fn prepare(&self, _req: &RunRequest, _tap: Arc<RunTap>) -> Result<PreparedRun, Missing> {
        Err(Missing::unsupported(self.reason.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_busy_surface_is_retryable() {
        use eframe::wgpu::wgc::{error::ContextError, present::ConfigureSurfaceError};
        let wrapped = |cause: ConfigureSurfaceError| eframe::wgpu::Error::Validation {
            source: Box::new(ContextError {
                fn_ident: "Surface::configure",
                label: String::new(),
                source: Box::new(cause),
            }),
            description: String::new(),
        };
        assert!(surface_busy(&wrapped(ConfigureSurfaceError::GpuWaitTimeout)));
        assert!(!surface_busy(&wrapped(ConfigureSurfaceError::InvalidSurface)));
        assert!(!surface_busy(&wrapped(ConfigureSurfaceError::ZeroArea)));
    }

    #[test]
    fn missing_driver_strings_become_unsupported_readings_not_blanks() {
        let info = GpuAdapterInfo {
            name: "Test".into(),
            vendor_id: 1,
            vendor_name: "unknown".into(),
            device_id: 2,
            device_type: "DiscreteGpu".into(),
            backend: "Vulkan".into(),
            driver: String::new(),
            driver_info: "  ".into(),
            pci_bus_id: String::new(),
            vulkan_api_version: Reading::Unavailable(Missing::unsupported("not exposed")),
            subgroup_min_size: 0,
            subgroup_max_size: 0,
            max_buffer_size: 0,
            max_storage_buffer_binding_size: 0,
            max_texture_dimension_2d: 0,
            is_software: false,
        };
        let f = facts_from(&info);
        assert!(f.driver.missing_reason().is_some());
        assert!(f.driver_info.missing_reason().is_some());
        assert!(f.api_version.missing_reason().is_some());
    }

    #[test]
    fn without_a_device_every_run_is_refused_with_the_reason() {
        let b = NoGpuBackend::new("no window");
        assert!(b.blocked().is_some());
        // the machine may well have a GPU; this run just cannot use it, so the state is never "not present"
        assert_eq!(b.adapter().missing_reason().map(|m| m.kind), Some(hypsicare_core::Unavailable::Unsupported));
        let s = super::super::model::UiSettings::default();
        let req = RunRequest { mode: s.mode, config: s.to_config(1), name: s.test_name(), preset: None };
        assert!(b.prepare(&req, Arc::new(RunTap::new())).is_err());
    }
}
