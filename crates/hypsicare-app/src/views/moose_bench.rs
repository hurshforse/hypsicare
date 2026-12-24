//! Hypsi Bench: the GPU benchmark screen (UI_DESIGN section 5, `docs/MOOSE_BENCH_CONCEPT.md` section 9).
//!
//! Wide: the live picture (as large as the window allows at 16:9) with the run read-out and the sensors under
//! it, and a column with Run / Stop, mode, presets, the video-memory estimate and the collapsed "Customise"
//! part beside it. Narrow: one column (picture, read-out, result, options) with Run / Stop pinned below it.
//!
//! The GPU side sits behind [`MooseBackend`](backend::MooseBackend): the real one runs
//! `hypsicare-gpu`'s benchmark on the window's wgpu device, the demo one runs a synthetic test with every
//! outcome. A run is started through the shared test runner (so the top-bar chip, *Stop all*, the Results
//! list and the recorder stream all see it) after an explicit confirmation.

// The submodules are private to the crate (`views/mod.rs` only re-exports the view); their items are `pub` so
// that they read as the API between the files of this view.
#![allow(unreachable_pub)]

#[path = "moose_bench/backend.rs"]
pub mod backend;
#[path = "moose_bench/demo.rs"]
pub mod demo;
#[path = "moose_bench/model.rs"]
pub mod model;
#[path = "moose_bench/preview.rs"]
pub mod preview;
#[path = "moose_bench/real.rs"]
pub mod real;
#[path = "moose_bench/tap.rs"]
pub mod tap;
#[path = "moose_bench/view_input.rs"]
pub mod view_input;

use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::jobs::Async;
use crate::services::recorder::RecorderStatus;
use crate::theme::{self, SeriesKind, Theme};
use crate::units::{format_age_ms, format_bytes, format_seconds};
use crate::views::results::model::VIEW_MOVED_REASON;
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, XLabels, YAxis};
use crate::widgets::reading::{DataState, describe_state};
use crate::widgets::toast::keep_right_clear;
use crate::widgets::{
    ConfirmRequest, Glyph, PasswordPrompt, StateHints, caption, card_grid, chip, confidence_chip, describe_missing,
    icon_button, page_header, primary_button_enabled, reading_value, sanitize_inline, section_heading,
    selectable_label, state_label, verdict_chip,
};
use backend::{AdapterFacts, MooseBackend, RunRequest};
use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui, vec2};
use hypsicare_core::{
    GPU_LIMIT_NOT_ENFORCED, Missing, Reading, TestKind, TestResult, TestRunId, Unavailable, Unit, Verdict,
    view_was_moved,
};
use hypsicare_gpu::bench::{PAUSED_NOTE, PreviewHandle};
use hypsicare_gpu::moose::view::ViewHandle;
use model::{
    DENSITIES, FRAMES_RANGE, MSAA, Mode, PresetChoice, RESOLUTIONS, SHADOWS, UiSettings, VramFit, lighting_name,
    reflection_name, resolution_name, shadow_name, sim_name, vram_fit,
};
use preview::{LivePreview, PreviewStatus};
use std::sync::Arc;
use tap::{RunTap, TapState};
use view_input::{ViewController, ZOOM_STEP};

/// Id of the run confirmation.
pub const CONFIRM_RUN: &str = "moose-run";
/// Width of the settings column, at least.
const SETTINGS_WIDTH: f32 = 312.0;
/// Width of the settings column, at most.
const SETTINGS_WIDTH_MAX: f32 = 420.0;
/// From this width of the view the settings are beside the picture.
const SIDE_BY_SIDE_FROM: f32 = 840.0;
/// From this width the result card moves into the settings column, so that it is seen without scrolling.
const RESULT_BESIDE_FROM: f32 = 1500.0;

/// From this height of the settings column on, the Run card is pinned above its scrolling part.
const PIN_RUN_FROM: f32 = 400.0;
/// The picture is not made lower than this for a short window.
const PICTURE_MIN_HEIGHT: f32 = 170.0;
/// Height left free under the picture for the view buttons and the run read-out, side by side.
const BELOW_PICTURE_WIDE: f32 = 190.0;
/// The height first kept free under a running picture, until the parts there have been measured.
const BELOW_PICTURE_RUNNING: f32 = 300.0;
/// The same in one column, below the header: the view buttons and the hint. On a compact page the buttons wrap.
const BELOW_PICTURE_NARROW: f32 = 65.0;
const BELOW_PICTURE_COMPACT: f32 = 95.0;
/// Frame-time window shown by the HUD graph, in milliseconds.
const GRAPH_WINDOW_MS: f64 = 30_000.0;
/// Frame samples needed before a 1 % low is shown from the sampled frame times.
const LOW_MIN_SAMPLES: usize = 100;

/// A run that is starting or running.
struct ActiveRun {
    request: RunRequest,
    tap: Arc<RunTap>,
    id: Option<TestRunId>,
    preview: Option<PreviewHandle>,
    stop_requested: bool,
    /// The user's view of this run's live picture: fresh for every run.
    view: ViewController,
}

/// What the start job returns.
struct Started {
    id: TestRunId,
    preview: Option<PreviewHandle>,
}

/// The last finished run, with what the card shows.
struct ResultCard {
    result: TestResult,
    adapter: String,
    settings_line: String,
    tap: Option<TapState>,
    synthetic: bool,
    recorded: Option<bool>,
    baseline_saved: bool,
}

/// The Hypsi Bench view.
#[derive(Default)]
pub struct MooseBenchView {
    backend: Option<Arc<dyn MooseBackend>>,
    settings: UiSettings,
    adapter: Async<Reading<AdapterFacts>>,
    start: Async<Started>,
    run: Option<ActiveRun>,
    card: Option<ResultCard>,
    placeholder: Option<egui::TextureHandle>,
    placeholder_error: Option<Missing>,
    live: Option<LivePreview>,
    pending: Option<RunRequest>,
    start_error: Option<Missing>,
    shown: bool,
    /// A run just finished: bring the result card into view once.
    scroll_to_card: bool,
    /// A run was just started: bring its picture into view once.
    scroll_to_picture: bool,
    /// "Custom" was just picked: open "Customise" once.
    open_customise: bool,
    /// Height of the pinned Run bar of the one-column layout, as drawn last frame.
    bar_height: f32,
    /// While a run goes on, in the wide layout: the column width, and the most height the parts from under the
    /// picture to the end of the sensor strip have taken at that width.
    below_run: Option<(f32, f32)>,
}

impl std::fmt::Debug for MooseBenchView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MooseBenchView")
            .field("backend", &self.backend.as_ref().map(|b| b.label()))
            .field("running", &self.run.is_some())
            .finish_non_exhaustive()
    }
}

fn card_frame(t: &theme::Tokens) -> Frame {
    Frame::new()
        .fill(t.bg_raised)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(theme::CARD_PADDING as i8))
}

/// Zoom and reset, offered for the idle preview and for a running one.
fn view_buttons(ui: &mut Ui, view: &mut ViewController, handle: &ViewHandle) {
    if icon_button(ui, Glyph::Minus, "Zoom out", false, 22.0).clicked() {
        view.zoom_by(handle, -ZOOM_STEP);
    }
    if icon_button(ui, Glyph::Plus, "Zoom in", false, 22.0).clicked() {
        view.zoom_by(handle, ZOOM_STEP);
    }
    if ui.button("Reset view").on_hover_text("Back to the standard view (double-click does the same)").clicked() {
        view.reset(handle);
    }
}

/// How to move the model.
const CAMERA_HINT: &str = "Drag turns, Shift-drag moves, Ctrl+wheel zooms, double-click resets.";

/// What the preview shows and whether it can be moved.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PictureState {
    /// The embedded still; `true` in demo mode.
    Still(bool),
    /// The live preview could not start, with the reason.
    Failed(String),
    /// The live preview is being built.
    Building,
    /// The live preview with no run.
    Idle,
    /// A run is starting and has no picture of its own yet.
    Starting,
    /// The run's picture, which does not take input at this stage.
    Held,
    /// The run's picture, which can be moved.
    Movable,
    /// The view of the running picture was moved.
    Moved,
    /// The integrity pass: nothing to move.
    Integrity,
}

impl PictureState {
    /// The state of a live, ready preview. `preview` is `Some(accepting)` when the run shows its own picture.
    fn live(run: Option<Mode>, preview: Option<bool>, moved: bool) -> Self {
        // benchmark and stress runs both time frames, so a moved view counts in both
        match (run, preview) {
            (Some(Mode::Integrity), _) => Self::Integrity,
            (_, Some(_)) if moved => Self::Moved,
            (_, Some(true)) => Self::Movable,
            (_, Some(false)) => Self::Held,
            (Some(_), None) => Self::Starting,
            (None, None) => Self::Idle,
        }
    }

    fn badge(&self) -> &'static str {
        match self {
            Self::Still(_) | Self::Failed(_) | Self::Building => "PLACEHOLDER",
            Self::Idle | Self::Starting => "LIVE",
            Self::Held | Self::Movable => "LIVE \u{b7} RUN",
            Self::Moved => "LIVE \u{b7} RUN \u{b7} VIEW MOVED",
            Self::Integrity => "LIVE \u{b7} INTEGRITY",
        }
    }

    /// The line under the picture.
    fn hint(&self) -> String {
        const WARNING: &str = "Moving the view makes this run's frame rates not comparable.";
        match self {
            Self::Still(true) => "Demo image \u{b7} Live rendering is off.".to_string(),
            Self::Still(false) => "Still image \u{b7} Open the desktop app for a live preview.".to_string(),
            Self::Failed(e) => format!("The live preview could not start: {e}"),
            Self::Building => "Building the preview scene\u{2026}".to_string(),
            Self::Idle => CAMERA_HINT.to_string(),
            Self::Movable => format!("{WARNING} {CAMERA_HINT}"),
            Self::Starting => format!("The view cannot be moved while the run gets ready. After that: {WARNING}"),
            Self::Held => {
                "The view cannot be moved at this stage of the run. Moving it while frames are timed makes this run's frame rates not comparable."
                    .to_string()
            }
            Self::Moved => {
                "View moved: not comparable. Reset restores the picture, not this run's frame rates.".to_string()
            }
            Self::Integrity => "Dragging is off during the integrity pass.".to_string(),
        }
    }

    /// The run's picture is on screen and its view buttons belong to it.
    fn run_picture(&self) -> bool {
        matches!(self, Self::Held | Self::Movable | Self::Moved)
    }
}

/// "Save as baseline": off once saved, and for a run whose view was moved.
fn baseline_button(ui: &mut Ui, saved: bool, moved: bool, recording: bool) -> egui::Response {
    let text = if saved { "Baseline saved" } else { "Save as baseline" };
    let resp = ui.add_enabled(!saved && !moved, egui::Button::new(text));
    if moved {
        resp.on_disabled_hover_text(VIEW_MOVED_REASON)
    } else if recording {
        resp.on_hover_text(
            "Adds a baseline note to the timeline of the current recording. Results uses it to compare later runs.",
        )
    } else {
        resp.on_hover_text("Adds a baseline note to the saved copy of this result (no recording is running). Results uses it to compare later runs.")
    }
}

/// Reads a score of a result as a reading: a missing score is a gap with the reason, never a zero.
fn score_reading(r: &TestResult, name: &str) -> Reading<f64> {
    match r.scores.iter().find(|s| s.name == name) {
        Some(s) if s.value.is_finite() => Reading::Value(s.value),
        _ => Reading::Unavailable(Missing {
            kind: Unavailable::NotSampled,
            detail: "the run ended before this figure could be measured".to_string(),
        }),
    }
}

/// `true` when a verdict says the device was lost.
fn device_lost(r: &TestResult, tap: Option<&TapState>) -> bool {
    tap.is_some_and(|t| t.device_lost)
        || matches!(&r.verdict, Verdict::Failed { reason } if reason.to_lowercase().contains("device was lost"))
}

impl MooseBenchView {
    /// A view that talks to `backend` instead of choosing one itself (tests).
    #[must_use]
    pub fn with_backend(backend: Arc<dyn MooseBackend>) -> Self {
        Self { backend: Some(backend), ..Self::default() }
    }

    /// `true` while a run is starting or running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.run.is_some()
    }

    /// The settings being edited.
    #[must_use]
    pub fn settings(&self) -> &UiSettings {
        &self.settings
    }

    fn backend(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn MooseBackend> {
        if let Some(b) = &self.backend {
            return Arc::clone(b);
        }
        let b: Arc<dyn MooseBackend> = if ctx.state.synthetic {
            Arc::new(demo::DemoBackend::default())
        } else if let Some(rs) = ctx.services.render_state.clone() {
            Arc::new(real::GpuBackend::new(rs))
        } else {
            Arc::new(real::NoGpuBackend::new(
                "this run has no graphics window to render on (headless); start Hypsicare normally to run Hypsi Bench",
            ))
        };
        self.backend = Some(Arc::clone(&b));
        b
    }

    fn begin_adapter_lookup(&mut self, ctx: &ViewCtx<'_>) {
        let b = self.backend_arc();
        self.adapter.start(&ctx.services.jobs, "moose-adapter", move |_| Ok(b.adapter()));
    }

    fn backend_arc(&self) -> Arc<dyn MooseBackend> {
        self.backend.clone().unwrap_or_else(|| Arc::new(real::NoGpuBackend::new("no backend")))
    }

    fn adapter_name(&self) -> String {
        match self.adapter.value() {
            Some(Reading::Value(a)) => a.name.clone(),
            _ => "unknown adapter".to_string(),
        }
    }

    fn request(&self) -> RunRequest {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
        RunRequest {
            mode: self.settings.mode,
            config: self.settings.to_config(threads),
            name: self.settings.test_name(),
            preset: self.settings.reported_preset(),
        }
    }

    fn vram_total(ctx: &ViewCtx<'_>) -> Reading<f64> {
        ctx.services.histories.latest("gpu.0.vram.total")
    }

    /// Opens the confirmation for the current settings.
    fn ask(&mut self, ctx: &mut ViewCtx<'_>) {
        let req = self.request();
        let fit = vram_fit(self.settings.vram_estimate(), Self::vram_total(ctx).value().copied());
        let mut summary = format!(
            "{}\n{}\nAdapter: {}.\n{}",
            req.name,
            self.settings.summary(),
            self.adapter_name(),
            match req.mode {
                Mode::Benchmark => format!(
                    "Renders {} frames offscreen, then an integrity pass. The GPU runs at full load for the whole run; the desktop may stutter. Moving the picture while frames are timed makes this run's frame rates not comparable.",
                    self.settings.frames
                ),
                Mode::Stress => format!(
                    "Runs until you press Stop, at most {} minutes, and stops itself if the GPU reaches {:.0} \u{b0}C. The GPU runs at full load (with the idle phases you set, if any); the desktop may stutter. Moving the picture while frames are timed makes this run's frame rates not comparable.",
                    hypsicare_gpu::bench::DEFAULT_STRESS_MAX_DURATION.as_secs() / 60,
                    hypsicare_gpu::bench::DEFAULT_TEMP_LIMIT_C
                ),
                Mode::Integrity => "Renders one small frame twice and compares them. Takes a few seconds.".to_string(),
            }
        );
        if let VramFit::Exceeds { ratio } | VramFit::Tight { ratio } = fit {
            summary.push_str(&format!(
                "\nWarning: this needs about {:.0} % of the adapter's video memory.",
                ratio * 100.0
            ));
        }
        summary.push_str("\nNo password prompt follows; Hypsicare changes nothing on the system.");
        ctx.confirm(ConfirmRequest {
            id: CONFIRM_RUN.to_string(),
            title: "Run Hypsi Bench?".to_string(),
            summary,
            command: Some(req.action_line()),
            password: PasswordPrompt::None,
            confirm_label: match req.mode {
                Mode::Benchmark => "Start benchmark",
                Mode::Stress => "Start stress test",
                Mode::Integrity => "Start integrity pass",
            }
            .to_string(),
            destructive: false,
        });
        self.pending = Some(req);
    }

    /// Starts the run asked for in the confirmation.
    fn launch(&mut self, ctx: &mut ViewCtx<'_>, req: RunRequest) {
        let tap = Arc::new(RunTap::new());
        let backend = self.backend_arc();
        let ctl = ctx.services.tests.control();
        let (job_req, job_tap) = (req.clone(), Arc::clone(&tap));
        self.start_error = None;
        self.scroll_to_picture = true;
        self.below_run = None;
        let guard = ctx.services.tests.start_guard();
        self.start.start(&ctx.services.jobs, "moose-start", move |_| {
            if guard.cancelled() {
                return Err(Missing::error("stopped before the run started"));
            }
            let prepared = backend.prepare(&job_req, job_tap)?;
            let preview = prepared.preview.clone();
            if guard.cancelled() {
                return Err(Missing::error("stopped before the run started"));
            }
            let id = ctl.start_test(prepared.test)?;
            if guard.cancelled() {
                ctl.stop(&id);
            }
            Ok(Started { id, preview })
        });
        self.run = Some(ActiveRun {
            request: req,
            tap,
            id: None,
            preview: None,
            stop_requested: false,
            view: ViewController::default(),
        });
    }

    fn stop(&mut self, ctx: &mut ViewCtx<'_>) {
        if let Some(run) = &mut self.run {
            run.stop_requested = true;
            if let Some(id) = &run.id {
                ctx.services.tests.stop(id);
            }
        }
    }

    /// Moves job results and finished runs into the view. Never blocks.
    fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        self.adapter.poll();
        if self.start.poll() {
            match self.start.take_value() {
                Some(s) => {
                    if let Some(run) = &mut self.run {
                        run.id = Some(s.id.clone());
                        run.preview = s.preview;
                        if run.stop_requested {
                            ctx.services.tests.stop(&s.id);
                        }
                    }
                }
                None => {
                    let e = self.start.error().cloned().unwrap_or_else(|| Missing::error("the run did not start"));
                    ctx.toast_error(format!("Hypsi Bench could not start: {}", sanitize_inline(&e.detail, 160)));
                    self.start_error = Some(e);
                    self.run = None;
                }
            }
        }
        let finished = self
            .run
            .as_ref()
            .and_then(|r| r.id.as_ref())
            .and_then(|id| ctx.services.tests.finished().find(|r| &r.run == id).cloned());
        if let Some(result) = finished
            && let Some(run) = self.run.take()
        {
            let recorded = match ctx.services.recorder.status() {
                RecorderStatus::Recording { .. } => Some(true),
                RecorderStatus::NotRecording | RecorderStatus::Unreachable { .. } => Some(false),
            };
            self.scroll_to_card = true;
            self.card = Some(ResultCard {
                adapter: self.adapter_name(),
                settings_line: if run.request.mode == Mode::Integrity {
                    "480\u{d7}270 integrity frame".to_string()
                } else {
                    UiSettings { quality: run.request.config.settings, ..UiSettings::default() }.summary()
                },
                tap: Some(run.tap.snapshot()),
                synthetic: self.backend.as_ref().is_some_and(|b| b.synthetic()),
                recorded,
                baseline_saved: false,
                result,
            });
        }
    }

    // ---------------------------------------------------------------- preview

    fn placeholder(&mut self, ctx: &egui::Context) -> Option<(egui::TextureId, (u32, u32))> {
        if self.placeholder.is_none() && self.placeholder_error.is_none() {
            match preview::placeholder_image() {
                Ok(img) => {
                    self.placeholder = Some(ctx.load_texture("moose-placeholder", img, egui::TextureOptions::LINEAR));
                }
                Err(e) => self.placeholder_error = Some(e),
            }
        }
        self.placeholder.as_ref().map(|t| (t.id(), preview::PLACEHOLDER_SIZE))
    }

    /// The picture at its exact aspect ratio, as wide as the column and as tall as `max_height` allows, with
    /// the view buttons and the hint under it.
    /// Returns the picture's rectangle.
    fn preview_area(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, max_height: f32) -> egui::Rect {
        let t = ctx.tokens();
        let run_preview = self.run.as_ref().and_then(|r| r.preview.clone());
        // The controls of the running picture, and whether its view was moved while frames were timed.
        let run_controls = run_preview.as_ref().map(PreviewHandle::controls);
        let run_mode = self.run.as_ref().map(|r| r.request.mode);
        // the size of the picture comes first: the live preview renders for it
        let column = ui.available_width();
        let (pw, ph) = preview::PREVIEW_SIZE;
        let aspect = pw as f32 / ph as f32;
        let height = (column / aspect).min(max_height);
        let width = (height * aspect).min(column);
        let pixels = width * ui.ctx().pixels_per_point();
        let running = self.run.is_some();
        let live =
            self.live.as_mut().map(|l| (l.tick(&ctx.services.jobs, pixels, running, run_preview.as_ref()), l.status()));
        let (tex, state) = match live {
            Some((Some(tex), PreviewStatus::Ready)) => (
                Some(tex),
                PictureState::live(
                    run_mode,
                    run_controls.as_ref().map(|c| c.accepting()),
                    run_controls.as_ref().is_some_and(|c| c.moved()),
                ),
            ),
            Some((_, PreviewStatus::Failed(e))) => {
                (self.placeholder(ui.ctx()), PictureState::Failed(sanitize_inline(&e.detail, 120)))
            }
            Some((_, _)) => (self.placeholder(ui.ctx()), PictureState::Building),
            None => {
                (self.placeholder(ui.ctx()), PictureState::Still(self.backend.as_ref().is_some_and(|b| b.synthetic())))
            }
        };
        let badge = state.badge();
        let idle = state == PictureState::Idle;
        let during_run = state.run_picture() && self.run.is_some();
        let (rect, area) = ui
            .vertical_centered(|ui| {
                ui.allocate_exact_size(
                    vec2(width, height),
                    if idle || during_run { egui::Sense::click_and_drag() } else { egui::Sense::hover() },
                )
            })
            .inner;
        if std::mem::take(&mut self.scroll_to_picture) {
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
        }
        area.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, format!("Preview ({badge})")));
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(theme::CARD_RADIUS), theme::BENCH_STUDIO);
        let mut picture = rect;
        if let Some((id, (iw, ih))) = tex {
            let aspect = iw.max(1) as f32 / ih.max(1) as f32;
            let mut size = vec2(rect.width(), rect.width() / aspect);
            if size.y > rect.height() {
                size = vec2(rect.height() * aspect, rect.height());
            }
            picture = egui::Rect::from_center_size(rect.center(), size);
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            // rounded like the frame around it
            painter.add(
                egui::epaint::RectShape::filled(picture, CornerRadius::same(theme::CARD_RADIUS), Color32::WHITE)
                    .with_texture(id, uv),
            );
        } else if let Some(e) = &self.placeholder_error {
            let text = describe_missing(e, &StateHints::thing("preview picture")).words;
            let galley = painter.layout(text, egui::FontId::proportional(13.0), t.crit, (width - 16.0).max(40.0));
            // on the card colour: the studio colour is dark in both themes
            let at = egui::Rect::from_center_size(rect.center(), galley.size());
            painter.rect_filled(at.expand(6.0), CornerRadius::same(4), t.bg_raised);
            painter.galley(at.min, galley, t.crit);
        }
        painter.rect_stroke(
            rect,
            CornerRadius::same(theme::CARD_RADIUS),
            Stroke::new(1.0, t.line),
            egui::StrokeKind::Inside,
        );
        if idle && let Some(live) = self.live.as_mut() {
            let (view, handle) = live.idle_view();
            view.input(ui, &area, picture, handle);
            if live.settling() {
                ui.ctx().request_repaint();
            }
        } else if during_run
            && let Some(handle) = run_controls.as_ref().filter(|c| c.accepting())
            && let Some(run) = self.run.as_mut()
        {
            run.view.input(ui, &area, picture, handle);
        }
        if (idle || during_run) && area.has_focus() {
            painter.rect_stroke(
                rect,
                CornerRadius::same(theme::CARD_RADIUS),
                Stroke::new(2.0, t.accent),
                egui::StrokeKind::Inside,
            );
        }
        // the one mark on the picture: what kind of picture it is
        let badge_color = match state {
            PictureState::Moved => t.warn,
            PictureState::Still(_) | PictureState::Failed(_) | PictureState::Building => t.text_faint,
            _ => t.ok,
        };
        let galley = painter.layout_no_wrap(badge.to_string(), egui::FontId::monospace(10.5), badge_color);
        let at = egui::Rect::from_min_size(rect.left_top() + vec2(10.0, 8.0), galley.size());
        painter.rect_filled(at.expand2(vec2(5.0, 3.0)), CornerRadius::same(4), t.bg_raised);
        painter.galley(at.min, galley, badge_color);
        ui.add_space(2.0);
        if idle || during_run {
            ui.horizontal_wrapped(|ui| {
                if idle && let Some(live) = self.live.as_mut() {
                    let (view, handle) = live.idle_view();
                    view_buttons(ui, view, handle);
                    if ui.button(if live.paused() { "Resume rotation" } else { "Pause rotation" }).clicked() {
                        live.set_paused(!live.paused());
                    }
                    if ui.button(if live.detail() { "Whole model" } else { "Feather detail" }).clicked() {
                        live.toggle_detail();
                    }
                    if ui.button("Side view").clicked() {
                        live.side_view();
                    }
                    if live.settling() {
                        ui.ctx().request_repaint();
                    }
                } else if during_run
                    && let Some(handle) = run_controls.as_ref()
                    && let Some(run) = self.run.as_mut()
                {
                    ui.add_enabled_ui(handle.accepting(), |ui| view_buttons(ui, &mut run.view, handle));
                }
            });
        }
        let color = if state == PictureState::Moved { t.warn } else { t.text_faint };
        ui.label(RichText::new(sanitize_inline(&state.hint(), 200)).size(theme::SIZE_CAPTION).color(color));
        rect
    }

    /// Progress, frame rate and frame time of the running test, under the picture.
    fn run_readout(&self, ui: &mut Ui, ctx: &ViewCtx<'_>, tap: Option<&TapState>) {
        let Some(s) = tap else { return };
        let t = ctx.tokens();
        ui.add_space(theme::SPACE);
        let phase = phase_text(&s.phase);
        match s.fraction {
            Some(f) => {
                ui.add(egui::ProgressBar::new(f).fill(t.progress_fill(t.accent)).text(format!(
                    "{} \u{b7} {:.0} %",
                    sanitize_inline(&phase, 60),
                    f * 100.0
                )));
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(sanitize_inline(&phase, 60));
                });
            }
        }
        ui.horizontal_wrapped(|ui| {
            // first in the line: a heat test stops itself on this figure, and a missing sensor's state is a
            // block that cannot wrap
            temperature(ui, ctx, "GPU temperature");
            if let Some(last) = s.samples.last() {
                ui.label(RichText::new(format!("{:.0} FPS", last.fps)).monospace().size(18.0).color(t.text));
                ui.label(RichText::new(format!("{:.2} ms per frame", last.frame_ms)).monospace().color(t.text));
            } else {
                let st = describe_state(DataState::Waiting, Some(&s.phase), &StateHints::thing("frame rate"));
                state_label(ui, &st);
            }
            if let Some(text) = self.run_overlay(s) {
                caption(ui, text);
            }
        });
    }

    fn run_overlay(&self, s: &TapState) -> Option<String> {
        let run = self.run.as_ref()?;
        let q = &run.request.config.settings;
        let size = if run.request.mode == Mode::Integrity {
            "480\u{d7}270".to_string()
        } else {
            resolution_name(q.width, q.height)
        };
        Some(match (s.frames, run.request.mode) {
            (Some(f), Mode::Benchmark) => format!("offscreen {size} \u{b7} frame {f} / {}", run.request.config.frames),
            (Some(f), _) => format!("offscreen {size} \u{b7} frame {f}"),
            (None, _) if s.phase.is_empty() => format!("starting {size}\u{2026}"),
            (None, _) => format!("{} \u{b7} {size}", s.phase),
        })
    }

    // -------------------------------------------------------------------- HUD

    fn hud(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, state: Option<&TapState>) {
        let t = ctx.tokens();
        let th = ctx.theme();
        let prefs = ctx.prefs();
        let h = &ctx.services.histories;
        card_frame(&t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let running = state.is_some();
            // row 1: FPS, 1 % low, frame-time graph (the graph goes below on a narrow strip)
            let stacked = ui.available_width() < 480.0;
            let cells = |ui: &mut Ui| {
                // during a run the frame rate is in the read-out above, next to the temperature
                if state.is_none() {
                    hud_cell(ui, &t, "FPS", 84.0, |ui| {
                        ui.label(RichText::new("not running").color(t.text_faint));
                    });
                }
                let low = state.as_ref().and_then(|s| one_percent_low(&s.samples));
                hud_cell(ui, &t, "1 % low", 84.0, |ui| match (&state, low) {
                    (Some(_), Some(v)) => {
                        ui.label(RichText::new(format!("{v:.0}")).monospace().size(20.0).color(t.text))
                            .on_hover_text("Average FPS of the slowest 1 % of the frame times sampled four times a second. The result card shows the exact figure from every frame.");
                    }
                    (Some(_), None) => {
                        let st = describe_state(
                            DataState::Waiting,
                            Some("needs about 25 s of samples"),
                            &StateHints::thing("1 % low"),
                        );
                        state_label(ui, &st);
                    }
                    (None, _) => {
                        ui.label(RichText::new("not running").color(t.text_faint));
                    }
                });
            };
            let graph = |ui: &mut Ui| {
                let w = ui.available_width();
                ui.vertical(|ui| {
                    ui.set_width(w);
                    ui.label(RichText::new("Frame time").size(theme::SIZE_CAPTION).color(t.text_faint));
                    let points: Vec<GraphPoint> = state
                        .as_ref()
                        .map(|s| s.samples.iter().map(|p| GraphPoint::value(p.t_ms, p.frame_ms)).collect())
                        .unwrap_or_default();
                    if running && !points.is_empty() {
                        let end = points.last().map_or(0.0, |p| p.t);
                        let series = [GraphSeries::new(
                            "frame time",
                            th.series_color(SeriesKind::Gpu),
                            Unit::Millis,
                            points,
                        )];
                        TimeGraph::new(
                            "moose-frame-time",
                            "frame time graph",
                            &series,
                            ((end - GRAPH_WINDOW_MS).max(0.0), end.max(1.0)),
                        )
                        .height(54.0)
                        .y_axis(YAxis::Auto { zero_based: true })
                        .gap_threshold_ms(2500.0)
                        .axes(false)
                        .interactive(false)
                        .x_labels(XLabels::RelativeToNow(end))
                        .prefs(prefs)
                        .show(ui);
                    } else {
                        let (rect, _) = ui.allocate_exact_size(vec2(w, 54.0), egui::Sense::hover());
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(3),
                            Stroke::new(1.0, t.line),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            if running { "waiting for the first frames\u{2026}" } else { "frame times appear during a run" },
                            egui::FontId::proportional(theme::SIZE_CAPTION),
                            t.text_faint,
                        );
                    }
                });
            };
            if stacked {
                ui.horizontal(cells);
                graph(ui);
            } else {
                ui.horizontal(|ui| {
                    cells(ui);
                    graph(ui);
                });
            }
            ui.add_space(theme::SPACE * 2.0);
            // row 2: sensors from the shared histories
            let temp = h.first_value_of(&["gpu.0.temp", "gpu.0.temp_junction"]);
            let util = h.latest("gpu.0.util");
            let clock = h.latest("gpu.0.clock.core");
            let mem_clock = h.latest("gpu.0.clock.mem");
            let power = h.latest("gpu.0.power");
            let (fan, fan_unit) = h.gpu_fan();
            let used = h.latest("gpu.0.vram.used");
            let total = h.latest("gpu.0.vram.total");
            card_grid(ui, 5, 124.0, 5, |ui, i| {
                let w = ui.available_width();
                match i {
                    0 => hud_cell(ui, &t, "GPU", w, |ui| {
                        reading_value(ui, &util, Unit::Percent, prefs, &StateHints::thing("GPU utilisation"));
                    }),
                    1 => hud_cell(ui, &t, "Temperature", w, |ui| {
                        reading_value(ui, &temp, Unit::Celsius, prefs, &StateHints::thing("GPU temperature sensor"));
                    }),
                    2 => hud_cell(ui, &t, "Clock", w, |ui| {
                        reading_value(ui, &clock, Unit::Hertz, prefs, &StateHints::thing("GPU clock"));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("memory").size(theme::SIZE_CAPTION).color(t.text_faint));
                            reading_value(ui, &mem_clock, Unit::Hertz, prefs, &StateHints::thing("GPU memory clock"));
                        });
                    }),
                    3 => hud_cell(ui, &t, "Power", w, |ui| {
                        reading_value(ui, &power, Unit::Watts, prefs, &StateHints::thing("GPU power sensor"));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("fan").size(theme::SIZE_CAPTION).color(t.text_faint));
                            reading_value(ui, &fan, fan_unit, prefs, &StateHints::thing("GPU fan"));
                        });
                    }),
                    _ => hud_cell(ui, &t, "VRAM", w, |ui| {
                        reading_value(ui, &used, Unit::Bytes, prefs, &StateHints::thing("VRAM use"));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("of").size(theme::SIZE_CAPTION).color(t.text_faint));
                            reading_value(ui, &total, Unit::Bytes, prefs, &StateHints::thing("VRAM size"));
                        });
                    }),
                }
            });
        });
    }

    // -------------------------------------------------------------- result card

    fn result_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let now = ctx.now_ms();
        let recording = matches!(ctx.services.recorder.status(), RecorderStatus::Recording { .. });
        let mut compare = false;
        let mut baseline = false;
        let Some(card) = &self.card else {
            card_frame(&t).show(ui, |ui| {
                ui.set_width(ui.available_width());
                section_heading(ui, "Result");
                caption(ui, "No run yet. Choose a preset and press Run: the average FPS, the 1 % and 0.1 % lows, the frame count and the verdict appear here.");
                if let Some(e) = &self.start_error {
                    let st = describe_missing(e, &StateHints::thing("benchmark"));
                    state_label(ui, &st);
                    caption(ui, sanitize_inline(&e.detail, 200));
                }
            });
            return;
        };
        let r = &card.result;
        let bring_into_view = std::mem::take(&mut self.scroll_to_card);
        let framed = card_frame(&t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Result");
                ui.label(RichText::new(sanitize_inline(&r.spec.name, 60)).strong());
            });
            // a row of its own: a verdict with its reason can be as long as the card
            ui.vertical(|ui| verdict_chip(ui, &r.verdict));
            // above the figures: a run that no temperature limit guarded must not read as a clean one
            for n in r.notes.iter().filter(|n| n.contains(GPU_LIMIT_NOT_ENFORCED)) {
                ui.add(egui::Label::new(
                    RichText::new(format!("Warning: {}", sanitize_inline(n, 320))).strong().color(t.warn),
                ).wrap());
            }
            row_or_stack(ui, |ui| {
                if view_was_moved(&r.notes) {
                    chip(ui, "View moved: not comparable", t.warn, false).on_hover_text(VIEW_MOVED_REASON);
                }
                if let Some(n) = r.notes.iter().find(|n| n.starts_with(PAUSED_NOTE)) {
                    chip(ui, "Window resized: lows include pauses", t.warn, false).on_hover_text(n);
                }
                if card.synthetic {
                    chip(ui, "synthetic demo data", t.text_faint, true)
                        .on_hover_text("Nothing was rendered: this run came from the demo backend.");
                }
                ui.label(RichText::new(format_age_ms(now - r.ended.wall_ms)).color(t.text_faint));
            });
            ui.add_space(theme::SPACE);
            let metrics: [(&str, Reading<f64>, &str); 3] = [
                ("Average FPS", score_reading(r, "Average FPS"), "fps"),
                ("1 % low", score_reading(r, "1% low FPS"), "fps"),
                ("0.1 % low", score_reading(r, "0.1% low FPS"), "fps"),
            ];
            let frames = score_reading(r, "Frames rendered");
            let secs = (r.ended.wall_ms - r.started.wall_ms).max(0) as f64 / 1000.0;
            let avg_ms = score_reading(r, "Average frame time");
            card_grid(ui, 6, 104.0, 6, |ui, i| match i {
                0..=2 => {
                    let (label, value, unit) = &metrics[i];
                    big_cell(ui, &t, label, |ui| match value {
                        Reading::Value(v) => {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{v:.1}")).monospace().size(20.0).color(t.text));
                                ui.label(RichText::new(*unit).size(theme::SIZE_CAPTION).color(t.text_faint));
                            });
                        }
                        Reading::Unavailable(m) => {
                            let st = describe_state(DataState::Gap, Some(&m.detail), &StateHints::thing(label));
                            state_label(ui, &st);
                        }
                    });
                }
                3 => big_cell(ui, &t, "Frames", |ui| match &frames {
                    Reading::Value(v) => {
                        ui.label(RichText::new(format!("{v:.0}")).monospace().size(20.0).color(t.text));
                    }
                    Reading::Unavailable(m) => {
                        let st = describe_state(DataState::Gap, Some(&m.detail), &StateHints::thing("frame count"));
                        state_label(ui, &st);
                    }
                }),
                4 => big_cell(ui, &t, "Duration", |ui| {
                    ui.label(RichText::new(format_seconds(secs)).monospace().size(18.0).color(t.text));
                }),
                _ => big_cell(ui, &t, "Frame time", |ui| match &avg_ms {
                    Reading::Value(v) => {
                        ui.label(RichText::new(format!("{v:.2} ms")).monospace().size(18.0).color(t.text));
                    }
                    Reading::Unavailable(m) => {
                        let st = describe_state(DataState::Gap, Some(&m.detail), &StateHints::thing("frame time"));
                        state_label(ui, &st);
                    }
                }),
            });
            ui.add_space(theme::SPACE);
            // fault indicators
            let lost = device_lost(r, card.tap.as_ref());
            let errors = card.tap.as_ref().map_or(0, |s| s.gpu_errors);
            let integrity = r.scores.iter().find(|s| s.name == "Integrity pass mismatching pixels").map(|s| s.value);
            row_or_stack(ui, |ui| {
                ui.label(RichText::new("Fault indicators").size(theme::SIZE_CAPTION).color(t.text_faint));
                if lost {
                    chip(ui, "Device lost", t.crit, false)
                        .on_hover_text("The GPU device was lost during the run (driver reset or hardware failure).");
                } else {
                    chip(ui, "Device lost: none reported", t.ok, false);
                }
                if errors > 0 {
                    chip(ui, &format!("GPU errors: {errors}"), t.warn, false)
                        .on_hover_text("Errors the graphics driver reported that the benchmark did not cause on purpose.");
                } else {
                    chip(ui, "GPU errors: none reported", t.ok, false);
                }
                match integrity {
                    Some(0.0) => {
                        chip(ui, "Integrity pass: identical", t.ok, false)
                            .on_hover_text("Two renders of the same frame were bit-identical.");
                    }
                    Some(n) => {
                        chip(ui, &format!("Integrity pass: {n:.0} pixels differ"), t.warn, false)
                            .on_hover_text("Two renders of the same frame differed: a suspected, not verified, GPU or memory fault.");
                    }
                    None => {
                        ui.label(RichText::new("Integrity pass: not run").size(theme::SIZE_CAPTION).color(t.text_faint));
                    }
                }
            });
            for f in &r.findings {
                ui.horizontal_wrapped(|ui| {
                    confidence_chip(ui, f.confidence);
                    ui.label(RichText::new(sanitize_inline(&f.title, 100)).strong());
                });
                caption(ui, sanitize_inline(&f.summary, 300));
                if !f.next_tests.is_empty() {
                    caption(ui, format!("Next: {}", sanitize_inline(&f.next_tests.join(", "), 160)));
                }
            }
            ui.add_space(theme::SPACE);
            caption(ui, format!("{} \u{b7} {}", sanitize_inline(&card.adapter, 60), card.settings_line));
            match card.recorded {
                Some(true) => {
                    caption(ui, "Recorded in the timeline of the current recording.");
                }
                Some(false) => {
                    caption(
                        ui,
                        "Not recorded: the recorder was not recording. Start recording before you test to see runs on the timeline.",
                    );
                }
                None => {}
            }
            ui.add_space(theme::SPACE);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Compare to\u{2026}").on_hover_text("Opens Results: select this run and another to compare.").clicked() {
                    compare = true;
                }
                let resp = baseline_button(ui, card.baseline_saved, view_was_moved(&r.notes), recording);
                if resp.clicked() {
                    baseline = true;
                }
            });
        });
        if bring_into_view {
            // a card taller than the window shows its bottom; with a warning, its top
            let warned = r.notes.iter().any(|n| n.contains(GPU_LIMIT_NOT_ENFORCED));
            let align = if warned { egui::Align::Min } else { egui::Align::Max };
            ui.scroll_to_rect(framed.response.rect, Some(align));
        }
        if compare && let Some(card) = &self.card {
            ctx.state.open_test_run(card.result.run.clone());
        }
        if baseline && let Some(card) = &mut self.card {
            let fps = score_reading(&card.result, "Average FPS");
            let text = format!(
                "{}{} \u{2014} {} on {}",
                hypsicare_analyze::compare::BASELINE_MARKER,
                sanitize_inline(&card.result.spec.name, 60),
                match fps {
                    Reading::Value(v) => format!("{v:.1} fps"),
                    Reading::Unavailable(_) => "no FPS figure".to_string(),
                },
                sanitize_inline(&card.adapter, 40),
            );
            if recording {
                ctx.request(crate::state::AppAction::Annotate(text));
            } else {
                let label = text.strip_prefix(hypsicare_analyze::compare::BASELINE_MARKER).unwrap_or(&text).to_string();
                ctx.request(crate::state::AppAction::MarkSavedBaseline {
                    run: card.result.run.clone(),
                    started_ms: card.result.started.wall_ms,
                    label,
                });
            }
            card.baseline_saved = true;
        }
    }

    // ---------------------------------------------------------------- run / stop

    /// Run, or Stop while a run is going. `compact` is the pinned bar of the one-column layout.
    fn run_controls(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, compact: bool, tap: Option<&TapState>) {
        let t = ctx.tokens();
        let blocked = self.backend.as_ref().and_then(|b| b.blocked());
        let stopping = self.run.as_ref().is_some_and(|r| r.stop_requested);
        if let Some(s) = tap {
            let btn = egui::Button::new((
                egui::Atom::grow(),
                RichText::new(if stopping { "Stopping\u{2026}" } else { "Stop" }).strong().color(t.text),
                egui::Atom::grow(),
            ))
            .fill(Theme::alpha(t.crit, 70))
            .stroke(Stroke::new(1.0, t.crit))
            .min_size(vec2(ui.available_width(), theme::MAIN_BUTTON_HEIGHT));
            if ui.add_enabled(!stopping, btn).clicked() {
                self.stop(ctx);
            }
            let mut line = phase_text(&s.phase);
            if let Some(f) = s.fraction {
                line.push_str(&format!(" \u{b7} {:.0} %", f * 100.0));
            }
            // the pinned bar stays in view when the read-out under the picture is scrolled away
            if compact {
                if let Some(last) = s.samples.last() {
                    line.push_str(&format!(" \u{b7} {:.0} FPS \u{b7} {:.2} ms", last.fps, last.frame_ms));
                }
                ui.horizontal_wrapped(|ui| {
                    temperature(ui, ctx, "GPU");
                    caption(ui, line);
                });
            } else {
                caption(ui, line);
            }
            return;
        }
        let enabled = blocked.is_none() && !self.start.is_loading();
        let resp = ui.vertical_centered_justified(|ui| primary_button_enabled(ui, &t, enabled, "Run")).inner;
        let resp = match &blocked {
            Some(m) => resp.on_disabled_hover_text(sanitize_inline(&m.detail, 200)),
            None => resp.on_hover_text("Asks for confirmation, then starts the run."),
        };
        if resp.clicked() {
            self.ask(ctx);
        }
        match &blocked {
            Some(m) => {
                let st = describe_missing(m, &StateHints::thing("graphics device"));
                state_label(ui, &st);
                if compact {
                    let text = RichText::new(sanitize_inline(&m.detail, 200)).size(theme::SIZE_CAPTION);
                    ui.add(egui::Label::new(text.color(t.text_faint)).truncate()).on_hover_text(&m.detail);
                } else {
                    caption(ui, sanitize_inline(&m.detail, 200));
                }
            }
            None => {
                caption(
                    ui,
                    format!(
                        "{} \u{b7} {} \u{b7} {}",
                        self.settings.mode.name(),
                        self.settings.test_name().trim_start_matches("Hypsi Bench").trim_start_matches(':').trim(),
                        match self.settings.mode {
                            Mode::Benchmark => format!("{} frames", self.settings.frames),
                            Mode::Stress => format!(
                                "until stopped, at most {} min",
                                hypsicare_gpu::bench::DEFAULT_STRESS_MAX_DURATION.as_secs() / 60
                            ),
                            Mode::Integrity => "one small frame, twice".to_string(),
                        }
                    ),
                );
                if !compact && self.settings.mode != Mode::Integrity {
                    caption(ui, "Leave the picture still during the run: a moved view is not comparable.");
                }
            }
        }
    }

    // ------------------------------------------------------------------ options

    fn options(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let running = self.run.is_some();

        // Mode switch
        section_heading(ui, "Mode");
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal_wrapped(|ui| {
                for m in Mode::ALL {
                    if selectable_label(ui, self.settings.mode == m, m.name()).on_hover_text(m.explanation()).clicked()
                    {
                        self.settings.mode = m;
                    }
                }
            });
        });
        caption(ui, self.settings.mode.explanation());
        if self.settings.mode == Mode::Stress {
            ui.add_enabled_ui(!running, |ui| {
                ui.checkbox(&mut self.settings.transitions, "Load transitions (alternate load and idle)");
                if self.settings.transitions {
                    egui::Grid::new("moose-transitions").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
                        ui.label("Full load");
                        drag_seconds(ui, "Load seconds", &mut self.settings.load_seconds);
                        ui.end_row();
                        ui.label("Idle");
                        drag_seconds(ui, "Idle seconds", &mut self.settings.idle_seconds);
                        ui.end_row();
                    });
                }
            });
        }
        ui.add_space(theme::SPACE * 2.0);

        // Presets
        section_heading(ui, "Quality preset");
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal_wrapped(|ui| {
                for c in PresetChoice::ALL {
                    if selectable_label(ui, self.settings.preset == c, c.name()).clicked() {
                        self.settings.choose(c);
                        self.open_customise |= c == PresetChoice::Custom;
                    }
                }
            });
        });
        ui.add_space(theme::SPACE);
        caption(ui, self.settings.summary());
        caption(ui, format!("{} feather strands per frame", self.settings.quality.total_strands()));
        if self.settings.mode == Mode::Integrity {
            caption(ui, "The integrity pass always renders one 480\u{d7}270 frame; the quality settings do not apply.");
        }
        ui.add_space(theme::SPACE);
        self.vram_block(ui, ctx);
        ui.add_space(theme::SPACE);
        let force = std::mem::take(&mut self.open_customise).then_some(true);
        egui::CollapsingHeader::new("Customise")
            .id_salt("moose-customise")
            .open(force)
            .show(ui, |ui| self.customise(ui));
    }

    /// The individual quality controls (a preset sets all of them).
    fn customise(&mut self, ui: &mut Ui) {
        let running = self.run.is_some();
        // Individual controls
        let mut changed = false;
        ui.add_enabled_ui(!running && self.settings.mode != Mode::Integrity, |ui| {
            let narrow = ui.available_width() < 250.0;
            let columns = if narrow { 1 } else { 2 };
            egui::Grid::new("moose-settings-grid").num_columns(columns).spacing([10.0, 6.0]).show(ui, |ui| {
                let q = &mut self.settings.quality;
                setting_label(ui, narrow, "Feather mesh", "How finely the body and its feathers are modelled.");
                combo(ui, "hypsi-mesh", "Feather mesh", &format!("{:?}", q.mesh), |ui| {
                    use hypsicare_gpu::moose::mesh::MeshQuality;
                    for detail in [MeshQuality::Low, MeshQuality::Medium, MeshQuality::High, MeshQuality::Ultra] {
                        changed |=
                            crate::widgets::selectable_value(ui, &mut q.mesh, detail, format!("{detail:?}")).changed();
                    }
                });
                ui.end_row();
                setting_label(ui, narrow, "Strand density", "How many feather strands are drawn each frame.");
                combo(ui, "moose-density", "Strand density", q.density.name(), |ui| {
                    for d in DENSITIES {
                        changed |= crate::widgets::selectable_value(ui, &mut q.density, d, d.name()).changed();
                    }
                });
                ui.end_row();
                setting_label(ui, narrow, "Simulation", "Which feather barbs move with wind and motion.");
                combo(ui, "moose-sim", "Simulation", sim_name(q.sim), |ui| {
                    for s in [
                        hypsicare_gpu::moose::settings::SimMode::Off,
                        hypsicare_gpu::moose::settings::SimMode::Guard,
                        hypsicare_gpu::moose::settings::SimMode::Full,
                    ] {
                        changed |= crate::widgets::selectable_value(ui, &mut q.sim, s, sim_name(s)).changed();
                    }
                });
                ui.end_row();
                setting_label(ui, narrow, "Shadows", "Shadow map size; \"rims\" adds shadows from the edge lights.");
                combo(ui, "moose-shadows", "Shadows", &shadow_name(q.shadows), |ui| {
                    for s in SHADOWS {
                        changed |= crate::widgets::selectable_value(ui, &mut q.shadows, s, shadow_name(s)).changed();
                    }
                });
                ui.end_row();
                setting_label(ui, narrow, "Reflections", "What is mirrored in the floor.");
                combo(ui, "moose-reflections", "Reflections", reflection_name(q.reflection), |ui| {
                    for r in [
                        hypsicare_gpu::moose::settings::ReflectionMode::Off,
                        hypsicare_gpu::moose::settings::ReflectionMode::Body,
                        hypsicare_gpu::moose::settings::ReflectionMode::BodyAndFur,
                    ] {
                        changed |=
                            crate::widgets::selectable_value(ui, &mut q.reflection, r, reflection_name(r)).changed();
                    }
                });
                ui.end_row();
                setting_label(ui, narrow, "Lighting quality", "How much work each lit pixel costs.");
                combo(ui, "moose-lighting", "Lighting quality", lighting_name(q.lighting), |ui| {
                    for l in [
                        hypsicare_gpu::moose::settings::LightingQuality::Basic,
                        hypsicare_gpu::moose::settings::LightingQuality::Standard,
                        hypsicare_gpu::moose::settings::LightingQuality::High,
                    ] {
                        changed |= crate::widgets::selectable_value(ui, &mut q.lighting, l, lighting_name(l)).changed();
                    }
                });
                ui.end_row();
                setting_label(
                    ui,
                    narrow,
                    "Resolution",
                    "Size of the frames the test renders. It does not depend on the window.",
                );
                combo(ui, "moose-resolution", "Resolution", &resolution_name(q.width, q.height), |ui| {
                    for (w, h) in RESOLUTIONS {
                        let sel = q.width == w && q.height == h;
                        if crate::widgets::selectable_label(ui, sel, resolution_name(w, h)).clicked() {
                            q.width = w;
                            q.height = h;
                            changed = true;
                        }
                    }
                });
                ui.end_row();
                setting_label(ui, narrow, "MSAA", "Multisample anti-aliasing: samples per pixel at the edges.");
                combo(ui, "moose-msaa", "MSAA", &format!("\u{d7}{}", q.msaa), |ui| {
                    for m in MSAA {
                        changed |= crate::widgets::selectable_value(ui, &mut q.msaa, m, format!("\u{d7}{m}")).changed();
                    }
                });
                ui.end_row();
                if self.settings.mode == Mode::Benchmark {
                    setting_label(ui, narrow, "Frames", "How many frames a benchmark times.");
                    let r = ui.add(egui::DragValue::new(&mut self.settings.frames).range(FRAMES_RANGE).speed(20.0));
                    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SpinButton, true, "Frames"));
                    changed |= r.changed();
                    ui.end_row();
                }
            });
        });
        if changed {
            self.settings.changed();
        }
    }

    fn vram_block(&self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        vram_card(ui, &ctx.tokens(), ctx.prefs(), self.settings.vram_estimate(), &Self::vram_total(ctx));
    }

    fn adapter_line(&self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            match self.adapter.value() {
                None => {
                    if let Some(e) = self.adapter.error() {
                        state_label(ui, &describe_missing(e, &StateHints::thing("graphics adapter")));
                    } else {
                        state_label(
                            ui,
                            &describe_state(DataState::Waiting, Some("looking up the adapter"), &StateHints::default()),
                        );
                    }
                }
                Some(Reading::Unavailable(m)) => {
                    state_label(ui, &describe_missing(m, &StateHints::thing("graphics adapter")));
                    if !m.detail.is_empty() {
                        ui.label(
                            RichText::new(sanitize_inline(&m.detail, 140))
                                .size(theme::SIZE_CAPTION)
                                .color(t.text_faint),
                        );
                    }
                }
                Some(Reading::Value(a)) => {
                    ui.label(RichText::new(sanitize_inline(&a.name, 80)).strong());
                    ui.label(RichText::new(format!("{} \u{b7} {}", a.backend, a.device_type)).color(t.text_dim));
                    // A second line: a state label is a block that cannot wrap, and at the minimum window
                    // size one at the end of a long first line pushed the whole page wider than its column.
                    ui.end_row();
                    ui.label(RichText::new("driver").color(t.text_faint));
                    reading_text_label(ui, &a.driver, "driver name");
                    reading_text_label(ui, &a.driver_info, "driver version");
                    ui.label(RichText::new("\u{b7} API").color(t.text_faint));
                    reading_text_label(ui, &a.api_version, "Vulkan API version");
                    // package, update and last reset come through the services' driver lookup
                    let facts = ctx.services.primary_driver_facts();
                    ui.end_row();
                    ui.label(RichText::new("package").color(t.text_faint));
                    reading_text_label(ui, &facts.package, "driver package");
                    ui.end_row();
                    ui.label(RichText::new("update").color(t.text_faint));
                    reading_text_label(ui, &crate::driver::update_text(&facts.update_available), "driver update");
                    ui.end_row();
                    ui.label(RichText::new("last reset").color(t.text_faint));
                    // on a row of its own: a wrapping label that starts mid-row runs past the column
                    ui.end_row();
                    match &facts.last_reset {
                        // a driver's message can be long: it wraps rather than being cut
                        Reading::Value(s) => {
                            ui.add(egui::Label::new(RichText::new(sanitize_inline(s, 200)).monospace()).wrap());
                        }
                        missing => reading_text_label(ui, missing, "last driver reset"),
                    }
                    if a.is_software {
                        chip(ui, "software rasteriser", t.warn, false)
                            .on_hover_text("A CPU renderer: the numbers say nothing about a GPU.");
                    }
                }
            }
        });
    }
}

/// The video-memory estimate against the adapter's memory. A missing total is shown as its state and never
/// compared (not with zero either).
fn vram_card(ui: &mut Ui, t: &theme::Tokens, prefs: crate::units::UnitPrefs, estimate: u64, total: &Reading<f64>) {
    card_frame(t).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new("Video memory needed").size(theme::SIZE_CAPTION).color(t.text_faint));
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("about {}", format_bytes(estimate as f64))).monospace().size(15.0));
            ui.label(RichText::new("of").color(t.text_faint));
            reading_value(ui, total, Unit::Bytes, prefs, &StateHints::thing("VRAM size"));
        });
        match vram_fit(estimate, total.value().copied()) {
            VramFit::Unknown => {
                caption(ui, "The adapter's memory is not known, so Hypsicare cannot say whether this fits.");
            }
            VramFit::Fits { ratio } => {
                caption(ui, format!("{:.0} % of the adapter's memory (estimate).", ratio * 100.0));
            }
            VramFit::Tight { ratio } => {
                ui.label(
                    RichText::new(format!(
                        "Close to the limit: {:.0} % of the adapter's memory. Other programs using video memory may make the run fail.",
                        ratio * 100.0
                    ))
                    .color(t.warn),
                );
            }
            VramFit::Exceeds { ratio } => {
                ui.label(
                    RichText::new(format!(
                        "Warning: this needs {:.0} % of the adapter's memory. The run will probably end with Could not run \u{2014} out of memory. Lower the density, resolution, shadows or MSAA.",
                        ratio * 100.0
                    ))
                    .color(t.crit),
                );
            }
        }
    });
}

/// The GPU temperature of a running test, from the same source as the sensor row, or its state.
fn temperature(ui: &mut Ui, ctx: &ViewCtx<'_>, label: &str) {
    let temp = ctx.services.histories.first_value_of(&["gpu.0.temp", "gpu.0.temp_junction"]);
    let t = ctx.tokens();
    ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_faint));
    reading_value(ui, &temp, Unit::Celsius, ctx.prefs(), &StateHints::thing("GPU temperature sensor"));
}

/// A one-line text reading: the text or the data state.
fn reading_text_label(ui: &mut Ui, r: &Reading<String>, thing: &str) {
    crate::widgets::reading_label(ui, r, &StateHints::thing(thing), |s| sanitize_inline(s, 60));
}

/// Average FPS of the slowest 1 % of the sampled frame times (needs [`LOW_MIN_SAMPLES`]).
fn one_percent_low(samples: &[tap::FrameSample]) -> Option<f64> {
    if samples.len() < LOW_MIN_SAMPLES {
        return None;
    }
    let mut times: Vec<f64> =
        samples.iter().map(|s| s.frame_ms / 1000.0).filter(|t| t.is_finite() && *t > 0.0).collect();
    if times.len() < LOW_MIN_SAMPLES {
        return None;
    }
    times.sort_by(|a, b| b.total_cmp(a));
    let n = (times.len() / 100).max(1);
    let mean: f64 = times[..n].iter().sum::<f64>() / n as f64;
    (mean > 0.0).then(|| 1.0 / mean)
}

/// Chips in one row where they fit, otherwise one under the other. A chip cannot move to the next row of a
/// wrapping layout by itself: it wraps its own text letter by letter at the end of the row instead.
fn row_or_stack(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    if ui.available_width() >= 620.0 {
        ui.horizontal(add);
    } else {
        ui.vertical(add);
    }
}

/// The engine's phase word as a line of its own: capitalised, never empty.
fn phase_text(phase: &str) -> String {
    let mut c = phase.chars();
    match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => "Starting".to_string(),
    }
}

/// A labelled cell of the HUD strip.
fn hud_cell(ui: &mut Ui, t: &theme::Tokens, label: &str, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.set_width(width);
        ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_faint));
        add(ui);
    });
}

/// A labelled cell of the result card.
fn big_cell(ui: &mut Ui, t: &theme::Tokens, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_faint));
        add(ui);
    });
}

/// The name of a setting; on a narrow column it has a row of its own above its control.
fn setting_label(ui: &mut Ui, narrow: bool, name: &str, explanation: &str) {
    ui.label(name).on_hover_text(explanation);
    if narrow {
        ui.end_row();
    }
}

/// A combo box with an accessible name `label: selected`.
fn combo(ui: &mut Ui, id: &str, label: &str, selected: &str, add: impl FnOnce(&mut Ui)) {
    let name = format!("{label}: {selected}");
    let r = egui::ComboBox::from_id_salt(id)
        .width(ui.available_width().clamp(80.0, 150.0))
        .selected_text(selected)
        .show_ui(ui, add);
    r.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, name.clone()));
}

fn drag_seconds(ui: &mut Ui, name: &str, v: &mut f64) {
    let r = ui.add(egui::DragValue::new(v).range(1.0..=3600.0).speed(1.0).suffix(" s"));
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SpinButton, true, name));
}

impl View for MooseBenchView {
    fn id(&self) -> ViewId {
        ViewId::MooseBench
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.shown = true;
        let b = self.backend(ctx);
        self.begin_adapter_lookup(ctx);
        if self.card.is_none() {
            if b.synthetic() {
                self.card = Some(ResultCard {
                    result: demo::example_result(ctx.now_ms()),
                    adapter: demo::DEMO_ADAPTER.to_string(),
                    settings_line: UiSettings::from_preset(hypsicare_gpu::moose::settings::BenchPreset::Yearling)
                        .summary(),
                    tap: None,
                    synthetic: true,
                    recorded: None,
                    baseline_saved: false,
                });
            } else if let Some(r) = ctx
                .services
                .tests
                .finished()
                .filter(|r| matches!(r.spec.kind, TestKind::GpuMooseBench | TestKind::GpuStress))
                .last()
            {
                self.card = Some(ResultCard {
                    adapter: self.adapter_name(),
                    settings_line: "settings of an earlier run".to_string(),
                    tap: None,
                    synthetic: false,
                    recorded: None,
                    baseline_saved: false,
                    result: r.clone(),
                });
            }
        }
        if self.live.is_none()
            && let Some(rs) = ctx.services.render_state.clone()
        {
            self.live = Some(LivePreview::new(rs));
        }
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.shown = false;
        // A drag cut off by leaving the view must not keep holding the running model.
        if let Some(run) = &mut self.run
            && let Some(preview) = &run.preview
        {
            run.view.release(&preview.controls());
        }
        // The preview texture and scene are released while the view is not visible; a run goes on.
        self.live = None;
        self.adapter.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if !self.shown {
            // used without the shell (tests): behave as if shown
            self.on_show(ctx);
        }
        self.poll(ctx);
        if let Some(answer) = ctx.confirmed(CONFIRM_RUN)
            && let Some(req) = self.pending.take()
            && answer
        {
            self.launch(ctx, req);
        }
        let presenting = self.run.as_ref().is_some_and(|run| run.preview.is_some()) && self.live.is_some();
        let rotating = self.run.is_none()
            && self.live.as_ref().is_some_and(|l| l.status() == PreviewStatus::Ready && (!l.paused() || l.settling()));
        if presenting || rotating {
            ui.ctx().request_repaint();
        } else if self.run.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        } else if self.live.as_ref().is_some_and(|l| l.pending() || (!l.paused() && l.status() != PreviewStatus::Ready))
            || self.adapter.is_loading()
        {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        // Not `egui::Panel`s: a panel nested in a view's ui is placed against the whole window and ignores the
        // margins of the central area. The parts are laid out inside the rect this view really has.
        let avail = ui.available_rect_before_wrap();
        // one copy per frame for every part of the page: it clones the samples under a lock
        let tap = self.run.as_ref().map(|r| r.tap.snapshot());
        if tap.is_none() {
            self.below_run = None;
        }
        if avail.width() >= SIDE_BY_SIDE_FROM {
            self.side_by_side(ui, ctx, avail, tap.as_ref());
        } else {
            self.one_column(ui, ctx, avail, tap.as_ref());
        }
    }
}

impl MooseBenchView {
    fn header(ui: &mut Ui, ctx: &ViewCtx<'_>) {
        ui.add_space(theme::SPACE);
        page_header(
            ui,
            &ctx.tokens(),
            "Hypsi Bench",
            "A GPU benchmark, stress test and integrity check that renders a feathered Hypsilophodon.",
            |_| {},
        );
        ui.add_space(theme::SPACE);
    }

    fn side_by_side(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, avail: egui::Rect, tap: Option<&TapState>) {
        let t = ctx.tokens();
        let column = (avail.width() * 0.2).clamp(SETTINGS_WIDTH, SETTINGS_WIDTH_MAX);
        let result_beside = avail.width() >= RESULT_BESIDE_FROM;
        let (scene_rect, settings_rect) = split_columns(avail, column);
        ui.scope_builder(egui::UiBuilder::new().max_rect(scene_rect), |ui| {
            ui.shrink_clip_rect(scene_rect);
            egui::ScrollArea::vertical().id_salt("moose-main").auto_shrink([false, false]).show(ui, |ui| {
                Self::header(ui, ctx);
                let header = ui.min_rect().height();
                let room = scene_rect.height() - header;
                let column_width = ui.available_width();
                let kept = self.below_run.filter(|(w, _)| (w - column_width).abs() < 0.5).map(|(_, h)| h);
                // during a run the read-out and the sensors stay on screen under the picture
                let wanted = match tap {
                    Some(_) => room - kept.unwrap_or(BELOW_PICTURE_RUNNING),
                    None => scene_rect.height() - BELOW_PICTURE_WIDE,
                };
                let picture = self.preview_area(ui, ctx, picture_height(wanted, room));
                self.run_readout(ui, ctx, tap);
                ui.add_space(theme::SPACE * 2.0);
                self.hud(ui, ctx, tap);
                if tap.is_some() {
                    let below = ui.min_rect().max.y - picture.max.y + theme::SPACE;
                    // only grows, so that the picture does not change size with every phase of the run
                    let most = kept.map_or(below, |k| k.max(below));
                    if kept.is_none_or(|k| most > k + 0.5) {
                        self.below_run = Some((column_width, most));
                        ui.ctx().request_repaint();
                    }
                }
                ui.add_space(theme::SPACE * 2.0);
                if !result_beside {
                    self.result_card(ui, ctx);
                    ui.add_space(theme::SPACE * 2.0);
                }
                section_heading(ui, "Graphics adapter");
                self.adapter_line(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
            });
        });
        if result_beside {
            // the result's buttons are at the bottom of this column: messages go beside it
            keep_right_clear(ui.ctx(), ui.ctx().content_rect().max.x - settings_rect.min.x);
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(settings_rect), |ui| {
            ui.shrink_clip_rect(settings_rect);
            Frame::new().fill(t.bg_window).inner_margin(Margin { left: 14, right: 0, top: 8, bottom: 4 }).show(
                ui,
                |ui| {
                    ui.set_min_size(settings_rect.size() - vec2(14.0, 12.0));
                    ui.set_max_size(ui.min_size());
                    // Run stays put while the options and the result scroll under it; a very short window
                    // has no room for that
                    let pinned = settings_rect.height() >= PIN_RUN_FROM;
                    if pinned {
                        self.run_card(ui, ctx, tap);
                    }
                    egui::ScrollArea::vertical().id_salt("moose-settings").auto_shrink([false, false]).show(ui, |ui| {
                        if !pinned {
                            self.run_card(ui, ctx, tap);
                        }
                        self.options(ui, ctx);
                        if result_beside {
                            ui.add_space(theme::SPACE * 2.0);
                            self.result_card(ui, ctx);
                        }
                    });
                },
            );
        });
    }

    /// Run / Stop in a card of its own, at the top of the settings column.
    fn run_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, tap: Option<&TapState>) {
        card_frame(&ctx.tokens()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            self.run_controls(ui, ctx, false, tap);
        });
        ui.add_space(theme::SPACE * 2.0);
    }

    /// Picture first and Run / Stop pinned under the scrolling page, so that it is always in reach.
    fn one_column(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, avail: egui::Rect, tap: Option<&TapState>) {
        let t = ctx.tokens();
        let bar = self.bar_height.max(52.0).min(avail.height() * 0.6);
        let split = avail.max.y - bar;
        let page = egui::Rect::from_min_max(avail.min, egui::pos2(avail.max.x, split - theme::SPACE));
        let pinned = egui::Rect::from_min_max(egui::pos2(avail.min.x, split), avail.max);
        ui.scope_builder(egui::UiBuilder::new().max_rect(page), |ui| {
            ui.shrink_clip_rect(page);
            egui::ScrollArea::vertical().id_salt("moose-main").auto_shrink([false, false]).show(ui, |ui| {
                Self::header(ui, ctx);
                let below = if ui.available_width() < 600.0 { BELOW_PICTURE_COMPACT } else { BELOW_PICTURE_NARROW };
                let header = ui.min_rect().height();
                // kept readable, but never taller than what is left of a very short page
                let room = page.height() - header;
                self.preview_area(ui, ctx, picture_height(room - below, room));
                self.run_readout(ui, ctx, tap);
                ui.add_space(theme::SPACE * 2.0);
                self.hud(ui, ctx, tap);
                ui.add_space(theme::SPACE * 2.0);
                self.result_card(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
                self.options(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
                section_heading(ui, "Graphics adapter");
                self.adapter_line(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
            });
        });
        let drawn = ui
            .scope_builder(egui::UiBuilder::new().max_rect(pinned), |ui| {
                ui.painter().hline(pinned.x_range(), pinned.min.y, Stroke::new(1.0, t.line));
                ui.add_space(theme::SPACE);
                self.run_controls(ui, ctx, true, tap);
                ui.min_rect().height()
            })
            .inner;
        if (drawn - self.bar_height).abs() > 0.5 {
            self.bar_height = drawn;
            ui.ctx().request_repaint();
        }
    }
}

/// The height of the picture: `wanted`, kept readable, but never more than the `room` under the header of a
/// very short page.
fn picture_height(wanted: f32, room: f32) -> f32 {
    wanted.max(PICTURE_MIN_HEIGHT.min(room - 6.0)).max(80.0)
}

/// Splits `avail` into the scene area on the left and a column of `column_w` on the right (never more than
/// 45 % of the width, never less than 200 points), with a gap between them.
fn split_columns(avail: egui::Rect, column_w: f32) -> (egui::Rect, egui::Rect) {
    let w = column_w.min(avail.width() * 0.45).max(200.0).min(avail.width());
    let gap = 8.0;
    let scene = egui::Rect::from_min_max(avail.min, egui::pos2((avail.max.x - w - gap).max(avail.min.x), avail.max.y));
    let column = egui::Rect::from_min_max(egui::pos2(avail.max.x - w, avail.min.y), avail.max);
    (scene, column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::{By, NodeT, Queryable};
    use tap::FrameSample;

    fn samples(n: usize, ms: impl Fn(usize) -> f64) -> Vec<FrameSample> {
        (0..n).map(|i| FrameSample { t_ms: i as f64 * 10.0, frame_ms: ms(i), fps: 0.0 }).collect()
    }

    #[test]
    fn the_scene_and_the_settings_column_never_overlap() {
        for width in [560.0_f32, 876.0, 1400.0, 100.0] {
            let avail = egui::Rect::from_min_size(egui::pos2(212.0, 90.0), vec2(width, 600.0));
            let (scene, column) = split_columns(avail, SETTINGS_WIDTH);
            assert!(scene.max.x <= column.min.x, "{width}: {scene:?} overlaps {column:?}");
            assert!(scene.min.x >= avail.min.x && column.max.x <= avail.max.x + 0.01);
        }
        let (scene, column) = split_columns(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(876.0, 10.0)), 312.0);
        assert_eq!(column.width(), 312.0);
        assert!(scene.width() > 500.0, "the scene keeps most of a 1100 px window");
    }

    #[test]
    fn the_one_percent_low_needs_enough_samples_and_ignores_junk() {
        assert_eq!(one_percent_low(&samples(99, |_| 10.0)), None, "too few samples is a gap, not a number");
        let v = one_percent_low(&samples(200, |i| if i < 2 { 50.0 } else { 10.0 })).expect("enough samples");
        assert!((v - 20.0).abs() < 1e-9, "{v}");
        let junk = samples(150, |i| if i % 2 == 0 { f64::NAN } else { 0.0 });
        assert_eq!(one_percent_low(&junk), None, "NaN and zero frame times are not frames");
    }

    #[test]
    fn a_missing_score_is_a_gap_with_a_reason_never_zero() {
        let r = demo::example_result(1_000_000);
        assert!(matches!(score_reading(&r, "Average FPS"), Reading::Value(v) if v > 0.0));
        match score_reading(&r, "No such score") {
            Reading::Unavailable(m) => assert_eq!(m.kind, Unavailable::NotSampled),
            Reading::Value(v) => panic!("invented a value: {v}"),
        }
    }

    #[test]
    fn a_device_loss_is_read_from_the_tap_or_the_verdict() {
        let r = demo::example_result(1_000_000);
        assert!(!device_lost(&r, None));
        let tap = TapState { device_lost: true, ..TapState::default() };
        assert!(device_lost(&r, Some(&tap)));
    }

    fn show_vram(estimate: u64, total: Reading<f64>) -> String {
        let t = Theme::dark().tokens;
        let mut h = egui_kittest::Harness::builder().with_size(vec2(420.0, 200.0)).build_ui(move |ui| {
            Theme::dark().apply(ui.ctx());
            vram_card(ui, &t, crate::units::UnitPrefs::default(), estimate, &total);
        });
        h.run_steps(2);
        let mut out = String::new();
        for n in h.query_all(By::new()) {
            let a = n.accesskit_node();
            for s in [a.label(), a.value()].into_iter().flatten() {
                out.push_str(&s);
                out.push('\n');
            }
        }
        out
    }

    #[test]
    fn the_video_memory_card_warns_only_when_it_knows_and_never_compares_to_zero() {
        const GIB: f64 = (1u64 << 30) as f64;
        let exceeds = show_vram(20 << 30, Reading::Value(12.0 * GIB));
        assert!(exceeds.contains("Warning: this needs"), "{exceeds}");
        let fits = show_vram(2 << 30, Reading::Value(12.0 * GIB));
        assert!(fits.contains("of the adapter's memory (estimate)"), "{fits}");
        assert!(!fits.contains("Warning"), "{fits}");
        let unknown = show_vram(20 << 30, Reading::Unavailable(Missing::unsupported("no VRAM size")));
        assert!(unknown.contains("not known"), "{unknown}");
        assert!(!unknown.contains("Warning"), "an unknown total must not warn: {unknown}");
    }

    #[test]
    fn a_moved_run_cannot_be_saved_as_a_baseline() {
        use egui_kittest::kittest::{NodeT, Queryable};
        for moved in [false, true] {
            let h = egui_kittest::Harness::new_ui(move |ui| {
                baseline_button(ui, false, moved, true);
            });
            let button = h.get_by_role_and_label(egui::Role::Button, "Save as baseline");
            assert_eq!(button.accesskit_node().is_disabled(), moved);
        }
    }

    /// Held by every test of this binary that uses Vulkan, for as long as it does. The loader is not safe against
    /// one thread setting up an instance (which unloads the drivers that have no device) while another calls into
    /// its own device: the process crashes.
    pub(super) static VULKAN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// The demo view in a page of `size`, its card holding a result with `notes`, just finished. The caller
    /// holds [`VULKAN`].
    fn card_with(size: (f32, f32), light: bool, notes: &[&str]) -> egui_kittest::Harness<'static> {
        // The harness builds and drops its own Vulkan instance; this one stays for the process and keeps the
        // driver loaded between them.
        drop(hypsicare_gpu::device::headless_instance());
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = hypsicare_core::Paths::under(dir.path());
        let mut state = crate::state::AppState::new(paths.clone(), crate::state::Settings::load(&paths));
        state.theme = if light { Theme::light() } else { Theme::dark() };
        let clock = crate::services::demo::ManualClock::new(1_000_000);
        let parts = crate::services::ServiceParts::demo(clock.as_clock());
        let mut services = crate::services::Services::new(parts, std::time::Duration::from_secs(1), None);
        let mut view = MooseBenchView::with_backend(Arc::new(demo::DemoBackend::default()));
        let mut result = demo::example_result(1_000_000);
        result.notes = notes.iter().map(|n| (*n).to_string()).collect();
        view.card = Some(ResultCard {
            result,
            adapter: demo::DEMO_ADAPTER.to_string(),
            settings_line: "1080p".into(),
            tap: None,
            synthetic: true,
            // with the longest line the card can end on, so that it is taller than a small window
            recorded: Some(false),
            baseline_saved: false,
        });
        let mut styled = false;
        egui_kittest::Harness::builder().with_size(vec2(size.0, size.1)).wgpu().build_ui(move |ui| {
            let _keep = &dir;
            state.theme.apply(ui.ctx());
            if !styled {
                styled = true;
                ui.ctx().request_repaint();
                return;
            }
            services.pump();
            let mut ctx = ViewCtx::new(&mut state, &mut services);
            // as when a run has just finished: the card is brought into view
            if !view.shown {
                view.on_show(&mut ctx);
                view.scroll_to_card = true;
            }
            view.ui(ui, &mut ctx);
        })
    }

    #[test]
    fn the_result_card_says_that_a_resize_paused_the_run() {
        use egui_kittest::kittest::Queryable;
        let _vulkan = VULKAN.lock();
        let note = format!("{PAUSED_NOTE}: frames waited 3 time(s), 40 ms in total.");
        for (notes, shown) in [(vec![note.as_str()], true), (vec![], false)] {
            let mut h = card_with((1280.0, 800.0), false, &notes);
            h.run_steps(4);
            assert_eq!(h.query_by_label("Window resized: lows include pauses").is_some(), shown);
        }
    }

    #[test]
    fn the_result_card_warns_in_view_when_the_gpu_limit_was_not_enforced() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let _vulkan = VULKAN.lock();
        let never =
            format!("The 90 \u{b0}C {GPU_LIMIT_NOT_ENFORCED}: no GPU temperature sensor was readable during this run.");
        let stopped = format!(
            "The 90 \u{b0}C {GPU_LIMIT_NOT_ENFORCED} from about 12 s to 345 s: the temperature sensor stopped answering and answered again later. It had also stopped answering 2 time(s) before that."
        );
        // the CPU monitor's note is about another sensor: it must not claim the GPU ran unguarded
        let cpu = "temperature probe returned no usable value: the temperature limit is NOT being enforced";
        for size in [(480.0, 480.0), (1280.0, 800.0)] {
            for light in [false, true] {
                for note in [&never, &stopped] {
                    let mut h = card_with(size, light, &["Adapter: x", cpu, note]);
                    h.run_steps(8);
                    let text = format!("Warning: {note}");
                    let w = h.get_by_label(&text);
                    let r = w.accesskit_node().bounding_box().expect("laid out");
                    assert!(
                        r.x0 >= 0.0 && r.x1 <= f64::from(size.0) && r.y0 >= 0.0 && r.y1 <= f64::from(size.1),
                        "{size:?} light {light}: {r:?}"
                    );
                    assert_eq!(h.query_all_by_label_contains("Warning: ").count(), 1);
                }
                let mut h = card_with(size, light, &["Adapter: x", cpu]);
                h.run_steps(8);
                assert_eq!(h.query_all_by_label_contains("Warning: ").count(), 0);
            }
        }
    }

    #[test]
    fn the_line_under_the_picture_is_true_in_every_state() {
        let hint = |run, preview, moved| PictureState::live(run, preview, moved).hint();
        assert_eq!(hint(None, None, false), CAMERA_HINT);
        // both kinds of run that time frames warn before the user can move the view, and before the gestures
        // once they can
        for timed in [Some(Mode::Benchmark), Some(Mode::Stress)] {
            for preview in [None, Some(false)] {
                let h = hint(timed, preview, false);
                assert!(h.contains("cannot be moved") && h.contains("not comparable"), "{h}");
                assert!(!h.contains("Drag"), "{h}");
            }
            let h = hint(timed, Some(true), false);
            assert!(h.starts_with("Moving the view makes this run's frame rates not comparable."), "{h}");
            assert!(h.ends_with(CAMERA_HINT) && h.len() <= 200, "{h}");
            assert!(hint(timed, Some(true), true).contains("not this run's frame rates"));
        }
        for preview in [None, Some(false), Some(true)] {
            assert_eq!(hint(Some(Mode::Integrity), preview, false), "Dragging is off during the integrity pass.");
        }
        assert_eq!(
            PictureState::live(Some(Mode::Stress), Some(true), true).badge(),
            "LIVE \u{b7} RUN \u{b7} VIEW MOVED"
        );
        assert!(!PictureState::Building.hint().contains("Drag"));
    }

    #[test]
    fn the_view_buttons_have_names_and_move_the_view() {
        use egui_kittest::kittest::Queryable;
        let handle = ViewHandle::open();
        let shared = handle.clone();
        let mut view = ViewController::default();
        let mut h = egui_kittest::Harness::new_ui(move |ui| view_buttons(ui, &mut view, &shared));
        h.get_by_label("Zoom in").click();
        h.run_steps(2);
        assert!(handle.target().zoom > 0.0);
        h.get_by_label("Zoom out").click();
        h.run_steps(2);
        assert!(handle.target().zoom.abs() < 1e-6);
        h.get_by_label("Reset view").click();
        h.run_steps(2);
        assert!(handle.target().home);
    }

    #[test]
    fn a_new_view_has_no_run_and_the_default_settings() {
        let v = MooseBenchView::with_backend(Arc::new(demo::DemoBackend::default()));
        assert!(!v.is_running());
        assert_eq!(v.settings().mode, Mode::Benchmark);
        assert!(demo::DemoBackend::default().calls().is_empty());
    }
}
