//! The application shell: owns the state, the services and the views, and draws one frame.
//!
//! [`HypsicareApp::show`] is the whole per-frame sequence and is also what the headless tests and the
//! screenshot path call, so what they see is what the window shows. [`eframe::App`] is implemented on top.

use crate::frame::{self, StatusFacts, TopBarInfo};
use crate::nav::{Badge, ViewId};
use crate::repaint::{FpsMeter, INTERACTION_GRACE, RepaintInputs, RepaintPolicy};
use crate::services::demo::Clock;
use crate::services::jobs::Job;
use crate::services::system_theme::{DesktopTheme, SystemThemeWatcher};
use crate::services::{ServiceParts, Services};
use crate::state::{AppAction, AppState, Settings, shortcut_action};
use crate::theme::{ThemeKind, ThemePreference, UiScale, limit_percent};
use crate::views::{View, ViewCtx, all_views};
use crate::widgets::WidthClass;
use crate::widgets::{ToastLevel, confirm_dialog, verdict_text};
use egui::{Frame, Margin};
use hypsicare_core::{CommandRunner, Paths, SessionId};
use hypsicare_gpu::device::SubmitGate;
use std::sync::Arc;

/// The 256 px logo, embedded so the window icon and the top bar need no files at run time.
pub const LOGO_PNG: &[u8] = include_bytes!("../../../assets/logo/hypsicare-256.png");

/// Height reserved for toasts above the status bar.
const TOAST_MARGIN: f32 = 34.0;

/// How the application starts.
pub struct AppInit {
    /// Where settings and data live.
    pub paths: Paths,
    /// Use synthetic data (`--demo`).
    pub demo: bool,
    /// Start on this view (`--view`).
    pub view: Option<ViewId>,
    /// Pre-select this session (`--session`).
    pub session: Option<SessionId>,
    /// Override the saved theme (`--theme`). Not persisted.
    pub theme: Option<ThemeKind>,
    /// Follow the desktop for this run (`--theme system`). Not persisted.
    pub follow_system: bool,
    /// Override the saved interface scale (`--scale`). Not persisted.
    pub scale: Option<UiScale>,
    /// How the desktop's colour scheme is read. `None` (tests, demo, screenshots) never asks it.
    pub desktop: Option<Arc<dyn CommandRunner>>,
    /// Replace the services (tests supply fakes). `None` builds live or demo parts from `demo`.
    pub parts: Option<ServiceParts>,
    /// Clock for demo data; `None` uses the wall clock.
    pub clock: Option<Clock>,
    /// The window's wgpu state from eframe (`cc.wgpu_render_state`); `None` for headless runs.
    pub render_state: Option<eframe::egui_wgpu::RenderState>,
    /// Write settings to `config.toml` (default `true`; `--screenshot` turns it off so rendering never
    /// touches the user's configuration).
    pub persist_settings: bool,
}

impl AppInit {
    /// Live start under `paths` with nothing overridden.
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            demo: false,
            view: None,
            session: None,
            theme: None,
            follow_system: false,
            scale: None,
            desktop: None,
            parts: None,
            clock: None,
            render_state: None,
            persist_settings: true,
        }
    }
}

/// The application.
pub struct HypsicareApp {
    /// Shared state (public so tests can drive and inspect it).
    pub state: AppState,
    /// Background services.
    pub services: Services,
    views: Vec<Box<dyn View>>,
    shown: Option<ViewId>,
    policy: RepaintPolicy,
    fps: FpsMeter,
    last_interaction: f64,
    applied_theme: Option<ThemeKind>,
    system_theme: SystemThemeWatcher,
    logo: Option<egui::TextureHandle>,
    /// The last automatic scale, for its hysteresis; `None` while the scale is fixed.
    auto_percent: Option<u16>,
    /// The zoom factor of the previous frame: the window size is not trustworthy in the frame it changes.
    last_zoom: f32,
    first_window: FirstWindow,
    save_job: Option<Job<()>>,
    is_root: bool,
    /// What a finished test left on the Stability badge until the user opens Stability: red for verified
    /// errors, amber for detected problems.
    unseen: Option<Badge>,
    stability_badge: Option<Badge>,
    search: SearchSync,
    surface_retry: SurfaceRetry,
}

/// Fits the new window to its screen, once the screen's size is known and has stopped changing (the scale
/// factor, and with it the size in points, arrives after the first frames on some desktops).
#[derive(Debug, Default)]
struct FirstWindow {
    seen: Option<egui::Vec2>,
    same: u8,
    frames: u8,
    done: bool,
    /// Frames until the window is maximised: the new size has to arrive first, or it is not the one the
    /// window returns to.
    maximize_in: Option<u8>,
}

impl FirstWindow {
    /// The frames the screen size must stay the same for.
    const SETTLE: u8 = 5;
    /// After this many frames without an answer the window is left as it is.
    const PATIENCE: u8 = 90;
    /// The frames between taking the smaller size and maximising.
    const MAXIMIZE_AFTER: u8 = 5;

    /// Takes this frame's screen size (in points at 100 %); returns the size to take before maximising.
    fn frame(&mut self, monitor: Option<egui::Vec2>) -> Option<egui::Vec2> {
        if self.done {
            return None;
        }
        self.frames = self.frames.saturating_add(1);
        let same = matches!((self.seen, monitor), (Some(a), Some(b)) if (a - b).length() < 1.0);
        self.same = if same { self.same + 1 } else { 0 };
        self.seen = monitor;
        self.done = self.same >= Self::SETTLE || self.frames >= Self::PATIENCE;
        monitor.filter(|_| self.same >= Self::SETTLE).and_then(crate::theme::first_window_fit)
    }

    fn apply(&mut self, ctx: &egui::Context) {
        if let Some(left) = self.maximize_in {
            self.maximize_in = left.checked_sub(1);
            if self.maximize_in.is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
            ctx.request_repaint();
        }
        if self.done {
            return;
        }
        let zoom = ctx.zoom_factor();
        let monitor = ctx.input(|i| i.viewport().monitor_size);
        if let Some(size) = self.frame(monitor.map(|m| m * zoom)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size / zoom));
            self.maximize_in = Some(Self::MAXIMIZE_AFTER);
            ctx.request_repaint();
        }
        if !self.done && monitor.is_some() {
            ctx.request_repaint();
        }
    }
}

/// How long the top-bar search box must rest before its text is sent to the view (a view re-filters, and
/// the Events view reads again, per change).
pub const SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);

/// Keeps the top-bar search box and the search text of the view on screen in step. `sent` is the text both
/// sides agree on; a difference on the box side is an edit that is still being typed or waiting out the
/// pause, a difference on the view side is an edit made inside the view.
#[derive(Debug, Default)]
struct SearchSync {
    /// The text last agreed with the view.
    sent: String,
    /// The box text at the last frame, to notice a change.
    seen: String,
    /// When the box text last changed (the pause is counted from here).
    changed_at: Option<std::time::Instant>,
}

/// The notice for a finished test: its name and its verdict, coloured by what was found.
fn finished_toast(name: &str, verdict: &hypsicare_core::Verdict) -> (ToastLevel, String) {
    use hypsicare_core::Verdict;
    let level = match verdict {
        Verdict::CompletedNoErrors => ToastLevel::Ok,
        Verdict::VerifiedErrors { .. } => ToastLevel::Error,
        Verdict::ProblemsDetected { .. } | Verdict::Failed { .. } => ToastLevel::Warn,
        _ => ToastLevel::Info,
    };
    (level, format!("Test finished: {name}. {}.", verdict_text(verdict).trim_end_matches('.')))
}

/// The badge a finished test leaves behind, merged with what an earlier one left (red beats amber; a run
/// without findings leaves it alone).
#[must_use]
pub fn finished_badge(verdict: &hypsicare_core::Verdict, earlier: Option<Badge>) -> Option<Badge> {
    use hypsicare_core::Verdict;
    match verdict {
        Verdict::VerifiedErrors { .. } => Some(Badge::Errors),
        Verdict::ProblemsDetected { .. } if earlier != Some(Badge::Errors) => Some(Badge::Suspected),
        _ => earlier,
    }
}

fn wall_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    })
}

fn decode_logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory_with_format(LOGO_PNG, image::ImageFormat::Png).ok()?.to_rgba8();
    let size = [usize::try_from(img.width()).ok()?, usize::try_from(img.height()).ok()?];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture("hypsicare-logo", color, egui::TextureOptions::LINEAR))
}

fn running_as_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

impl HypsicareApp {
    /// Builds the application: loads settings, starts the services and the initial view.
    #[must_use]
    pub fn new(ctx: &egui::Context, init: AppInit) -> Self {
        let loaded = Settings::load(&init.paths);
        let mut state = AppState::new(init.paths.clone(), loaded);
        // Overrides for this run only: the persisted settings keep the user's choice.
        state.theme_override = match init.theme {
            Some(t) => Some(t.into()),
            None => init.follow_system.then_some(ThemePreference::System),
        };
        state.resolve_theme();
        state.scale_override = init.scale;
        // one source of truth for zooming: the app's own shortcuts, which save the choice
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let mut first_zoom = 1.0;
        if let UiScale::Percent(p) = state.ui_scale() {
            state.ui_percent = p;
            first_zoom = f32::from(p) / 100.0;
            ctx.set_zoom_factor(first_zoom);
        }
        let system_theme = SystemThemeWatcher::new(if init.demo { None } else { init.desktop });
        if system_theme.can_ask() {
            state.desktop_theme = DesktopTheme::Pending;
        }
        state.persist_settings = init.persist_settings;
        if let Some(v) = init.view {
            state.current = v;
        }
        state.selected_session = init.session;
        state.synthetic = init.demo;
        let parts = match init.parts {
            Some(p) => p,
            None if init.demo => ServiceParts::demo(init.clock.unwrap_or_else(wall_clock)),
            None => ServiceParts::live(&init.paths),
        };
        state.synthetic = parts.source.synthetic();
        let mut services = Services::new(parts, state.interval, Some(ctx.clone()));
        services.render_state = init.render_state;
        let policy = RepaintPolicy::with_cap(state.settings.repaint_cap_hz);
        Self {
            state,
            services,
            views: all_views(),
            shown: None,
            policy,
            fps: FpsMeter::default(),
            last_interaction: f64::NEG_INFINITY,
            applied_theme: None,
            system_theme,
            logo: decode_logo(ctx),
            auto_percent: None,
            last_zoom: first_zoom,
            first_window: FirstWindow::default(),
            save_job: None,
            is_root: running_as_root(),
            unseen: None,
            stability_badge: None,
            search: SearchSync::default(),
            surface_retry: SurfaceRetry::default(),
        }
    }

    /// Sends the top-bar text to the view on screen once it has rested for [`SEARCH_DEBOUNCE`]. Does nothing
    /// for a view that has no text filter.
    fn forward_search(&mut self, id: ViewId, ctx: &egui::Context) {
        let Some(i) = self.view_index(id) else { return };
        if !self.views[i].accepts_global_search() {
            return;
        }
        if self.state.search != self.search.seen {
            self.search.seen.clone_from(&self.state.search);
            self.search.changed_at = Some(std::time::Instant::now());
        }
        if self.state.search == self.search.sent {
            self.search.changed_at = None;
            return;
        }
        let waited = self.search.changed_at.map_or(SEARCH_DEBOUNCE, |t| t.elapsed());
        if waited < SEARCH_DEBOUNCE {
            ctx.request_repaint_after(SEARCH_DEBOUNCE - waited);
            return;
        }
        self.search.changed_at = None;
        self.search.sent.clone_from(&self.state.search);
        let q = self.search.sent.clone();
        let mut c = ViewCtx::new(&mut self.state, &mut self.services);
        self.views[i].set_global_search(&q, &mut c);
    }

    /// Shows in the box what a search field inside the view holds, when it was edited there.
    fn mirror_search(&mut self, id: ViewId) {
        let Some(i) = self.view_index(id) else { return };
        if !self.views[i].accepts_global_search() || self.state.search != self.search.sent {
            // not a search view, or the box has an edit that has not been sent yet: the box wins
            return;
        }
        if let Some(t) = self.views[i].global_search_text()
            && t != self.search.sent
        {
            self.search.sent.clone_from(&t);
            self.search.seen.clone_from(&t);
            self.state.search = t;
        }
    }

    /// The box starts with the search text of the view just shown, or empty when it has none.
    fn seed_search(&mut self, id: ViewId) {
        let text = self
            .view_index(id)
            .filter(|i| self.views[*i].accepts_global_search())
            .and_then(|i| self.views[i].global_search_text())
            .unwrap_or_default();
        self.search = SearchSync { sent: text.clone(), seen: text.clone(), changed_at: None };
        self.state.search = text;
    }

    /// Installs the theme into `ctx` when it changed. Returns `true` if it did.
    fn apply_theme(&mut self, ctx: &egui::Context) -> bool {
        if self.applied_theme == Some(self.state.theme.kind) {
            return false;
        }
        self.state.theme.apply(ctx);
        self.applied_theme = Some(self.state.theme.kind);
        true
    }

    /// The view that is currently shown.
    #[must_use]
    pub fn current_view(&self) -> ViewId {
        self.state.current
    }

    fn view_index(&self, id: ViewId) -> Option<usize> {
        self.views.iter().position(|v| v.id() == id)
    }

    fn switch_to(&mut self, id: ViewId) {
        if self.shown == Some(id) {
            return;
        }
        if let Some(old) = self.shown.and_then(|o| self.view_index(o)) {
            let mut c = ViewCtx::new(&mut self.state, &mut self.services);
            self.views[old].on_hide(&mut c);
        }
        self.state.current = id;
        if id == ViewId::Stability {
            self.unseen = None;
        }
        if self.state.settings.last_view != Some(id) {
            self.state.settings.last_view = Some(id);
            self.state.settings_dirty = true;
        }
        self.shown = Some(id);
        if let Some(new) = self.view_index(id) {
            let mut c = ViewCtx::new(&mut self.state, &mut self.services);
            self.views[new].on_show(&mut c);
        }
        self.seed_search(id);
    }

    fn handle_action(&mut self, a: AppAction) {
        match a {
            AppAction::ToggleRecording => {
                if let Some(msg) = self.services.toggle_recording() {
                    self.state.toasts.warn(msg);
                }
            }
            AppAction::StartRecording => self.services.start_recording(),
            AppAction::StopRecording => self.services.stop_recording(),
            AppAction::Annotate(text) => self.services.annotate(text),
            AppAction::MarkSavedBaseline { run, started_ms, label } => {
                self.services.mark_saved_baseline(run, started_ms, label);
            }
            AppAction::RetryRecorder => self.services.retry_recorder(),
            AppAction::StopAllTests => self.services.tests.stop_all(),
            AppAction::StopTest(run) => self.services.tests.stop(&run),
            AppAction::SaveSettings => self.state.settings_dirty = true,
            AppAction::SetTheme(k) => self.state.set_theme(k),
            AppAction::SetUiScale(s) => self.state.set_ui_scale(s),
        }
    }

    /// The Stability badge: a red dot while a running test has errors, and afterwards, until the user opens
    /// Stability, red for a finished run with verified errors or amber for detected problems. It is only touched when that state
    /// changes, so a badge another view sets is not clobbered every frame.
    fn update_badges(&mut self) {
        let errors: u64 = self.services.tests.running().iter().map(|r| r.errors).sum();
        let want = if errors > 0 { Some(Badge::Errors) } else { self.unseen };
        if want != self.stability_badge {
            self.stability_badge = want;
            self.state.set_badge(ViewId::Stability, want);
        }
    }

    fn save_settings_if_needed(&mut self) {
        if let Some(job) = &self.save_job {
            match job.try_take() {
                None => return,
                Some(Ok(())) => {}
                Some(Err(e)) => self.state.toasts.error(format!("Settings could not be saved: {e}")),
            }
            self.save_job = None;
        }
        if self.state.settings_dirty && self.settings_writable() {
            self.state.settings_dirty = false;
            let settings = self.state.settings.clone();
            let paths = self.state.paths.clone();
            self.save_job = Some(self.services.jobs.spawn("save-settings", move |_| settings.save(&paths)));
        } else if !self.settings_writable() {
            self.state.settings_dirty = false;
        }
    }

    /// Settings go to disk only for a real, persisting run whose config file is not protected.
    fn settings_writable(&self) -> bool {
        self.state.persist_settings && !self.state.synthetic && !self.state.settings.file_protected
    }

    /// Draws one frame into `ui` (the root ui) and schedules the next repaint.
    ///
    /// The frame always covers the whole window, whatever margin the host gave the root ui.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let full = ui.ctx().content_rect();
        ui.scope_builder(egui::UiBuilder::new().max_rect(full), |ui| self.show_full(ui));
    }

    /// Picks the interface scale (from the window size when automatic) and hands it to egui.
    fn apply_scale(&mut self, ctx: &egui::Context) {
        // In the frame a new zoom takes effect (and before it has), the screen rectangle may not match it.
        if (ctx.zoom_factor() - self.last_zoom).abs() > 0.001 {
            self.last_zoom = ctx.zoom_factor();
            ctx.request_repaint();
            return;
        }
        // the window in points at 100 %, which does not change when the scale does
        let native = ctx.content_rect().size() * ctx.zoom_factor();
        let scale = self.state.ui_scale();
        let asked = scale.percent(native, self.auto_percent);
        self.auto_percent = (scale == UiScale::Auto).then_some(asked);
        let percent = limit_percent(asked, native);
        self.state.ui_limited_from = (percent != asked).then_some(asked);
        self.state.ui_percent = percent;
        let zoom = f32::from(percent) / 100.0;
        if (ctx.zoom_factor() - zoom).abs() > 0.001 {
            ctx.set_zoom_factor(zoom);
            ctx.request_repaint();
        }
    }

    /// Asks the desktop for its colour scheme when that is due, and takes its answer.
    fn follow_desktop(&mut self, ctx: &egui::Context, now: f64) {
        let answer = self.system_theme.tick(
            &self.services.slow_jobs,
            crate::services::system_theme::Conditions {
                now,
                follow_system: self.state.theme_preference() == ThemePreference::System,
                focused: ctx.input(|i| i.focused),
                testing: self.services.tests.cpu_or_ram_running() || self.services.tests.starting(),
            },
        );
        if let Some(a) = answer {
            self.state.desktop_theme = a;
            self.state.resolve_theme();
        }
    }

    fn show_full(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        self.fps.frame(now);
        crate::widgets::layout::follow_focus(&ctx);
        self.follow_desktop(&ctx, now);
        self.apply_scale(&ctx);
        self.first_window.apply(&ctx);
        if self.apply_theme(&ctx) {
            // The root ui took its style before the theme changed; give it the new one for this frame.
            ui.set_style(ctx.global_style());
        }

        let interacted = ctx.input(|i| {
            i.pointer.is_moving()
                || i.pointer.any_down()
                || i.smooth_scroll_delta != egui::Vec2::ZERO
                || i.events.iter().any(|e| matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)))
        });
        if interacted {
            self.last_interaction = now;
        }

        let report = self.services.pump();
        for (level, text) in report.toasts {
            self.state.toasts.push(level, text);
        }
        for r in &report.finished_tests {
            self.unseen = finished_badge(&r.verdict, self.unseen);
            let (level, text) = finished_toast(&r.spec.name, &r.verdict);
            self.state.toasts.push(level, text);
        }
        if let Some(n) = report.previous_run {
            // a different earlier session than the one the user dismissed is news again
            if self.state.previous_run.notice.as_ref().map(|p| &p.session) != n.as_ref().map(|p| &p.session) {
                self.state.previous_run.dismissed = false;
            }
            self.state.previous_run.notice = n;
        }
        self.update_badges();

        // Keyboard shortcuts.
        let dialog_open = self.state.confirm.is_open() || self.state.note_draft.is_some();
        if let Some(a) = ctx.input_mut(|i| shortcut_action(i, dialog_open)) {
            use crate::nav::ShortcutAction as S;
            match a {
                S::Group(g) => {
                    if let Some(v) = crate::state::group_target(self.state.current, g) {
                        self.state.navigate(v);
                    }
                }
                S::ToggleRecording => self.state.request(AppAction::ToggleRecording),
                S::CloseDialogs => {
                    self.state.confirm.cancel();
                    self.state.note_draft = None;
                }
                S::FocusSearch => self.state.focus_search = true,
                S::StopAllTests => self.state.request(AppAction::StopAllTests),
                S::ZoomIn => self.state.step_ui_scale(true),
                S::ZoomOut => self.state.step_ui_scale(false),
                S::ZoomReset => self.state.set_ui_scale(UiScale::Auto),
            }
        }

        // The initial view needs its on_show.
        if self.shown.is_none() {
            let v = self.state.current;
            self.switch_to(v);
        }

        let t = self.state.theme.tokens;
        let facts = StatusFacts {
            interval_ms: u64::try_from(self.state.interval.as_millis()).unwrap_or(1000),
            fps: self.fps.fps(),
            dropped: self.services.sampler_stats().dropped_batches,
            overhead: self.services.recorder_overhead(),
            is_root: self.is_root,
            synthetic: self.state.synthetic,
        };

        let width = ctx.content_rect().width();
        let class = WidthClass::of(width);
        let wide = width >= frame::RAIL_FROM_WIDTH;
        if wide {
            self.state.drawer_open = false;
        }

        let logo = self.logo.clone();
        let search = self.view_index(self.state.current).is_some_and(|i| self.views[i].accepts_global_search());
        let search_takes_focus = !self.state.current.has_own_search_field();
        let range = self.state.current.follows_range();
        egui::Panel::top("top-bar").frame(Frame::new().fill(t.bg_panel)).show(ui, |ui| {
            frame::top_bar(
                ui,
                &mut self.state,
                &mut self.services,
                &TopBarInfo { logo: logo.as_ref(), search, search_takes_focus, range },
            );
            frame::previous_run_banner(ui, &mut self.state);
            frame::stalled_banner(ui, &self.state, self.services.sampler_stalled_ms());
        });
        egui::Panel::bottom("status-bar").frame(Frame::new().fill(t.bg_panel)).show(ui, |ui| {
            frame::status_bar(ui, &mut self.state, &facts);
        });
        let mut clicked = None;
        if wide && !self.state.settings.rail_hidden {
            egui::Panel::left("rail")
                .exact_size(frame::RAIL_WIDTH)
                .resizable(false)
                .frame(Frame::new().fill(t.bg_panel).inner_margin(Margin::symmetric(8, 0)))
                .show(ui, |ui| {
                    clicked = frame::rail(ui, &self.state);
                });
        }
        // before the view, so that `Esc` closes the menu first
        if self.state.drawer_open {
            let tests = !self.services.tests.running().is_empty() || self.services.tests.starting();
            clicked = frame::drawer(&ctx, &mut self.state, tests).or(clicked);
        }
        if let Some(v) = clicked {
            self.state.drawer_open = false;
            self.state.navigate(v);
        }

        let cur = self.state.current;
        // hidden views with a rail badge keep it current (Services, Devices, OS stability)
        for i in 0..self.views.len() {
            if self.views[i].id() != cur {
                let mut c = ViewCtx::new(&mut self.state, &mut self.services);
                self.views[i].background_tick(&mut c);
            }
        }
        self.forward_search(cur, &ctx);
        egui::CentralPanel::default()
            .frame(Frame::new().fill(t.bg_window).inner_margin({
                let side = if class == WidthClass::Compact { 8 } else { 16 };
                Margin { left: side, right: side, top: 4, bottom: 0 }
            }))
            .show(ui, |ui| {
                if let Some(i) = self.view_index(cur) {
                    let mut c = ViewCtx::new(&mut self.state, &mut self.services);
                    self.views[i].ui(ui, &mut c);
                }
            });
        self.mirror_search(cur);
        // Ctrl+F was offered to the top-bar box and to the view's own search field; whoever there is has taken it
        self.state.focus_search = false;

        confirm_dialog(&ctx, &mut self.state.confirm);
        frame::note_dialog(&ctx, &mut self.state);
        self.state.toasts.show(&ctx, TOAST_MARGIN);

        while let Some(a) = self.state.actions.pop_front() {
            self.handle_action(a);
        }
        if let Some(v) = self.state.take_pending_view() {
            self.switch_to(v);
            ctx.request_repaint();
        }
        self.save_settings_if_needed();
        crate::widgets::layout::note_escape_owner(&ctx);

        let inputs = RepaintInputs {
            focused: ctx.input(|i| i.focused),
            interacting: now - self.last_interaction < INTERACTION_GRACE.as_secs_f64(),
            cpu_ram_test_running: self.services.tests.cpu_or_ram_running(),
        };
        self.policy = RepaintPolicy::with_cap(self.state.settings.repaint_cap_hz);
        let next = self.policy.interval(inputs);
        self.services.set_repaint_interval(next);
        ctx.request_repaint_after(next);
    }

    /// Stops background work and writes pending settings (called when the window closes).
    pub fn shutdown(&mut self) {
        if self.state.settings_dirty
            && self.settings_writable()
            && let Err(e) = self.state.settings.save(&self.state.paths)
        {
            tracing::warn!("settings not saved on exit: {e}");
        }
        // No further frame of the window releases a held run, and stopping waits for it.
        SURFACE_GATE.release();
        self.services.shutdown();
    }
}

/// The window's surface could not be configured for its new size (a run had work queued).
pub static SURFACE_STALE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A running benchmark submits through this, so that it can be held back while the window's surface is configured.
pub static SURFACE_GATE: std::sync::LazyLock<std::sync::Arc<SubmitGate>> = std::sync::LazyLock::new(Default::default);

/// How long a run is held back for the window at most. A frame of the window releases it much sooner; the
/// configure itself first waits for the frames already submitted, which a slow adapter takes seconds over.
const SURFACE_HOLD: std::time::Duration = std::time::Duration::from_secs(5);

/// Called from the device's error callback, inside the configure that failed: it must not wait.
pub fn surface_busy_seen() {
    SURFACE_GATE.hold(SURFACE_HOLD);
    SURFACE_STALE.store(true, std::sync::atomic::Ordering::Release);
}

/// The latency to set in this frame, if any, holding the run back over every configure of the surface. The window
/// paints after this, so the hold lasts until the next frame.
fn surface_frame(
    retry: &mut SurfaceRetry,
    gate: &SubmitGate,
    stale: bool,
    testing: bool,
    current: Option<u32>,
    now: f64,
) -> Option<Option<u32>> {
    // With the run held, a stale surface is configured again in this frame: drawn at the old size it shows nothing.
    retry.held = stale;
    if stale {
        gate.hold(SURFACE_HOLD);
    }
    let next = retry.step(stale, testing, current, now);
    if next.is_some() {
        gate.hold(SURFACE_HOLD);
    } else if !stale {
        gate.release();
    }
    next
}

/// The least time between two changes of the frame latency (each one configures the surface again).
const SURFACE_RETRY: f64 = 0.25;

/// Makes egui-wgpu configure a surface again that kept an old size, by changing the frame latency, and puts the
/// latency back once no test fills the queue.
#[derive(Debug, Default)]
struct SurfaceRetry {
    stale: bool,
    /// Nothing submits meanwhile, so a change need not wait its turn.
    held: bool,
    /// The latency from before the first change.
    original: Option<Option<u32>>,
    changed_at: Option<f64>,
}

impl SurfaceRetry {
    /// The latency to set now, if any.
    fn step(&mut self, stale: bool, testing: bool, current: Option<u32>, now: f64) -> Option<Option<u32>> {
        self.stale |= stale;
        if !self.held && self.changed_at.is_some_and(|t| now - t < SURFACE_RETRY) {
            return None;
        }
        let next = if self.stale {
            self.stale = false;
            self.original.get_or_insert(current);
            Some(if current == Some(1) { 2 } else { 1 })
        } else if testing {
            return None;
        } else {
            self.original.take().filter(|o| *o != current)?
        };
        self.changed_at = Some(now);
        Some(next)
    }

    /// Whether a change is still to come, so that a frame has to follow.
    fn pending(&self) -> bool {
        self.stale || self.original.is_some()
    }
}

impl eframe::App for HypsicareApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // A size change while a run fills the queue can fail; the surface then keeps its old size for good.
        if let Some(mut c) = frame.wgpu_surface_config() {
            let stale = SURFACE_STALE.swap(false, std::sync::atomic::Ordering::AcqRel);
            let testing = !self.services.tests.running().is_empty() || self.services.tests.starting();
            let now = ui.input(|i| i.time);
            let latency = c.desired_maximum_frame_latency;
            let next = surface_frame(&mut self.surface_retry, &SURFACE_GATE, stale, testing, latency, now);
            if let Some(latency) = next {
                c.desired_maximum_frame_latency = latency;
                frame.set_wgpu_surface_config(c);
            }
            if stale || next.is_some() {
                // the frame that lets the run go on
                ui.ctx().request_repaint();
            } else if self.surface_retry.pending() {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(SURFACE_RETRY));
            }
        }
        self.show(ui);
    }

    fn on_exit(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::Verdict;

    #[test]
    fn the_finished_notice_says_the_verdict_and_is_coloured_by_it() {
        let (level, text) = finished_toast("CPU stress", &Verdict::VerifiedErrors { count: 2 });
        assert_eq!(level, ToastLevel::Error);
        assert!(text.contains("CPU stress") && text.contains("Errors verified"), "{text}");
        assert_eq!(finished_toast("x", &Verdict::ProblemsDetected { count: 1 }).0, ToastLevel::Warn);
        assert_eq!(finished_toast("x", &Verdict::Interrupted { reason: "stopped".into() }).0, ToastLevel::Info);
        assert_eq!(finished_toast("x", &Verdict::CompletedNoErrors).0, ToastLevel::Ok);
    }

    #[test]
    fn a_finished_run_with_findings_leaves_a_badge_that_a_clean_run_keeps() {
        let errs = Verdict::VerifiedErrors { count: 2 };
        let probs = Verdict::ProblemsDetected { count: 1 };
        assert_eq!(finished_badge(&errs, None), Some(Badge::Errors));
        assert_eq!(finished_badge(&probs, None), Some(Badge::Suspected));
        assert_eq!(finished_badge(&probs, Some(Badge::Errors)), Some(Badge::Errors), "red beats amber");
        assert_eq!(finished_badge(&Verdict::CompletedNoErrors, Some(Badge::Errors)), Some(Badge::Errors));
        assert_eq!(finished_badge(&Verdict::CompletedNoErrors, None), None);
    }
}

#[cfg(test)]
mod first_window_tests {
    use super::FirstWindow;
    use egui::vec2;

    fn settle(screens: &[egui::Vec2]) -> Vec<egui::Vec2> {
        let mut w = FirstWindow::default();
        screens.iter().filter_map(|s| w.frame(Some(*s))).collect()
    }

    #[test]
    fn small_and_scaled_screens_get_a_maximised_window_and_large_ones_the_usual_size() {
        // 1366x768, FHD at 125 % and 150 %
        for screen in [vec2(1366.0, 768.0), vec2(1536.0, 864.0), vec2(1280.0, 720.0)] {
            let sizes = settle(&[screen; 20]);
            assert_eq!(sizes.len(), 1, "{screen:?}: once");
            assert!(sizes[0].x <= screen.x && sizes[0].y <= screen.y - 100.0, "{screen:?}: {sizes:?}");
        }
        // FHD, 1440p at 125 %
        for screen in [vec2(1920.0, 1080.0), vec2(2048.0, 1152.0)] {
            assert!(settle(&[screen; 20]).is_empty(), "{screen:?}");
        }
    }

    #[test]
    fn the_window_is_maximised_only_after_the_smaller_size_had_time_to_arrive() {
        let ctx = egui::Context::default();
        let mut w = FirstWindow::default();
        let (mut sized, mut maximised) = (None, None);
        for frame in 0..30 {
            let mut input = egui::RawInput::default();
            input.viewports.entry(egui::ViewportId::ROOT).or_default().monitor_size = Some(vec2(1366.0, 768.0));
            let mut out = ctx.run_ui(input, |ui| w.apply(ui.ctx()));
            out.textures_delta.clear();
            for command in &out.viewport_output[&egui::ViewportId::ROOT].commands {
                match command {
                    egui::ViewportCommand::InnerSize(_) => sized = Some(frame),
                    egui::ViewportCommand::Maximized(true) => maximised = Some(frame),
                    _ => {}
                }
            }
        }
        let (sized, maximised) = (sized.expect("resized"), maximised.expect("maximised"));
        assert!(maximised >= sized + 3, "size in frame {sized}, maximised in frame {maximised}");
    }

    #[test]
    fn a_screen_size_that_is_still_changing_is_not_acted_on() {
        // a rounded-up scale factor first, the real one after it
        let mut screens = vec![vec2(960.0, 540.0); 3];
        screens.extend([vec2(2048.0, 1152.0); 10]);
        assert!(settle(&screens).is_empty());
    }
}

#[cfg(test)]
mod surface_retry_tests {
    use super::{SubmitGate, SurfaceRetry, surface_frame};

    fn held(gate: &SubmitGate) -> bool {
        let before = gate.waited().0;
        std::thread::scope(|s| {
            let t = s.spawn(|| gate.pass(|| ()));
            std::thread::sleep(std::time::Duration::from_millis(30));
            let held = !t.is_finished();
            gate.release();
            held || gate.waited().0 > before
        })
    }

    #[test]
    fn a_surface_that_fails_again_at_once_is_configured_in_that_frame_with_the_run_held() {
        let (mut r, gate) = (SurfaceRetry::default(), SubmitGate::default());
        assert_eq!(surface_frame(&mut r, &gate, true, true, Some(1), 1.0), Some(Some(2)));
        // the next resize step, one frame later
        assert_eq!(surface_frame(&mut r, &gate, true, true, Some(2), 1.016), Some(Some(1)));
        assert!(held(&gate));
    }

    #[test]
    fn the_run_goes_on_in_the_frame_after_the_configure() {
        let (mut r, gate) = (SurfaceRetry::default(), SubmitGate::default());
        surface_frame(&mut r, &gate, true, true, Some(1), 1.0);
        assert_eq!(surface_frame(&mut r, &gate, false, true, Some(2), 1.016), None);
        assert!(!held(&gate));
        // the old latency comes back after the run, with a hold of its own
        assert_eq!(surface_frame(&mut r, &gate, false, false, Some(2), 2.0), Some(Some(1)));
        assert!(held(&gate));
    }

    #[test]
    fn a_stale_surface_gets_another_latency_and_the_old_one_back_after_the_run() {
        let mut r = SurfaceRetry::default();
        assert_eq!(r.step(false, false, Some(1), 0.0), None);
        assert!(!r.pending());
        assert_eq!(r.step(true, true, Some(1), 1.0), Some(Some(2)));
        // while the test runs the changed latency stays
        assert_eq!(r.step(false, true, Some(2), 2.0), None);
        // a failure right after a change waits its turn
        assert_eq!(r.step(true, true, Some(2), 3.0), Some(Some(1)));
        assert_eq!(r.step(true, true, Some(1), 3.1), None);
        assert!(r.pending());
        assert_eq!(r.step(false, true, Some(1), 3.3), Some(Some(2)));
        assert_eq!(r.step(false, false, Some(2), 4.0), Some(Some(1)));
        assert!(!r.pending());
        assert_eq!(r.step(false, false, Some(1), 5.0), None);
    }

    #[test]
    fn the_default_latency_comes_back_as_the_default() {
        let mut r = SurfaceRetry::default();
        assert_eq!(r.step(true, false, None, 1.0), Some(Some(1)));
        assert_eq!(r.step(false, false, Some(1), 2.0), Some(None));
        assert!(!r.pending());
    }
}
