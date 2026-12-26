//! The Services view: systemd units with search, scope and state filters, resource use and restarts, a
//! detail panel (dependencies, restart history, recent log) and confirmed Start / Stop / Restart / Enable /
//! Disable (`docs/UI_DESIGN.md` section 5).
//!
//! Data comes through [`ServicesBackend`]: the real one wraps `hypsicare-sysmgmt`'s service manager, the
//! demo one wraps its in-memory fake. Every call runs as a job; the UI thread only reads results. A control
//! action is planned (pure), shown in the confirmation dialog with the exact argv and the authorisation
//! prompt that follows, and only executed after the user confirmed.

mod demo;
pub(in crate::views) mod ui;

use super::{View, ViewCtx};
use crate::nav::{Badge, EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::theme::{self, Tokens};
use crate::units::{format_bytes, format_seconds};
use crate::widgets::glyph::{Glyph, glyph};
use crate::widgets::reading::StateText;
use crate::widgets::{
    Column, ConfirmRequest, MasterDetail, Pane, PasswordPrompt, StateHints, TableState, VirtualTable, caption,
    describe_missing, master_detail, open_details, page_header, page_scroll, reading_label, sanitize_inline,
    section_heading, state_label,
};
use egui::{RichText, Role, Ui, WidgetInfo};
use hypsicare_core::{CancelToken, Event, Missing, Reading, RealCommandRunner, SysRoot};
use hypsicare_sysmgmt::services::{
    ActionOutcome, ActiveState, InitSystem, LoadState, ResourceUse, RestartHistory, ServiceAction, ServiceError,
    ServiceManager, ServiceOp, ServiceRequest, ServiceScope, ServiceUnit, StartupState, UnitDetails,
    service_manager_for,
};
use std::collections::HashMap;
use std::sync::Arc;
use ui::{count_word, event_line, hidden_note, kv, kv_text, notice, refresh_spinner, toggle_button};

/// Units whose resource use and restart counter are read in the background (active or failed services).
const EXTRAS_RESTART_CAP: usize = 80;
/// Most units asked for resource use at once.
const EXTRAS_RESOURCE_CAP: usize = 400;
/// Lines of unit log and restart history shown.
const LOG_LINES: usize = 25;
/// Seconds between automatic refreshes of the list.
const REFRESH_SECS: f64 = 10.0;

/// The list job's result.
#[derive(Debug, Clone)]
pub(crate) struct ListResult {
    /// Scope that was listed.
    pub scope: ServiceScope,
    /// The init system found.
    pub init: InitSystem,
    /// The units, or why none can be listed.
    pub units: Reading<Vec<ServiceUnit>>,
}

/// Resource use and restart counters gathered after the list.
#[derive(Debug, Clone, Default)]
pub(crate) struct Extras {
    /// Per unit resource use.
    pub resources: HashMap<String, ResourceUse>,
    /// Why resource use could not be read at all.
    pub resources_error: Option<Missing>,
    /// Restart counters of the units that were asked.
    pub restarts: HashMap<String, Reading<u64>>,
    /// Units whose resource use was asked for.
    pub asked: Vec<String>,
}

/// Everything the detail panel shows about one unit.
#[derive(Debug, Clone)]
pub(crate) struct UnitInfo {
    /// Unit name.
    pub name: String,
    /// Properties and dependencies.
    pub details: Reading<UnitDetails>,
    /// Restart counter and restart related journal events.
    pub history: Reading<RestartHistory>,
    /// Recent log lines.
    pub logs: Reading<Vec<Event>>,
}

/// What the Services view needs from the system. The real implementation drives `systemctl`; the demo one is
/// an in-memory fake that never touches the machine.
pub(crate) trait ServicesBackend: Send + Sync {
    /// The init system behind the backend.
    fn init_system(&self) -> InitSystem;
    /// Units of `scope`.
    fn list(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>>;
    /// The failed ones among [`Self::list`], which is much less work for the service manager to say.
    fn failed(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>>;
    /// Makes the next [`Self::list`] read everything anew. May wait for a listing that is running: for jobs.
    fn forget(&self);
    /// Resource use of many units.
    fn resources(&self, scope: ServiceScope, names: &[String]) -> Reading<Vec<(String, ResourceUse)>>;
    /// Details of one unit.
    fn details(&self, scope: ServiceScope, name: &str) -> Reading<UnitDetails>;
    /// Restart history of one unit.
    fn history(&self, scope: ServiceScope, name: &str, cancel: &CancelToken) -> Reading<RestartHistory>;
    /// Recent log of one unit.
    fn logs(&self, scope: ServiceScope, name: &str, cancel: &CancelToken) -> Reading<Vec<Event>>;
    /// Turns a request into the exact action (pure).
    fn plan(&self, request: &ServiceRequest) -> Result<ServiceAction, ServiceError>;
    /// Executes an approved action.
    fn execute(&self, action: &ServiceAction, cancel: &CancelToken) -> Result<ActionOutcome, ServiceError>;
    /// Commands executed so far, as `argv` strings (the demo fake records them for tests).
    fn executed(&self) -> Vec<String>;
}

/// A backend over any [`ServiceManager`].
pub(crate) struct ManagerBackend {
    mgr: Box<dyn ServiceManager>,
    demo: Option<Arc<hypsicare_sysmgmt::services::FakeServiceManager>>,
}

impl ManagerBackend {
    /// The real machine: `systemctl` for systemd, read-only detection for other init systems.
    pub(crate) fn real() -> Self {
        Self { mgr: service_manager_for(&SysRoot::real(), Arc::new(RealCommandRunner)), demo: None }
    }

    /// A backend over a manager that is not the real system (tests and the demo).
    pub(crate) fn synthetic(mgr: Box<dyn ServiceManager>) -> Self {
        Self { mgr, demo: None }
    }

    /// The demo backend: a fake manager whose `execute` only records.
    pub(crate) fn demo(fake: Arc<hypsicare_sysmgmt::services::FakeServiceManager>) -> Self {
        struct Shared(Arc<hypsicare_sysmgmt::services::FakeServiceManager>);
        impl ServiceManager for Shared {
            fn init_system(&self) -> InitSystem {
                self.0.init_system()
            }
            fn list_units(&self, s: ServiceScope) -> Reading<Vec<ServiceUnit>> {
                self.0.list_units(s)
            }
            fn unit_details(&self, s: ServiceScope, n: &str) -> Reading<UnitDetails> {
                self.0.unit_details(s, n)
            }
            fn resource_use(&self, s: ServiceScope, n: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
                self.0.resource_use(s, n)
            }
            fn restart_history(&self, s: ServiceScope, n: &str, l: usize, c: &CancelToken) -> Reading<RestartHistory> {
                self.0.restart_history(s, n, l, c)
            }
            fn related_logs(&self, s: ServiceScope, n: &str, l: usize, c: &CancelToken) -> Reading<Vec<Event>> {
                self.0.related_logs(s, n, l, c)
            }
            fn plan(&self, r: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
                self.0.plan(r)
            }
            fn execute(&self, a: &ServiceAction, c: &CancelToken) -> Result<ActionOutcome, ServiceError> {
                self.0.execute(a, c)
            }
        }
        Self { mgr: Box::new(Shared(Arc::clone(&fake))), demo: Some(fake) }
    }
}

impl ServicesBackend for ManagerBackend {
    fn init_system(&self) -> InitSystem {
        self.mgr.init_system()
    }
    fn list(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        self.mgr.list_units(scope)
    }
    fn failed(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        self.mgr.failed_units(scope)
    }
    fn forget(&self) {
        self.mgr.forget();
    }
    fn resources(&self, scope: ServiceScope, names: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
        self.mgr.resource_use(scope, names)
    }
    fn details(&self, scope: ServiceScope, name: &str) -> Reading<UnitDetails> {
        self.mgr.unit_details(scope, name)
    }
    fn history(&self, scope: ServiceScope, name: &str, cancel: &CancelToken) -> Reading<RestartHistory> {
        self.mgr.restart_history(scope, name, LOG_LINES, cancel)
    }
    fn logs(&self, scope: ServiceScope, name: &str, cancel: &CancelToken) -> Reading<Vec<Event>> {
        self.mgr.related_logs(scope, name, LOG_LINES, cancel)
    }
    fn plan(&self, request: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
        self.mgr.plan(request)
    }
    fn execute(&self, action: &ServiceAction, cancel: &CancelToken) -> Result<ActionOutcome, ServiceError> {
        self.mgr.execute(action, cancel)
    }
    fn executed(&self) -> Vec<String> {
        self.demo
            .as_ref()
            .map(|f| f.executed().iter().map(|a| a.proposed.display_command()).collect())
            .unwrap_or_default()
    }
}

/// One table row.
#[derive(Debug, Clone)]
struct Row {
    unit: ServiceUnit,
    memory: Reading<u64>,
    cpu_ns: Reading<u64>,
    /// `None`: the counter is not read for this unit (inactive units and units beyond the cap).
    restarts: Option<Reading<u64>>,
}

/// A running control action.
struct PendingRun {
    action: ServiceAction,
}

fn active_color(a: &ActiveState, t: &Tokens) -> egui::Color32 {
    match a {
        ActiveState::Active => t.ok,
        ActiveState::Failed => t.crit,
        ActiveState::Activating | ActiveState::Deactivating | ActiveState::Reloading | ActiveState::Maintenance => {
            t.warn
        }
        ActiveState::Inactive => t.text_dim,
        ActiveState::Other(_) => t.text_faint,
    }
}

fn active_name(a: &ActiveState) -> String {
    match a {
        ActiveState::Active => "active".into(),
        ActiveState::Reloading => "reloading".into(),
        ActiveState::Inactive => "inactive".into(),
        ActiveState::Failed => "failed".into(),
        ActiveState::Activating => "activating".into(),
        ActiveState::Deactivating => "deactivating".into(),
        ActiveState::Maintenance => "maintenance".into(),
        ActiveState::Other(s) => sanitize_inline(s, 24),
    }
}

fn startup_name(s: &StartupState) -> String {
    match s {
        StartupState::Enabled => "enabled".into(),
        StartupState::EnabledRuntime => "enabled (runtime)".into(),
        StartupState::Disabled => "disabled".into(),
        StartupState::Static => "static".into(),
        StartupState::Masked => "masked".into(),
        StartupState::Indirect => "indirect".into(),
        StartupState::Generated => "generated".into(),
        StartupState::Transient => "transient".into(),
        StartupState::Alias => "alias".into(),
        StartupState::Other(s) => sanitize_inline(s, 24),
    }
}

fn load_name(l: &LoadState) -> String {
    match l {
        LoadState::Loaded => "loaded".into(),
        LoadState::NotFound => "not found".into(),
        LoadState::Masked => "masked".into(),
        LoadState::Error => "load error".into(),
        LoadState::Other(s) => sanitize_inline(s, 24),
    }
}

fn is_running(u: &ServiceUnit) -> bool {
    matches!(u.active.value(), Some(ActiveState::Active)) && u.sub.value().is_some_and(|s| s == "running")
}

fn badge_for(failed: usize) -> Option<Badge> {
    u32::try_from(failed).ok().filter(|n| *n > 0).map(Badge::Count)
}

fn is_failed(u: &ServiceUnit) -> bool {
    matches!(u.active.value(), Some(ActiveState::Failed))
}

fn is_enabled(u: &ServiceUnit) -> bool {
    matches!(u.startup.value(), Some(StartupState::Enabled | StartupState::EnabledRuntime))
}

fn is_up(u: &ServiceUnit) -> bool {
    matches!(u.active.value(), Some(ActiveState::Active | ActiveState::Reloading | ActiveState::Activating))
}

/// Draws a reading of a state enum in its own colour, or the data state.
fn state_cell<T>(
    ui: &mut Ui,
    r: &Reading<T>,
    thing: &str,
    text: impl Fn(&T) -> String,
    color: impl Fn(&T, &Tokens) -> egui::Color32,
    dot: bool,
) {
    let t = theme::current(ui.ctx()).tokens;
    match r {
        Reading::Value(v) => {
            let c = color(v, &t);
            if dot {
                glyph(ui, Glyph::Dot, c, 9.0);
            }
            ui.label(RichText::new(text(v)).color(c));
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing(thing)));
        }
    }
}

/// Table cells cut their text with an ellipsis (and a tooltip) instead of wrapping or running on.
fn cut(ui: &mut Ui) {
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

/// The whole row in words, for the tooltip of the unit name: nothing is lost when a column is left out.
fn row_tooltip(r: &Row) -> String {
    let hints = StateHints::default();
    let state = |m: &Missing| describe_missing(m, &hints).words;
    let word = |v: Result<String, &Missing>| v.unwrap_or_else(state);
    fn read<T>(r: &Reading<T>, f: impl Fn(&T) -> String) -> Result<String, &Missing> {
        match r {
            Reading::Value(v) => Ok(f(v)),
            Reading::Unavailable(m) => Err(m),
        }
    }
    let restarts = match &r.restarts {
        Some(x) => word(read(x, u64::to_string)),
        None => format!("{} ({RESTARTS_READ_FOR})", state(&Missing::not_sampled())),
    };
    format!(
        "{}\n{}\nActive: {} \u{b7} Startup: {}\nMemory: {} \u{b7} CPU time: {} \u{b7} Restarts: {restarts}",
        sanitize_inline(&r.unit.name, 100),
        sanitize_inline(&r.unit.description, 160),
        word(read(&r.unit.active, active_name)),
        word(read(&r.unit.startup, startup_name)),
        word(read(&r.memory, |v| format_bytes(*v as f64))),
        word(read(&r.cpu_ns, |v| format_seconds(*v as f64 / 1e9))),
    )
}

/// Which units the list reads a restart counter for.
const RESTARTS_READ_FOR: &str = "read for active and failed services only";

/// A cell of a number column: the value, or the sign of the data state alone. Most units are not running, and the
/// words in every row would drown the numbers; they are in the tooltip and in the accessible name.
fn number_cell<T>(ui: &mut Ui, r: &Reading<T>, thing: &str, fmt: impl FnOnce(&T) -> String) {
    cut(ui);
    let hints = StateHints::thing(thing);
    match r {
        Reading::Value(_) => {
            reading_label(ui, r, &hints, fmt);
        }
        Reading::Unavailable(m) => {
            let st = describe_missing(m, &hints);
            sign_only(ui, &st, &st.tooltip);
        }
    }
}

fn sign_only(ui: &mut Ui, st: &StateText, tooltip: &str) {
    let color = st.state.color(&theme::current(ui.ctx()).tokens);
    let sign = glyph(ui, st.state.glyph(), color, 12.0);
    let enabled = ui.is_enabled();
    sign.widget_info(|| WidgetInfo::labeled(Role::Label, enabled, &st.words));
    sign.on_hover_text(format!("{}\n{tooltip}", st.words));
}

fn memory_cell(ui: &mut Ui, r: &Row) {
    number_cell(ui, &r.memory, "running processes for this unit", |v| format_bytes(*v as f64));
}

fn cpu_cell(ui: &mut Ui, r: &Row) {
    number_cell(ui, &r.cpu_ns, "running processes for this unit", |v| format_seconds(*v as f64 / 1e9));
}

fn restarts_cell(ui: &mut Ui, r: &Row) {
    match &r.restarts {
        Some(rd) => number_cell(ui, rd, "restart counter", |v| v.to_string()),
        None => sign_only(
            ui,
            &describe_missing(&Missing::not_sampled(), &StateHints::default()),
            &format!("Restart counters are {RESTARTS_READ_FOR}. Select the unit to read its own."),
        ),
    }
}

/// Orders two units by name as a reader looks for them: upper and lower case together.
fn by_name(a: &ServiceUnit, b: &ServiceUnit) -> std::cmp::Ordering {
    let lower = |u: &'_ ServiceUnit| u.name.to_lowercase();
    lower(a).cmp(&lower(b)).then_with(|| a.name.cmp(&b.name))
}

fn columns() -> Vec<Column<Row>> {
    fn cmp_reading(a: &Reading<u64>, b: &Reading<u64>) -> std::cmp::Ordering {
        a.value().cmp(&b.value())
    }
    vec![
        Column {
            title: "Unit",
            width: 200.0,
            cmp: Some(|a: &Row, b: &Row| by_name(&a.unit, &b.unit)),
            cell: |ui: &mut Ui, r: &Row| {
                let t = theme::current(ui.ctx()).tokens;
                ui.add(egui::Label::new(RichText::new(sanitize_inline(&r.unit.name, 60)).color(t.text)).truncate())
                    .on_hover_ui(|ui| {
                        ui.label(row_tooltip(r));
                    });
            },
            right: false,
        },
        Column {
            title: "Active",
            width: 100.0,
            cmp: Some(|a: &Row, b: &Row| {
                a.unit.active.value().map(active_name).cmp(&b.unit.active.value().map(active_name))
            }),
            cell: |ui: &mut Ui, r: &Row| {
                cut(ui);
                state_cell(ui, &r.unit.active, "unit state", active_name, active_color, true);
            },
            right: false,
        },
        Column {
            title: "Startup",
            width: 108.0,
            cmp: Some(|a: &Row, b: &Row| {
                a.unit.startup.value().map(startup_name).cmp(&b.unit.startup.value().map(startup_name))
            }),
            cell: |ui: &mut Ui, r: &Row| {
                cut(ui);
                state_cell(
                    ui,
                    &r.unit.startup,
                    "startup state",
                    startup_name,
                    |s, t| match s {
                        StartupState::Enabled | StartupState::EnabledRuntime => t.text,
                        StartupState::Masked => t.warn,
                        _ => t.text_dim,
                    },
                    false,
                );
            },
            right: false,
        },
        Column {
            title: "Memory",
            width: 88.0,
            cmp: Some(|a: &Row, b: &Row| cmp_reading(&a.memory, &b.memory)),
            cell: memory_cell,
            right: true,
        },
        Column {
            title: "CPU time",
            width: 92.0,
            cmp: Some(|a: &Row, b: &Row| cmp_reading(&a.cpu_ns, &b.cpu_ns)),
            cell: cpu_cell,
            right: true,
        },
        Column {
            title: "Restarts",
            width: 80.0,
            cmp: Some(|a: &Row, b: &Row| {
                let v = |r: &Row| r.restarts.as_ref().and_then(|x| x.value().copied());
                v(a).cmp(&v(b))
            }),
            cell: restarts_cell,
            right: true,
        },
        Column {
            title: "Description",
            width: 150.0,
            cmp: Some(|a: &Row, b: &Row| a.unit.description.cmp(&b.unit.description)),
            cell: |ui: &mut Ui, r: &Row| {
                let t = theme::current(ui.ctx()).tokens;
                ui.add(
                    egui::Label::new(RichText::new(sanitize_inline(&r.unit.description, 80)).color(t.text_dim))
                        .truncate(),
                );
            },
            right: false,
        },
    ]
}

/// The Services view.
pub struct ServicesView {
    badge_probe: super::BadgeProbe,
    backend: Option<Arc<dyn ServicesBackend>>,
    scope: ServiceScope,
    search: String,
    only_failed: bool,
    only_running: bool,
    only_enabled: bool,
    list: Async<ListResult>,
    list_at: Option<f64>,
    extras: Async<Extras>,
    extras_for: Option<ServiceScope>,
    units: Vec<ServiceUnit>,
    init: Option<InitSystem>,
    list_error: Option<Missing>,
    /// `units` is a list that was read (for `scope`): only then do its counts mean anything.
    listed: bool,
    table: VirtualTable<Row>,
    tstate: TableState,
    rows_dirty: bool,
    shown_count: usize,
    /// The first unit to look at was chosen, once for each scope that is opened.
    auto_selected: bool,
    /// The view chose the selected unit itself, or none: scroll the list to it, or to its top, once its rows are
    /// there.
    reveal_wanted: bool,
    /// An evidence link asked for one unit: show its details in the narrow layout too.
    open_wanted: bool,
    /// The user changed the search or a filter: the narrow layout goes back to the list, which is what
    /// changed.
    to_list: bool,
    selected: Option<String>,
    detail: Async<UnitInfo>,
    detail_for: Option<(ServiceScope, String)>,
    action: Async<(ServiceAction, ActionOutcome)>,
    pending: Option<PendingRun>,
    running_action: Option<ServiceAction>,
    last_outcome: Option<(String, Result<ActionOutcome, String>)>,
}

impl std::fmt::Debug for ServicesView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServicesView")
            .field("scope", &self.scope)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl Default for ServicesView {
    fn default() -> Self {
        Self {
            badge_probe: super::BadgeProbe::default(),
            backend: None,
            scope: ServiceScope::System,
            search: String::new(),
            only_failed: false,
            only_running: false,
            only_enabled: false,
            list: Async::default(),
            list_at: None,
            extras: Async::default(),
            extras_for: None,
            units: Vec::new(),
            init: None,
            list_error: None,
            listed: false,
            table: VirtualTable::new(columns(), |r: &Row| String::new() + &r.unit.name)
                .with_row_name(|r: &Row| r.unit.name.clone())
                .with_priorities(&[u8::MAX, u8::MAX, 4, 3, 1, 5, 2])
                .with_max_widths(&[340.0, 130.0, 140.0, 110.0, 110.0, 90.0, 900.0]),
            tstate: TableState::default(),
            rows_dirty: false,
            shown_count: 0,
            auto_selected: false,
            reveal_wanted: false,
            open_wanted: false,
            to_list: false,
            selected: None,
            detail: Async::default(),
            detail_for: None,
            action: Async::default(),
            pending: None,
            running_action: None,
            last_outcome: None,
        }
    }
}

impl ServicesView {
    /// A view over a specific backend (tests choose scenarios through the `demo_*` constructors).
    fn with_backend(b: Arc<dyn ServicesBackend>) -> Self {
        Self { backend: Some(b), ..Self::default() }
    }

    /// A view on the synthetic demo machine (what `--demo` shows).
    #[must_use]
    pub fn demo() -> Self {
        Self::with_backend(Arc::new(demo::backend(hypsicare_core::Timestamp::now().wall_ms)))
    }

    /// A demo view whose service manager is not systemd (the explanation state).
    #[must_use]
    pub fn demo_non_systemd() -> Self {
        Self::with_backend(Arc::new(ManagerBackend::synthetic(Box::new(
            hypsicare_sysmgmt::services::UnsupportedManager::new(
                "no supported init system was detected (systemd, OpenRC, runit and s6 are recognised)",
            ),
        ))))
    }

    /// A demo view whose listing fails (systemctl missing).
    #[must_use]
    pub fn demo_list_error() -> Self {
        Self::with_backend(Arc::new(ManagerBackend::synthetic(Box::new(
            hypsicare_sysmgmt::services::FakeServiceManager::new()
                .with_list_error(Missing::service_absent("systemctl")),
        ))))
    }

    /// A demo view with a systemd that has no units at all.
    #[must_use]
    pub fn demo_empty() -> Self {
        Self::with_backend(Arc::new(ManagerBackend::synthetic(Box::new(
            hypsicare_sysmgmt::services::FakeServiceManager::new(),
        ))))
    }

    /// The commands a demo backend recorded as executed (always empty on the real system).
    #[must_use]
    pub fn executed_commands(&self) -> Vec<String> {
        self.backend.as_ref().map(|b| b.executed()).unwrap_or_default()
    }

    /// The unit selected in the table.
    #[must_use]
    pub fn selected_unit(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    fn backend(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn ServicesBackend> {
        if let Some(b) = &self.backend {
            return Arc::clone(b);
        }
        let b: Arc<dyn ServicesBackend> =
            if ctx.state.synthetic { Arc::new(demo::backend(ctx.now_ms())) } else { Arc::new(ManagerBackend::real()) };
        self.backend = Some(Arc::clone(&b));
        b
    }

    fn start_list(&mut self, ctx: &mut ViewCtx<'_>) {
        self.start_list_anew(ctx, false);
    }

    /// The user asks for the list: one that could not be read makes room for the word that it is read again.
    fn retry(&mut self, ctx: &mut ViewCtx<'_>) {
        if !self.listed {
            self.list_error = None;
        }
        self.start_list_anew(ctx, true);
    }

    /// Reads the unit list; `anew` also what the service manager is otherwise asked for less often.
    fn start_list_anew(&mut self, ctx: &mut ViewCtx<'_>, anew: bool) {
        let be = self.backend(ctx);
        let scope = self.scope;
        self.badge_probe.yield_to_view();
        self.list.start(&ctx.services.jobs, "services-list", move |_| {
            if anew {
                be.forget();
            }
            Ok(ListResult { scope, init: be.init_system(), units: be.list(scope) })
        });
    }

    fn start_extras(&mut self, ctx: &mut ViewCtx<'_>) {
        let be = self.backend(ctx);
        let scope = self.scope;
        let up: Vec<&ServiceUnit> =
            self.units.iter().filter(|u| u.unit_type == "service" && (is_up(u) || is_failed(u))).collect();
        let res_names: Vec<String> = up.iter().take(EXTRAS_RESOURCE_CAP).map(|u| u.name.clone()).collect();
        let restart_names: Vec<String> = up.iter().take(EXTRAS_RESTART_CAP).map(|u| u.name.clone()).collect();
        self.extras_for = Some(scope);
        self.extras.start(&ctx.services.jobs, "services-extras", move |cancel| {
            let mut ex = Extras { asked: res_names.clone(), ..Extras::default() };
            match be.resources(scope, &res_names) {
                Reading::Value(v) => ex.resources = v.into_iter().collect(),
                Reading::Unavailable(m) => ex.resources_error = Some(m),
            }
            for n in &restart_names {
                if cancel.is_cancelled() {
                    break;
                }
                let r = be.details(scope, n).map(|d| d.restarts.clone());
                let r = match r {
                    Reading::Value(x) => x,
                    Reading::Unavailable(m) => Reading::Unavailable(m),
                };
                ex.restarts.insert(n.clone(), r);
            }
            Ok(ex)
        });
    }

    fn start_detail(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(name) = self.selected.clone() else { return };
        let be = self.backend(ctx);
        let scope = self.scope;
        self.detail_for = Some((scope, name.clone()));
        self.detail.start(&ctx.services.jobs, "services-detail", move |cancel| {
            Ok(UnitInfo {
                details: be.details(scope, &name),
                history: be.history(scope, &name, cancel),
                logs: be.logs(scope, &name, cancel),
                name,
            })
        });
    }

    fn select(&mut self, ctx: &mut ViewCtx<'_>, name: Option<String>) {
        if self.selected == name {
            return;
        }
        self.selected = name;
        self.detail.clear();
        self.last_outcome = None;
        if self.selected.is_some() {
            self.start_detail(ctx);
        }
        self.sync_selection_index();
    }

    /// An evidence link to a unit ([`EvidenceTarget::Unit`]): search for it with every filter off and select
    /// it, so it is on screen whatever state it is in.
    fn take_focus(&mut self, ctx: &mut ViewCtx<'_>) {
        if matches!(ctx.state.focus, Some(EvidenceTarget::Unit(_)))
            && let Some(EvidenceTarget::Unit(name)) = ctx.state.focus.take()
        {
            self.search = name.clone();
            self.only_failed = false;
            self.only_running = false;
            self.only_enabled = false;
            self.selected = Some(name);
            self.auto_selected = true;
            self.open_wanted = true;
            self.rows_dirty = true;
            self.detail.clear();
        }
    }

    fn sync_selection_index(&mut self) {
        self.tstate.selected = self
            .selected
            .as_ref()
            .and_then(|n| (0..self.table.len()).find(|&i| self.table.row(i).is_some_and(|r| &r.unit.name == n)));
    }

    fn build_rows(&mut self) {
        let q = self.search.trim().to_lowercase();
        let extras = self.extras.value();
        let rows: Vec<Row> = self
            .units
            .iter()
            .filter(|u| {
                (!self.only_failed || is_failed(u))
                    && (!self.only_running || is_running(u))
                    && (!self.only_enabled || is_enabled(u))
            })
            .filter(|u| q.is_empty() || u.name.to_lowercase().contains(&q) || u.description.to_lowercase().contains(&q))
            .map(|u| row_for(u, extras, self.extras.is_loading()))
            .collect();
        self.shown_count = rows.len();
        self.table.set_rows(rows);
        self.rows_dirty = false;
        self.sync_selection_index();
        if !self.table.is_empty() && std::mem::take(&mut self.reveal_wanted) {
            self.table.reveal(self.tstate.selected.unwrap_or(0));
        }
    }

    fn badge(&mut self, ctx: &mut ViewCtx<'_>) {
        // a list that could not be read says nothing about failed units: the badge stays as it was
        if self.scope != ServiceScope::System || self.init.is_none() || self.list_error.is_some() {
            return;
        }
        let failed = self.units.iter().filter(|u| is_failed(u)).count();
        ctx.state.set_badge(ViewId::Services, badge_for(failed));
        self.badge_probe.answered(super::BADGE_SERVICES);
    }

    fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.list.poll() {
            match self.list.value().cloned() {
                Some(r) if r.scope == self.scope => {
                    self.init = Some(r.init);
                    match r.units {
                        Reading::Value(mut v) => {
                            v.sort_by(by_name);
                            self.units = v;
                            self.listed = true;
                            self.list_error = None;
                        }
                        Reading::Unavailable(m) => {
                            self.units.clear();
                            self.listed = false;
                            self.list_error = Some(m);
                        }
                    }
                    self.rows_dirty = true;
                    self.badge(ctx);
                    if self.listed && !self.auto_selected && self.selected.is_none() {
                        // land on the problem: the first failed unit, or else the top of the list
                        self.auto_selected = true;
                        self.reveal_wanted = true;
                        let first_failed = self.units.iter().find(|u| is_failed(u)).map(|u| u.name.clone());
                        self.select(ctx, first_failed);
                    }
                    if self.list_error.is_none() && r.init == InitSystem::Systemd {
                        self.start_extras(ctx);
                    }
                }
                _ => {}
            }
            if let Some(e) = self.list.error() {
                self.list_error = Some(e.clone());
                self.listed = false;
            }
        }
        if self.extras.poll() {
            self.rows_dirty = true;
        }
        if self.detail.poll() {
            // keep only the answer for the unit still selected
            if let Some(v) = self.detail.value()
                && Some(&v.name) != self.selected.as_ref()
            {
                self.detail.clear();
            }
        }
        if self.action.poll() {
            let outcome = match self.action.value() {
                Some((a, o)) => Some((a.proposed.display_command(), Ok(o.clone()))),
                None => self.action.error().map(|e| {
                    (
                        self.running_action.as_ref().map(|a| a.proposed.display_command()).unwrap_or_default(),
                        Err(e.to_string()),
                    )
                }),
            };
            self.running_action = None;
            if let Some((cmd, res)) = outcome {
                match &res {
                    Ok(o) if o.success => ctx.toast_ok(format!("Done: {cmd}")),
                    Ok(o) => ctx.toast_error(format!("{cmd} failed: {}", sanitize_inline(&outcome_text(o), 160))),
                    Err(e) => ctx.toast_error(format!("{cmd} could not run: {}", sanitize_inline(e, 160))),
                }
                self.last_outcome = Some((cmd, res));
            }
            self.action.clear();
            self.start_list(ctx);
            self.start_detail(ctx);
        }
        if self.pending.is_some()
            && let Some(answer) = ctx.confirmed("services-action")
        {
            let p = self.pending.take();
            if answer && let Some(p) = p {
                let be = self.backend(ctx);
                let action = p.action.clone();
                self.running_action = Some(p.action);
                self.action.start(&ctx.services.slow_jobs, "services-action", move |cancel| {
                    be.execute(&action, cancel).map(|o| (action.clone(), o)).map_err(|e| Missing::error(e.to_string()))
                });
            }
        }
        if self.rows_dirty {
            self.build_rows();
        }
    }

    fn request_action(&mut self, ctx: &mut ViewCtx<'_>, unit: &str, op: ServiceOp, now: bool) {
        let be = self.backend(ctx);
        let req = ServiceRequest { scope: self.scope, unit: unit.to_string(), op, now };
        match be.plan(&req) {
            Ok(action) => {
                let (title, label) = op_texts(op, unit, now);
                let mut summary = action.proposed.description.clone();
                if op == ServiceOp::Stop || op == ServiceOp::Disable {
                    summary.push_str(" Anything that depends on this unit may stop working.");
                }
                ctx.confirm(ConfirmRequest {
                    id: "services-action".into(),
                    title,
                    summary,
                    command: Some(action.proposed.display_command()),
                    password: if action.proposed.requires_privilege {
                        PasswordPrompt::Polkit
                    } else {
                        PasswordPrompt::None
                    },
                    confirm_label: label,
                    destructive: matches!(op, ServiceOp::Stop | ServiceOp::Disable),
                });
                self.pending = Some(PendingRun { action });
            }
            Err(e) => ctx.toast_error(format!("Cannot plan the action: {e}")),
        }
    }

    // ---- drawing -----------------------------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let found = match self.init {
            Some(i) if self.listed => {
                let failed = match self.units.iter().filter(|u| is_failed(u)).count() {
                    0 => String::new(),
                    n => format!(" \u{b7} {n} failed"),
                };
                format!("{} \u{b7} {}{failed}", i.name(), count_word(self.units.len(), "unit", "units"))
            }
            Some(i) => i.name().to_string(),
            None if self.list_error.is_some() => "the service manager could not be asked".into(),
            None => "looking for the service manager\u{2026}".into(),
        };
        let sub = format!("Programs that run in the background \u{b7} {found}");
        page_header(ui, &t, "Services", &sub, |ui| {
            ui.label(RichText::new("Scope").color(t.text_dim).size(theme::SIZE_CAPTION));
            for (s, name, tip) in [
                (ServiceScope::System, "System", "Services of the whole machine"),
                (ServiceScope::User, "User", "Services of your own user account"),
            ] {
                if crate::widgets::selectable_label(ui, self.scope == s, name).on_hover_text(tip).clicked()
                    && self.scope != s
                {
                    self.scope = s;
                    self.units.clear();
                    self.listed = false;
                    self.list_error = None;
                    self.extras.clear();
                    self.auto_selected = false;
                    self.selected = None;
                    self.detail.clear();
                    self.rows_dirty = true;
                    self.start_list(ctx);
                }
            }
            refresh_spinner(ui, self.listed && (self.list.is_loading() || self.extras.is_loading()));
            if ui.button("Refresh").on_hover_text("Reads the unit list again").clicked() {
                self.retry(ctx);
            }
        });
    }

    fn filters(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        let listed = self.listed;
        let count = |f: fn(&ServiceUnit) -> bool| listed.then(|| self.units.iter().filter(|u| f(u)).count());
        let (n_failed, n_running, n_enabled) = (count(is_failed), count(is_running), count(is_enabled));
        ui.horizontal_wrapped(|ui| {
            let width = ui.available_width().min(200.0);
            let r = ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search units").desired_width(width));
            if ctx.state.focus_search {
                r.request_focus();
            }
            if r.changed() {
                self.rows_dirty = true;
                self.to_list = true;
            }
            ui.add_space(8.0);
            for (label, on, count, tip) in [
                ("Failed", &mut self.only_failed, n_failed, "Show only units that failed"),
                ("Running", &mut self.only_running, n_running, "Show only units that are running now"),
                ("Enabled", &mut self.only_enabled, n_enabled, "Show only units that start at boot"),
            ] {
                let r = ui.add_enabled(listed, toggle_button(&t, label, *on, count));
                if r.on_hover_text(tip).on_disabled_hover_text("The unit list has not been read").clicked() {
                    *on = !*on;
                    self.rows_dirty = true;
                    self.to_list = true;
                }
            }
            if self.only_failed || self.only_running || self.only_enabled || !self.search.is_empty() {
                // a list without a match has the same button under its sentence
                if !(listed && self.table.is_empty()) && ui.button("Clear filters").clicked() {
                    self.clear_filters();
                }
                if listed {
                    caption(ui, format!("showing {} of {}", self.shown_count, self.units.len()));
                }
            }
        });
    }

    fn clear_filters(&mut self) {
        self.only_failed = false;
        self.only_running = false;
        self.only_enabled = false;
        self.search.clear();
        self.rows_dirty = true;
        self.to_list = true;
    }

    fn explanation(&self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        let init = self.init.unwrap_or(InitSystem::Unknown);
        notice(ui, t.info, |ui| {
            section_heading(ui, "systemd was not found on this machine");
            let found = match init {
                InitSystem::OpenRc | InitSystem::Runit | InitSystem::S6 => {
                    format!("The init system looks like {}.", init.name())
                }
                _ => "No supported init system was recognised (systemd, OpenRC, runit and s6 are looked for)."
                    .to_string(),
            };
            ui.label(found);
            ui.add_space(theme::SPACE);
            kv_text(
                ui,
                &t,
                "Available",
                "a read-only list of services, where the init system keeps them on disk.",
                200,
            );
            kv_text(
                ui,
                &t,
                "Not available",
                "dependencies, restart counters, per-unit logs, and Start, Stop, Restart, Enable and Disable. Hypsicare controls services through systemctl only.",
                260,
            );
            if let Some(m) = &self.list_error {
                ui.add_space(theme::SPACE);
                state_label(ui, &describe_missing(m, &StateHints::thing("service list")));
                if !m.detail.is_empty() {
                    caption(ui, sanitize_inline(&m.detail, 200));
                }
            }
        });
    }

    /// Draws the list. Returns `true` when the user clicked a row.
    fn table_area(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        if !self.listed && self.list_error.is_none() {
            ui.add_space(16.0);
            crate::widgets::loading(ui, "Reading the unit list\u{2026}");
            return false;
        }
        if let Some(m) = &self.list_error
            && self.init.is_none_or(|i| i == InitSystem::Systemd)
        {
            ui.add_space(8.0);
            state_label(
                ui,
                &describe_missing(
                    m,
                    &StateHints {
                        tool: Some("systemctl"),
                        package: Some("systemd"),
                        ..StateHints::thing("service list")
                    },
                ),
            );
            if !m.detail.is_empty() {
                caption(ui, sanitize_inline(&m.detail, 240));
            }
            if ui.button("Try again").clicked() {
                self.retry(ctx);
            }
            return false;
        }
        if !self.listed {
            // the explanation above the list says why there is none
            return false;
        }
        if self.units.is_empty() {
            ui.add_space(8.0);
            caption(ui, "The service manager lists no units in this scope.");
            caption(ui, "Choose the other scope above, or press Refresh.");
            return false;
        }
        if self.table.is_empty() {
            ui.add_space(8.0);
            ui.label("No unit matches the search and filters.");
            if ui.button("Clear search and filters").clicked() {
                self.clear_filters();
            }
            return false;
        }
        if let Some(ex) = self.extras.value()
            && let Some(m) = &ex.resources_error
        {
            ui.horizontal_wrapped(|ui| {
                state_label(ui, &describe_missing(m, &StateHints::thing("resource accounting")));
                caption(ui, "Memory and CPU columns are unavailable.");
            });
        }
        // text in a cell must not swallow the click that selects its row
        let r = ui
            .scope(|ui| {
                ui.style_mut().interaction.selectable_labels = false;
                self.table.show(ui, "services-table", &mut self.tstate)
            })
            .inner;
        if let Some(i) = r.clicked {
            let name = self.table.row(i).map(|r| r.unit.name.clone());
            self.select(ctx, name);
        }
        r.clicked.is_some()
    }

    fn detail_panel(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let Some(name) = self.selected.clone() else {
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new("Select a unit to see its dependencies, restarts and log.")
                        .size(theme::SIZE_CAPTION)
                        .color(t.text_faint),
                )
                .wrap(),
            );
            return;
        };
        let unit = self.units.iter().find(|u| u.name == name).cloned();
        let control = self.init == Some(InitSystem::Systemd);
        let hidden = unit.is_some() && self.tstate.selected.is_none();
        egui::ScrollArea::vertical().id_salt("services-detail").auto_shrink([false, false]).show(ui, |ui| {
            if hidden {
                hidden_note(ui);
            }
            ui.add(
                egui::Label::new(RichText::new(sanitize_inline(&name, 80)).text_style(theme::section_style())).wrap(),
            );
            if let Some(u) = &unit {
                ui.add(egui::Label::new(RichText::new(sanitize_inline(&u.description, 160)).color(t.text_dim)).wrap());
                ui.add_space(theme::SPACE);
                unit_facts(ui, &t, u);
            }
            ui.add_space(theme::SPACE * 2.0);
            self.action_buttons(ui, ctx, &name, unit.as_ref(), control);
            ui.add_space(theme::SPACE);
            match self.detail.value() {
                Some(info) if info.name == name => {
                    let info = info.clone();
                    self.detail_body(ui, ctx, &info);
                }
                _ => {
                    if self.detail.is_loading() {
                        crate::widgets::loading(ui, "Reading the unit\u{2026}");
                    } else if let Some(e) = self.detail.error() {
                        state_label(ui, &describe_missing(e, &StateHints::thing("unit details")));
                    }
                }
            }
        });
    }

    fn action_buttons(
        &mut self,
        ui: &mut Ui,
        ctx: &mut ViewCtx<'_>,
        name: &str,
        unit: Option<&ServiceUnit>,
        control: bool,
    ) {
        let t = ctx.tokens();
        let up = unit.is_some_and(is_up);
        let failed = unit.is_some_and(is_failed);
        let enabled = unit.is_some_and(is_enabled);
        let startup_known = unit.is_some_and(|u| u.startup.is_value());
        let masked = unit.is_some_and(|u| matches!(u.startup.value(), Some(StartupState::Masked)));
        let busy = self.action.is_loading() || self.pending.is_some();
        let mut fire: Option<ServiceOp> = None;
        for (group, ops) in [
            (
                "Now",
                [
                    Some((
                        ServiceOp::Start,
                        "Start",
                        !up && !masked,
                        if masked { "The unit is masked" } else { "The unit is already running" },
                    )),
                    Some((ServiceOp::Stop, "Stop", up, "The unit is not running")),
                    Some((ServiceOp::Restart, "Restart", !masked, "The unit is masked")),
                ],
            ),
            (
                "At boot",
                [
                    Some((
                        ServiceOp::Enable,
                        "Enable",
                        !enabled && !masked,
                        if masked { "The unit is masked" } else { "Already enabled at boot" },
                    )),
                    Some((ServiceOp::Disable, "Disable", enabled || !startup_known, "Not enabled at boot")),
                    None,
                ],
            ),
        ] {
            ui.horizontal_wrapped(|ui| {
                let w = 48.0;
                let (r, _) = ui.allocate_exact_size(egui::vec2(w, ui.spacing().interact_size.y), egui::Sense::hover());
                ui.painter().text(
                    r.left_center(),
                    egui::Align2::LEFT_CENTER,
                    group,
                    egui::FontId::proportional(theme::SIZE_CAPTION),
                    t.text_dim,
                );
                for (op, label, ok, why) in ops.into_iter().flatten() {
                    // what to do instead about a unit that keeps failing
                    let why = if op == ServiceOp::Stop && failed && enabled {
                        "The unit is not running; to stop it failing again at each start, use Disable under \"At boot\""
                    } else {
                        why
                    };
                    let enabled_btn = control && ok && !busy;
                    let r = ui.add_enabled(enabled_btn, egui::Button::new(label));
                    let r = if !control {
                        r.on_disabled_hover_text("Service control needs systemd")
                    } else if !ok {
                        r.on_disabled_hover_text(why)
                    } else if busy {
                        r.on_disabled_hover_text("Another action is in progress")
                    } else {
                        r.on_hover_text(match (self.scope, op) {
                            (ServiceScope::System, _) => {
                                "Shows the exact command first. A system password prompt follows."
                            }
                            (ServiceScope::User, _) => {
                                "Shows the exact command first. Your own user manager, no password needed."
                            }
                        })
                    };
                    if r.clicked() {
                        fire = Some(op);
                    }
                }
            });
        }
        let note = match (control, self.scope) {
            (false, _) => "Start, Stop, Restart, Enable and Disable need systemd.",
            (true, ServiceScope::System) => {
                "Each action asks for confirmation, then systemd asks polkit for your password. Hypsicare never sees it."
            }
            (true, ServiceScope::User) => {
                "Each action asks for confirmation. Your user manager runs it; no password is needed."
            }
        };
        caption(ui, note);
        if let Some(op) = fire {
            self.request_action(ctx, name, op, false);
        }
        if self.action.is_loading() {
            ui.horizontal(|ui| {
                crate::widgets::spinner(ui);
                caption(ui, "Running the command\u{2026}");
            });
        }
        if let Some((cmd, res)) = &self.last_outcome {
            match res {
                Ok(o) if o.success => {
                    ui.label(RichText::new(format!("Done: {}", sanitize_inline(cmd, 100))).color(t.ok));
                }
                Ok(o) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Failed: {}", sanitize_inline(&outcome_text(o), 200))).color(t.crit),
                        )
                        .wrap(),
                    );
                }
                Err(e) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Could not run: {}", sanitize_inline(e, 200))).color(t.crit),
                        )
                        .wrap(),
                    );
                }
            }
        }
    }

    fn detail_body(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, info: &UnitInfo) {
        let t = ctx.tokens();
        match &info.details {
            Reading::Value(d) => {
                ui.add_space(theme::SPACE);
                if let Some(p) = &d.fragment_path {
                    kv_text(ui, &t, "Unit file", p, 120);
                }
                if let Some(p) = d.main_pid {
                    kv_text(ui, &t, "Main PID", &p.to_string(), 12);
                }
                if let Some(r) = &d.result {
                    kv(ui, &t, "Last result", |ui| {
                        let c = if r == "success" { t.ok } else { t.warn };
                        ui.label(RichText::new(sanitize_inline(r, 40)).color(c));
                    });
                }
                kv(ui, &t, "Restarts", |ui| {
                    reading_label(ui, &d.restarts, &StateHints::thing("restart counter"), |v| v.to_string());
                });
                kv(ui, &t, "Memory", |ui| {
                    reading_label(ui, &d.resources.memory_bytes, &StateHints::thing("memory accounting"), |v| {
                        format_bytes(*v as f64)
                    });
                });
                kv(ui, &t, "CPU time", |ui| {
                    reading_label(ui, &d.resources.cpu_nsec, &StateHints::thing("CPU accounting"), |v| {
                        format_seconds(*v as f64 / 1e9)
                    });
                });
                kv(ui, &t, "Tasks", |ui| {
                    reading_label(ui, &d.resources.tasks, &StateHints::thing("task accounting"), |v| v.to_string());
                });
                ui.add_space(theme::SPACE);
                egui::CollapsingHeader::new(RichText::new("Dependencies").strong())
                    .id_salt("svc-deps")
                    .default_open(true)
                    .show(ui, |ui| {
                        let mut any = false;
                        // lines of words, not of controls
                        ui.spacing_mut().interact_size.y = theme::SIZE_BODY + theme::SPACE;
                        ui.spacing_mut().item_spacing.y = theme::SPACE;
                        for (label, list) in [
                            ("Requires", &d.requires),
                            ("Wants", &d.wants),
                            ("After", &d.after),
                            ("Before", &d.before),
                            ("Conflicts", &d.conflicts),
                            ("Required by", &d.required_by),
                            ("Wanted by", &d.wanted_by),
                        ] {
                            if list.is_empty() {
                                continue;
                            }
                            any = true;
                            ui.label(RichText::new(label).color(t.text_faint).size(theme::SIZE_CAPTION));
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().button_padding.y = 0.0;
                                for n in list.iter().take(24) {
                                    let known = self.units.iter().any(|u| &u.name == n);
                                    let text = RichText::new(sanitize_inline(n, 48))
                                        .monospace()
                                        .size(theme::SIZE_CAPTION + 0.5);
                                    if known {
                                        if ui
                                            .add(egui::Button::new(text.color(t.accent_2)).frame(false))
                                            .on_hover_text("Select this unit")
                                            .clicked()
                                        {
                                            self.select(ctx, Some(n.clone()));
                                        }
                                    } else {
                                        ui.label(text.color(t.text_dim));
                                    }
                                }
                                if list.len() > 24 {
                                    caption(ui, format!("and {} more", list.len() - 24));
                                }
                            });
                        }
                        if !any {
                            caption(ui, "The unit declares no dependencies.");
                        }
                    });
            }
            Reading::Unavailable(m) => {
                state_label(ui, &describe_missing(m, &StateHints::thing("unit details")));
                if !m.detail.is_empty() {
                    caption(ui, sanitize_inline(&m.detail, 160));
                }
            }
        }
        egui::CollapsingHeader::new(RichText::new("Restart history").strong())
            .id_salt("svc-history")
            .default_open(true)
            .show(ui, |ui| match &info.history {
                Reading::Value(h) => {
                    kv(ui, &t, "Restart counter", |ui| {
                        reading_label(ui, &h.n_restarts, &StateHints::thing("restart counter"), |v| v.to_string());
                    });
                    if let Some(c) = h.journal_restart_counter {
                        kv_text(ui, &t, "Highest in log", &c.to_string(), 12);
                    }
                    if h.events.is_empty() {
                        caption(ui, "No restart or failure events in the journal window.");
                    }
                    for e in h.events.iter().rev().take(8) {
                        event_line(ui, ctx, &e.origin, Some(e));
                    }
                }
                Reading::Unavailable(m) => {
                    state_label(
                        ui,
                        &describe_missing(
                            m,
                            &StateHints { tool: Some("journalctl"), ..StateHints::thing("restart history") },
                        ),
                    );
                }
            });
        egui::CollapsingHeader::new(RichText::new("Recent log").strong()).id_salt("svc-log").default_open(true).show(
            ui,
            |ui| match &info.logs {
                Reading::Value(v) if v.is_empty() => {
                    caption(ui, "The journal holds no lines for this unit.");
                }
                Reading::Value(v) => {
                    for e in v.iter().rev().take(LOG_LINES) {
                        event_line(ui, ctx, &e.origin, Some(e));
                    }
                }
                Reading::Unavailable(m) => {
                    state_label(
                        ui,
                        &describe_missing(m, &StateHints { tool: Some("journalctl"), ..StateHints::thing("unit log") }),
                    );
                    if !m.detail.is_empty() {
                        caption(ui, sanitize_inline(&m.detail, 160));
                    }
                }
            },
        );
    }
}

/// What state a unit is in, each word with its name: `failed` alone says nothing about which state it is.
fn unit_facts(ui: &mut Ui, t: &Tokens, u: &ServiceUnit) {
    kv(ui, t, "Active", |ui| {
        state_cell(ui, &u.active, "unit state", active_name, active_color, true);
        // systemd's finer word, where it says more
        let same = u.active.value().map(active_name) == u.sub.value().cloned();
        if u.active.is_value() && !same {
            state_cell(ui, &u.sub, "sub-state", |s| format!("({})", sanitize_inline(s, 24)), |_, _| t.text_dim, false);
        }
    });
    kv(ui, t, "Startup", |ui| {
        state_cell(ui, &u.startup, "startup state", startup_name, |_, _| t.text, false);
    });
    kv(ui, t, "Load state", |ui| {
        let color = |l: &LoadState, t: &Tokens| if matches!(l, LoadState::Loaded) { t.text } else { t.warn };
        state_cell(ui, &u.load, "load state", load_name, color, false);
    });
}

fn outcome_text(o: &ActionOutcome) -> String {
    if let Some(f) = &o.failure {
        return f.clone();
    }
    let code = o.exit_code.map(|c| format!("exit code {c}")).unwrap_or_else(|| "no exit code".into());
    if o.message.trim().is_empty() { code } else { format!("{code}: {}", o.message.trim()) }
}

fn op_texts(op: ServiceOp, unit: &str, now: bool) -> (String, String) {
    let unit = sanitize_inline(unit, 60);
    match op {
        ServiceOp::Start => (format!("Start {unit}?"), "Start".into()),
        ServiceOp::Stop => (format!("Stop {unit}?"), "Stop".into()),
        ServiceOp::Restart => (format!("Restart {unit}?"), "Restart".into()),
        ServiceOp::Enable => {
            (format!("Enable {unit} at boot?"), if now { "Enable and start".into() } else { "Enable".into() })
        }
        ServiceOp::Disable => {
            (format!("Disable {unit} at boot?"), if now { "Disable and stop".into() } else { "Disable".into() })
        }
    }
}

fn row_for(u: &ServiceUnit, extras: Option<&Extras>, loading: bool) -> Row {
    let waiting = || Reading::Unavailable(Missing::not_sampled());
    let idle = || Reading::Unavailable(Missing::not_present("the unit has no running processes"));
    let (memory, cpu_ns, restarts) = match extras {
        None if loading && (is_up(u) || is_failed(u)) => (waiting(), waiting(), Some(waiting())),
        None => (idle(), idle(), None),
        Some(ex) => {
            let asked = ex.asked.iter().any(|n| n == &u.name);
            let (mem, cpu) = match (ex.resources.get(&u.name), &ex.resources_error, asked) {
                (Some(r), _, _) => (r.memory_bytes.clone(), r.cpu_nsec.clone()),
                (None, Some(m), true) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
                (None, None, true) => {
                    let m = Missing::unsupported("the service manager returned no accounting for this unit");
                    (Reading::Unavailable(m.clone()), Reading::Unavailable(m))
                }
                _ => (idle(), idle()),
            };
            (mem, cpu, ex.restarts.get(&u.name).cloned())
        }
    };
    Row { unit: u.clone(), memory, cpu_ns, restarts }
}

impl View for ServicesView {
    fn id(&self) -> ViewId {
        ViewId::Services
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.take_focus(ctx);
        self.list_at = None;
        self.start_list(ctx);
        if self.selected.is_some() {
            self.start_detail(ctx);
        }
    }

    fn background_tick(&mut self, ctx: &mut ViewCtx<'_>) {
        // the badge is about the system's units, whichever scope the page was left in
        let be = self.backend(ctx);
        let mut probe = std::mem::take(&mut self.badge_probe);
        probe.tick(ctx, ViewId::Services, super::BADGE_SERVICES, move |_| {
            Some(Box::new(move |_| {
                // only a unit list that was read counts: an unreadable list leaves the badge as it was
                match be.failed(ServiceScope::System) {
                    Reading::Value(failed) => Ok(badge_for(failed.len())),
                    Reading::Unavailable(m) => Err(m),
                }
            }))
        });
        self.badge_probe = probe;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.list.cancel();
        self.extras.cancel();
        self.detail.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if self.backend.is_none() {
            let _ = self.backend(ctx);
        }
        self.poll(ctx);
        let now = ui.input(|i| i.time);
        if self.list_at.is_none_or(|t0| now - t0 >= REFRESH_SECS) && !self.list.is_loading() {
            if self.list_at.is_some() {
                self.start_list(ctx);
            }
            self.list_at = Some(now);
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(REFRESH_SECS as u64));
        if std::mem::take(&mut self.open_wanted) {
            open_details(ui.ctx(), "services");
        }
        let t = ctx.tokens();
        let explain = self.init.is_some_and(|i| i != InitSystem::Systemd);
        page_scroll(ui, "services-page", if explain { 720.0 } else { 440.0 }, |ui| {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx);
            ui.add_space(theme::SPACE);
            if explain {
                self.explanation(ui, ctx);
                ui.add_space(theme::SPACE * 2.0);
            }
            self.filters(ui, ctx);
            ui.add_space(theme::SPACE);
            let name = self.selected.as_ref().map(|n| sanitize_inline(n, 60));
            let layout = MasterDetail::new("services", name.as_deref()).panel_width(288.0).min_list_width(500.0);
            let to_list = std::mem::take(&mut self.to_list);
            master_detail(ui, &t, layout, |ui, pane, details| match pane {
                Pane::List => {
                    if self.table_area(ui, ctx) {
                        details.open();
                    }
                }
                Pane::Details => {
                    if to_list && details.is_narrow() {
                        details.close();
                        ui.ctx().request_repaint();
                    }
                    self.detail_panel(ui, ctx);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests;
