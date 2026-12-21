//! Hypsi Bench: the GPU benchmark screen (UI_DESIGN section 5, `docs/MOOSE_BENCH_CONCEPT.md` section 9).
//!
//! Left: the scene on pure black (letterboxed), the HUD strip, the result card. Right: the settings column
//! with presets, the individual quality controls, the mode switch, the video-memory estimate and Run / Stop.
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

use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::jobs::Async;
use crate::services::recorder::RecorderStatus;
use crate::theme::{self, SeriesKind, Theme};
use crate::units::{format_age_ms, format_bytes, format_seconds};
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, XLabels, YAxis};
use crate::widgets::reading::{DataState, describe_state};
use crate::widgets::{
    ConfirmRequest, PasswordPrompt, StateHints, caption, chip, confidence_chip, describe_missing, page_title,
    reading_value, sanitize_inline, section_heading, state_label, verdict_chip,
};
use backend::{AdapterFacts, MooseBackend, RunRequest};
use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui, vec2};
use hypsicare_core::{Missing, Reading, TestKind, TestResult, TestRunId, Unavailable, Unit, Verdict};
use hypsicare_gpu::bench::PreviewHandle;
use model::{
    DENSITIES, FRAMES_RANGE, MSAA, Mode, PresetChoice, RESOLUTIONS, SHADOWS, UiSettings, VramFit, lighting_name,
    reflection_name, resolution_name, shadow_name, sim_name, vram_fit,
};
use preview::{LivePreview, PreviewStatus};
use std::sync::Arc;
use tap::{RunTap, TapState};

/// Id of the run confirmation.
pub const CONFIRM_RUN: &str = "moose-run";
/// Width of the settings column.
const SETTINGS_WIDTH: f32 = 312.0;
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
                    "Renders {} frames offscreen, then an integrity pass. The GPU runs at full load for the whole run; the desktop may stutter.",
                    self.settings.frames
                ),
                Mode::Stress => format!(
                    "Runs until you press Stop, at most {} minutes, and stops itself if the GPU reaches {:.0} \u{b0}C. The GPU runs at full load (with the idle phases you set, if any); the desktop may stutter.",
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
        self.run = Some(ActiveRun { request: req, tap, id: None, preview: None, stop_requested: false });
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
        self.placeholder.as_ref().map(|t| (t.id(), preview::PREVIEW_SIZE))
    }

    fn preview_area(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let run_preview = self.run.as_ref().and_then(|r| r.preview.clone());
        let live = self.live.as_mut().map(|l| (l.tick(run_preview.as_ref()), l.status()));
        let (tex, caption_text, badge) = match live {
            Some((Some(tex), PreviewStatus::Ready)) => {
                if run_preview.is_some() {
                    (Some(tex), "Live benchmark output. FPS measures rendered frames.".to_string(), "LIVE \u{b7} RUN")
                } else {
                    (Some(tex), "Drag to rotate the low-detail preview.".to_string(), "LIVE")
                }
            }
            Some((_, PreviewStatus::Failed(e))) => (
                self.placeholder(ui.ctx()),
                format!("The live preview could not start: {}", sanitize_inline(&e.detail, 120)),
                "PLACEHOLDER",
            ),
            Some((_, _)) => {
                (self.placeholder(ui.ctx()), "Building the preview scene\u{2026}".to_string(), "PLACEHOLDER")
            }
            None => (
                self.placeholder(ui.ctx()),
                if self.backend.as_ref().is_some_and(|b| b.synthetic()) {
                    "Demo image · Live rendering is off."
                } else {
                    "Still image · Open the desktop app for a live preview."
                }
                .to_string(),
                "PLACEHOLDER",
            ),
        };
        let avail = ui.available_size();
        let height = (avail.x * 9.0 / 16.0).min((avail.y * 0.65).max(240.0));
        let interactive = badge == "LIVE" && self.run.is_none();
        let (rect, area) = ui.allocate_exact_size(
            vec2(avail.x, height),
            if interactive { egui::Sense::drag() } else { egui::Sense::hover() },
        );
        if interactive && let Some(live) = self.live.as_mut() {
            if area.dragged() {
                live.turn(f64::from(area.drag_delta().x / rect.width().max(1.)), true);
            }
            area.clone().on_hover_cursor(egui::CursorIcon::Grab);
        }
        area.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, format!("Preview ({badge})")));
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(theme::CARD_RADIUS), Color32::from_rgb(7, 24, 50));
        painter.rect_stroke(
            rect,
            CornerRadius::same(theme::CARD_RADIUS),
            Stroke::new(1.0, t.line),
            egui::StrokeKind::Inside,
        );
        if let Some((id, (iw, ih))) = tex {
            let aspect = iw.max(1) as f32 / ih.max(1) as f32;
            let mut size = vec2(rect.width(), rect.width() / aspect);
            if size.y > rect.height() {
                size = vec2(rect.height() * aspect, rect.height());
            }
            let fit = egui::Rect::from_center_size(rect.center(), size);
            painter.image(
                id,
                fit,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else if let Some(e) = &self.placeholder_error {
            let text = describe_missing(e, &StateHints::thing("preview picture")).words;
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(13.0), t.crit);
        }
        // Preview status and measured frame counter
        let badge_color = if badge.starts_with("LIVE") { t.ok } else { t.text_faint };
        painter.text(
            rect.left_top() + vec2(10.0, 8.0),
            egui::Align2::LEFT_TOP,
            badge,
            egui::FontId::monospace(10.5),
            badge_color,
        );
        let overlay = self.run_overlay();
        if let Some(text) = overlay {
            painter.text(
                rect.right_top() + vec2(-10.0, 8.0),
                egui::Align2::RIGHT_TOP,
                text,
                egui::FontId::monospace(11.5),
                t.accent,
            );
        }
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            if interactive && let Some(live) = self.live.as_mut() {
                if ui.small_button(if live.paused() { "Resume rotation" } else { "Pause rotation" }).clicked() {
                    live.turn(0., !live.paused());
                }
                if ui.small_button(if live.detail() { "Whole model" } else { "Feather detail" }).clicked() {
                    live.toggle_detail();
                }
                if ui.small_button("Side view").clicked() {
                    live.side_view();
                }
            }
            ui.label(RichText::new(sanitize_inline(&caption_text, 170)).size(theme::SIZE_CAPTION).color(t.text_faint));
        });
    }

    fn run_overlay(&self) -> Option<String> {
        let run = self.run.as_ref()?;
        let s = run.tap.snapshot();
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

    fn hud(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let th = ctx.theme();
        let prefs = ctx.prefs();
        let state = self.run.as_ref().map(|r| r.tap.snapshot());
        let h = &ctx.services.histories;
        card_frame(&t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let running = state.is_some();
            // row 1: FPS, 1 % low, frame-time graph
            ui.horizontal(|ui| {
                let last = state.as_ref().and_then(|s| s.samples.last().copied());
                hud_cell(ui, &t, "FPS", 84.0, |ui| match (&state, last) {
                    (Some(_), Some(s)) => {
                        ui.label(RichText::new(format!("{:.0}", s.fps)).monospace().size(20.0).color(t.text));
                    }
                    (Some(s), None) => {
                        let st = describe_state(DataState::Waiting, Some(&s.phase), &StateHints::thing("frame rate"));
                        state_label(ui, &st);
                    }
                    (None, _) => {
                        ui.label(RichText::new("not running").color(t.text_faint));
                    }
                });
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
                let w = ui.available_width().max(120.0);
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
            });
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
            let cell_w = ((ui.available_width() - 4.0 * 8.0) / 5.0).max(80.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                hud_cell(ui, &t, "GPU", cell_w, |ui| {
                    reading_value(ui, &util, Unit::Percent, prefs, &StateHints::thing("GPU utilisation"));
                });
                hud_cell(ui, &t, "Temperature", cell_w, |ui| {
                    reading_value(ui, &temp, Unit::Celsius, prefs, &StateHints::thing("GPU temperature sensor"));
                });
                hud_cell(ui, &t, "Clock", cell_w, |ui| {
                    reading_value(ui, &clock, Unit::Hertz, prefs, &StateHints::thing("GPU clock"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("memory").size(theme::SIZE_CAPTION).color(t.text_faint));
                        reading_value(ui, &mem_clock, Unit::Hertz, prefs, &StateHints::thing("GPU memory clock"));
                    });
                });
                hud_cell(ui, &t, "Power", cell_w, |ui| {
                    reading_value(ui, &power, Unit::Watts, prefs, &StateHints::thing("GPU power sensor"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("fan").size(theme::SIZE_CAPTION).color(t.text_faint));
                        reading_value(ui, &fan, fan_unit, prefs, &StateHints::thing("GPU fan"));
                    });
                });
                hud_cell(ui, &t, "VRAM", cell_w, |ui| {
                    reading_value(ui, &used, Unit::Bytes, prefs, &StateHints::thing("VRAM use"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("of").size(theme::SIZE_CAPTION).color(t.text_faint));
                        reading_value(ui, &total, Unit::Bytes, prefs, &StateHints::thing("VRAM size"));
                    });
                });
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
                verdict_chip(ui, &r.verdict);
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
            // wrapped: six cells need about 640 points, the scene area of a 1100 px window has 550
            ui.horizontal_wrapped(|ui| {
                for (label, value, unit) in &metrics {
                    big_cell(ui, &t, label, 104.0, |ui| match value {
                        Reading::Value(v) => {
                            ui.label(RichText::new(format!("{v:.1}")).monospace().size(20.0).color(t.text));
                            ui.label(RichText::new(*unit).size(theme::SIZE_CAPTION).color(t.text_faint));
                        }
                        Reading::Unavailable(m) => {
                            let st = describe_state(DataState::Gap, Some(&m.detail), &StateHints::thing(label));
                            state_label(ui, &st);
                        }
                    });
                }
                let frames = score_reading(r, "Frames rendered");
                big_cell(ui, &t, "Frames", 92.0, |ui| match frames {
                    Reading::Value(v) => {
                        ui.label(RichText::new(format!("{v:.0}")).monospace().size(20.0).color(t.text));
                    }
                    Reading::Unavailable(m) => {
                        let st = describe_state(DataState::Gap, Some(&m.detail), &StateHints::thing("frame count"));
                        state_label(ui, &st);
                    }
                });
                let secs = (r.ended.wall_ms - r.started.wall_ms).max(0) as f64 / 1000.0;
                big_cell(ui, &t, "Duration", 92.0, |ui| {
                    ui.label(RichText::new(format_seconds(secs)).monospace().size(18.0).color(t.text));
                });
                let avg_ms = score_reading(r, "Average frame time");
                big_cell(ui, &t, "Frame time", 92.0, |ui| match avg_ms {
                    Reading::Value(v) => {
                        ui.label(RichText::new(format!("{v:.2} ms")).monospace().size(18.0).color(t.text));
                    }
                    Reading::Unavailable(m) => {
                        let st = describe_state(DataState::Gap, Some(&m.detail), &StateHints::thing("frame time"));
                        state_label(ui, &st);
                    }
                });
            });
            ui.add_space(theme::SPACE);
            // fault indicators
            let lost = device_lost(r, card.tap.as_ref());
            let errors = card.tap.as_ref().map_or(0, |s| s.gpu_errors);
            let integrity = r.scores.iter().find(|s| s.name == "Integrity pass mismatching pixels").map(|s| s.value);
            ui.horizontal_wrapped(|ui| {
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
            ui.horizontal(|ui| {
                if ui.button("Compare to\u{2026}").on_hover_text("Opens Results: select this run and another to compare.").clicked() {
                    compare = true;
                }
                let can = !card.baseline_saved;
                let resp = ui.add_enabled(can, egui::Button::new(if card.baseline_saved { "Baseline saved" } else { "Save as baseline" }));
                let resp = if recording {
                    resp.on_hover_text("Adds a baseline note to the timeline of the current recording. Results uses it to compare later runs.")
                } else {
                    resp.on_hover_text("Adds a baseline note to the saved copy of this result (no recording is running). Results uses it to compare later runs.")
                };
                if resp.clicked() {
                    baseline = true;
                }
            });
        });
        if bring_into_view {
            ui.scroll_to_rect(framed.response.rect, Some(egui::Align::Max));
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

    // ----------------------------------------------------------- settings column

    fn settings_column(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let blocked = self.backend.as_ref().and_then(|b| b.blocked());
        let running = self.run.is_some();
        let stopping = self.run.as_ref().is_some_and(|r| r.stop_requested);
        section_heading(ui, "Test controls");
        // Run / Stop
        card_frame(&t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let tap = self.run.as_ref().map(|r| r.tap.snapshot());
            if running {
                let btn = egui::Button::new(
                    RichText::new(if stopping { "Stopping\u{2026}" } else { "Stop" }).strong().color(t.text),
                )
                .fill(Theme::alpha(t.crit, 70))
                .stroke(Stroke::new(1.0, t.crit))
                .min_size(vec2(ui.available_width(), 32.0));
                if ui.add_enabled(!stopping, btn).clicked() {
                    self.stop(ctx);
                }
                let line = match &tap {
                    Some(s) if s.phase.is_empty() => "Starting\u{2026}".to_string(),
                    Some(s) => match s.fraction {
                        Some(f) => format!("{} \u{b7} {:.0} %", s.phase, f * 100.0),
                        None => s.phase.clone(),
                    },
                    None => String::new(),
                };
                caption(ui, line);
            } else {
                let btn = egui::Button::new(RichText::new("Run").strong().color(t.bg_window))
                    .fill(t.accent)
                    .min_size(vec2(ui.available_width(), 32.0));
                let resp = ui.add_enabled(blocked.is_none() && !self.start.is_loading(), btn);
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
                        caption(ui, sanitize_inline(&m.detail, 200));
                    }
                    None => {
                        caption(
                            ui,
                            format!(
                                "{} \u{b7} {}",
                                self.settings
                                    .test_name()
                                    .trim_start_matches("Hypsi Bench")
                                    .trim_start_matches(':')
                                    .trim(),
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
                    }
                }
            }
        });
        ui.add_space(theme::SPACE * 2.0);

        // Mode switch
        ui.label(RichText::new("Mode").size(theme::SIZE_CAPTION).color(t.text_faint));
        ui.horizontal_wrapped(|ui| {
            for m in Mode::ALL {
                let sel = self.settings.mode == m;
                if ui.add_enabled(!running, egui::Button::selectable(sel, m.name())).clicked() {
                    self.settings.mode = m;
                }
            }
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
        ui.horizontal_wrapped(|ui| {
            for c in PresetChoice::ALL {
                let sel = self.settings.preset == c;
                if ui.add_enabled(!running, egui::Button::selectable(sel, c.name())).clicked() {
                    self.settings.choose(c);
                }
            }
        });
        ui.add_space(theme::SPACE);

        caption(ui, format!("{} feather strands per frame", self.settings.quality.total_strands()));
        // Individual controls
        let mut changed = false;
        ui.add_enabled_ui(!running && self.settings.mode != Mode::Integrity, |ui| {
            egui::Grid::new("moose-settings-grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                let q = &mut self.settings.quality;
                ui.label("Feather mesh");
                combo(ui, "hypsi-mesh", "Feather mesh", &format!("{:?}", q.mesh), |ui| {
                    use hypsicare_gpu::moose::mesh::MeshQuality;
                    for detail in [MeshQuality::Low, MeshQuality::Medium, MeshQuality::High, MeshQuality::Ultra] {
                        changed |= ui.selectable_value(&mut q.mesh, detail, format!("{detail:?}")).changed();
                    }
                });
                ui.end_row();
                ui.label("Strand density");
                combo(ui, "moose-density", "Strand density", q.density.name(), |ui| {
                    for d in DENSITIES {
                        changed |= ui.selectable_value(&mut q.density, d, d.name()).changed();
                    }
                });
                ui.end_row();
                ui.label("Simulation");
                combo(ui, "moose-sim", "Simulation", sim_name(q.sim), |ui| {
                    for s in [
                        hypsicare_gpu::moose::settings::SimMode::Off,
                        hypsicare_gpu::moose::settings::SimMode::Guard,
                        hypsicare_gpu::moose::settings::SimMode::Full,
                    ] {
                        changed |= ui.selectable_value(&mut q.sim, s, sim_name(s)).changed();
                    }
                });
                ui.end_row();
                ui.label("Shadows");
                combo(ui, "moose-shadows", "Shadows", &shadow_name(q.shadows), |ui| {
                    for s in SHADOWS {
                        changed |= ui.selectable_value(&mut q.shadows, s, shadow_name(s)).changed();
                    }
                });
                ui.end_row();
                ui.label("Reflections");
                combo(ui, "moose-reflections", "Reflections", reflection_name(q.reflection), |ui| {
                    for r in [
                        hypsicare_gpu::moose::settings::ReflectionMode::Off,
                        hypsicare_gpu::moose::settings::ReflectionMode::Body,
                        hypsicare_gpu::moose::settings::ReflectionMode::BodyAndFur,
                    ] {
                        changed |= ui.selectable_value(&mut q.reflection, r, reflection_name(r)).changed();
                    }
                });
                ui.end_row();
                ui.label("Lighting quality");
                combo(ui, "moose-lighting", "Lighting quality", lighting_name(q.lighting), |ui| {
                    for l in [
                        hypsicare_gpu::moose::settings::LightingQuality::Basic,
                        hypsicare_gpu::moose::settings::LightingQuality::Standard,
                        hypsicare_gpu::moose::settings::LightingQuality::High,
                    ] {
                        changed |= ui.selectable_value(&mut q.lighting, l, lighting_name(l)).changed();
                    }
                });
                ui.end_row();
                ui.label("Resolution");
                combo(ui, "moose-resolution", "Resolution", &resolution_name(q.width, q.height), |ui| {
                    for (w, h) in RESOLUTIONS {
                        let sel = q.width == w && q.height == h;
                        if ui.selectable_label(sel, resolution_name(w, h)).clicked() {
                            q.width = w;
                            q.height = h;
                            changed = true;
                        }
                    }
                });
                ui.end_row();
                ui.label("MSAA");
                combo(ui, "moose-msaa", "MSAA", &format!("\u{d7}{}", q.msaa), |ui| {
                    for m in MSAA {
                        changed |= ui.selectable_value(&mut q.msaa, m, format!("\u{d7}{m}")).changed();
                    }
                });
                ui.end_row();
                if self.settings.mode == Mode::Benchmark {
                    ui.label("Frames");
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
        if self.settings.mode == Mode::Integrity {
            caption(ui, "The integrity pass always renders one 480\u{d7}270 frame; the quality settings do not apply.");
        }
        ui.add_space(theme::SPACE * 2.0);
        self.vram_block(ui, ctx);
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
                    reading_text_label(ui, &facts.last_reset, "last driver reset");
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

/// A labelled cell of the HUD strip.
fn hud_cell(ui: &mut Ui, t: &theme::Tokens, label: &str, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.set_width(width);
        ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_faint));
        add(ui);
    });
}

/// A labelled cell of the result card.
fn big_cell(ui: &mut Ui, t: &theme::Tokens, label: &str, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.set_min_width(width);
        ui.label(RichText::new(label).size(theme::SIZE_CAPTION).color(t.text_faint));
        add(ui);
    });
}

/// A combo box with an accessible name `label: selected`.
fn combo(ui: &mut Ui, id: &str, label: &str, selected: &str, add: impl FnOnce(&mut Ui)) {
    let name = format!("{label}: {selected}");
    let r = egui::ComboBox::from_id_salt(id).width(150.0).selected_text(selected).show_ui(ui, add);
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
            self.live = Some(LivePreview::new(rs, &ctx.services.jobs));
        }
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.shown = false;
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
        let rotating =
            self.run.is_none() && self.live.as_ref().is_some_and(|l| l.status() == PreviewStatus::Ready && !l.paused());
        if presenting || rotating {
            ui.ctx().request_repaint();
        } else if self.run.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        } else if self.live.as_ref().is_some_and(|l| !l.paused() && l.status() != PreviewStatus::Ready)
            || self.adapter.is_loading()
        {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        }
        let t = ctx.tokens();
        // Not `egui::Panel::right`: a panel nested in a view's ui is placed against the whole window and
        // ignores the margins of the central area, so at the minimum window size it covered the HUD strip.
        // Both halves are laid out inside the rect this view really has, each clipped to its own half.
        let (scene_rect, settings_rect) = split_columns(ui.available_rect_before_wrap(), SETTINGS_WIDTH);
        ui.scope_builder(egui::UiBuilder::new().max_rect(scene_rect), |ui| {
            ui.shrink_clip_rect(scene_rect);
            egui::ScrollArea::vertical().id_salt("moose-main").auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(theme::SPACE);
                page_title(ui, "Hypsi Bench");
                caption(ui, "Hypsilophodon  ·  Feather rendering and simulation");

                ui.add_space(theme::SPACE * 2.0);
                self.preview_area(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
                self.hud(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
                section_heading(ui, "Graphics adapter");
                self.adapter_line(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
                self.result_card(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
            });
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(settings_rect), |ui| {
            ui.shrink_clip_rect(settings_rect);
            Frame::new().fill(t.bg_window).inner_margin(Margin { left: 14, right: 0, top: 8, bottom: 4 }).show(
                ui,
                |ui| {
                    ui.set_min_size(settings_rect.size() - vec2(14.0, 12.0));
                    ui.set_max_size(ui.min_size());
                    egui::ScrollArea::vertical().id_salt("moose-settings").auto_shrink([false, false]).show(ui, |ui| {
                        self.settings_column(ui, ctx);
                    });
                },
            );
        });
    }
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
    fn a_new_view_has_no_run_and_the_default_settings() {
        let v = MooseBenchView::with_backend(Arc::new(demo::DemoBackend::default()));
        assert!(!v.is_running());
        assert_eq!(v.settings().mode, Mode::Benchmark);
        assert!(demo::DemoBackend::default().calls().is_empty());
    }
}
