//! Live preview: the Moose renderer drawing into a texture view owned by the application.
//!
//! The benchmark always renders offscreen at its preset resolution (see [`crate::bench::MooseBench`]).
//! A [`MoosePreview`] is a second, independent renderer for the GUI: it is created on the application's
//! own device and queue ([`GpuHandle::from_device`]), renders at *its own* size (typically the size of
//! the widget that shows it) and presents each frame into any caller-visible [`wgpu::TextureView`] of any
//! colour-renderable format. The preview uses the same fixed scene camera as the benchmark.
//!
//! Resizing a preview rebuilds the renderer (the coat is regenerated), so applications should resize
//! only when the widget size has settled, not on every drag event.

use super::render::{MooseAssets, MooseRenderer, RendererOptions};
use super::settings::QualitySettings;
use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::util::{wait_submission, with_error_scope};
use hypsicare_core::CancelToken;
use std::sync::Arc;

const BLIT: &str = include_str!("../../shaders/blit.wgsl");

/// Renders the moose at a caller-chosen size and presents it into a caller-provided texture view.
pub struct MoosePreview {
    renderer: MooseRenderer,
    assets: Arc<MooseAssets>,
    options: RendererOptions,
    format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    bind_group: wgpu::BindGroup,
    sampler: wgpu::Sampler,
    frames: u64,
}

impl std::fmt::Debug for MoosePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoosePreview")
            .field("size", &self.size())
            .field("format", &self.format)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl MoosePreview {
    /// Builds a preview renderer for `settings` (its `width`/`height` are the preview size) that presents
    /// into views of `target_format`.
    ///
    /// # Errors
    /// [`GpuError::Unsupported`] for a zero size or a non-colour-renderable `target_format`, plus every
    /// error of [`MooseRenderer::new`].
    pub fn new(
        gpu: &GpuHandle,
        settings: &QualitySettings,
        assets: &Arc<MooseAssets>,
        options: &RendererOptions,
        target_format: wgpu::TextureFormat,
        cancel: Option<&CancelToken>,
    ) -> Result<Self, GpuError> {
        if settings.width == 0 || settings.height == 0 {
            return Err(GpuError::Unsupported("preview size must be non-zero".into()));
        }
        if target_format.is_depth_stencil_format() || target_format.is_compressed() {
            return Err(GpuError::Unsupported(format!("{target_format:?} is not a colour render target")));
        }
        let renderer = MooseRenderer::new(gpu, settings, assets, options, cancel)?;
        let device = &gpu.device;
        let (built, err) = with_error_scope(device, || {
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("moose preview blit layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("moose preview blit"),
                source: wgpu::ShaderSource::Wgsl(BLIT.into()),
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("moose preview blit pl"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("moose preview blit"),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_blit"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(if target_format.is_srgb() { "fs_linear" } else { "fs_encode" }),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: target_format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("moose preview sampler"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            (layout, pipeline, sampler)
        });
        if let Some(e) = err {
            return Err(e);
        }
        let (layout, pipeline, sampler) = built;
        let bind_group = Self::make_bind_group(device, &layout, renderer.output_view(), &sampler);
        Ok(Self {
            renderer,
            assets: Arc::clone(assets),
            options: *options,
            format: target_format,
            pipeline,
            layout,
            bind_group,
            sampler,
            frames: 0,
        })
    }

    fn make_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("moose preview blit bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
            ],
        })
    }

    /// Current render size in pixels.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        let s = self.renderer.settings();
        (s.width, s.height)
    }

    /// The format of the views this preview presents into.
    #[must_use]
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// Frames presented so far.
    #[must_use]
    pub fn frames_presented(&self) -> u64 {
        self.frames
    }

    /// The underlying renderer (info, settings, optional review camera for stills).
    #[must_use]
    pub fn renderer(&self) -> &MooseRenderer {
        &self.renderer
    }

    /// Inspect the overlapping back feathers without changing benchmark cameras.
    pub fn feather_detail(&mut self, enabled: bool) {
        self.renderer.set_review_camera(enabled.then_some(super::scene::ReviewCamera {
            eye: glam::Vec3::new(0.45, 1.65, 2.4),
            target: glam::Vec3::new(0.45, 1.32, 0.),
            fov_deg: 20.,
        }));
    }

    /// Changes the render size, rebuilding the renderer (expensive; see the module docs). A request for
    /// the current size is a no-op. On error the preview keeps its previous size.
    ///
    /// # Errors
    /// Zero size, plus every error of [`MooseRenderer::new`].
    pub fn resize(&mut self, width: u32, height: u32, cancel: Option<&CancelToken>) -> Result<(), GpuError> {
        if width == 0 || height == 0 {
            return Err(GpuError::Unsupported("preview size must be non-zero".into()));
        }
        if self.size() == (width, height) {
            return Ok(());
        }
        let mut settings = *self.renderer.settings();
        settings.width = width;
        settings.height = height;
        let renderer = MooseRenderer::new(self.renderer.gpu(), &settings, &self.assets, &self.options, cancel)?;
        self.bind_group =
            Self::make_bind_group(&renderer.gpu().device, &self.layout, renderer.output_view(), &self.sampler);
        self.renderer = renderer;
        Ok(())
    }

    /// Renders turntable frame `frame` and records a presentation into `target`. Returns the submission
    /// index so the caller can wait for completion (an application that draws `target` in the same queue
    /// does not need to wait).
    ///
    /// `target` must be a view of a texture with `RENDER_ATTACHMENT` usage and the format given at
    /// creation; it may have any size (the picture is stretched, so pass a view whose aspect matches
    /// [`MoosePreview::size`]).
    pub fn render_into(&mut self, frame: u32, target: &wgpu::TextureView) -> wgpu::SubmissionIndex {
        self.renderer.render_frame(frame);
        let gpu = self.renderer.gpu();
        let mut enc =
            gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("moose preview") });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("moose preview present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.frames += 1;
        gpu.queue.submit([enc.finish()])
    }

    /// [`MoosePreview::render_into`] and wait for the GPU.
    ///
    /// # Errors
    /// Cancellation or device loss while waiting.
    pub fn render_into_blocking(
        &mut self,
        frame: u32,
        target: &wgpu::TextureView,
        cancel: Option<&CancelToken>,
    ) -> Result<(), GpuError> {
        let idx = self.render_into(frame, target);
        let gpu = self.renderer.gpu();
        wait_submission(&gpu.device, Some(idx), cancel, Some(&gpu.faults))
    }
}
