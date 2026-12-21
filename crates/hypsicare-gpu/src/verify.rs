//! On-GPU word comparison (`shaders/verify.wgsl`) used by the compute and VRAM tests.

use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::util::{read_buffer, shader_module, wait_submission, with_error_scope};
use hypsicare_core::CancelToken;
use wgpu::util::DeviceExt;

/// One word that differed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordMismatch {
    /// Word index (plus the `base` passed to [`Verifier::compare`]).
    pub index: u64,
    /// Value found on the GPU.
    pub got: u32,
    /// Value that was expected.
    pub expected: u32,
}

/// Outcome of one comparison.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VerifyReport {
    /// Total mismatching words.
    pub mismatches: u64,
    /// Smallest mismatching index, if any.
    pub first_index: Option<u64>,
    /// Up to 16 recorded mismatches (which 16 is scheduling-dependent; sort by index).
    pub samples: Vec<WordMismatch>,
}

/// The verify pipeline.
#[derive(Debug)]
pub struct Verifier {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

const WG: u32 = 64;
const RESULT_BYTES: u64 = 16 + 16 * 16;

/// Splits `threads` into a 2D dispatch of 64-wide workgroups: `(groups_x, groups_y, threads_per_row)`.
#[must_use]
pub fn dispatch_2d(threads: u64) -> (u32, u32, u32) {
    let groups = threads.div_ceil(u64::from(WG)).max(1);
    let x = groups.min(65_535);
    let y = groups.div_ceil(x);
    (x as u32, y as u32, x as u32 * WG)
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

impl Verifier {
    /// Compiles the verify shader.
    ///
    /// # Errors
    /// Shader or pipeline creation failure.
    pub fn new(device: &wgpu::Device) -> Result<Self, GpuError> {
        let module = shader_module(device, "verify", include_str!("../shaders/verify.wgsl"))?;
        let (res, err) = with_error_scope(device, || {
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("verify bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    storage_entry(1, true),
                    storage_entry(2, true),
                    storage_entry(3, false),
                ],
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("verify pl"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("verify"),
                layout: Some(&pl),
                module: &module,
                entry_point: Some("verify_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
            (pipeline, layout)
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(Self { pipeline: res.0, layout: res.1 })
    }

    /// Compares `len_words` u32 words of `got` (from byte offset `got_off`) with `expected` (from
    /// `exp_off`). Offsets must be multiples of 256 bytes; the ranges must fit one storage binding.
    /// `base` is added to reported indices (so chunked callers report global positions).
    ///
    /// # Errors
    /// Misaligned or oversized ranges, GPU errors, cancellation, device loss.
    #[allow(clippy::too_many_arguments)]
    pub fn compare(
        &self,
        gpu: &GpuHandle,
        got: &wgpu::Buffer,
        got_off: u64,
        expected: &wgpu::Buffer,
        exp_off: u64,
        len_words: u64,
        base: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<VerifyReport, GpuError> {
        let device = &gpu.device;
        let limits = device.limits();
        let bytes = len_words * 4;
        let align = u64::from(limits.min_storage_buffer_offset_alignment);
        if !got_off.is_multiple_of(align) || !exp_off.is_multiple_of(align) {
            return Err(GpuError::Unsupported(format!("verify offsets must be multiples of {align} bytes")));
        }
        if bytes > limits.max_storage_buffer_binding_size {
            return Err(GpuError::Unsupported("verify range exceeds the storage binding limit".into()));
        }
        if len_words == 0 {
            return Ok(VerifyReport::default());
        }
        let (gx, gy, stride) = dispatch_2d(len_words);
        let params: [u32; 4] = [len_words as u32, stride, base as u32, 0];
        let (setup, err) = with_error_scope(device, || {
            let params_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("verify params"),
                contents: bytemuck::cast_slice(&params),
                usage: wgpu::BufferUsages::UNIFORM,
            });
            let mut init = vec![0u32; (RESULT_BYTES / 4) as usize];
            init[2] = u32::MAX;
            let result = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("verify result"),
                contents: bytemuck::cast_slice(&init),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            });
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("verify bg"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: params_buf.as_entire_binding() },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: got,
                            offset: got_off,
                            size: wgpu::BufferSize::new(bytes),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: expected,
                            offset: exp_off,
                            size: wgpu::BufferSize::new(bytes),
                        }),
                    },
                    wgpu::BindGroupEntry { binding: 3, resource: result.as_entire_binding() },
                ],
            });
            let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("verify") });
            {
                let mut pass = enc
                    .begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("verify"), timestamp_writes: None });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups(gx, gy, 1);
            }
            let idx = gpu.queue.submit([enc.finish()]);
            (result, idx)
        });
        if let Some(e) = err {
            return Err(e);
        }
        let (result, idx) = setup;
        wait_submission(device, Some(idx), cancel, Some(&gpu.faults))?;
        let raw = read_buffer(device, &gpu.queue, &result, 0, RESULT_BYTES, cancel, Some(&gpu.faults))?;
        let words: Vec<u32> = crate::util::bytes_to_words(&raw);
        let count = u64::from(words[0]);
        let recorded = words[1].min(16) as usize;
        let mut samples: Vec<WordMismatch> = (0..recorded)
            .map(|s| WordMismatch {
                index: u64::from(words[4 + s * 4]),
                got: words[5 + s * 4],
                expected: words[6 + s * 4],
            })
            .collect();
        samples.sort_by_key(|m| m.index);
        Ok(VerifyReport { mismatches: count, first_index: (count > 0).then(|| u64::from(words[2])), samples })
    }
}
