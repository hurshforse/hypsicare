//! Rendering without a window: the `--screenshot` path and the headless tests.
//!
//! The harness is `egui_kittest`'s, and the renderer is wgpu on a **software** adapter (llvmpipe or similar).
//! A GPU adapter is never chosen, so a screenshot works with no display server and never wakes the
//! graphics card. If no software adapter exists the error says so instead of falling back.

use crate::app::{AppInit, HypsicareApp};
use crate::nav::ViewId;
use crate::services::SamplerState;
use crate::theme::{ThemeKind, UiScale, limit_percent};
use eframe::egui_wgpu::{WgpuSetup, WgpuSetupCreateNew, wgpu};
use egui_kittest::Harness;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Why a headless render failed.
#[derive(Debug, thiserror::Error)]
pub enum HeadlessError {
    /// The renderer or the read-back failed.
    #[error("rendering failed: {0}")]
    Render(String),
    /// The PNG could not be written.
    #[error("could not write {path}: {reason}")]
    Write {
        /// The output path.
        path: String,
        /// The reason.
        reason: String,
    },
}

/// The wgpu setup that only accepts CPU (software) adapters and needs no display handle.
#[must_use]
pub fn software_setup() -> WgpuSetup {
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends.remove(wgpu::Backends::BROWSER_WEBGPU);
    setup.native_adapter_selector = Some(Arc::new(|adapters, _surface| {
        adapters
            .iter()
            .find(|a| a.get_info().device_type == wgpu::DeviceType::Cpu)
            .cloned()
            .ok_or_else(|| "no software (CPU) graphics adapter is available for offscreen rendering".to_owned())
    }));
    WgpuSetup::CreateNew(setup)
}

/// Holds the application inside a harness: the app is built on the first frame, when the egui context
/// exists.
pub struct Shell {
    init: Option<AppInit>,
    /// The application, once the first frame ran.
    pub app: Option<HypsicareApp>,
}

impl Shell {
    /// A shell that will start `init` on its first frame.
    #[must_use]
    pub fn new(init: AppInit) -> Self {
        Self { init: Some(init), app: None }
    }

    fn frame(&mut self, ui: &mut egui::Ui) {
        if self.app.is_none()
            && let Some(init) = self.init.take()
        {
            self.app = Some(HypsicareApp::new(ui.ctx(), init));
        }
        if let Some(app) = &mut self.app {
            app.show(ui);
        }
    }

    /// `true` once the sampler runs and has delivered data and the tool and GPU driver lookups have answered (or
    /// the sampler failed, so waiting is pointless).
    #[must_use]
    pub fn settled(&self) -> bool {
        let Some(app) = &self.app else { return false };
        match app.services.sampler_state() {
            SamplerState::Running => {
                app.services.histories.has("cpu.total.util")
                    && !app.services.tools.is_loading()
                    && !app.services.driver_facts.is_loading()
            }
            SamplerState::Failed(_) => true,
            SamplerState::Starting => false,
        }
    }
}

/// A harness running the whole application at `size`. With `render` it can produce images.
///
/// A character no bundled font can draw **panics** here (the strict policy the glyph tests rely on, with
/// demo data). The `--screenshot` path uses [`harness_lenient`] because real machines hold arbitrary text.
#[must_use]
pub fn harness(init: AppInit, size: (f32, f32), render: bool) -> Harness<'static, Shell> {
    build_harness(init, size, render, false)
}

/// Like [`harness`], but a character without a glyph is drawn as a placeholder box instead of panicking.
/// Process names, interface names and event messages are untrusted text, so this is what the shipped
/// `--screenshot` command uses.
#[must_use]
pub fn harness_lenient(init: AppInit, size: (f32, f32), render: bool) -> Harness<'static, Shell> {
    build_harness(init, size, render, true)
}

fn build_harness(init: AppInit, size: (f32, f32), render: bool, tofu: bool) -> Harness<'static, Shell> {
    let mut b = Harness::builder().with_size(egui::vec2(size.0, size.1));
    if tofu {
        b = b.allow_missing_glyphs();
    }
    if render {
        b = b.wgpu_setup(software_setup());
    }
    b.build_ui_state(|ui, shell: &mut Shell| shell.frame(ui), Shell::new(init))
}

/// Steps the harness until the data arrived (at most `timeout`), then a few frames more so everything
/// that depends on it has drawn. Returns whether it settled.
pub fn settle(h: &mut Harness<'static, Shell>, timeout: Duration) -> bool {
    let start = Instant::now();
    let mut ok = false;
    while start.elapsed() < timeout {
        h.step();
        if h.state().settled() {
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    for _ in 0..6 {
        h.step();
        std::thread::sleep(Duration::from_millis(15));
    }
    ok
}

/// Gives the harness the size a real window of `native` points (at 100 %) has at the scale the application
/// is using: the screen holds fewer points at a larger scale. Tests of sizes and scales use this.
pub fn set_window_size(h: &mut Harness<'static, Shell>, native: (f32, f32)) {
    for _ in 0..3 {
        let percent = h.state().app.as_ref().map_or(100, |a| a.state.ui_percent);
        h.set_size(egui::vec2(native.0, native.1) * (100.0 / f32::from(percent.max(1))));
        h.run_steps(4);
    }
}

/// Renders `view` of an application started with `init` to an image of `size` pixels.
///
/// # Errors
/// [`HeadlessError::Render`] when no software adapter exists or the read-back fails.
pub fn render_view(
    mut init: AppInit,
    view: ViewId,
    size: (u32, u32),
    theme: Option<ThemeKind>,
) -> Result<image::RgbaImage, HeadlessError> {
    init.view = Some(view);
    // A screenshot never writes the user's configuration.
    init.persist_settings = false;
    if theme.is_some() {
        init.theme = theme;
    }
    // a picture never depends on the desktop, and without `--scale` it is at 100 % whatever is saved
    init.desktop = None;
    let native = egui::vec2(size.0 as f32, size.1 as f32);
    let asked = init.scale.unwrap_or(UiScale::Percent(100));
    let percent = limit_percent(asked.percent(native, None), native);
    init.scale = Some(UiScale::Percent(percent));
    // the harness is sized in points: fewer of them at a larger scale, so the picture stays `size` pixels
    let points = native * (100.0 / f32::from(percent));
    let mut h = harness_lenient(init, (points.x, points.y), true);
    settle(&mut h, Duration::from_secs(8));
    // Applying a zoom rescales the screen rectangle once; a real window then reports its size again, so do
    // that. While the rectangle was stale the app may have limited the scale for a window it took to be
    // smaller, so the scale is put back first.
    h.ctx.set_zoom_factor(f32::from(percent) / 100.0);
    h.run_steps(1);
    h.set_size(points);
    h.run_steps(4);
    let img = h.render().map_err(HeadlessError::Render);
    if let Some(app) = h.state_mut().app.as_mut() {
        app.shutdown();
    }
    img
}

/// Renders a view and writes it as a PNG at `out` (parent directories are created).
///
/// # Errors
/// See [`render_view`]; [`HeadlessError::Write`] when the file cannot be written.
pub fn write_screenshot(
    init: AppInit,
    view: ViewId,
    size: (u32, u32),
    theme: Option<ThemeKind>,
    out: &Path,
) -> Result<(), HeadlessError> {
    let img = render_view(init, view, size, theme)?;
    let werr = |e: String| HeadlessError::Write { path: out.display().to_string(), reason: e };
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| werr(e.to_string()))?;
    }
    img.save_with_format(out, image::ImageFormat::Png).map_err(|e| werr(e.to_string()))
}
