//! The views, and the contract between them and the shell.
//!
//! # Contract
//!
//! Every screen of `docs/UI_DESIGN.md` section 5 is one struct in its own file under `src/views/`
//! implementing [`View`]. The shell ([`crate::app`]) owns one instance of each, registered in rail order by
//! [`all_views`], and calls them like this:
//!
//! 1. [`View::on_show`] once when the user navigates to the view (also the first time at start-up),
//! 2. [`View::ui`] every frame while it is visible, inside the central panel,
//! 3. [`View::on_hide`] once when the user navigates away.
//!
//! A view receives a [`ViewCtx`]: the shared [`crate::state::AppState`] (selection, time range, theme,
//! export selection), the [`crate::services::Services`] (histories, jobs, recorder, tests), and helpers for
//! navigation, toasts, confirmations and evidence links.
//!
//! ## Rules every view follows
//!
//! * **No I/O on the UI thread.** Anything that reads a file, runs a tool or queries the store is a job:
//!   keep a [`crate::services::jobs::Async`] in the view struct and start it with
//!   `Async::start(&ctx.services.jobs, "name", |cancel| ...)`; poll it each frame.
//! * **Honest data.** Show a [`hypsicare_core::Reading`] with [`crate::widgets::reading_value`] /
//!   [`crate::widgets::reading_label`]; never print `0`, `n/a` or an empty graph for missing data.
//! * **Evidence is linkable.** Findings, badges and report lines use [`ViewCtx::evidence_link`].
//! * **Nothing destructive by accident.** Actions that change the system go through [`ViewCtx::confirm`].
//! * **Own file only.** Replace the body of your file; do not edit `mod.rs`, the shell or the widgets. If
//!   something is missing in the shell, say so in the change request.
//!
//! ## Worked example
//!
//! ```ignore
//! use super::{View, ViewCtx};
//! use crate::nav::ViewId;
//! use crate::services::jobs::Async;
//! use crate::widgets::{page_title, reading_value, StateHints};
//! use hypsicare_core::{Reading, Unit};
//!
//! #[derive(Default)]
//! pub struct BoardView {
//!     // a background query whose answer the view shows
//!     sensors: Async<Vec<(String, Reading<f64>)>>,
//! }
//!
//! impl View for BoardView {
//!     fn id(&self) -> ViewId { ViewId::Board }
//!
//!     fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
//!         // load when the view opens; the previous value stays visible while it reloads
//!         self.sensors.start(&ctx.services.jobs, "board-sensors", |_cancel| Ok(read_sensors()));
//!     }
//!
//!     fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut ViewCtx<'_>) {
//!         self.sensors.poll();
//!         page_title(ui, self.title());
//!         let prefs = ctx.state.unit_prefs();
//!         for (name, value) in self.sensors.value().into_iter().flatten() {
//!             ui.horizontal(|ui| {
//!                 ui.label(name);
//!                 reading_value(ui, value, Unit::Celsius, prefs, &StateHints::thing(name));
//!             });
//!         }
//!         if self.sensors.is_loading() { crate::widgets::spinner(ui); }
//!     }
//! }
//! ```
//!
//! Replacing a stub means replacing the body of its file: keep the struct name and `id()`, as
//! [`all_views`] constructs it with `Default` (`Box::<YourView>::default()`), so the struct may have any
//! fields as long as it implements `Default`.

mod ai_access;
mod board;
mod devices;
mod events;
mod export;
mod hardware;
mod incident;
mod moose_bench;
mod network;
mod os_stability;
mod overview;
pub mod placeholder;
mod previous_run;
mod processes;
mod results;
mod scope;
mod services;
mod settings;
mod stability;
mod storage;
mod timeline;

pub use ai_access::AiAccessView;
pub use board::BoardView;
pub use devices::DevicesView;
pub use events::EventsView;
pub use export::ExportView;
pub use hardware::HardwareView;
pub use incident::IncidentView;
pub use moose_bench::MooseBenchView;
pub use network::NetworkView;
pub use os_stability::OsStabilityView;
pub use overview::OverviewView;
pub use previous_run::PreviousRunView;
pub use processes::ProcessesView;
pub use results::ResultsView;
pub use services::ServicesView;
pub use settings::SettingsView;
pub use stability::StabilityView;
pub use storage::StorageView;
pub use timeline::TimelineView;

use crate::nav::{EvidenceTarget, ViewId};
use crate::services::Services;
use crate::state::{AppAction, AppState, ExportSelection};
use crate::theme::{Theme, Tokens};
use crate::units::UnitPrefs;
use crate::widgets::{ConfirmRequest, evidence_link};
use std::time::{Duration, Instant};

/// A screen of the application. See the [module documentation](self) for the contract and an example.
pub trait View {
    /// Which view this is. Must be constant and match the struct's file.
    fn id(&self) -> ViewId;

    /// The page title (the rail label). Defaults to [`ViewId::title`].
    fn title(&self) -> &str {
        self.id().title()
    }

    /// Draws the view into `ui` (the central panel, no margin). Called every frame while visible; must not
    /// block or do I/O.
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut ViewCtx<'_>);

    /// The user navigated to this view (also called for the initial view at start-up). A good place to
    /// start background queries or to consume [`AppState::focus`].
    fn on_show(&mut self, _ctx: &mut ViewCtx<'_>) {}

    /// The user navigated away. Cancel queries that are no longer needed.
    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {}

    /// Called every frame for a view that is *not* shown. A view with a rail badge uses it to keep the badge
    /// current without being visited (see [`BadgeProbe`]); it must be cheap when nothing is due.
    fn background_tick(&mut self, _ctx: &mut ViewCtx<'_>) {}
}

/// When a [`BadgeProbe`] asks: `first` after the window appeared, so that the first page is up and still before
/// anything is read in the background, and then `every` so often. The first times also give the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadgeTimes {
    /// The first query, counted from the first frame.
    pub first: Duration,
    /// Between the starts of two queries.
    pub every: Duration,
}

/// Failed units: one cheap question to the service manager.
pub const BADGE_SERVICES: BadgeTimes = BadgeTimes { first: Duration::from_secs(4), every: Duration::from_secs(60) };
/// Device problems: a walk through `/sys` and the kernel log of this boot.
pub const BADGE_DEVICES: BadgeTimes = BadgeTimes { first: Duration::from_secs(7), every: Duration::from_secs(300) };
/// New stability findings: tens of thousands of journal lines, of which few are ever new.
pub const BADGE_OS_STABILITY: BadgeTimes =
    BadgeTimes { first: Duration::from_secs(12), every: Duration::from_secs(900) };

/// A failed query is repeated after this long at the latest.
const BADGE_RETRY: Duration = Duration::from_secs(300);
/// How long a due query waits for other work on the slow pool (another badge, a running test) to end.
const BADGE_PATIENCE: Duration = Duration::from_secs(60);

/// Whether a query that was due at `due` starts at `now`: when nothing else runs, or when it waited long enough.
fn badge_starts(now: Instant, due: Instant, busy: bool) -> bool {
    now >= due && (!busy || now.duration_since(due) >= BADGE_PATIENCE)
}

/// The work a [`BadgeProbe`] runs: reads the data and answers with the badge to show.
pub type BadgeWork =
    Box<dyn FnOnce(&hypsicare_core::CancelToken) -> Result<Option<crate::nav::Badge>, hypsicare_core::Missing> + Send>;

/// Keeps one rail badge current while its view is hidden: a background query on the slow pool at the given
/// [`BadgeTimes`], one probe after the other, whose answer becomes the badge. A failed query leaves the badge as
/// it was; it is never turned into "no problems".
#[derive(Default)]
pub struct BadgeProbe {
    job: crate::services::jobs::Async<Option<crate::nav::Badge>>,
    /// When the next query is due; `None` before the first frame.
    due: Option<Instant>,
}

impl BadgeProbe {
    /// Collects a finished answer and starts the next query when one is due. `make` builds the work and is
    /// only called when a query starts; `None` means there is nothing to read now.
    pub fn tick(
        &mut self,
        ctx: &mut ViewCtx<'_>,
        view: crate::nav::ViewId,
        times: BadgeTimes,
        make: impl FnOnce(&ViewCtx<'_>) -> Option<BadgeWork>,
    ) {
        self.tick_at(Instant::now(), ctx, view, times, make);
    }

    fn tick_at(
        &mut self,
        now: Instant,
        ctx: &mut ViewCtx<'_>,
        view: crate::nav::ViewId,
        times: BadgeTimes,
        make: impl FnOnce(&ViewCtx<'_>) -> Option<BadgeWork>,
    ) {
        if self.job.poll() {
            match self.job.take_value() {
                Some(b) => ctx.state.set_badge(view, b),
                None => self.due = self.due.map(|d| d.min(now + BADGE_RETRY)),
            }
        }
        // synthetic data costs nothing to read, so there is nothing to wait for
        let first = if ctx.state.synthetic { Duration::ZERO } else { times.first };
        let due = *self.due.get_or_insert(now + first);
        let pool = ctx.services.slow_jobs.stats();
        let busy = !ctx.state.synthetic && pool.spawned > pool.completed;
        if self.job.is_loading() || !badge_starts(now, due, busy) {
            return;
        }
        self.due = Some(now + times.every);
        if let Some(work) = make(ctx) {
            self.job.start(&ctx.services.slow_jobs, "badge-probe", work);
        }
    }

    /// The view is shown and reads the data itself: a running query is dropped, and asked again when the view is
    /// left without [`Self::answered`].
    pub fn yield_to_view(&mut self) {
        if self.job.is_loading() {
            self.job.cancel();
            self.due = Some(Instant::now());
        }
    }

    /// The view has just set the badge from a reading of its own: the next query is a full interval away.
    pub fn answered(&mut self, times: BadgeTimes) {
        self.job.cancel();
        self.due = Some(Instant::now() + times.every);
    }

    /// `true` while a query runs.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.job.is_loading()
    }
}

impl std::fmt::Debug for BadgeProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BadgeProbe").field("loading", &self.job.is_loading()).finish()
    }
}

/// What the shell lends a view for one call.
pub struct ViewCtx<'a> {
    /// Shared application state: time range, selection, settings, export selection, toasts.
    pub state: &'a mut AppState,
    /// Background services: histories, job pool, recorder, tests, data source.
    pub services: &'a mut Services,
}

impl<'a> ViewCtx<'a> {
    /// A context over `state` and `services`.
    pub fn new(state: &'a mut AppState, services: &'a mut Services) -> Self {
        Self { state, services }
    }

    /// The active theme.
    #[must_use]
    pub fn theme(&self) -> Theme {
        self.state.theme
    }

    /// The colour tokens of the active theme.
    #[must_use]
    pub fn tokens(&self) -> Tokens {
        self.state.theme.tokens
    }

    /// Unit display preferences (°C/°F).
    #[must_use]
    pub fn prefs(&self) -> UnitPrefs {
        self.state.unit_prefs()
    }

    /// Current time in unix ms according to the data source.
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.services.now_ms()
    }

    /// The selected time window `[from, to]` in unix ms.
    #[must_use]
    pub fn window(&self) -> (i64, i64) {
        self.services.window(&self.state.range)
    }

    /// Navigates to a view at the end of this frame.
    pub fn navigate(&mut self, view: ViewId) {
        self.state.navigate(view);
    }

    /// Opens the event or metric window an evidence link points to.
    pub fn open(&mut self, target: EvidenceTarget) {
        self.state.open(target);
    }

    /// Draws an evidence link chip and opens its target when clicked.
    pub fn evidence_link(&mut self, ui: &mut egui::Ui, label: &str, target: &EvidenceTarget) {
        if let Some(t) = evidence_link(ui, label, target) {
            self.state.open(t);
        }
    }

    /// Shows an information toast.
    pub fn toast_info(&mut self, text: impl AsRef<str>) {
        self.state.toasts.info(text);
    }

    /// Shows a success toast.
    pub fn toast_ok(&mut self, text: impl AsRef<str>) {
        self.state.toasts.ok(text);
    }

    /// Shows a warning toast.
    pub fn toast_warn(&mut self, text: impl AsRef<str>) {
        self.state.toasts.warn(text);
    }

    /// Shows an error toast.
    pub fn toast_error(&mut self, text: impl AsRef<str>) {
        self.state.toasts.error(text);
    }

    /// Opens the confirmation dialog for a system-changing action. Read the answer next frame with
    /// [`ViewCtx::confirmed`].
    pub fn confirm(&mut self, req: ConfirmRequest) {
        self.state.confirm.request(req);
    }

    /// The answer to a confirmation: `Some(true)` once, `Some(false)` if cancelled, `None` while open.
    pub fn confirmed(&mut self, id: &str) -> Option<bool> {
        self.state.confirm.take_answer(id)
    }

    /// The export/share selection.
    pub fn export(&mut self) -> &mut ExportSelection {
        &mut self.state.export
    }

    /// Asks the shell to do something (start/stop recording, stop tests, ...).
    pub fn request(&mut self, a: AppAction) {
        self.state.request(a);
    }
}

/// Builds a view with `Default`. Every view is constructed this way, so a view may gain fields (an
/// [`crate::services::jobs::Async`] for its data, a selection, a filter) without anybody touching this file.
fn boxed<V: View + Default + 'static>() -> Box<dyn View> {
    Box::<V>::default()
}

/// One instance of every view, in rail order (the order of [`ViewId::ALL`]).
#[must_use]
pub fn all_views() -> Vec<Box<dyn View>> {
    vec![
        boxed::<OverviewView>(),
        boxed::<ProcessesView>(),
        boxed::<HardwareView>(),
        boxed::<StabilityView>(),
        boxed::<MooseBenchView>(),
        boxed::<ResultsView>(),
        boxed::<StorageView>(),
        boxed::<BoardView>(),
        boxed::<DevicesView>(),
        boxed::<ServicesView>(),
        boxed::<EventsView>(),
        boxed::<OsStabilityView>(),
        boxed::<NetworkView>(),
        boxed::<TimelineView>(),
        boxed::<PreviousRunView>(),
        boxed::<IncidentView>(),
        boxed::<AiAccessView>(),
        boxed::<ExportView>(),
        boxed::<SettingsView>(),
    ]
}

#[cfg(test)]
mod tests {
    use super::services::ui::testkit::Env;
    use super::*;
    use crate::nav::Badge;

    #[test]
    fn the_registry_matches_the_navigation_order_and_titles() {
        let views = all_views();
        assert_eq!(views.len(), ViewId::ALL.len());
        for (v, id) in views.iter().zip(ViewId::ALL) {
            assert_eq!(v.id(), id);
            assert_eq!(v.title(), id.title());
        }
    }

    fn wait_for_the_slow_pool(env: &Env) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let s = env.services.slow_jobs.stats();
            if s.spawned == s.completed {
                return;
            }
            assert!(Instant::now() < end, "the slow pool is still busy");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A probe of a machine that is not synthetic, asked at chosen times. Counts its queries; each answers what
    /// `answer` makes of its number.
    struct Asked {
        probe: BadgeProbe,
        env: Env,
        start: Instant,
        queries: usize,
    }

    impl Asked {
        fn new() -> Self {
            let mut env = Env::new();
            env.state.synthetic = false;
            wait_for_the_slow_pool(&env); // the driver lookup of the start
            Self { probe: BadgeProbe::default(), env, start: Instant::now(), queries: 0 }
        }

        fn at(&mut self, secs: u64, answer: Result<Option<Badge>, hypsicare_core::Missing>) -> usize {
            let now = self.start + Duration::from_secs(secs);
            let queries = &mut self.queries;
            let mut ctx = ViewCtx::new(&mut self.env.state, &mut self.env.services);
            self.probe.tick_at(now, &mut ctx, ViewId::Devices, BADGE_DEVICES, |_| {
                *queries += 1;
                Some(Box::new(move |_| answer))
            });
            self.queries
        }

        fn badge(&self) -> Option<Badge> {
            self.env.state.badges.get(&ViewId::Devices).copied()
        }
    }

    #[test]
    fn the_first_page_comes_before_any_badge_query_and_the_queries_come_in_turn() {
        let firsts = [BADGE_SERVICES.first, BADGE_DEVICES.first, BADGE_OS_STABILITY.first];
        assert!(firsts[0] >= Duration::from_secs(3) && firsts.is_sorted(), "{firsts:?}");
        let mut a = Asked::new();
        let two = Ok(Some(Badge::Count(2)));
        assert_eq!((a.at(0, two.clone()), a.at(6, two.clone())), (0, 0), "nothing is read while the page settles");
        assert_eq!(a.at(7, two.clone()), 1);
        wait_for_the_slow_pool(&a.env);
        assert_eq!((a.at(8, two.clone()), a.badge()), (1, Some(Badge::Count(2))));
        assert_eq!((a.at(306, two.clone()), a.at(307, two)), (1, 2), "the interval counts from the last query");
    }

    #[test]
    fn synthetic_data_is_read_at_once() {
        let mut a = Asked::new();
        a.env.state.synthetic = true;
        assert_eq!(a.at(0, Ok(None)), 1);
    }

    #[test]
    fn a_query_waits_for_other_background_work_but_not_for_ever() {
        let mut a = Asked::new();
        assert_eq!(a.at(0, Ok(None)), 0);
        let (done, blocked) = std::sync::mpsc::channel::<()>();
        let job = a.env.services.slow_jobs.spawn("other-work", move |_| {
            let _ = blocked.recv();
            Ok(())
        });
        assert_eq!((a.at(7, Ok(None)), a.at(30, Ok(None))), (0, 0), "one after the other");
        assert_eq!(a.at(67, Ok(None)), 1, "a test that runs for hours does not stop the badges");
        drop(done);
        drop(job);
    }

    #[test]
    fn a_failed_query_leaves_the_badge_and_is_repeated_soon() {
        let mut a = Asked::new();
        let failed = || Err(hypsicare_core::Missing::error("no journal"));
        a.at(0, failed());
        assert_eq!(a.at(7, Ok(Some(Badge::Count(3)))), 1);
        wait_for_the_slow_pool(&a.env);
        assert_eq!(a.at(307, failed()), 2);
        wait_for_the_slow_pool(&a.env);
        // the view found something else in the meantime: the failure must not bring the old answer back either
        a.env.state.set_badge(ViewId::Devices, Some(Badge::Count(5)));
        assert_eq!((a.at(308, Ok(None)), a.badge()), (2, Some(Badge::Count(5))));
        assert_eq!(a.at(607, Ok(None)), 3);
        let later = Instant::now();
        let mut p = BadgeProbe { due: Some(later + BADGE_OS_STABILITY.every), ..BadgeProbe::default() };
        let mut ctx = ViewCtx::new(&mut a.env.state, &mut a.env.services);
        p.job.start(&ctx.services.slow_jobs, "fails", move |_| failed());
        wait_for_the_slow_pool(&a.env);
        ctx = ViewCtx::new(&mut a.env.state, &mut a.env.services);
        p.tick_at(later, &mut ctx, ViewId::OsStability, BADGE_OS_STABILITY, |_| None);
        assert_eq!(p.due, Some(later + BADGE_RETRY), "sooner than the interval of a rare query");
    }

    #[test]
    fn a_view_that_reads_for_itself_replaces_the_query() {
        let mut a = Asked::new();
        a.at(0, Ok(None));
        assert_eq!(a.at(7, Ok(Some(Badge::Count(9)))), 1);
        a.probe.yield_to_view();
        assert!(!a.probe.is_loading() && a.probe.due.is_some_and(|d| d <= Instant::now()), "asked again on leaving");
        a.probe.answered(BADGE_DEVICES);
        assert!(a.probe.due.is_some_and(|d| d > Instant::now() + BADGE_DEVICES.every / 2));
        wait_for_the_slow_pool(&a.env);
        assert_eq!((a.at(9, Ok(None)), a.badge()), (1, None), "the dropped answer does not arrive later");
    }

    /// A real view owns state (an `Async` for its data, a selection). The registry must be able to build
    /// it without the view's author editing this file.
    #[derive(Default)]
    struct StatefulView {
        rows: Vec<String>,
        query: crate::services::jobs::Async<Vec<u8>>,
    }

    impl View for StatefulView {
        fn id(&self) -> ViewId {
            ViewId::Board
        }
        fn ui(&mut self, _ui: &mut egui::Ui, _ctx: &mut ViewCtx<'_>) {
            let _ = (&self.rows, &self.query);
        }
    }

    #[test]
    fn a_view_with_fields_is_constructed_through_default() {
        let v = boxed::<StatefulView>();
        assert_eq!(v.id(), ViewId::Board);
    }
}
