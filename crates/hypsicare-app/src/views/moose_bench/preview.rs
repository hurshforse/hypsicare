//! The picture in the preview area.
//!
//! * [`LivePreview`]: inside the window, `hypsicare-gpu`'s [`MoosePreview`] renders a reduced-cost scene on
//!   eframe's own wgpu device into a texture that is registered with egui's wgpu renderer
//!   (`register_native_texture`). What that scene is depends on the adapter and on how large the picture is on
//!   screen (see [`settings_for`]). While a run is active the window samples the benchmark output directly on
//!   each repaint. Both rendering and presentation use the same wgpu queue.
//! * [`placeholder_image`]: without a window (headless tests and `--screenshot`) there is no egui wgpu
//!   renderer to register a texture with. The area then shows a still of the scene, rendered once by
//!   `hypsicare-gpu` (`render_still`, at 2560x1440 and scaled down to 640x360) and embedded in the
//!   application. It is labelled as a placeholder on screen.

use super::view_input::ViewController;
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
use hypsicare_gpu::moose::scene::{FRAMES_PER_REVOLUTION, turntable_angle};
use hypsicare_gpu::moose::settings::{LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode};
use hypsicare_gpu::moose::view::{ViewDriver, ViewHandle};
use std::time::{Duration, Instant};

/// A still of the scene for headless use: 640x360, rendered by `hypsicare-gpu` on the software adapter.
pub const PLACEHOLDER_PNG: &[u8] = include_bytes!("../../../assets/moose-placeholder.png");

/// Size of [`preview_settings`], the live preview of a discrete graphics card before the picture's size on
/// screen is taken into account. Every preview size has its 16:9 shape.
pub const PREVIEW_SIZE: (u32, u32) = (1280, 720);

/// Size of [`PLACEHOLDER_PNG`], and of the live preview on any other adapter. An integrated one gets
/// [`PREVIEW_SIZE`] for a picture so large that this would look coarse.
pub const PLACEHOLDER_SIZE: (u32, u32) = (640, 360);

/// The live preview sizes of a discrete graphics card, smallest first.
const TIERS: [(u32, u32); 3] = [PREVIEW_SIZE, (1920, 1080), (2560, 1440)];

/// How far a size may be stretched to cover a picture before the next one up is used.
const MAX_STRETCH: f32 = 1.15;

/// From this width in physical pixels the picture of an integrated adapter has the larger size.
const COARSE_FROM: f32 = 1300.0;

/// How long a new picture size has to hold before the scene is rebuilt for it (a window being resized).
const RESIZE_SETTLE: Duration = Duration::from_millis(400);

/// The time between two frames while the picture fills the window, or moves the way the user moves it.
const SMOOTH: Duration = Duration::from_micros(16_667);
/// The same for a picture in a window that is not focused.
const UNFOCUSED: Duration = Duration::from_millis(100);
/// The same for the picture of a run in a window that is not focused.
const UNFOCUSED_RUN: Duration = Duration::from_millis(33);
/// A frame is asked for this much early, so that it does not just miss the refresh of the screen it is meant for.
const HEAD_START: Duration = Duration::from_millis(3);

/// What decides how often the picture is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    /// The picture fills the window.
    pub stage: bool,
    /// The window has the keyboard.
    pub focused: bool,
    /// The repaint cap of the settings.
    pub cap_hz: u32,
}

impl Pace {
    /// The time between two frames of the rotating model. It turns slowly: drawing it at the rate of a fast
    /// screen would cost a multiple of the graphics card for nothing to see.
    #[must_use]
    pub fn rotation(self) -> Duration {
        match self {
            Self { focused: false, .. } => UNFOCUSED,
            Self { stage: true, .. } => SMOOTH,
            Self { cap_hz, .. } => Duration::from_secs_f64(1.0 / f64::from(cap_hz.clamp(1, 60))),
        }
    }

    /// The time between two looks at the picture of a run, which a screen faster than this does not speed up:
    /// each one takes a little of the graphics card away from the run.
    #[must_use]
    pub fn run(self) -> Duration {
        if self.focused { SMOOTH } else { UNFOCUSED_RUN }
    }
}

/// How long to wait before asking for the frame that is due `gap` after the one `since` ago.
#[must_use]
pub fn wait_for(gap: Duration, since: Duration) -> Duration {
    gap.saturating_sub(HEAD_START).saturating_sub(since)
}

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

/// The scene of the idle preview on a discrete graphics card, at [`PREVIEW_SIZE`]: the full body mesh, soft
/// edges and a reflection, with 60,000 strands: enough for the coat to look furry, few enough to stay a small load.
#[must_use]
pub fn preview_settings() -> QualitySettings {
    QualitySettings {
        width: PREVIEW_SIZE.0,
        height: PREVIEW_SIZE.1,
        density: DensityPreset::Low,
        strand_scale: 0.40,
        sim: SimMode::Guard,
        shadows: ShadowSettings { resolution: 2048, key_and_rims: false },
        reflection: ReflectionMode::Body,
        msaa: 4,
        lighting: LightingQuality::Standard,
        mesh: MeshQuality::High,
    }
}

/// The scene for a processor-only, integrated or unknown adapter: small and cheap, with 45,000 strands.
fn light_settings() -> QualitySettings {
    QualitySettings {
        width: PLACEHOLDER_SIZE.0,
        height: PLACEHOLDER_SIZE.1,
        density: DensityPreset::Low,
        strand_scale: 0.30,
        sim: SimMode::Guard,
        shadows: ShadowSettings { resolution: 1024, key_and_rims: false },
        reflection: ReflectionMode::Off,
        msaa: 2,
        lighting: LightingQuality::Standard,
        mesh: MeshQuality::Low,
    }
}

/// The idle preview for this kind of adapter and a picture `picture_width` physical pixels wide.
#[must_use]
pub fn settings_for(adapter: wgpu::DeviceType, picture_width: f32) -> QualitySettings {
    match adapter {
        wgpu::DeviceType::DiscreteGpu => {}
        wgpu::DeviceType::IntegratedGpu if picture_width >= COARSE_FROM => {
            return QualitySettings { width: PREVIEW_SIZE.0, height: PREVIEW_SIZE.1, ..light_settings() };
        }
        _ => return light_settings(),
    }
    let largest = TIERS[TIERS.len() - 1];
    let (width, height) = TIERS.into_iter().find(|(w, _)| *w as f32 * MAX_STRETCH >= picture_width).unwrap_or(largest);
    let mut s = QualitySettings { width, height, ..preview_settings() };
    if (width, height) == largest {
        // the pixels are fine enough there, and it keeps the video memory down
        s.msaa = 2;
    }
    s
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
    size: (u32, u32),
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
    /// The size of the last build that was started.
    requested: Option<(u32, u32)>,
    /// Another size the picture now wants, and since when.
    wanted: Option<((u32, u32), Instant)>,
    feed: Option<RunFeed>,
    last_draw: Option<Instant>,
    angle: f64,
    paused: bool,
    /// The idle preview's own view of the model; a run has its own, which starts untouched.
    view: ViewHandle,
    driver: ViewDriver,
    controller: ViewController,
}

impl std::fmt::Debug for LivePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LivePreview").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl LivePreview {
    /// A preview on `state`'s device. The scene is built by the first [`LivePreview::tick`], which knows how
    /// large the picture is.
    #[must_use]
    pub fn new(state: RenderState) -> Self {
        Self {
            state,
            build: Async::default(),
            ready: None,
            requested: None,
            wanted: None,
            feed: None,
            last_draw: None,
            angle: 0.,
            paused: false,
            view: ViewHandle::open(),
            driver: ViewDriver::default(),
            controller: ViewController::default(),
        }
    }

    /// Builds the scene for `settings` in the background. The picture on screen stays until it is done.
    fn start_build(&mut self, jobs: &Jobs, settings: QualitySettings) {
        let rs = self.state.clone();
        self.requested = Some((settings.width, settings.height));
        self.wanted = None;
        self.build.start(jobs, "moose-preview-build", move |cancel| {
            let gpu = GpuHandle::from_device(
                rs.device.clone(),
                rs.queue.clone(),
                Some(rs.adapter.clone()),
                FaultIndicators::new(),
            );
            let assets = MooseAssets::build_cancellable(settings.mesh, 2, cancel).map_err(gpu_error)?;
            let preview = MoosePreview::new(
                &gpu,
                &settings,
                &assets,
                &RendererOptions { gen_threads: 2 },
                wgpu::TextureFormat::Rgba8Unorm,
                Some(cancel),
            )
            .map_err(gpu_error)?;
            let size = (settings.width, settings.height);
            let texture = rs.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("moose preview target"),
                size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            Ok(Built { preview, texture, size })
        });
    }

    /// Starts the first build, and another one when the picture has settled at a size that wants it. Nothing is
    /// rebuilt while a run goes on: that would disturb its timed frames.
    fn follow_size(&mut self, jobs: &Jobs, picture_width: f32, running: bool) {
        let kind = self.state.adapter.get_info().device_type;
        if running {
            if let Some(ready) = &self.ready {
                self.build.cancel();
                self.requested = Some(ready.built.size);
                self.wanted = None;
            } else if self.requested.is_none() {
                // the page was opened during a run: the cheapest scene
                self.start_build(jobs, light_settings());
            }
            return;
        }
        let settings = settings_for(kind, picture_width);
        let size = (settings.width, settings.height);
        let failed = self.ready.is_none() && self.build.error().is_some();
        if self.requested == Some(size) || failed {
            self.wanted = None;
        } else if self.requested.is_none() {
            self.start_build(jobs, settings);
        } else if let Some((s, since)) = self.wanted
            && s == size
        {
            if since.elapsed() >= RESIZE_SETTLE {
                self.start_build(jobs, settings);
            }
        } else {
            self.wanted = Some((size, Instant::now()));
        }
    }

    /// A scene is being built, or is about to be: the window has to keep repainting to pick it up.
    pub(super) fn pending(&self) -> bool {
        self.wanted.is_some() || self.build.is_loading()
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
    /// frame is shown. `running` is set for the whole run, also before it has a picture of its own.
    /// `picture_width` is the width of the picture on screen in physical pixels. The model turns by one frame
    /// every `rotation`, and stands still without one.
    pub fn tick(
        &mut self,
        jobs: &Jobs,
        picture_width: f32,
        running: bool,
        run: Option<&PreviewHandle>,
        rotation: Option<Duration>,
    ) -> Option<(TextureId, (u32, u32))> {
        self.follow_size(jobs, picture_width, running);
        if self.build.poll()
            && let Some(built) = self.build.take_value()
        {
            let view = built.texture.create_view(&wgpu::TextureViewDescriptor::default());
            let id = self.state.renderer.write().register_native_texture(
                &self.state.device,
                &view,
                wgpu::FilterMode::Linear,
            );
            if let Some(old) = self.ready.replace(Ready { built, view, id }) {
                self.state.renderer.write().free_texture(&old.id);
            }
            // the new scene draws at once, also while the rotation is paused
            self.last_draw = None;
        }
        match run {
            Some(handle) => self.run_frame(handle),
            None => {
                self.feed = self.feed.take().and_then(|f| {
                    self.state.renderer.write().free_texture(&f.id);
                    None
                });
                self.draw_preview(rotation)
            }
        }
    }

    /// How long until the idle preview has another frame to draw: `None` while it stands still.
    pub(super) fn next_frame(&self, rotation: Option<Duration>) -> Option<Duration> {
        self.ready.as_ref()?;
        let gap = if self.settling() { SMOOTH } else { rotation.filter(|_| !self.paused)? };
        Some(self.last_draw.map_or(Duration::ZERO, |t| wait_for(gap, t.elapsed())))
    }

    pub(super) fn paused(&self) -> bool {
        self.paused
    }

    pub(super) fn detail(&self) -> bool {
        self.controller.detail()
    }

    pub(super) fn toggle_detail(&mut self) {
        let enabled = !self.detail();
        self.side_view();
        if enabled {
            self.controller.feather_detail(&self.view);
        }
    }

    /// Stops the rotation and goes back to the standard view, side on to the model.
    pub(super) fn side_view(&mut self) {
        self.view.begin();
        self.driver = ViewDriver::default();
        self.controller = ViewController::default();
        self.angle = 0.;
        self.paused = true;
        self.last_draw = None;
    }

    pub(super) fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.last_draw = None;
    }

    /// The idle preview's view controls.
    pub(super) fn idle_view(&mut self) -> (&mut ViewController, &ViewHandle) {
        (&mut self.controller, &self.view)
    }

    /// The idle view is still on its way to where the user asked for it.
    pub(super) fn settling(&self) -> bool {
        self.ready.is_some() && !self.driver.settled(&self.view)
    }

    fn draw_preview(&mut self, rotation: Option<Duration>) -> Option<(TextureId, (u32, u32))> {
        // the user's own movement is drawn at every repaint, the rotation when it is due
        let due = self.last_draw.is_none() || self.settling() || self.next_frame(rotation) == Some(Duration::ZERO);
        let ready = self.ready.as_mut()?;
        if due {
            let period = f64::from(FRAMES_PER_REVOLUTION);
            let elapsed = self.last_draw.map(|last| last.elapsed().as_secs_f64());
            if let Some(e) = elapsed
                && !self.paused
            {
                self.angle = (self.angle + e.min(0.25) * TURNTABLE_FPS / period).fract();
            }
            let frame = (self.angle * period) as u32;
            // The angle of the frame actually drawn, so that a held model does not jitter.
            let dt = elapsed.map_or(1.0 / 60.0, |e| e as f32);
            ready.built.preview.set_view(self.driver.step(&self.view, turntable_angle(frame), dt));
            let _submission = ready.built.preview.render_into(frame, &ready.view);
            self.last_draw = Some(Instant::now());
        }
        Some((ready.id, ready.built.size))
    }

    fn run_frame(&mut self, handle: &PreviewHandle) -> Option<(TextureId, (u32, u32))> {
        let Some(src) = handle.texture() else {
            // The run is still building its scene: keep the last picture on screen.
            return self
                .feed
                .as_ref()
                .map(|f| (f.id, f.size))
                .or_else(|| self.ready.as_ref().map(|r| (r.id, r.built.size)));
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
        assert_eq!((img.width() as u32, img.height() as u32), PLACEHOLDER_SIZE);
    }

    #[test]
    fn the_model_turns_at_the_cap_on_the_page_smoothly_on_the_stage_and_slowly_unfocused() {
        let hz = |p: Pace| (1.0 / p.rotation().as_secs_f64()).round();
        let page = Pace { stage: false, focused: true, cap_hz: 30 };
        assert_eq!(hz(page), 30.0);
        assert_eq!(hz(Pace { cap_hz: 10, ..page }), 10.0);
        assert_eq!(hz(Pace { stage: true, ..page }), 60.0);
        for stage in [false, true] {
            assert_eq!(hz(Pace { stage, focused: false, cap_hz: 60 }), 10.0);
        }
        assert!(page.run() < Pace { focused: false, ..page }.run());
    }

    #[test]
    fn a_frame_is_asked_for_just_before_it_is_due() {
        let ms = Duration::from_millis;
        assert_eq!(wait_for(ms(33), ms(0)), ms(30));
        assert_eq!(wait_for(ms(33), ms(20)), ms(10));
        // a repaint in between does not push the frame back, and a late one is due at once
        assert_eq!(wait_for(ms(33), ms(31)), ms(0));
        assert_eq!(wait_for(ms(33), ms(500)), ms(0));
    }

    #[test]
    fn the_idle_preview_scene_is_cheap() {
        let s = preview_settings();
        assert!(s.total_strands() <= 60_000, "{}", s.total_strands());
        assert!(light_settings().total_strands() <= 45_000);
        assert_eq!((s.width, s.height), PREVIEW_SIZE);
        assert!(hypsicare_gpu::moose::settings::memory_budget(&s).total() < 512 << 20);
    }

    #[test]
    fn only_a_discrete_card_gets_more_than_the_light_preview() {
        use wgpu::DeviceType as D;
        for kind in [D::Cpu, D::IntegratedGpu, D::VirtualGpu, D::Other] {
            for width in [300.0, 1280.0] {
                assert_eq!(settings_for(kind, width), light_settings(), "{kind:?} {width}");
            }
            // the same light scene on the stage; only where a graphics chip draws it, with more pixels
            let large = settings_for(kind, 4000.0);
            let size = if kind == D::IntegratedGpu { PREVIEW_SIZE } else { PLACEHOLDER_SIZE };
            assert_eq!((large.width, large.height), size, "{kind:?}");
            assert_eq!(large.total_strands(), light_settings().total_strands());
        }
        assert_eq!(settings_for(D::DiscreteGpu, 1280.0), preview_settings());
    }

    #[test]
    fn a_discrete_card_follows_the_picture_and_stays_light() {
        let size = |width| {
            let s = settings_for(wgpu::DeviceType::DiscreteGpu, width);
            assert!(s.total_strands() <= 60_000, "{}", s.total_strands());
            assert!(hypsicare_gpu::moose::settings::memory_budget(&s).total() < 512 << 20);
            assert_eq!(s.width * 9, s.height * 16);
            (s.width, s.height)
        };
        assert_eq!(size(0.0), PREVIEW_SIZE);
        assert_eq!(size(1472.0), PREVIEW_SIZE);
        assert_eq!(size(1700.0), (1920, 1080));
        assert_eq!(size(2300.0), (2560, 1440));
        assert_eq!(size(9000.0), (2560, 1440));
    }
}
