//! The Settings view (UI_DESIGN section 5): recorder, interface, tests, privacy, paths, about.
//!
//! * **Recorder** edits the `[recorder]` table of `config.toml` (what the daemon reads when it starts and
//!   what Start recording uses), can apply the values to a running recorder live, shows what the recorder
//!   reports about itself, and enables or disables start on login through the user unit (behind a
//!   confirmation that shows the exact command).
//! * **Interface** and **Tests** change [`crate::state::Settings`] immediately.
//! * **Privacy** edits the redaction policy with a live before/after preview made by
//!   [`hypsicare_core::Redactor`].
//! * **Paths** shows where everything lives and how much disk the retained sessions use.
//! * **About** shows the version, the licence, third-party notices and the logo credit.
//!
//! Everything that touches the machine goes through [`provider::SettingsProvider`]: a real implementation
//! for normal runs and a deterministic in-memory one for `--demo` and the tests. No I/O happens on the UI
//! thread.

mod about;
mod form;
mod interface;
mod paths_section;
mod privacy;
mod provider;
mod recorder_section;
#[cfg(test)]
mod tests;

use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::privacy::PrivacyPolicy;
use crate::services::jobs::Async;
use crate::services::recorder::{ConfigReport, DaemonSettings};
use crate::theme::{self, Tokens};
use crate::widgets::{caption, page_title, section_heading};
use egui::{Color32, RichText, Ui};
use egui_extras::{Size, StripBuilder};
use form::RecorderForm;
use hypsicare_core::{Reading, RedactionContext};
use provider::{DemoSettings, DiskUsage, LoadedConfig, RealSettings, SettingsProvider};
use std::path::PathBuf;
use std::sync::Arc;

/// The sections of the left-hand list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Section {
    /// The recorder and start on login.
    #[default]
    Recorder,
    /// Theme, repaint cap, units.
    Interface,
    /// Defaults for tests.
    Tests,
    /// Redaction policy.
    Privacy,
    /// Directories and disk use.
    Paths,
    /// Version, licence, credits.
    About,
}

impl Section {
    /// Every section in list order.
    pub(super) const ALL: [Section; 6] =
        [Self::Recorder, Self::Interface, Self::Tests, Self::Privacy, Self::Paths, Self::About];

    /// The label in the list.
    #[must_use]
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Recorder => "Recorder",
            Self::Interface => "Interface",
            Self::Tests => "Tests",
            Self::Privacy => "Privacy",
            Self::Paths => "Paths and storage",
            Self::About => "About and licences",
        }
    }

    /// One line under the page title for the section.
    #[must_use]
    pub(super) fn blurb(self) -> &'static str {
        match self {
            Self::Recorder => {
                "What is recorded, how often, how long it is kept, and whether it starts with your login."
            }
            Self::Interface => "Appearance and display units. Changes apply at once and are saved automatically.",
            Self::Tests => "Defaults for stress tests and benchmarks. Each test can still override them.",
            Self::Privacy => "What is removed before anything leaves this machine, with a live preview.",
            Self::Paths => "Where Hypsicare keeps its files and how much disk the retained recordings use.",
            Self::About => "Version, licence and credits.",
        }
    }
}

/// What came back from saving the recorder settings (and applying them live).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SaveOutcome {
    /// The recorder's answer to the live change.
    pub report: Option<ConfigReport>,
    /// Why the live change failed.
    pub apply_error: Option<String>,
    /// Settings that only take effect when the recorder process starts again.
    pub restart: Vec<&'static str>,
    /// "Save and apply" was asked but the recorder is not running, so nothing could be applied.
    pub not_running: bool,
    /// The live change had nothing to change (the running recorder already has these values).
    pub nothing_to_apply: bool,
}

/// The Settings view.
#[derive(Default)]
pub struct SettingsView {
    provider: Option<Arc<dyn SettingsProvider>>,
    section: Section,
    // --- recorder ---
    config: Async<LoadedConfig>,
    form: Option<RecorderForm>,
    /// The recorder settings as they are in the file now (also supplies the values the form does not edit).
    saved: DaemonSettings,
    save: Async<SaveOutcome>,
    pending_save: Option<DaemonSettings>,
    save_note: Option<(bool, String)>,
    config_notes: Vec<String>,
    // --- start on login ---
    login: Async<Reading<bool>>,
    login_change: Async<String>,
    daemon_exe: Async<Option<PathBuf>>,
    unit_path: Option<PathBuf>,
    login_note: Option<(bool, String)>,
    // --- interface / tests ---
    workers_auto: bool,
    workers_text: String,
    margin_text: String,
    drafts_synced: bool,
    // --- privacy ---
    privacy: PrivacyPolicy,
    privacy_saved: PrivacyPolicy,
    names: privacy::NameFields,
    sample: String,
    sample_touched: bool,
    identity: Async<RedactionContext>,
    preview: Option<privacy::Preview>,
    privacy_save: Async<()>,
    /// The policy a running save writes (the form may change while it runs).
    privacy_pending: Option<PrivacyPolicy>,
    privacy_note: Option<(bool, String)>,
    // --- paths ---
    disk: Async<DiskUsage>,
    open_note: Option<String>,
    open_job: Async<()>,
    // --- about ---
    notices: Async<Option<String>>,
    logo: Option<egui::TextureHandle>,
}

impl std::fmt::Debug for SettingsView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsView").field("section", &self.section).finish_non_exhaustive()
    }
}

pub(crate) use crate::widgets::card;

/// A one-line message in the colour of its kind.
pub(crate) fn note_line(ui: &mut Ui, t: &Tokens, ok: bool, text: &str) {
    let color: Color32 = if ok { t.ok } else { t.crit };
    ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
}

impl SettingsView {
    /// A view that reads and writes through `provider` (tests inject their own).
    #[cfg(test)]
    fn with_provider(provider: Arc<dyn SettingsProvider>) -> Self {
        Self { provider: Some(provider), ..Self::default() }
    }

    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn SettingsProvider> {
        Arc::clone(self.provider.get_or_insert_with(|| {
            // Synthetic data (`--demo`, tests) never touches the machine: no systemctl, no df, no files.
            if ctx.state.synthetic { Arc::new(DemoSettings::default()) } else { Arc::new(RealSettings) }
        }))
    }

    /// Starts every background read this view shows.
    fn reload(&mut self, ctx: &mut ViewCtx<'_>) {
        let provider = self.provider(ctx);
        let paths = ctx.state.paths.clone();
        let jobs = ctx.services.jobs.clone();
        let (p, pa) = (Arc::clone(&provider), paths.clone());
        self.config.start(&jobs, "settings-config", move |_| p.load(&pa));
        self.reload_disk(ctx);
        self.reload_login(ctx);
        let link = ctx.services.recorder.link();
        self.daemon_exe.start(&jobs, "settings-daemon-binary", move |_| Ok(link.daemon_binary()));
        let p = Arc::clone(&provider);
        self.identity.start(&jobs, "settings-identity", move |_| Ok(p.identity()));
        if self.notices.value().is_none() {
            let p = Arc::clone(&provider);
            self.notices.start(&jobs, "settings-notices", move |_| Ok(p.third_party_notices()));
        }
        self.unit_path = provider.unit_path();
    }

    fn reload_disk(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        let paths = ctx.state.paths.clone();
        self.disk.start(&ctx.services.jobs, "settings-disk", move |_| p.disk_usage(&paths));
    }

    fn reload_login(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        self.login.start(&ctx.services.slow_jobs, "settings-login-state", move |_| Ok(p.login_state()));
    }

    /// Collects finished background work. Returns `true` while something is still running.
    fn poll(&mut self, ctx: &mut ViewCtx<'_>) -> bool {
        if self.config.poll()
            && let Some(c) = self.config.value().cloned()
        {
            self.adopt_config(&c);
        }
        if self.config.error().is_some() && self.form.is_none() {
            // keep the form usable even if the file could not be read at all
            self.form = Some(RecorderForm::from_settings(&self.saved));
        }
        if self.save.poll() {
            self.finish_save(ctx);
        }
        self.login.poll();
        if self.login_change.poll() {
            match (self.login_change.value().cloned(), self.login_change.error().cloned()) {
                (Some(msg), _) => {
                    ctx.toast_ok(&msg);
                    self.login_note = Some((true, msg));
                }
                (None, Some(e)) => {
                    ctx.toast_error(format!("Start on login: {e}"));
                    self.login_note = Some((false, e.to_string()));
                }
                (None, None) => {}
            }
            self.reload_login(ctx);
        }
        self.daemon_exe.poll();
        if self.identity.poll() {
            self.preview = None;
        }
        if self.privacy_save.poll() {
            match self.privacy_save.error() {
                None => {
                    let saved = self.privacy_pending.take().unwrap_or_else(|| self.privacy.clone());
                    // the one policy every export, copy and AI-access preview reads
                    ctx.state.privacy.set(saved.clone());
                    self.privacy_saved = saved;
                    self.privacy_note = Some((true, "Privacy policy saved in config.toml.".to_string()));
                    ctx.toast_ok("Privacy policy saved");
                }
                Some(e) => {
                    self.privacy_pending = None;
                    self.privacy_note = Some((false, e.to_string()));
                    ctx.toast_error(format!("Privacy policy not saved: {e}"));
                }
            }
        }
        self.disk.poll();
        self.notices.poll();
        self.config.is_loading()
            || self.save.is_loading()
            || self.login.is_loading()
            || self.login_change.is_loading()
            || self.identity.is_loading()
            || self.privacy_save.is_loading()
            || self.disk.is_loading()
    }

    /// A freshly read `config.toml`: fill the forms from it.
    fn adopt_config(&mut self, c: &LoadedConfig) {
        self.saved = c.recorder.clone();
        self.form = Some(RecorderForm::from_settings(&c.recorder));
        self.privacy = c.privacy.clone();
        self.privacy_saved = c.privacy.clone();
        self.names = privacy::NameFields::from_policy(&c.privacy);
        self.preview = None;
        self.config_notes =
            [&c.recorder_problem, &c.privacy_problem, &c.file_error].into_iter().flatten().cloned().collect();
    }

    fn finish_save(&mut self, ctx: &mut ViewCtx<'_>) {
        let pending = self.pending_save.take();
        match (self.save.value().cloned(), self.save.error().cloned()) {
            (Some(out), _) => {
                if let Some(s) = pending {
                    self.saved = s;
                }
                let msg = recorder_section::describe_outcome(&out);
                ctx.toast_ok("Recorder settings saved");
                self.save_note = Some((out.apply_error.is_none(), msg));
            }
            (None, Some(e)) => {
                ctx.toast_error(format!("Recorder settings not saved: {e}"));
                self.save_note = Some((false, e.to_string()));
            }
            (None, None) => {}
        }
    }

    fn sync_drafts(&mut self, ctx: &ViewCtx<'_>) {
        let s = &ctx.state.settings;
        self.workers_auto = s.test_default_workers.is_none();
        self.workers_text = s.test_default_workers.map_or_else(|| "4".to_string(), |w| w.to_string());
        self.margin_text = s.test_memory_margin_percent.to_string();
        self.drafts_synced = true;
    }

    fn left_list(&mut self, ui: &mut Ui, t: &Tokens) {
        ui.add_space(2.0);
        for s in Section::ALL {
            let on = self.section == s;
            let text = RichText::new(s.title()).color(if on { t.accent } else { t.text });
            if ui.selectable_label(on, text).clicked() {
                self.section = s;
            }
        }
    }
}

impl View for SettingsView {
    fn id(&self) -> ViewId {
        ViewId::Settings
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        // A development aid for `--screenshot`: open on a named section (the first show only).
        if !self.drafts_synced
            && let Ok(name) = std::env::var("HYPSICARE_SETTINGS_SECTION")
        {
            let name = name.to_lowercase();
            if let Some(s) = Section::ALL.iter().find(|s| s.title().to_lowercase().starts_with(&name)) {
                self.section = *s;
            }
        }
        self.reload(ctx);
        self.sync_drafts(ctx);
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        // reads can stop; a save or a login change that already started finishes and is collected on return
        self.disk.cancel();
        self.identity.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if self.provider.is_none() {
            self.on_show(ctx);
        }
        if !self.drafts_synced {
            self.sync_drafts(ctx);
        }
        let busy = self.poll(ctx);
        if busy {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        }
        let t = ctx.tokens();
        ui.add_space(theme::SPACE);
        page_title(ui, self.title());
        caption(ui, self.section.blurb());
        ui.add_space(2.0 * theme::SPACE);
        if ctx.state.settings.file_protected {
            card(ui, &t, |ui| {
                note_line(
                    ui,
                    &t,
                    false,
                    "config.toml has errors and is left untouched, so changes here are applied for this run only. Fix or remove the file to save settings.",
                );
            });
            ui.add_space(2.0 * theme::SPACE);
        }
        StripBuilder::new(ui).size(Size::exact(168.0)).size(Size::exact(12.0)).size(Size::remainder()).horizontal(
            |mut strip| {
                strip.cell(|ui| self.left_list(ui, &t));
                strip.empty();
                strip.cell(|ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        ui.set_max_width(ui.available_width().min(900.0));
                        section_heading(ui, self.section.title());
                        ui.add_space(theme::SPACE);
                        match self.section {
                            Section::Recorder => self.recorder_ui(ui, ctx, &t),
                            Section::Interface => self.interface_ui(ui, ctx, &t),
                            Section::Tests => self.tests_ui(ui, ctx, &t),
                            Section::Privacy => self.privacy_ui(ui, ctx, &t),
                            Section::Paths => self.paths_ui(ui, ctx, &t),
                            Section::About => self.about_ui(ui, ctx, &t),
                        }
                        ui.add_space(2.0 * theme::SPACE);
                    });
                });
            },
        );
    }
}
