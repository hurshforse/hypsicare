//! The picture in the preview area.
//!
//! * [`LivePreview`]: inside the window, `hypsicare-gpu`'s [`MoosePreview`] renders a reduced-cost scene on
//!   eframe's own wgpu device into a texture that is registered with egui's wgpu renderer
//!   (`register_native_texture`). While a run is active the window samples the benchmark output
//!   directly on each repaint. Both rendering and presentation use the same wgpu queue.
//! * [`placeholder_image`]: without a window (headless tests and `--screenshot`) there is no egui wgpu
//!   renderer to register a texture with. The area then shows a fixed still of the scene, rendered once by
//!   `hypsicare-gpu` on the software adapter (`render_still`, round-2 art pass) and embedded in the
//!   application. It is labelled as a placeholder on screen.

use crate::services::jobs::{Async, Jobs};
use eframe::egui_wgpu::RenderState;
use eframe::wgpu;
use egui::TextureId;
use hypsicare_core::Missing;
use hypsicare_gpu::bench::PreviewHandle;
use hypsicare_gpu::device::{FaultIndicators, GpuHandle};
use hypsicare_gpu::error::GpuError;
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::preview::MoosePreview;
use hypsicare_gpu::moose::render::{MooseAssets, RendererOptions};
use hypsicare_gpu::moose::scene::FRAMES_PER_REVOLUTION;
use hypsicare_gpu::moose::settings::{LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode};
use std::time::Instant;

/// A fixed still of the scene for headless use: 640x360, rendered by `hypsicare-gpu` on the software adapter.
pub const PLACEHOLDER_PNG: &[u8] = include_bytes!("../../../assets/moose-placeholder.png");

/// Size of the live preview texture.
pub const PREVIEW_SIZE: (u32, u32) = (640, 360);

/// The turntable turns one revolution (3600 frames) per minute.
const TURNTABLE_FPS: f64 = 60.0;

/// Decodes the embedded placeholder still.
///
/// # Errors
/// The embedded PNG is corrupt (a build defect, reported instead of panicking).
pub fn placeholder_image() -> Result<egui::ColorImage, Missing> {
    let img = image::load_from_memory_with_format(PLACEHOLDER_PNG, image::ImageFormat::Png)
        .map_err(|e| Missing::error(format!("the embedded placeholder picture is unreadable: {e}")))?
        .to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

/// The scene of the idle preview: few strands, one shadow map, no reflection, cheap to draw.
#[must_use]
pub fn preview_settings() -> QualitySettings {
    QualitySettings {
        width: PREVIEW_SIZE.0,
        height: PREVIEW_SIZE.1,
        density: DensityPreset::Low,
        strand_scale: 0.12,
        sim: SimMode::Guard,
        shadows: ShadowSettings { resolution: 1024, key_and_rims: false },
        reflection: ReflectionMode::Off,
        msaa: 2,
        lighting: LightingQuality::Standard,
        mesh: MeshQuality::Low,
    }
}

fn gpu_error(e: GpuError) -> Missing {
    match e {
        GpuError::Unsupported(r) => Missing::unsupported(r),
        other => Missing::error(other.to_string()),
    }
}

struct Built {
    preview: MoosePreview,
    texture: wgpu::Texture,
}

struct Ready {
    built: Built,
    view: wgpu::TextureView,
    id: TextureId,
}

/// A registered view of the live benchmark output, retained until the run changes.
struct RunFeed {
    texture: wgpu::Texture,
    id: TextureId,
    size: (u32, u32),
}

/// What the live preview is doing.
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewStatus {
    /// The scene is being built.
    Building,
    /// Frames are being drawn.
    Ready,
    /// The scene could not be built.
    Failed(Missing),
}

/// The preview inside the window.
pub struct LivePreview {
    state: RenderState,
    build: Async<Built>,
    ready: Option<Ready>,
    feed: Option<RunFeed>,
    last_draw: Option<Instant>,
    angle: f64,
    paused: bool,
}

impl std::fmt::Debug for LivePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LivePreview").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl LivePreview {
    /// Starts building the preview scene on `state`'s device.
    #[must_use]
    pub fn new(state: RenderState, jobs: &Jobs) -> Self {
        let mut build = Async::default();
        let rs = state.clone();
        build.start(jobs, "moose-preview-build", move |cancel| {
            let gpu = GpuHandle::from_device(
                rs.device.clone(),
                rs.queue.clone(),
                Some(rs.adapter.clone()),
                FaultIndicators::new(),
            );
            let assets = MooseAssets::build_cancellable(MeshQuality::Low, 2, cancel).map_err(gpu_error)?;
            let preview = MoosePreview::new(
                &gpu,
                &preview_settings(),
                &assets,
                &RendererOptions { gen_threads: 2 },
                wgpu::TextureFormat::Rgba8Unorm,
                Some(cancel),
            )
            .map_err(gpu_error)?;
            let texture = rs.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("moose preview target"),
                size: wgpu::Extent3d { width: PREVIEW_SIZE.0, height: PREVIEW_SIZE.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            Ok(Built { preview, texture })
        });
        Self { state, build, ready: None, feed: None, last_draw: None, angle: 0., paused: false }
    }

    /// Where the preview stands.
    #[must_use]
    pub fn status(&self) -> PreviewStatus {
        if self.ready.is_some() {
            PreviewStatus::Ready
        } else if let Some(e) = self.build.error() {
            PreviewStatus::Failed(e.clone())
        } else {
            PreviewStatus::Building
        }
    }

    /// Advances the preview by one UI frame and returns the texture to draw (with its size in pixels), or
    /// `None` while there is nothing to show yet.
    ///
    /// With `run` set, a benchmark is rendering: the preview scene is not drawn and the benchmark's own
    /// frame is shown at the window refresh rate.
    pub fn tick(&mut self, run: Option<&PreviewHandle>) -> Option<(TextureId, (u32, u32))> {
        if self.ready.is_none()
            && self.build.poll()
            && let Some(built) = self.build.take_value()
        {
            let view = built.texture.create_view(&wgpu::TextureViewDescriptor::default());
            let id = self.state.renderer.write().register_native_texture(
                &self.state.device,
                &view,
                wgpu::FilterMode::Linear,
            );
            self.ready = Some(Ready { built, view, id });
        }
        match run {
            Some(handle) => self.run_frame(handle),
            None => {
                self.feed = self.feed.take().and_then(|f| {
                    self.state.renderer.write().free_texture(&f.id);
                    None
                });
                self.draw_preview()
            }
        }
    }

    pub(super) fn paused(&self) -> bool {
        self.paused
    }

    pub(super) fn detail(&self) -> bool {
        self.ready.as_ref().is_some_and(|r| r.built.preview.renderer().review_camera().is_some())
    }

    pub(super) fn toggle_detail(&mut self) {
        let enabled = !self.detail();
        self.side_view();
        if let Some(r) = self.ready.as_mut() {
            r.built.preview.feather_detail(enabled);
        }
    }

    pub(super) fn side_view(&mut self) {
        self.turn(-self.angle, true);
    }

    pub(super) fn turn(&mut self, turns: f64, paused: bool) {
        if let Some(r) = self.ready.as_mut() {
            r.built.preview.feather_detail(false);
        }
        self.angle = (self.angle + turns).rem_euclid(1.);
        self.paused = paused;
        self.last_draw = None;
    }

    fn draw_preview(&mut self) -> Option<(TextureId, (u32, u32))> {
        let ready = self.ready.as_mut()?;
        let due = self.last_draw.is_none() || !self.paused;
        if due {
            let period = f64::from(FRAMES_PER_REVOLUTION);
            if let Some(last) = self.last_draw {
                self.angle = (self.angle + last.elapsed().as_secs_f64().min(0.25) * TURNTABLE_FPS / period).fract();
            }
            let frame = (self.angle * period) as u32;
            let _submission = ready.built.preview.render_into(frame, &ready.view);
            self.last_draw = Some(Instant::now());
        }
        Some((ready.id, PREVIEW_SIZE))
    }

    fn run_frame(&mut self, handle: &PreviewHandle) -> Option<(TextureId, (u32, u32))> {
        let Some(src) = handle.texture() else {
            // The run is still building its scene: keep the last picture on screen.
            return self
                .feed
                .as_ref()
                .map(|f| (f.id, f.size))
                .or_else(|| self.ready.as_ref().map(|r| (r.id, PREVIEW_SIZE)));
        };
        let size = (src.width(), src.height());
        if self.feed.as_ref().is_none_or(|f| f.texture != src) {
            if let Some(old) = self.feed.take() {
                self.state.renderer.write().free_texture(&old.id);
            }
            let view = src.create_view(&wgpu::TextureViewDescriptor {
                format: Some(wgpu::TextureFormat::Rgba8Unorm),
                ..Default::default()
            });
            let id = self.state.renderer.write().register_native_texture(
                &self.state.device,
                &view,
                wgpu::FilterMode::Linear,
            );
            self.feed = Some(RunFeed { texture: src, id, size });
        }
        let feed = self.feed.as_ref()?;
        Some((feed.id, feed.size))
    }
}

impl Drop for LivePreview {
    fn drop(&mut self) {
        let mut r = self.state.renderer.write();
        if let Some(ready) = &self.ready {
            r.free_texture(&ready.id);
        }
        if let Some(feed) = &self.feed {
            r.free_texture(&feed.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_placeholder_decodes_to_the_documented_size() {
        let img = placeholder_image().expect("decodes");
        assert_eq!(img.width(), 640);
        assert_eq!(img.height(), 360);
    }

    #[test]
    fn the_idle_preview_scene_is_cheap() {
        let s = preview_settings();
        assert!(s.total_strands() < 30_000, "{}", s.total_strands());
        assert_eq!((s.width, s.height), PREVIEW_SIZE);
        assert!(hypsicare_gpu::moose::settings::memory_budget(&s).total() < 512 << 20);
    }
}
