//! Sustained arithmetic load. No CPU reference generation or per-batch readback.
use super::{GpuComputeTest, RunOutcome};
use crate::error::GpuError;
use crate::util::{shader_module, wait_submission, with_error_scope};
use hypsicare_core::{CancelToken, Score, TestRunId, TestSink, Verdict};
use std::time::{Duration, Instant};

// One 4 MiB allocation, leaving the bulk of the adapter for concurrent VRAM tests.
const GROUPS: u32 = 2048;
const WIDTH: u64 = 128;
const TARGET: Duration = Duration::from_millis(6);

struct Kernel {
    pipe: wgpu::ComputePipeline,
    bind: wgpu::BindGroup,
    groups: u32,
    #[cfg(test)]
    state: wgpu::Buffer,
}

impl Kernel {
    fn new(device: &wgpu::Device, groups: u32) -> Result<Self, GpuError> {
        let shader = shader_module(device, "GPU heat", include_str!("../../shaders/heat.wgsl"))?;
        let (kernel, err) = with_error_scope(device, || {
            let pipe = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("GPU heat"),
                layout: None,
                module: &shader,
                entry_point: Some("heat"),
                compilation_options: Default::default(),
                cache: None,
            });
            let state = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("heat state"),
                size: u64::from(groups) * WIDTH * 16,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("GPU heat"),
                layout: &pipe.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: state.as_entire_binding() }],
            });
            Self {
                pipe,
                bind,
                groups,
                #[cfg(test)]
                state,
            }
        });
        err.map_or(Ok(kernel), Err)
    }

    fn encode(&self, device: &wgpu::Device, count: u32) -> wgpu::CommandBuffer {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("GPU heat") });
        {
            let mut pass = encoder
                .begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("GPU heat"), timestamp_writes: None });
            pass.set_pipeline(&self.pipe);
            pass.set_bind_group(0, &self.bind, &[]);
            for _ in 0..count {
                pass.dispatch_workgroups(self.groups, 1, 1);
            }
        }
        encoder.finish()
    }
}

impl GpuComputeTest {
    pub(super) fn heat(
        &self,
        run: &TestRunId,
        cancel: &CancelToken,
        sink: &dyn TestSink,
        out: &mut RunOutcome,
    ) -> Result<(), GpuError> {
        out.notes.push(
            "GPU heat stress uses continuous FP32 arithmetic. Results are not checked against a reference.".into(),
        );
        if cancel.is_cancelled() {
            return Err(GpuError::Cancelled);
        }
        let requested = self.spec.duration_limit.unwrap_or(Duration::from_millis(self.params.duration_ms));
        let limit = self.spec.stop.max_duration.map_or(requested, |cap| cap.min(requested));
        if requested.is_zero() {
            return Err(GpuError::Unsupported("GPU heat stress requires a positive duration".into()));
        }
        let gpu = &self.gpu;
        let software = gpu.adapter.as_ref().is_some_and(|a| a.get_info().device_type == wgpu::DeviceType::Cpu);
        let kernel = Kernel::new(&gpu.device, if software { 32 } else { GROUPS })?;
        let start = Instant::now();
        let mut last = start;
        let mut batch_start = start;
        let mut completed = 0u64;
        let mut count = 1u32;
        let mut pending = std::collections::VecDeque::new();
        self.progress(run, sink, Some(0.), "GPU heat stress", 0, vec![]);
        loop {
            // Submit ahead by one batch to hide host wake-up latency. Stop
            // submitting on cancellation and poll even when a device stalls.
            while pending.len() < 2 && !cancel.is_cancelled() && start.elapsed() < limit {
                let cmd = kernel.encode(&gpu.device, count);
                pending.push_back((gpu.queue.submit([cmd]), count));
            }
            let Some((idx, n)) = pending.pop_front() else { break };
            wait_submission(&gpu.device, Some(idx), Some(cancel), Some(&gpu.faults))?;
            if gpu.faults.uncaptured_errors() > 0 {
                return Err(GpuError::Validation(gpu.faults.snapshot().messages.join("; ")));
            }
            completed += u64::from(n);
            let now = Instant::now();
            let elapsed = now.duration_since(last);
            if elapsed >= Duration::from_millis(250) {
                let seconds = start.elapsed().as_secs_f32();
                self.progress(
                    run,
                    sink,
                    Some((seconds / limit.as_secs_f32()).min(1.)),
                    "GPU heat stress",
                    0,
                    vec![("dispatches".into(), completed as f64)],
                );
                last = now;
            }
            // Only tune from a completed batch at the current size. A batch
            // queued before the previous change still has the old size.
            if n == count {
                let dt = now.duration_since(batch_start);
                if dt < TARGET / 2 {
                    count = (count * 2).min(64);
                } else if dt > TARGET * 2 {
                    count = (count / 2).max(1);
                }
            }
            batch_start = now;
        }
        out.scores.push(Score {
            name: "completed heat dispatches".into(),
            value: completed as f64,
            unit: "dispatches".into(),
            higher_is_better: true,
        });
        if cancel.is_cancelled() {
            return Err(GpuError::Cancelled);
        }
        if limit < requested {
            out.verdict = Verdict::Interrupted { reason: "maximum duration reached".into() };
            return Ok(());
        }
        if completed == 0 {
            return Err(GpuError::Unsupported("Duration too short to dispatch heat workload".into()));
        }
        self.progress(run, sink, Some(1.), "done", 0, vec![]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute::ComputeMode, device::GpuHandle, testutil::software_gpu, util::read_buffer};
    use hypsicare_core::{CollectingSink, DiagnosticTest, Verdict};

    #[test]
    fn heat_shader_updates_finite_state() {
        let Some(g) = software_gpu() else { return };
        let gpu = GpuHandle::from_context(g.ctx);
        let k = Kernel::new(&gpu.device, 2).expect("heat kernel");
        let sample = || {
            gpu.queue.submit([k.encode(&gpu.device, 2)]);
            let bytes = read_buffer(&gpu.device, &gpu.queue, &k.state, 0, 256, None, Some(&gpu.faults)).expect("read");
            assert!(bytes.chunks_exact(4).all(|v| f32::from_ne_bytes(v.try_into().unwrap()).is_finite()));
            bytes
        };
        assert_ne!(sample(), sample());
    }

    #[test]
    fn heat_obeys_duration_and_cancellation_without_claiming_verification() {
        let Some(g) = software_gpu() else { return };
        let mut spec = GpuComputeTest::default_spec(ComputeMode::Heat);
        spec.duration_limit = Some(Duration::from_millis(100));
        let mut test = GpuComputeTest::new(GpuHandle::from_context(g.ctx), spec, false);
        let sink = CollectingSink::new();
        let start = Instant::now();
        let r = test.run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert!(r.coverage.is_none() && r.scores.len() == 1 && r.scores[0].value > 0.);
        assert!(sink.progress_events().iter().any(|p| p.phase == "GPU heat stress"));
        let token = CancelToken::new();
        token.cancel();
        assert!(matches!(test.run(&token, &sink).verdict, Verdict::Interrupted { .. }));
        test.spec.stop.max_duration = Some(Duration::from_millis(40));
        assert!(matches!(test.run(&CancelToken::new(), &sink).verdict, Verdict::Interrupted { .. }));
    }
}
