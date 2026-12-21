//! The application shell: owns the state, the services and the views, and draws one frame.
//!
//! [`HypsicareApp::show`] is the whole per-frame sequence and is also what the headless tests and the
//! screenshot path call, so what they see is what the window shows. [`eframe::App`] is implemented on top.

use crate::frame::{self, StatusFacts, TopBarInfo};
use crate::nav::{Badge, ViewId};
use crate::repaint::{FpsMeter, INTERACTION_GRACE, RepaintInputs, RepaintPolicy};
use crate::services::demo::Clock;
use crate::services::jobs::Job;
use crate::services::{ServiceParts, Services};
use crate::state::{AppAction, AppState, Settings, shortcut_action};
use crate::theme::{self, ThemeKind};
use crate::views::{View, ViewCtx, all_views};
use crate::widgets::{ToastLevel, confirm_dialog};
use egui::{Frame, Margin};
use hypsicare_core::{Paths, SessionId};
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
    logo: Option<egui::TextureHandle>,
    save_job: Option<Job<()>>,
    is_root: bool,
    /// What a finished test left on the Stability badge until the user opens Stability: red for verified
    /// errors, amber for detected problems.
    unseen: Option<Badge>,
    stability_badge: Option<Badge>,
    search: SearchSync,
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
        if let Some(t) = init.theme {
            // An override for this run only: the persisted `settings.theme` keeps the user's choice.
            state.theme = theme::Theme::of(t);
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
            logo: decode_logo(ctx),
            save_job: None,
            is_root: running_as_root(),
            unseen: None,
            stability_badge: None,
            search: SearchSync::default(),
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

    fn show_full(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        self.fps.frame(now);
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
            self.state.toasts.push(ToastLevel::Info, format!("Test finished: {}", r.spec.name));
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

        let logo = self.logo.clone();
        let search = self.view_index(self.state.current).is_some_and(|i| self.views[i].accepts_global_search());
        let search_takes_focus = !self.state.current.has_own_search_field();
        egui::Panel::top("top-bar").frame(Frame::new().fill(t.bg_panel)).show(ui, |ui| {
            frame::top_bar(
                ui,
                &mut self.state,
                &mut self.services,
                &TopBarInfo { logo: logo.as_ref(), search, search_takes_focus },
            );
            frame::previous_run_banner(ui, &mut self.state);
            frame::stalled_banner(ui, &self.state, self.services.sampler_stalled_ms());
        });
        let mut toggled = None;
        egui::Panel::bottom("status-bar").frame(Frame::new().fill(t.bg_panel)).show(ui, |ui| {
            toggled = frame::status_bar(ui, &self.state, &facts);
        });
        if let Some(k) = toggled {
            self.state.request(AppAction::SetTheme(k));
        }
        let mut clicked = None;
        egui::Panel::left("rail")
            .exact_size(frame::RAIL_WIDTH)
            .resizable(false)
            .frame(Frame::new().fill(t.bg_panel).inner_margin(Margin::symmetric(8, 0)))
            .show(ui, |ui| {
                clicked = frame::rail(ui, &self.state);
            });
        if let Some(v) = clicked {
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
            .frame(Frame::new().fill(t.bg_window).inner_margin(Margin::symmetric(16, 0)))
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
        self.services.shutdown();
    }
}

impl eframe::App for HypsicareApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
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
