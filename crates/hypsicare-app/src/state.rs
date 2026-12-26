//! Application state: settings, navigation, selections, badges and shortcuts.
//!
//! [`AppState`] is owned by the shell and lent to views through [`crate::views::ViewCtx`]. It never does
//! I/O itself; saving settings is a job started by the shell.

use crate::nav::{Badge, EvidenceTarget, RailGroup, ShortcutAction, ViewId};
use crate::services::source::PreviousRunNotice;
use crate::services::system_theme::DesktopTheme;
use crate::theme::{Theme, ThemePreference, UiScale, scale_step};
use crate::units::UnitPrefs;
use crate::widgets::{ConfirmState, Toasts};
use hypsicare_core::{EventFilter, EventOrigin, MetricId, Missing, Paths, SessionId, TestRunId, TestSpec, TimeRange};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

/// Live range presets of the global range selector, in seconds.
pub const RANGE_PRESETS_SECS: [u64; 6] = [60, 300, 900, 3600, 21_600, 86_400];
/// Sampling interval presets in milliseconds (0.25 s to 10 s).
pub const INTERVAL_PRESETS_MS: [u64; 6] = [250, 500, 1000, 2000, 5000, 10_000];

/// The persisted settings (`config.toml` under the config directory). Unknown keys written by other
/// components (the recorder's section, newer versions) are preserved on save.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The theme asked for.
    pub theme: ThemePreference,
    /// Interface scale.
    pub ui_scale: UiScale,
    /// The side bar is hidden on wide windows.
    pub rail_hidden: bool,
    /// Show temperatures in Fahrenheit.
    pub fahrenheit: bool,
    /// Repaint cap in frames per second (5 to 60).
    pub repaint_cap_hz: u32,
    /// Sampling interval in milliseconds (250 to 10000).
    pub sampling_interval_ms: u64,
    /// Live range of graphs in seconds.
    pub range_secs: u64,
    /// The view shown at start.
    pub last_view: Option<ViewId>,
    /// The first-run welcome was dismissed.
    pub welcome_dismissed: bool,
    /// Default worker count for tests (`None` = automatic).
    pub test_default_workers: Option<usize>,
    /// Memory safety margin for RAM tests, percent of RAM kept free.
    pub test_memory_margin_percent: u8,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub other: BTreeMap<String, toml::Value>,
    /// Known keys whose value in the file this version could not read (for example `theme = "high-contrast"`
    /// written by a newer version). They are not written back unless the user changed them.
    #[serde(skip)]
    pub invalid_keys: BTreeSet<String>,
    /// The file exists but is not valid TOML (or could not be read). It is never overwritten.
    #[serde(skip)]
    pub file_protected: bool,
}

/// The keys of [`Settings`] this version owns (everything else in `config.toml` belongs to someone else).
pub const KNOWN_KEYS: [&str; 11] = [
    "theme",
    "ui_scale",
    "rail_hidden",
    "fahrenheit",
    "repaint_cap_hz",
    "sampling_interval_ms",
    "range_secs",
    "last_view",
    "welcome_dismissed",
    "test_default_workers",
    "test_memory_margin_percent",
];

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemePreference::Dark,
            ui_scale: UiScale::Auto,
            rail_hidden: false,
            fahrenheit: false,
            repaint_cap_hz: 30,
            sampling_interval_ms: 1000,
            range_secs: 300,
            last_view: None,
            welcome_dismissed: false,
            test_default_workers: None,
            test_memory_margin_percent: 15,
            other: BTreeMap::new(),
            invalid_keys: BTreeSet::new(),
            file_protected: false,
        }
    }
}

impl Settings {
    /// Forces every value into its valid range.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.ui_scale = self.ui_scale.sanitized();
        self.repaint_cap_hz = self.repaint_cap_hz.clamp(5, 60);
        self.sampling_interval_ms = self.sampling_interval_ms.clamp(250, 10_000);
        self.range_secs = self.range_secs.clamp(60, 86_400);
        self.test_memory_margin_percent = self.test_memory_margin_percent.clamp(5, 50);
        self.test_default_workers = self.test_default_workers.filter(|w| (1..=4096).contains(w));
        self
    }

    /// Loads `config.toml`.
    ///
    /// * A missing file gives the defaults and `first_run = true`.
    /// * A value this version cannot read (an unknown enum value, a wrong type) falls back to the default
    ///   for that one key, with a warning; the key is remembered in [`Settings::invalid_keys`] so the file's
    ///   value survives a later save.
    /// * A file that is not valid TOML, or cannot be read, gives the defaults and a warning, and sets
    ///   [`Settings::file_protected`]: it is never overwritten.
    #[must_use]
    pub fn load(paths: &Paths) -> LoadedSettings {
        let file = paths.config_file();
        let protected = |why: String| {
            let settings = Settings { file_protected: true, ..Settings::default() };
            LoadedSettings {
                settings,
                first_run: false,
                warning: Some(format!(
                    "{} could not be read ({why}); using defaults and leaving the file alone",
                    file.display()
                )),
            }
        };
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return LoadedSettings { settings: Settings::default(), first_run: true, warning: None };
            }
            Err(e) => return protected(e.to_string()),
        };
        let mut table = match text.parse::<toml::Table>() {
            Ok(t) => t,
            Err(e) => return protected(e.to_string().lines().next().unwrap_or("invalid TOML").to_string()),
        };
        let mut invalid = BTreeSet::new();
        for key in KNOWN_KEYS {
            let Some(v) = table.get(key) else { continue };
            let mut one = toml::Table::new();
            one.insert(key.to_string(), v.clone());
            if one.try_into::<Settings>().is_err() {
                invalid.insert(key.to_string());
            }
        }
        for k in &invalid {
            table.remove(k);
        }
        match table.try_into::<Settings>() {
            Ok(mut s) => {
                let warning = (!invalid.is_empty()).then(|| {
                    format!(
                        "{}: could not read {}; using the default for {} and keeping the file's value",
                        file.display(),
                        invalid.iter().map(String::as_str).collect::<Vec<_>>().join(", "),
                        if invalid.len() == 1 { "it" } else { "them" },
                    )
                });
                s.invalid_keys = invalid;
                LoadedSettings { settings: s.sanitized(), first_run: false, warning }
            }
            Err(e) => protected(e.to_string()),
        }
    }

    /// Writes `config.toml` atomically (temporary file, then rename), **merging** into the file as it is
    /// now: only the keys this version owns are written, so sections and keys other components added (the
    /// recorder's `[recorder]`, newer versions' keys), also those added while the app ran, survive.
    ///
    /// # Errors
    /// The file is protected (see [`Settings::file_protected`]), or the directory or file could not be
    /// written.
    pub fn save(&self, paths: &Paths) -> Result<(), Missing> {
        let file = paths.config_file();
        if self.file_protected {
            return Err(Missing::error(format!(
                "{} has errors and was left untouched; fix or remove it to save settings",
                file.display()
            )));
        }
        let mut merged = match std::fs::read_to_string(&file) {
            Ok(t) => t.parse::<toml::Table>().map_err(|e| {
                Missing::error(format!("{} is not valid TOML now ({e}); not overwritten", file.display()))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(e) => return Err(Missing::from_io(&e, &file.display().to_string())),
        };
        let mine =
            toml::Table::try_from(self).map_err(|e| Missing::error(format!("settings could not be encoded: {e}")))?;
        let defaults = toml::Table::try_from(Settings::default())
            .map_err(|e| Missing::error(format!("settings could not be encoded: {e}")))?;
        for key in KNOWN_KEYS {
            match mine.get(key) {
                // a value this version could not read stays as the file has it, unless the user changed it
                Some(v) if self.invalid_keys.contains(key) && defaults.get(key) == Some(v) => {}
                Some(v) => {
                    merged.insert(key.to_string(), v.clone());
                }
                // an Option that is None now
                None if !self.invalid_keys.contains(key) => {
                    merged.remove(key);
                }
                None => {}
            }
        }
        for (k, v) in &self.other {
            // not ours: only fill in what the file lacks, never overwrite what someone else maintains
            merged.entry(k.clone()).or_insert_with(|| v.clone());
        }
        let text = toml::to_string_pretty(&merged)
            .map_err(|e| Missing::error(format!("settings could not be encoded: {e}")))?;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Missing::from_io(&e, &dir.display().to_string()))?;
        }
        let tmp = file.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|e| Missing::from_io(&e, &tmp.display().to_string()))?;
        std::fs::rename(&tmp, &file).map_err(|e| Missing::from_io(&e, &file.display().to_string()))
    }
}

/// The result of [`Settings::load`].
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedSettings {
    /// The settings (sanitised).
    pub settings: Settings,
    /// No config file existed.
    pub first_run: bool,
    /// Something was wrong with an existing file.
    pub warning: Option<String>,
}

/// The global time range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeSel {
    /// The last `secs` seconds up to now.
    Live {
        /// Window length in seconds.
        secs: u64,
    },
    /// A fixed window (a stored session or a brushed selection).
    Fixed(TimeRange),
}

impl RangeSel {
    /// The label of the range selector: `Live · 5 min`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Live { secs } => format!("Live \u{b7} {}", range_name(*secs)),
            Self::Fixed(r) => format!(
                "{} to {}",
                crate::units::format_utc_datetime(r.start_ms),
                crate::units::format_utc_clock(r.end_ms)
            ),
        }
    }

    /// The window `[from, to]` in unix ms given the current time.
    #[must_use]
    pub fn window(&self, now_ms: i64) -> (i64, i64) {
        match self {
            Self::Live { secs } => (now_ms - i64::try_from(*secs).unwrap_or(300) * 1000, now_ms),
            Self::Fixed(r) => (r.start_ms, r.end_ms),
        }
    }

    /// `true` for a live range.
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
    }
}

/// `1 min`, `5 min`, `1 h`, `24 h`.
#[must_use]
pub fn range_name(secs: u64) -> String {
    if secs >= 3600 { format!("{} h", secs / 3600) } else { format!("{} min", secs / 60) }
}

/// `0.25 s`, `1 s`.
#[must_use]
pub fn interval_name(ms: u64) -> String {
    if ms.is_multiple_of(1000) { format!("{} s", ms / 1000) } else { format!("{:.2} s", ms as f64 / 1000.0) }
}

/// One thing in the export or share selection.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportEntry {
    /// An event.
    Event(EventOrigin),
    /// A metric over a window.
    Metric {
        /// The metric.
        metric: MetricId,
        /// The window.
        range: TimeRange,
    },
    /// A test result.
    Test(TestRunId),
    /// A whole session.
    Session(SessionId),
}

/// What the user collected for export or sharing ("Add to export selection").
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExportSelection {
    /// The entries, in the order added.
    pub entries: Vec<ExportEntry>,
    /// The time range of the selection, if one was brushed.
    pub range: Option<TimeRange>,
    /// Free-text description of the filters in force when entries were added.
    pub filters: Vec<String>,
    /// The event filter in force where the selection was made (severity, source, text, ...), in a form the
    /// analysis layer can apply. `None` means "all events in the range": a share or export built from this
    /// selection then says so instead of silently widening or narrowing.
    pub event_filter: Option<EventFilter>,
}

impl ExportSelection {
    /// Adds an entry unless it is already there. Returns `true` if added.
    pub fn add(&mut self, e: ExportEntry) -> bool {
        if self.entries.contains(&e) {
            false
        } else {
            self.entries.push(e);
            true
        }
    }

    /// Removes an entry. Returns `true` if it was there.
    pub fn remove(&mut self, e: &ExportEntry) -> bool {
        let n = self.entries.len();
        self.entries.retain(|x| x != e);
        n != self.entries.len()
    }

    /// Empties the selection.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// `true` when nothing is selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.range.is_none()
    }
}

/// How large Hypsi Bench shows its picture. A mode of this run of the program: it is never saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchStage {
    /// On its page, beside the settings.
    #[default]
    Page,
    /// The picture and its control strip fill the window.
    Expanded,
    /// The same, with the window filling the screen.
    FullScreen {
        /// It was entered from [`BenchStage::Expanded`], and leads back there.
        from_expanded: bool,
    },
}

impl BenchStage {
    /// The picture fills the window: the shell draws no bars.
    #[must_use]
    pub fn on(self) -> bool {
        self != Self::Page
    }

    /// The window is to fill the screen.
    #[must_use]
    pub fn full_screen(self) -> bool {
        matches!(self, Self::FullScreen { .. })
    }

    /// One step smaller: full screen leads back to where it was entered from.
    #[must_use]
    pub fn back(self) -> Self {
        match self {
            Self::FullScreen { from_expanded: true } => Self::Expanded,
            Self::Page | Self::Expanded | Self::FullScreen { from_expanded: false } => Self::Page,
        }
    }

    /// Into full screen, or back out of it.
    #[must_use]
    pub fn toggle_full_screen(self) -> Self {
        if self.full_screen() { self.back() } else { Self::FullScreen { from_expanded: self == Self::Expanded } }
    }
}

/// An action a view asks the shell to perform.
#[derive(Debug, Clone, PartialEq)]
pub enum AppAction {
    /// Start recording if stopped, stop if recording.
    ToggleRecording,
    /// Start recording.
    StartRecording,
    /// Stop recording.
    StopRecording,
    /// Add a note to the timeline.
    Annotate(String),
    /// Add the baseline note `text` (the part after `baseline: `) to the saved copy of a finished test, which
    /// needs no recording.
    MarkSavedBaseline {
        /// The test run.
        run: TestRunId,
        /// When it started (finds its saved copy directly).
        started_ms: i64,
        /// The mark's label.
        label: String,
    },
    /// Ask the recorder for its status again now (the pill's "Try again").
    RetryRecorder,
    /// Stop every running test.
    StopAllTests,
    /// Stop one test.
    StopTest(TestRunId),
    /// Persist the settings now.
    SaveSettings,
    /// Choose the theme.
    SetTheme(ThemePreference),
    /// Choose the interface scale.
    SetUiScale(UiScale),
}

/// What the Incident view hands to the Stability view when a suggested test is chosen
/// ([`AppState::suggest_test`]). Stability takes it in `on_show`: it selects the component of `spec.kind`,
/// fills in the options it can from `spec`, shows `rationale` and `for_findings` as the reason, and waits for
/// the user to press Start. Nothing starts on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct StabilityHandoff {
    /// The id of the suggestion, for example `gpu_stress.transitions`.
    pub suggestion_id: String,
    /// The test to prepare.
    pub spec: TestSpec,
    /// Why this test is suggested, in plain words.
    pub rationale: String,
    /// Titles of the findings it would narrow down.
    pub for_findings: Vec<String>,
    /// The incident session the suggestion came from.
    pub session: SessionId,
}

/// The previous-run banner slot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PreviousRunBanner {
    /// The notice from the data source, if the newest earlier session has no clean end.
    pub notice: Option<PreviousRunNotice>,
    /// The user dismissed it.
    pub dismissed: bool,
}

impl PreviousRunBanner {
    /// `true` when the banner should be drawn.
    #[must_use]
    pub fn visible(&self) -> bool {
        self.notice.is_some() && !self.dismissed
    }
}

/// Everything the shell and the views share.
#[derive(Debug)]
pub struct AppState {
    /// Where files live.
    pub paths: Paths,
    /// Persisted settings.
    pub settings: Settings,
    /// Settings changed and not saved yet.
    pub settings_dirty: bool,
    /// The active theme (resolved from [`AppState::theme_preference`] and [`AppState::desktop_theme`]).
    pub theme: Theme,
    /// `--theme` for this run only; dropped as soon as the user chooses a theme.
    pub theme_override: Option<ThemePreference>,
    /// What the desktop answered when last asked.
    pub desktop_theme: DesktopTheme,
    /// `--scale` for this run only; dropped as soon as the user chooses a size.
    pub scale_override: Option<UiScale>,
    /// The interface scale in force, percent (set by the shell every frame).
    pub ui_percent: u16,
    /// The percentage asked for, when the window is too small for it and [`AppState::ui_percent`] is less
    /// (set by the shell every frame).
    pub ui_limited_from: Option<u16>,
    /// The navigation drawer of narrow windows is open.
    pub drawer_open: bool,
    /// The view on screen.
    pub current: ViewId,
    /// Global time range.
    pub range: RangeSel,
    /// Sampling interval.
    pub interval: Duration,
    /// The stored session being looked at, if not the live one.
    pub selected_session: Option<SessionId>,
    /// A brushed time selection over a stored recording (Timeline, Previous run, Incident). It is what
    /// Export and AI access take as the "current view" range.
    pub time_selection: Option<TimeRange>,
    /// A time range brushed on a graph of live, in-memory data (Overview). Kept apart from
    /// `time_selection` on purpose: it belongs to no recording, so Export and AI access never take it for
    /// the range of the newest stored one.
    pub live_brush: Option<TimeRange>,
    /// The export/share selection.
    pub export: ExportSelection,
    /// The redaction policy in force (Settings > Privacy edits it; Export, AI access and every copy read it).
    pub privacy: crate::privacy::PrivacyHandle,
    /// Notifications.
    pub toasts: Toasts,
    /// The confirmation dialog.
    pub confirm: ConfirmState,
    /// Rail badges.
    pub badges: BTreeMap<ViewId, Badge>,
    /// The evidence target a view should show when it opens (take it with `focus.take()`).
    pub focus: Option<EvidenceTarget>,
    /// A suggested test waiting for the Stability view to prepare itself (see [`StabilityHandoff`]).
    pub stability_request: Option<StabilityHandoff>,
    /// Previous-run banner.
    pub previous_run: PreviousRunBanner,
    /// This is the first run (no config file existed).
    pub first_run: bool,
    /// The data is synthetic (`--demo`).
    pub synthetic: bool,
    /// Settings are written to `config.toml` (off for `--screenshot` and for `--demo`).
    pub persist_settings: bool,
    /// Requests for the shell.
    pub actions: VecDeque<AppAction>,
    /// The search field of the view on screen should take focus this frame.
    pub focus_search: bool,
    /// The text of the "Add note" dialog while it is open (`None` = closed).
    pub note_draft: Option<String>,
    /// How large Hypsi Bench shows its picture (not saved); leaving the view resets it. Read it with
    /// [`AppState::stage`].
    pub bench_stage: BenchStage,
    /// The window was asked to leave full screen and still has the size of the screen (set by the shell).
    pub leaving_full_screen: bool,
    pending_view: Option<ViewId>,
}

impl AppState {
    /// State for `paths` with loaded settings.
    #[must_use]
    pub fn new(paths: Paths, loaded: LoadedSettings) -> Self {
        let settings = loaded.settings;
        let mut toasts = Toasts::default();
        if let Some(w) = &loaded.warning {
            toasts.warn(w);
        }
        let (policy, problem) = crate::privacy::PrivacyPolicy::load(&paths);
        if let Some(p) = problem {
            toasts.warn(p);
        }
        Self {
            paths,
            theme: Theme::of(settings.theme.resolve(None)),
            theme_override: None,
            desktop_theme: DesktopTheme::NotAsked,
            scale_override: None,
            ui_percent: 100,
            ui_limited_from: None,
            drawer_open: false,
            current: settings.last_view.unwrap_or(ViewId::Overview),
            range: RangeSel::Live { secs: settings.range_secs },
            interval: Duration::from_millis(settings.sampling_interval_ms),
            settings,
            settings_dirty: false,
            selected_session: None,
            time_selection: None,
            live_brush: None,
            export: ExportSelection::default(),
            privacy: crate::privacy::PrivacyHandle::new(policy),
            toasts,
            confirm: ConfirmState::default(),
            badges: BTreeMap::new(),
            focus: None,
            stability_request: None,
            previous_run: PreviousRunBanner::default(),
            first_run: loaded.first_run,
            synthetic: false,
            persist_settings: true,
            actions: VecDeque::new(),
            focus_search: false,
            note_draft: None,
            pending_view: None,
            bench_stage: BenchStage::Page,
            leaving_full_screen: false,
        }
    }

    /// How large the picture of Hypsi Bench is now: [`BenchStage::Page`] on every other view.
    #[must_use]
    pub fn stage(&self) -> BenchStage {
        if self.current == ViewId::MooseBench { self.bench_stage } else { BenchStage::Page }
    }

    /// Display preferences derived from the settings.
    #[must_use]
    pub fn unit_prefs(&self) -> UnitPrefs {
        UnitPrefs { fahrenheit: self.settings.fahrenheit }
    }

    /// Asks the shell to show `view` at the end of this frame.
    pub fn navigate(&mut self, view: ViewId) {
        self.pending_view = Some(view);
        self.drawer_open = false;
    }

    /// The view requested for the end of this frame.
    #[must_use]
    pub fn pending_view(&self) -> Option<ViewId> {
        self.pending_view
    }

    /// Takes the pending navigation request (the shell calls this).
    pub fn take_pending_view(&mut self) -> Option<ViewId> {
        self.pending_view.take()
    }

    /// Opens the view that shows `target` and remembers the target in [`AppState::focus`].
    pub fn open(&mut self, target: EvidenceTarget) {
        self.navigate(target.view());
        self.focus = Some(target);
    }

    /// Opens the Timeline on a window of a recording (an evidence link with a time and, optionally, the event
    /// that prompted it).
    pub fn open_timeline(&mut self, session: Option<SessionId>, range: TimeRange, origin: Option<EventOrigin>) {
        self.open(EvidenceTarget::Timeline { session, range, origin });
    }

    /// Opens Results with one test run picked.
    pub fn open_test_run(&mut self, run: TestRunId) {
        self.open(EvidenceTarget::TestRun(run));
    }

    /// Opens Services with `unit` searched.
    pub fn open_unit(&mut self, unit: impl Into<String>) {
        self.open(EvidenceTarget::Unit(unit.into()));
    }

    /// Hands a suggested test to the Stability view and goes there. Nothing is started.
    pub fn suggest_test(&mut self, handoff: StabilityHandoff) {
        self.stability_request = Some(handoff);
        self.navigate(ViewId::Stability);
    }

    /// Hands a brushed time range to another view (Export, AI access, Incident): it becomes the shell's time
    /// selection and the export selection's range, the recording becomes the selected one, and the view
    /// opens. Entries of the export selection are the caller's to fill in.
    pub fn share_range(&mut self, range: TimeRange, session: Option<SessionId>, to: ViewId) {
        self.time_selection = Some(range);
        self.export.range = Some(range);
        if session.is_some() {
            self.selected_session = session;
        }
        self.navigate(to);
    }

    /// The theme asked for: the `--theme` override of this run, else the saved preference.
    #[must_use]
    pub fn theme_preference(&self) -> ThemePreference {
        self.theme_override.unwrap_or(self.settings.theme)
    }

    /// Re-resolves [`AppState::theme`] from the preference and the desktop's answer.
    pub fn resolve_theme(&mut self) {
        let kind = self.theme_preference().resolve(self.desktop_theme.kind());
        if self.theme.kind != kind {
            self.theme = Theme::of(kind);
        }
    }

    /// Changes the theme and marks the settings dirty.
    pub fn set_theme(&mut self, preference: impl Into<ThemePreference>) {
        let p = preference.into();
        if self.settings.theme != p || self.settings.invalid_keys.contains("theme") {
            self.settings.theme = p;
            self.settings.invalid_keys.remove("theme");
            self.settings_dirty = true;
        }
        self.theme_override = None;
        self.theme = Theme::of(p.resolve(self.desktop_theme.kind()));
    }

    /// The scale asked for: the `--scale` override of this run, else the saved one.
    #[must_use]
    pub fn ui_scale(&self) -> UiScale {
        self.scale_override.unwrap_or(self.settings.ui_scale)
    }

    /// Changes the interface scale and marks the settings dirty.
    pub fn set_ui_scale(&mut self, scale: UiScale) {
        let scale = scale.sanitized();
        if self.settings.ui_scale != scale || self.settings.invalid_keys.contains("ui_scale") {
            self.settings.ui_scale = scale;
            self.settings.invalid_keys.remove("ui_scale");
            self.settings_dirty = true;
        }
        self.scale_override = None;
    }

    /// One step larger (`up`) or smaller than the scale in force.
    pub fn step_ui_scale(&mut self, up: bool) {
        // "larger" while the window already limits the size would replace a larger saved choice with a smaller
        if up && self.ui_limited_from.is_some() {
            return;
        }
        let next = scale_step(self.ui_percent, up);
        self.ui_percent = next;
        self.set_ui_scale(UiScale::Percent(next));
    }

    /// Shows or hides the side bar of wide windows (and persists it).
    pub fn set_rail_hidden(&mut self, hidden: bool) {
        if self.settings.rail_hidden != hidden || self.settings.invalid_keys.contains("rail_hidden") {
            self.settings.rail_hidden = hidden;
            self.settings.invalid_keys.remove("rail_hidden");
            self.settings_dirty = true;
        }
    }

    /// Changes the live range (and persists it).
    pub fn set_range_secs(&mut self, secs: u64) {
        self.range = RangeSel::Live { secs };
        if self.settings.range_secs != secs || self.settings.invalid_keys.contains("range_secs") {
            self.settings.range_secs = secs;
            self.settings.invalid_keys.remove("range_secs");
            self.settings_dirty = true;
        }
    }

    /// Changes the sampling interval (and persists it).
    pub fn set_interval_ms(&mut self, ms: u64) {
        let ms = ms.clamp(250, 10_000);
        self.interval = Duration::from_millis(ms);
        if self.settings.sampling_interval_ms != ms || self.settings.invalid_keys.contains("sampling_interval_ms") {
            self.settings.sampling_interval_ms = ms;
            self.settings.invalid_keys.remove("sampling_interval_ms");
            self.settings_dirty = true;
        }
    }

    /// Queues a shell action.
    pub fn request(&mut self, a: AppAction) {
        self.actions.push_back(a);
    }

    /// Sets or clears a rail badge.
    pub fn set_badge(&mut self, view: ViewId, badge: Option<Badge>) {
        match badge {
            Some(b) => {
                self.badges.insert(view, b);
            }
            None => {
                self.badges.remove(&view);
            }
        }
    }
}

/// The view `Ctrl+<n>` goes to: the first item of group `n` (1-based... passed as the 0-based `group`),
/// or the next item of that group when `current` is already in it (so repeated presses cycle).
#[must_use]
pub fn group_target(current: ViewId, group: usize) -> Option<ViewId> {
    let g = *RailGroup::ALL.get(group)?;
    let items = g.items();
    match items.iter().position(|v| *v == current) {
        Some(i) => Some(items[(i + 1) % items.len()]),
        None => items.first().copied(),
    }
}

/// Reads the shortcuts of UI_DESIGN section 4 from this frame's input and consumes the keys it uses.
///
/// `Ctrl+1` to `Ctrl+8` select the rail groups (seven groups plus Settings), `Ctrl+R` toggles recording,
/// `Ctrl+F` focuses the view's search field, `Ctrl+.` stops all tests, `Ctrl` with `+`/`=` and `-` changes the interface
/// scale, `Ctrl+0` returns it to automatic, and `Esc` closes dialogs (only consumed when
/// `dialog_open`, so text fields keep their own `Esc` behaviour).
pub fn shortcut_action(input: &mut egui::InputState, dialog_open: bool) -> Option<ShortcutAction> {
    use egui::{Key, Modifiers};
    if dialog_open && input.consume_key(Modifiers::NONE, Key::Escape) {
        return Some(ShortcutAction::CloseDialogs);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Plus) || input.consume_key(Modifiers::COMMAND, Key::Equals) {
        return Some(ShortcutAction::ZoomIn);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Minus) {
        return Some(ShortcutAction::ZoomOut);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Num0) {
        return Some(ShortcutAction::ZoomReset);
    }
    const NUM: [Key; 8] = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8];
    for (i, k) in NUM.iter().enumerate() {
        if input.consume_key(Modifiers::COMMAND, *k) {
            return Some(ShortcutAction::Group(i));
        }
    }
    if input.consume_key(Modifiers::COMMAND, Key::R) {
        return Some(ShortcutAction::ToggleRecording);
    }
    if input.consume_key(Modifiers::COMMAND, Key::F) {
        return Some(ShortcutAction::FocusSearch);
    }
    if input.consume_key(Modifiers::COMMAND, Key::Period) {
        return Some(ShortcutAction::StopAllTests);
    }
    None
}

/// Takes the presses of `key` out of this frame's input. `true` for a real press: a key that is held down
/// repeats, and would otherwise walk through several steps at once.
pub fn take_press(input: &mut egui::InputState, key: egui::Key) -> bool {
    let mut pressed = false;
    input.events.retain(|e| match e {
        egui::Event::Key { key: k, pressed: true, repeat, modifiers, .. } if *k == key && modifiers.is_none() => {
            pressed |= !repeat;
            false
        }
        _ => true,
    });
    pressed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeKind;

    #[test]
    fn full_screen_leads_back_to_where_it_was_entered_from() {
        for from in [BenchStage::Page, BenchStage::Expanded] {
            let full = from.toggle_full_screen();
            assert!(full.full_screen() && full.on());
            assert_eq!(full.back(), from);
            assert_eq!(full.toggle_full_screen(), from);
        }
        assert_eq!(BenchStage::Expanded.back(), BenchStage::Page);
        assert!(!BenchStage::Page.on());
    }

    #[test]
    fn settings_round_trip_and_keep_unknown_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let first = Settings::load(&paths);
        assert!(first.first_run);
        assert_eq!(first.settings, Settings::default());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(paths.config_file(), "theme = \"light\"\nrepaint_cap_hz = 999\n[recorder]\ninterval = 2\n")
            .expect("write");
        let loaded = Settings::load(&paths);
        assert!(!loaded.first_run && loaded.warning.is_none());
        assert_eq!(loaded.settings.theme, ThemeKind::Light);
        assert_eq!(loaded.settings.repaint_cap_hz, 60, "clamped");
        loaded.settings.save(&paths).expect("save");
        let text = std::fs::read_to_string(paths.config_file()).expect("read");
        assert!(text.contains("[recorder]") && text.contains("interval = 2"), "{text}");
        let again = Settings::load(&paths).settings;
        assert_eq!(again, loaded.settings);
    }

    #[test]
    fn a_broken_config_gives_defaults_and_a_warning_not_a_crash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(paths.config_file(), "theme = [[[ not toml").expect("write");
        let l = Settings::load(&paths);
        assert!(l.warning.is_some());
        assert_eq!(l.settings, Settings { file_protected: true, ..Settings::default() });
        std::fs::write(paths.config_file(), "theme = \"neon\"\n").expect("write");
        assert!(Settings::load(&paths).warning.is_some(), "an unknown theme name is an error, not silently dark");
        std::fs::write(paths.config_file(), vec![0xff, 0xfe, 0x00]).expect("write");
        assert!(Settings::load(&paths).warning.is_some());
    }

    fn table(paths: &Paths) -> toml::Table {
        std::fs::read_to_string(paths.config_file()).expect("read").parse().expect("toml")
    }

    #[test]
    fn an_unreadable_value_falls_back_for_that_key_only_and_survives_a_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(
            paths.config_file(),
            "theme = \"high-contrast\"\nwelcome_dismissed = true\n[recorder]\ninterval_ms = 500\n",
        )
        .expect("write");
        let l = Settings::load(&paths);
        assert!(l.warning.as_deref().is_some_and(|w| w.contains("theme")), "{:?}", l.warning);
        assert_eq!(l.settings.theme, ThemeKind::Dark, "the default for the unreadable key");
        assert!(l.settings.welcome_dismissed, "every other key is still read");
        assert!(l.settings.invalid_keys.contains("theme") && !l.settings.file_protected);
        let mut s = l.settings;
        s.fahrenheit = true;
        s.save(&paths).expect("save");
        let t = table(&paths);
        assert_eq!(t["theme"].as_str(), Some("high-contrast"));
        assert_eq!(t["recorder"]["interval_ms"].as_integer(), Some(500));
        assert_eq!(t["fahrenheit"].as_bool(), Some(true));
        // choosing a theme replaces the unreadable value
        let mut st = AppState::new(paths.clone(), LoadedSettings { settings: s, first_run: false, warning: None });
        st.set_theme(ThemeKind::Dark);
        st.settings.save(&paths).expect("save");
        assert_eq!(table(&paths)["theme"].as_str(), Some("dark"));
    }

    #[test]
    fn a_file_that_is_not_toml_is_protected_and_refuses_to_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(paths.config_file(), "theme = [[[").expect("write");
        let l = Settings::load(&paths);
        assert!(l.settings.file_protected);
        assert!(l.settings.save(&paths).is_err());
        assert_eq!(std::fs::read_to_string(paths.config_file()).expect("read"), "theme = [[[");
        // a file that turns invalid while the app runs is not clobbered either
        std::fs::write(paths.config_file(), "").expect("write");
        let ok = Settings::load(&paths).settings;
        std::fs::write(paths.config_file(), "a = = 1").expect("write");
        assert!(ok.save(&paths).is_err());
        assert_eq!(std::fs::read_to_string(paths.config_file()).expect("read"), "a = = 1");
    }

    #[test]
    fn saving_merges_keys_other_processes_wrote_since_the_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(paths.config_file(), "[recorder]\ninterval_ms = 1000\n").expect("write");
        let mut s = Settings::load(&paths).settings;
        // the recorder changes its section while the app runs
        std::fs::write(paths.config_file(), "last_view = \"events\"\n[recorder]\ninterval_ms = 250\nnew_key = 1\n")
            .expect("write");
        s.last_view = None;
        s.range_secs = 900;
        s.save(&paths).expect("save");
        let t = table(&paths);
        assert_eq!(t["recorder"]["interval_ms"].as_integer(), Some(250), "not reset to the startup snapshot");
        assert_eq!(t["recorder"]["new_key"].as_integer(), Some(1));
        assert_eq!(t["range_secs"].as_integer(), Some(900));
        assert!(!t.contains_key("last_view"), "an option set back to None is removed");
    }

    #[test]
    fn scale_and_theme_persist_and_an_unreadable_scale_survives_a_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).expect("mkdir");
        std::fs::write(paths.config_file(), "theme = \"system\"\nui_scale = \"huge\"\n").expect("write");
        let l = Settings::load(&paths);
        assert!(l.warning.as_deref().is_some_and(|w| w.contains("ui_scale")), "{:?}", l.warning);
        assert_eq!(l.settings.theme, ThemePreference::System);
        assert_eq!(l.settings.ui_scale, UiScale::Auto);
        let mut s = l.settings;
        s.fahrenheit = true;
        s.save(&paths).expect("save");
        assert_eq!(table(&paths)["ui_scale"].as_str(), Some("huge"), "kept until the user chooses");
        let mut st = AppState::new(paths.clone(), LoadedSettings { settings: s, first_run: false, warning: None });
        st.set_ui_scale(UiScale::Auto);
        st.settings.save(&paths).expect("save");
        assert_eq!(table(&paths)["ui_scale"].as_str(), Some("auto"));
        st.set_ui_scale(UiScale::Percent(125));
        st.set_rail_hidden(true);
        st.settings.save(&paths).expect("save");
        assert_eq!(table(&paths)["ui_scale"].as_integer(), Some(125));
        let again = Settings::load(&paths).settings;
        assert_eq!((again.ui_scale, again.rail_hidden), (UiScale::Percent(125), true));
        std::fs::write(paths.config_file(), "ui_scale = 9000\n").expect("write");
        assert_eq!(Settings::load(&paths).settings.ui_scale, UiScale::Percent(300), "clamped like the other keys");
        std::fs::write(paths.config_file(), "ui_scale = -4\n").expect("write");
        assert_eq!(Settings::load(&paths).settings.ui_scale, UiScale::Percent(50));
    }

    #[test]
    fn a_run_only_override_is_not_saved_and_a_choice_drops_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = AppState::new(
            Paths::under(dir.path()),
            LoadedSettings { settings: Settings::default(), first_run: true, warning: None },
        );
        st.theme_override = Some(ThemePreference::Light);
        st.scale_override = Some(UiScale::Percent(150));
        st.resolve_theme();
        assert_eq!(st.theme.kind, ThemeKind::Light);
        assert_eq!(st.ui_scale(), UiScale::Percent(150));
        assert_eq!(st.settings, Settings::default());
        st.set_theme(ThemePreference::System);
        st.ui_percent = 150;
        st.step_ui_scale(true);
        assert_eq!((st.theme_override, st.scale_override), (None, None));
        assert_eq!(st.settings.ui_scale, UiScale::Percent(175));
        assert_eq!(st.theme.kind, ThemeKind::Dark, "system with no answer is dark");
        st.desktop_theme = DesktopTheme::Light;
        st.resolve_theme();
        assert_eq!(st.theme.kind, ThemeKind::Light);
    }

    #[test]
    fn range_and_interval_labels() {
        assert_eq!(RangeSel::Live { secs: 300 }.label(), "Live \u{b7} 5 min");
        assert_eq!(RangeSel::Live { secs: 86_400 }.label(), "Live \u{b7} 24 h");
        assert_eq!(RangeSel::Live { secs: 60 }.window(100_000), (40_000, 100_000));
        assert_eq!(interval_name(250), "0.25 s");
        assert_eq!(interval_name(2000), "2 s");
    }

    #[test]
    fn group_shortcuts_jump_then_cycle() {
        assert_eq!(group_target(ViewId::Overview, 1), Some(ViewId::Stability));
        assert_eq!(group_target(ViewId::Stability, 1), Some(ViewId::MooseBench));
        assert_eq!(group_target(ViewId::Results, 1), Some(ViewId::Stability));
        assert_eq!(group_target(ViewId::Overview, 7), Some(ViewId::Settings));
        assert_eq!(group_target(ViewId::Overview, 8), None);
        assert_eq!(group_target(ViewId::Network, 4), Some(ViewId::Network));
    }

    #[test]
    fn export_selection_deduplicates() {
        let mut s = ExportSelection::default();
        let e = ExportEntry::Test(TestRunId("r1".into()));
        assert!(s.add(e.clone()));
        assert!(!s.add(e.clone()));
        assert!(!s.is_empty());
        assert!(s.remove(&e));
        assert!(s.is_empty());
    }

    #[test]
    fn navigation_requests_are_taken_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = AppState::new(
            Paths::under(dir.path()),
            LoadedSettings { settings: Settings::default(), first_run: true, warning: None },
        );
        st.open(EvidenceTarget::Event(EventOrigin::new("journal", "c=1")));
        assert_eq!(st.take_pending_view(), Some(ViewId::Events));
        assert_eq!(st.take_pending_view(), None);
        assert!(matches!(st.focus, Some(EvidenceTarget::Event(_))));
        st.set_interval_ms(5);
        assert_eq!(st.interval, Duration::from_millis(250));
        assert!(st.settings_dirty);
    }
}
