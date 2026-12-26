//! The Storage view: the device, partition, filesystem and mount tree with usage bars and device classes, and
//! for the selected drive a health panel, the full attribute table, a self-test panel, related kernel events
//! and an "Unlock SMART read" flow (UI_DESIGN section 5, "Storage").
//!
//! The view owns no I/O. A [`StorageProvider`] (real or synthetic) is called from jobs; the view draws the
//! answers with the shared data-state widgets, so a missing reading is never a zero. Everything that needs
//! privileges (the unlock, a self-test) goes through the confirmation dialog, which shows the exact command
//! that will run, and only the argv that was confirmed is executed. Findings come from `hypsicare-health` and
//! are phrased as evidence, never as a verdict on the drive.

use super::board::{card, dim, finding};
use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::{Async, AsyncStatus};
use crate::theme::{self, Tokens};
use crate::units::{UnitPrefs, format_age_ms, format_bytes, format_utc_datetime, format_value};
use crate::widgets::confirm::{ConfirmRequest, PasswordPrompt};
use crate::widgets::table::{Column, TableState, VirtualTable};
use crate::widgets::{
    StateHints, WidthClass, caption, chip, confidence_chip, count, describe_missing, loading, page_header, prose,
    reading_label, reading_value, row_keys, sanitize_inline, section_heading, severity_dot, state_label, text_measure,
    text_width, verdict_chip,
};
use egui::{Align, Layout, Rangef, RichText, Sense, Ui, UiBuilder, vec2};
use hypsicare_core::{Missing, Reading, Unit, Verdict};
use hypsicare_health::HEALTH_DISCLAIMER;
use hypsicare_health::events::MatchReason;
use hypsicare_health::smart::selftest::supports_self_test;
use hypsicare_health::smart::{
    DriveHealth, DriveProtocol, HelperInvocation, SelfTestInfo, SelfTestKind, SelfTestRequest, SelfTestResult,
    SelfTestState, SmartAssessment,
};
use hypsicare_health::storage::{DeviceClass, FsUsage, OtherMount, StorageMap};
use std::collections::HashSet;
use std::sync::Arc;

#[path = "storage/demo.rs"]
mod demo;
#[path = "storage/provider.rs"]
pub(crate) mod provider;
#[cfg(test)]
#[path = "storage/tests.rs"]
mod tests;

use demo::{ArgvLog, DemoMachine, DemoStorageProvider};
use provider::{DeviceDetail, LiveStorage, RelatedEvent, Scan, StorageProvider};

/// The sentence at the bottom of the page (UI_DESIGN section 5).
pub(crate) const FOOTER: &str = "Hypsicare never writes to raw devices, edits partitions, or repairs filesystems.";

/// Label of the unlock button.
pub(crate) const UNLOCK_LABEL: &str = "Unlock SMART read\u{2026}";

/// Seconds between two automatic rescans while the view is visible (mounts and usage change slowly).
const RESCAN_SECS: f64 = 30.0;

/// The least height of the device tree beside the panels before it scrolls.
const TREE_HEIGHT_MIN: f32 = 180.0;

/// Kernel interfaces: they hold no files of the user and take no room, so the device list only counts them.
/// Network and FUSE mounts are not among them, whatever they say about their size.
const KERNEL_FS: [&str; 20] = [
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "proc",
    "pstore",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "sysfs",
    "tracefs",
];

/// Height of a row of the attribute table, without the margin of its cells.
const ATTR_ROW: f32 = 20.0;

/// Most related kernel events listed.
const EVENT_ROWS: usize = 40;

/// Under this height the header and the footer scroll with the page instead of staying put.
const SHORT_PAGE: f32 = 520.0;

/// The device tree with its description column at full width, card included.
const TREE_COLUMN: f32 = TREE_FIXED_WIDTH + DESCRIPTION_MAX + ROW_PAD + 2.0 * theme::CARD_PADDING + 2.0;

/// The narrowest the selected drive's panels may be beside the tree.
const PANELS_MIN: f32 = 690.0;

/// From this width (inside its card) the health readings are a grid of name and value; under it they stack.
const HEALTH_GRID_MIN: f32 = 660.0;

/// Gap between the tree and the panels when they sit side by side.
const COLUMN_GAP: f32 = 2.0 * theme::SPACE;

/// How far the tint of a list row reaches past its texts, inside the padding of the card.
const ROW_PAD: f32 = 8.0;

/// Height of a line of the device table and of the first line of a block of the narrow list.
const ROW_HEIGHT: f32 = 26.0;

/// Height of the usage line of a block.
const USAGE_HEIGHT: f32 = 20.0;

/// Widths of the name, class, size and usage columns of the device table.
const TREE_COLUMNS: [f32; 4] = [204.0, 86.0, 76.0, 284.0];

/// Gap between two columns of the device table.
const TREE_GAP: f32 = 12.0;

/// Width of the fixed columns of the device table and the gaps between them.
const TREE_FIXED_WIDTH: f32 = TREE_COLUMNS[0] + TREE_COLUMNS[1] + TREE_COLUMNS[2] + TREE_COLUMNS[3] + 4.0 * TREE_GAP;

/// The widest the description column of the tree table gets.
const DESCRIPTION_MAX: f32 = 250.0;

/// Under this width (inside its card) the device tree is a list of short blocks instead of a table.
const TREE_TABLE_MIN: f32 = 800.0;

/// Height reserved below the scroll area for the fixed footer sentence.
const FOOTER_HEIGHT: f32 = 48.0;

/// The Storage view.
#[derive(Default)]
pub struct StorageView {
    provider: Option<Arc<dyn StorageProvider>>,
    scan: Async<Scan>,
    tree: Tree,
    tree_for_ms: Option<i64>,
    selected: Option<String>,
    detail: Async<DeviceDetail>,
    unlocked: Option<DeviceDetail>,
    action: Async<Done>,
    pending: Option<Pending>,
    note: Option<Note>,
    progress: Async<Reading<SelfTestInfo>>,
    progress_for: Option<String>,
    awaiting_first_poll: bool,
    next_poll_at: Option<f64>,
    attr_table: Option<VirtualTable<AttrRow>>,
    attr_state: TableState,
    attr_for: Option<(String, i64)>,
    scanned_at: Option<f64>,
    reload_wanted: bool,
    /// The user picked a drive: bring its panels into view if they are below the fold.
    reveal: bool,
    /// "Show details" was pressed: bring the panels to the top.
    show_details: bool,
    /// The findings line was pressed: bring the Findings card to the top.
    show_findings: bool,
}

impl std::fmt::Debug for StorageView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageView")
            .field("selected", &self.selected)
            .field("loading", &self.scan.is_loading())
            .finish_non_exhaustive()
    }
}

/// An action waiting for the answer of the confirmation dialog.
struct Pending {
    id: String,
    what: PendingAction,
}

enum PendingAction {
    Unlock { device: String, invocation: HelperInvocation },
    SelfTest { request: SelfTestRequest, argv: Vec<String> },
}

/// The outcome of a confirmed action.
enum Done {
    Unlocked(Box<DeviceDetail>),
    SelfTest { device: String, kind: SelfTestKind, message: String },
}

/// The last thing an action said, kept under the self-test panel.
struct Note {
    text: String,
    ok: bool,
}

/// Something a panel asks the view to do after the frame is drawn.
enum Act {
    ShowDetails,
    ShowFindings,
    Select(String),
    Unlock { device: String, invocation: HelperInvocation },
    SelfTest(SelfTestKind),
    Refresh,
}

impl StorageView {
    fn with_provider(p: Arc<dyn StorageProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    /// A view over the synthetic workstation whatever the data source of the application is, plus the log of
    /// every argv the synthetic helper was asked to run. Used by the tests: the log is how a test proves that
    /// the confirmed command, and only it, reached the helper.
    #[must_use]
    pub fn demo_recording() -> (Self, Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        let p = DemoStorageProvider::new(DemoMachine::Workstation);
        let log: ArgvLog = p.log();
        (Self::with_provider(Arc::new(p)), log)
    }

    /// Like [`StorageView::demo_recording`], but the helper refuses every request (the password prompt was
    /// dismissed).
    #[must_use]
    pub fn demo_refusing() -> (Self, Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        let p = DemoStorageProvider::new(DemoMachine::Workstation).refusing();
        let log: ArgvLog = p.log();
        (Self::with_provider(Arc::new(p)), log)
    }

    /// A view over the synthetic workstation on which neither `smartctl` nor `nvme` is installed.
    #[must_use]
    pub fn demo_without_tools() -> Self {
        Self::with_provider(Arc::new(DemoStorageProvider::new(DemoMachine::NoTools)))
    }

    /// A view over a machine without block devices.
    #[must_use]
    pub fn demo_empty() -> Self {
        Self::with_provider(Arc::new(DemoStorageProvider::new(DemoMachine::Empty)))
    }

    /// A view whose scan fails.
    #[must_use]
    pub fn demo_scan_failed() -> Self {
        Self::with_provider(Arc::new(DemoStorageProvider::new(DemoMachine::ScanFailed)))
    }

    /// A view over the real machine regardless of the data source. Never use it in tests.
    #[must_use]
    pub fn live() -> Self {
        Self::with_provider(Arc::new(LiveStorage::new()))
    }

    fn ensure_provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn StorageProvider> {
        if let Some(p) = &self.provider {
            return Arc::clone(p);
        }
        let p: Arc<dyn StorageProvider> = if ctx.services.source.synthetic() {
            let source = Arc::clone(&ctx.services.source);
            Arc::new(DemoStorageProvider::with_clock(DemoMachine::Workstation, Arc::new(move || source.now_ms())))
        } else {
            Arc::new(LiveStorage::new())
        };
        self.provider = Some(Arc::clone(&p));
        p
    }

    fn rescan(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.ensure_provider(ctx);
        self.scan.start(&ctx.services.jobs, "storage-scan", move |cancel| p.scan(cancel));
        self.reload_wanted = false;
    }

    fn reload_device(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(dev) = self.selected.clone() else { return };
        let p = self.ensure_provider(ctx);
        self.unlocked = None;
        self.progress_for = None;
        self.progress = Async::default();
        self.awaiting_first_poll = false;
        self.next_poll_at = None;
        self.detail.start(&ctx.services.jobs, "storage-device", move |cancel| p.read_device(&dev, cancel));
    }

    fn select(&mut self, dev: &str, ctx: &mut ViewCtx<'_>) {
        if self.selected.as_deref() == Some(dev) {
            return;
        }
        self.selected = Some(dev.to_string());
        self.detail = Async::default();
        self.note = None;
        self.attr_state = TableState::default();
        let physical = self.device_class(dev).is_some_and(DeviceClass::is_physical);
        if physical {
            self.reload_device(ctx);
        } else {
            self.unlocked = None;
            self.progress = Async::default();
            self.progress_for = None;
        }
    }

    fn device_class(&self, dev: &str) -> Option<DeviceClass> {
        self.scan.value().and_then(|s| s.map.device(dev)).map(|d| d.class)
    }

    /// The first physical device is selected when nothing (or something that vanished) is selected.
    fn auto_select(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(scan) = self.scan.value() else { return };
        let still_there = self.selected.as_deref().is_some_and(|s| scan.map.device(s).is_some());
        if still_there {
            return;
        }
        let first = scan
            .map
            .devices
            .iter()
            .find(|d| d.class.is_physical() && d.slaves.is_empty())
            .or_else(|| scan.map.devices.first())
            .map(|d| d.name.clone());
        self.selected = None;
        if let Some(name) = first {
            self.select(&name, ctx);
        }
    }

    fn confirm_unlock(&mut self, ctx: &mut ViewCtx<'_>, device: String, invocation: HelperInvocation) {
        let id = format!("storage.unlock.{device}");
        ctx.confirm(ConfirmRequest {
            id: id.clone(),
            title: format!("Unlock SMART read for /dev/{device}?"),
            summary: "Reading this drive's SMART data needs root. Hypsicare starts its privileged helper once, \
                      through pkexec, to read the drive's health. The read changes nothing on the drive."
                .to_string(),
            command: Some(invocation.display()),
            password: PasswordPrompt::Pkexec,
            confirm_label: "Unlock SMART read".to_string(),
            destructive: false,
        });
        self.pending = Some(Pending { id, what: PendingAction::Unlock { device, invocation } });
    }

    fn confirm_selftest(&mut self, ctx: &mut ViewCtx<'_>, kind: SelfTestKind) {
        let Some(dev) = self.selected.clone() else { return };
        let request = match SelfTestRequest::new(&dev, kind) {
            Ok(r) => r,
            Err(e) => {
                ctx.toast_error(format!("Cannot start the self-test: {e}"));
                return;
            }
        };
        let argv = request.helper_invocation().argv;
        let tool = request.privileged_tool_argv().join(" ");
        let eta = match self.effective_detail().and_then(DeviceDetail::health) {
            Some(h) => match request.estimated_minutes(h) {
                Reading::Value(m) => format!("about {m} min"),
                Reading::Unavailable(_) => "the drive does not report how long it takes".to_string(),
            },
            None => "duration unknown".to_string(),
        };
        let (title, summary, label) = match kind {
            SelfTestKind::Abort => (
                format!("Abort the running self-test on /dev/{dev}?"),
                format!(
                    "Asks the drive to stop the self-test it is running ({tool}). The partial result is discarded. \
                     No data on the drive is changed."
                ),
                "Abort self-test".to_string(),
            ),
            _ => {
                let name = if kind == SelfTestKind::Short { "short" } else { "extended" };
                (
                    format!("Start a {name} self-test on /dev/{dev}?"),
                    format!(
                        "The drive's firmware runs its own {name} self-test in the background ({eta}). It reads the \
                         media and does not write your data; the drive stays usable but can be slower meanwhile. \
                         The privileged helper runs: {tool}."
                    ),
                    format!("Start {name} self-test"),
                )
            }
        };
        let id = format!("storage.selftest.{dev}.{kind:?}");
        ctx.confirm(ConfirmRequest {
            id: id.clone(),
            title,
            summary,
            command: Some(argv.join(" ")),
            password: PasswordPrompt::Pkexec,
            confirm_label: label,
            destructive: false,
        });
        self.pending = Some(Pending { id, what: PendingAction::SelfTest { request, argv } });
    }

    fn answer_pending(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(p) = &self.pending else { return };
        match ctx.confirmed(&p.id) {
            None => {}
            Some(false) => self.pending = None,
            Some(true) => {
                let Some(p) = self.pending.take() else { return };
                let provider = self.ensure_provider(ctx);
                match p.what {
                    PendingAction::Unlock { device, invocation } => {
                        self.action.start(&ctx.services.slow_jobs, "storage-unlock", move |cancel| {
                            provider.unlock(&device, &invocation, cancel).map(|d| Done::Unlocked(Box::new(d)))
                        });
                    }
                    PendingAction::SelfTest { request, argv } => {
                        self.action.start(&ctx.services.slow_jobs, "storage-selftest", move |cancel| {
                            let message = provider.start_selftest(&request, &argv, cancel)?;
                            Ok(Done::SelfTest { device: request.device().to_string(), kind: request.kind(), message })
                        });
                    }
                }
            }
        }
    }

    fn collect_action(&mut self, ctx: &mut ViewCtx<'_>, now: f64) {
        if !self.action.poll() {
            return;
        }
        if let Some(e) = self.action.error() {
            let text =
                format!("{}: {}", describe_missing(e, &StateHints::default()).words, sanitize_inline(&e.detail, 240));
            ctx.toast_error(&text);
            self.note = Some(Note { text, ok: false });
            return;
        }
        match self.action.take_value() {
            Some(Done::Unlocked(d)) => {
                ctx.toast_ok(format!("SMART data of /dev/{} read through the helper", d.device));
                self.note = Some(Note {
                    text: "SMART read unlocked for this view only; nothing is remembered.".into(),
                    ok: true,
                });
                if self.selected.as_deref() == Some(d.device.as_str()) {
                    self.unlocked = Some(*d);
                }
            }
            Some(Done::SelfTest { device, kind, message }) => {
                let what = match kind {
                    SelfTestKind::Abort => "abort request",
                    SelfTestKind::Short => "short self-test",
                    _ => "extended self-test",
                };
                ctx.toast_ok(format!("/dev/{device}: {what} sent"));
                self.note = Some(Note { text: format!("{what}: {message}"), ok: true });
                if self.selected.as_deref() == Some(device.as_str()) {
                    self.awaiting_first_poll = true;
                    self.next_poll_at = Some(now);
                }
            }
            None => {}
        }
    }

    fn effective_detail(&self) -> Option<&DeviceDetail> {
        effective(&self.unlocked, &self.detail, self.selected.as_deref())
    }

    fn drive_polling(&mut self, ctx: &mut ViewCtx<'_>, now: f64) {
        if self.progress.poll() {
            self.awaiting_first_poll = false;
            let secs = self.provider.as_ref().map_or(10.0, |p| p.poll_secs());
            let running = matches!(
                self.progress.value().and_then(Reading::value).and_then(|i| i.state.value()),
                Some(SelfTestState::InProgress { .. })
            );
            self.next_poll_at = running.then_some(now + secs);
        }
        let Some(at) = self.next_poll_at else { return };
        if now >= at && !self.progress.is_loading() {
            let (Some(dev), Some(p)) = (self.selected.clone(), self.provider.clone()) else { return };
            self.progress_for = Some(dev.clone());
            self.progress.start(&ctx.services.slow_jobs, "storage-selftest-poll", move |cancel| {
                Ok(p.poll_selftest(&dev, cancel))
            });
            self.next_poll_at = None;
        }
    }

    fn header(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        let mut text = String::new();
        if self.provider.as_ref().is_some_and(|p| p.synthetic()) {
            text.push_str("Synthetic demo data \u{b7} ");
        }
        match self.scan.value() {
            Some(s) => text.push_str(&format!("scanned {}", format_age_ms(ctx.now_ms() - s.taken_ms))),
            None if self.scan.is_loading() => text.push_str("scanning\u{2026}"),
            None => text.push_str("not scanned"),
        }
        let mut refresh = false;
        page_header(
            ui,
            &t,
            "Storage",
            "Your drives, how full they are and what they report about their health",
            |ui| {
                ui.label(RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_faint));
                refresh =
                    ui.button("Refresh").on_hover_text("Scans the drives again and reads the selected one").clicked();
            },
        );
        self.reload_wanted |= refresh;
        ui.add_space(theme::SPACE * 2.0);
    }

    /// Everything between the header and the footer sentence.
    fn body(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, page_h: f32, acts: &mut Vec<Act>) {
        let t = ctx.tokens();
        if self.scan.value().is_none() {
            if let Some(e) = self.scan.error() {
                card(ui, &t, |ui| {
                    state_label(ui, &describe_missing(e, &StateHints::thing("storage devices")));
                    detail_prose(ui, sanitize_inline(&e.detail, 240));
                    ui.add_space(theme::SPACE);
                    if ui.button("Try again").clicked() {
                        acts.push(Act::Refresh);
                    }
                });
            } else {
                loading(ui, "Reading the device list\u{2026}");
            }
            return;
        }
        let width = ui.available_width();
        if width >= TREE_COLUMN + COLUMN_GAP + PANELS_MIN {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = COLUMN_GAP;
                let top_down = Layout::top_down(Align::Min);
                ui.allocate_ui_with_layout(vec2(TREE_COLUMN, page_h), top_down, |ui| {
                    ui.set_width(TREE_COLUMN);
                    let Some(scan) = self.scan.value() else { return };
                    tree_card(ui, &t, scan, &self.tree, self.selected.as_deref(), TreeLook::Pinned(page_h), acts);
                });
                let rest = width - TREE_COLUMN - COLUMN_GAP;
                ui.allocate_ui_with_layout(vec2(rest, page_h), top_down, |ui| {
                    ui.set_width(rest);
                    self.drive_panels(ui, ctx, acts);
                });
            });
        } else {
            // the list scrolls with the page and the panels follow all of it: say first what is selected
            self.selection_bar(ui, &t, acts);
            if let Some(scan) = self.scan.value() {
                // inside a card the tree has less than the page's width
                let table = width - 2.0 * theme::CARD_PADDING - 2.0 >= TREE_TABLE_MIN;
                let look = if table { TreeLook::Table } else { TreeLook::Blocks };
                tree_card(ui, &t, scan, &self.tree, self.selected.as_deref(), look, acts);
            }
            self.drive_panels(ui, ctx, acts);
        }
        ui.add_space(theme::SPACE * 2.0);
    }

    /// What is selected and what it reports, above a list that pushes its panels far down.
    fn selection_bar(&self, ui: &mut Ui, t: &Tokens, acts: &mut Vec<Act>) {
        let Some(scan) = self.scan.value() else { return };
        let Some(sel) = self.selected.as_deref() else { return };
        let Some(d) = scan.map.device(sel) else { return };
        card(ui, t, |ui| {
            let physical = d.class.is_physical();
            ui.horizontal(|ui| {
                caption(ui, if physical { "Selected drive" } else { "Selected device" });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let button =
                        ui.button("Show details").on_hover_text("Scrolls to this device's panels below the list");
                    if button.clicked() {
                        acts.push(Act::ShowDetails);
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                let what = if physical { device_description(d) } else { "virtual device".to_string() };
                ui.label(RichText::new(format!("{} \u{b7} {what}", sanitize_inline(sel, 40))).strong());
                class_chip(ui, t, d.class);
            });
            if physical {
                match effective(&self.unlocked, &self.detail, self.selected.as_deref()) {
                    Some(detail) => {
                        health_line(ui, t, detail);
                        findings_line(ui, detail, acts);
                    }
                    None => match self.detail.error() {
                        Some(e) => {
                            state_label(ui, &describe_missing(e, &StateHints::thing("drive health")));
                        }
                        None => loading(ui, "Reading the drive's health\u{2026}"),
                    },
                }
            }
        });
    }

    /// The panels of the selected device: what it is, its health first, the raw tables after.
    fn drive_panels(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, acts: &mut Vec<Act>) {
        let t = ctx.tokens();
        let Some(scan) = self.scan.value() else { return };
        let Some(sel) = self.selected.clone() else { return };
        let Some(dev) = scan.map.device(&sel) else { return };
        let loaded = !dev.class.is_physical()
            || effective(&self.unlocked, &self.detail, self.selected.as_deref()).is_some()
            || self.detail.error().is_some();
        if std::mem::take(&mut self.show_details)
            || (self.reveal && ui.cursor().top() > ui.clip_rect().bottom() - 160.0)
        {
            ui.scroll_to_cursor(Some(egui::Align::TOP));
        }
        // while the drive is still being read the page is too short to scroll all the way: try again then
        self.reveal &= !loaded;
        if !dev.class.is_physical() {
            virtual_card(ui, ctx, &t, &scan.map, &sel, acts);
            return;
        }
        let detail = effective(&self.unlocked, &self.detail, self.selected.as_deref());
        identity_card(ui, &t, &scan.map, &sel, detail, acts);
        match detail {
            None => loading_or_failed(ui, &t, &self.detail, acts),
            // the other cards all need the reading that is missing: the Health card says so once
            Some(d) if d.health().is_none() => {
                health_card(ui, ctx, &t, d, self.note.as_ref(), acts);
                events_card(ui, ctx, &t, d);
            }
            Some(d) => {
                health_card(ui, ctx, &t, d, self.note.as_ref(), acts);
                if std::mem::take(&mut self.show_findings) {
                    ui.scroll_to_cursor(Some(egui::Align::TOP));
                }
                findings_card(ui, ctx, &t, d);
                attributes_card(ui, &t, d, &mut self.attr_table, &mut self.attr_state, &mut self.attr_for);
                let info =
                    if self.progress_for.as_deref() == self.selected.as_deref() && self.progress.value().is_some() {
                        self.progress.value().cloned()
                    } else {
                        d.health().map(|h| Reading::Value(h.self_tests.clone()))
                    };
                selftest_card(
                    ui,
                    &t,
                    d,
                    info.as_ref(),
                    self.awaiting_first_poll,
                    self.action.is_loading(),
                    self.note.as_ref(),
                    acts,
                );
                events_card(ui, ctx, &t, d);
            }
        }
    }
}

fn footer(ui: &mut Ui, ctx: &ViewCtx<'_>) {
    ui.add_space(theme::SPACE);
    ui.separator();
    ui.add(egui::Label::new(RichText::new(FOOTER).size(theme::SIZE_CAPTION).color(ctx.tokens().text_dim)).wrap());
}

impl View for StorageView {
    fn id(&self) -> ViewId {
        ViewId::Storage
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.rescan(ctx);
        self.scanned_at = None;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.scan.cancel();
        self.progress.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if self.provider.is_none() || matches!(self.scan.status(), AsyncStatus::Idle) {
            self.rescan(ctx);
        }
        let now = ui.input(|i| i.time);
        if self.scan.poll() {
            self.scanned_at = Some(now);
            let stamp = self.scan.value().map(|s| s.taken_ms);
            if stamp != self.tree_for_ms {
                self.tree = self.scan.value().map(|s| Tree::new(&s.map)).unwrap_or_default();
                self.tree_for_ms = stamp;
            }
            self.auto_select(ctx);
        }
        if self.detail.poll() {
            self.attr_for = None;
        }
        self.collect_action(ctx, now);
        self.answer_pending(ctx);
        self.drive_polling(ctx, now);
        let due = self.scanned_at.is_some_and(|s| now - s >= RESCAN_SECS);
        if (self.reload_wanted || due) && !self.scan.is_loading() {
            let was_reload = self.reload_wanted;
            self.rescan(ctx);
            self.scanned_at = Some(now);
            if was_reload {
                self.reload_device(ctx);
            }
        }
        let busy = self.next_poll_at.is_some() || self.progress.is_loading() || self.action.is_loading();
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(if busy { 250 } else { 1000 }));

        let mut acts: Vec<Act> = Vec::new();
        let page_h = ui.available_height();
        if page_h < SHORT_PAGE {
            // too short to keep the header and footer in place: they would leave no room between them
            egui::ScrollArea::vertical().id_salt("storage-page").auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(theme::SPACE);
                self.header(ui, ctx);
                self.body(ui, ctx, page_h, &mut acts);
                footer(ui, ctx);
            });
        } else {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx);
            let scroll_h = (ui.available_height() - FOOTER_HEIGHT).max(120.0);
            egui::ScrollArea::vertical()
                .id_salt("storage-page")
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| self.body(ui, ctx, scroll_h, &mut acts));
            footer(ui, ctx);
        }

        for a in acts {
            match a {
                Act::Select(dev) => {
                    self.reveal = true;
                    self.select(&dev, ctx);
                }
                Act::Refresh => self.reload_wanted = true,
                Act::ShowDetails => {
                    self.show_details = true;
                    ui.ctx().request_repaint();
                }
                Act::ShowFindings => {
                    self.show_findings = true;
                    ui.ctx().request_repaint();
                }
                Act::Unlock { device, invocation } => self.confirm_unlock(ctx, device, invocation),
                Act::SelfTest(kind) => self.confirm_selftest(ctx, kind),
            }
        }
    }
}

/// The detail to show: the unlocked one or the unprivileged read, but only for the selected device.
fn effective<'a>(
    unlocked: &'a Option<DeviceDetail>,
    detail: &'a Async<DeviceDetail>,
    selected: Option<&str>,
) -> Option<&'a DeviceDetail> {
    let sel = selected?;
    if let Some(u) = unlocked
        && u.device == sel
    {
        return Some(u);
    }
    detail.value().filter(|d| d.device == sel)
}

// ---------------------------------------------------------------------------------------------------------
// The tree
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Device,
    Partition,
    Layer,
    Mount,
    Other,
}

/// One line of the device tree, formatted once when the scan arrives.
#[derive(Debug, Clone)]
struct TreeRow {
    depth: usize,
    kind: RowKind,
    /// The block device a click selects.
    target: Option<String>,
    name: String,
    class: Option<DeviceClass>,
    description: String,
    size: Option<u64>,
    /// `None` for rows without usage (devices, partitions, layers).
    usage: Option<Reading<FsUsage>>,
    read_only: bool,
}

/// The lines of the device list, made once when the scan arrives.
#[derive(Debug, Clone, Default)]
struct Tree {
    rows: Vec<TreeRow>,
    /// Mounts of kernel interfaces that are not listed.
    hidden_mounts: usize,
}

impl Tree {
    fn new(map: &StorageMap) -> Self {
        let hidden_mounts = map.other_mounts.iter().filter(|o| is_kernel_interface(&o.fs_type)).count();
        Self { rows: build_tree(map), hidden_mounts }
    }

    /// What the list leaves out, or nothing.
    fn hidden_text(&self, idle_devices: usize) -> Option<String> {
        let devices = count(idle_devices, "idle virtual device", "idle virtual devices");
        let mounts =
            count(self.hidden_mounts, "mount of the kernel's own interfaces", "mounts of the kernel's own interfaces");
        let (what, n) = match (idle_devices, self.hidden_mounts) {
            (0, 0) => return None,
            (n, 0) => (devices, n),
            (0, n) => (mounts, n),
            (a, b) => (format!("{devices} and {mounts}"), a + b),
        };
        Some(format!("{what} {} hidden.", if n == 1 { "is" } else { "are" }))
    }
}

/// `nfs4 · nas.lan:/export`, `tmpfs · memory`: a source that only repeats the type says nothing.
fn other_mount_text(o: &OtherMount) -> String {
    let mut parts = vec![o.fs_type.as_str()];
    if o.source != o.fs_type && o.source != "none" {
        parts.push(&o.source);
    }
    if o.is_memory_backed {
        parts.push("memory");
    }
    parts.join(" \u{b7} ")
}

fn is_kernel_interface(fs_type: &str) -> bool {
    KERNEL_FS.contains(&fs_type)
}

/// Names of the physical whole disks that back `name` (itself when it is one).
fn physical_disks(map: &StorageMap, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![name.to_string()];
    while let Some(n) = stack.pop() {
        if !seen.insert(n.clone()) || seen.len() > 64 {
            continue;
        }
        if let Some(d) = map.device(&n) {
            if d.slaves.is_empty() {
                if d.class.is_physical() && !out.contains(&d.name) {
                    out.push(d.name.clone());
                }
            } else {
                stack.extend(d.slaves.iter().cloned());
            }
        } else if let Some((d, _)) = map.partition(&n) {
            stack.push(d.name.clone());
        }
    }
    out.sort();
    out
}

fn layer_text(d: &hypsicare_health::storage::BlockDevice) -> String {
    use hypsicare_health::storage::{LayerKind, VirtualKind};
    match (&d.layer, d.virtual_kind) {
        (Some(LayerKind::Luks { version }), _) => version.map_or_else(|| "LUKS".to_string(), |v| format!("LUKS{v}")),
        (Some(LayerKind::Lvm), _) => "LVM".to_string(),
        (Some(LayerKind::Multipath), _) => "multipath".to_string(),
        (Some(LayerKind::MdRaid { level, .. }), _) => {
            format!("md RAID {}", level.value().map_or("(level unknown)", String::as_str))
        }
        (Some(LayerKind::DeviceMapper { .. }), _) | (None, Some(VirtualKind::DeviceMapper)) => {
            "device-mapper".to_string()
        }
        (None, Some(VirtualKind::Zram)) => "compressed RAM".to_string(),
        (None, Some(VirtualKind::Loop)) => "loop".to_string(),
        (None, _) => d.class.label().to_string(),
    }
}

fn device_description(d: &hypsicare_health::storage::BlockDevice) -> String {
    if !d.class.is_physical() {
        let mut s = layer_text(d);
        if let Some(n) = d.dm_name.value() {
            s = format!("{n} \u{b7} {s}");
        }
        return sanitize_inline(&s, 80);
    }
    let vendor = d.vendor.value().map(|v| v.trim()).filter(|v| !v.is_empty() && *v != "ATA");
    let model = d.model.value().map(|v| v.trim()).filter(|v| !v.is_empty());
    match (vendor, model) {
        (Some(v), Some(m)) => sanitize_inline(&format!("{v} {m}"), 80),
        (None, Some(m)) => sanitize_inline(m, 80),
        _ => "model not reported".to_string(),
    }
}

/// Builds the rows of the tree: every root device with its partitions, filesystems, mounts and the stacked
/// layers (LUKS, LVM, md) on top, then the mounts that no device of the map explains, without the kernel's own.
fn build_tree(map: &StorageMap) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut roots: Vec<&hypsicare_health::storage::BlockDevice> = map.roots();
    roots.sort_by_key(|d| (!d.class.is_physical(), d.name.clone()));
    for d in roots {
        push_device(map, d, 0, &mut visited, &mut rows);
    }
    for d in &map.devices {
        if !visited.contains(&d.name) {
            push_device(map, d, 0, &mut visited, &mut rows);
        }
    }
    for o in map.other_mounts.iter().filter(|o| !is_kernel_interface(&o.fs_type)) {
        rows.push(TreeRow {
            depth: 0,
            kind: RowKind::Other,
            target: None,
            name: sanitize_inline(&o.mount_point, 60),
            class: None,
            description: sanitize_inline(&other_mount_text(o), 90),
            size: None,
            usage: Some(o.usage.clone()),
            read_only: false,
        });
    }
    rows
}

fn push_filesystem(map: &StorageMap, fs_id: &str, depth: usize, target: &str, rows: &mut Vec<TreeRow>) {
    let Some(fs) = map.filesystem(fs_id) else { return };
    let label = fs.label.value().map(|l| format!(" \"{}\"", sanitize_inline(l, 30))).unwrap_or_default();
    if fs.mounts.is_empty() {
        rows.push(TreeRow {
            depth,
            kind: RowKind::Mount,
            target: Some(target.to_string()),
            name: "not mounted".to_string(),
            class: None,
            description: format!("{}{label}", sanitize_inline(&fs.fs_type, 20)),
            size: None,
            usage: None,
            read_only: false,
        });
    }
    for m in &fs.mounts {
        let size = m.usage.value().map(|u| u.total_bytes);
        rows.push(TreeRow {
            depth,
            kind: RowKind::Mount,
            target: Some(target.to_string()),
            name: sanitize_inline(&m.mount_point, 60),
            class: None,
            description: format!("{}{label}", sanitize_inline(&fs.fs_type, 20)),
            size,
            usage: Some(m.usage.clone()),
            read_only: m.read_only,
        });
    }
}

fn push_device(
    map: &StorageMap,
    d: &hypsicare_health::storage::BlockDevice,
    depth: usize,
    visited: &mut HashSet<String>,
    rows: &mut Vec<TreeRow>,
) {
    if depth > 8 || !visited.insert(d.name.clone()) {
        return;
    }
    rows.push(TreeRow {
        depth,
        kind: if depth == 0 { RowKind::Device } else { RowKind::Layer },
        target: Some(d.name.clone()),
        name: sanitize_inline(&d.name, 40),
        class: Some(d.class),
        description: device_description(d),
        size: d.size_bytes.value().copied(),
        usage: None,
        read_only: false,
    });
    if let Some(fs) = &d.filesystem {
        push_filesystem(map, fs, depth + 1, &d.name, rows);
    }
    for p in &d.partitions {
        let desc = match p.signature.value() {
            Some(s) => sanitize_inline(&s.fs_type, 30),
            None => "no signature".to_string(),
        };
        rows.push(TreeRow {
            depth: depth + 1,
            kind: RowKind::Partition,
            target: Some(d.name.clone()),
            name: sanitize_inline(&p.name, 40),
            class: None,
            description: desc,
            size: p.size_bytes.value().copied(),
            usage: None,
            read_only: false,
        });
        if let Some(fs) = &p.filesystem {
            push_filesystem(map, fs, depth + 2, &d.name, rows);
        }
        for h in &p.holders {
            if let Some(hd) = map.device(h) {
                push_device(map, hd, depth + 2, visited, rows);
            }
        }
    }
    for h in &d.holders {
        if let Some(hd) = map.device(h) {
            push_device(map, hd, depth + 1, visited, rows);
        }
    }
}

/// Width of the figures beside a usage bar, gaps included.
const USAGE_FIGURES: f32 = 194.0;

/// The bar and figures of a filesystem in what is left of a line.
fn usage_bar(ui: &mut Ui, t: &Tokens, u: &FsUsage) {
    let Some(pct) = u.used_percent() else {
        // No size means no fraction: a bar at zero would claim an empty filesystem.
        let m = Missing::unsupported("the filesystem reports no size");
        state_label(ui, &describe_missing(&m, &StateHints::thing("filesystem usage")));
        return;
    };
    let color = if pct >= 95.0 {
        t.crit
    } else if pct >= 85.0 {
        t.warn
    } else {
        t.accent
    };
    let width = (ui.available_width() - USAGE_FIGURES).clamp(60.0, 220.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 10.0), Sense::hover());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, format!("{pct:.0} % of the filesystem used"))
    });
    if ui.is_rect_visible(rect) {
        let radius = egui::CornerRadius::same(3);
        ui.painter().rect_filled(rect, radius, t.line);
        let mut fill = rect;
        fill.set_width(rect.width() * (pct / 100.0).clamp(0.0, 1.0) as f32);
        ui.painter().rect_filled(fill, radius, color);
    }
    // as wide as "100 %", so that the sizes behind it stand in one line
    ui.label(RichText::new(format!("{pct:>3.0} %")).monospace());
    ui.label(
        RichText::new(format!("{} of {}", format_bytes(u.used_bytes() as f64), format_bytes(u.total_bytes as f64)))
            .size(theme::SIZE_CAPTION)
            .color(t.text_dim),
    );
}

/// The width the description column gets in a table that has `available` points: what the fixed columns
/// leave, between a readable minimum and its comfortable maximum.
fn description_width(available: f32) -> f32 {
    if available.is_finite() { (available - TREE_FIXED_WIDTH).clamp(90.0, DESCRIPTION_MAX) } else { DESCRIPTION_MAX }
}

/// The columns of a table line that runs over `x`: name, class, description, size and usage, which takes the rest.
fn tree_columns(x: Rangef) -> [Rangef; 5] {
    let [name, class, size, _] = TREE_COLUMNS;
    let mut at = x.min;
    let mut next = |w: f32| {
        let column = Rangef::new(at, at + w);
        at = column.max + TREE_GAP;
        column
    };
    let head = [next(name), next(class), next(description_width(x.span())), next(size)];
    [head[0], head[1], head[2], head[3], Rangef::new(at, x.max.max(at))]
}

fn class_chip(ui: &mut Ui, t: &Tokens, class: DeviceClass) -> egui::Response {
    let color = if class.is_physical() { t.info } else { t.text_faint };
    chip(ui, class.label(), color, false)
}

/// How the device list is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TreeLook {
    /// A table beside the panels, in a card at most this tall that scrolls by itself.
    Pinned(f32),
    /// A table that scrolls with the page.
    Table,
    /// Short blocks that scroll with the page.
    Blocks,
}

/// The list of devices with their partitions and mounts.
fn tree_card(
    ui: &mut Ui,
    t: &Tokens,
    scan: &Scan,
    tree: &Tree,
    selected: Option<&str>,
    look: TreeLook,
    acts: &mut Vec<Act>,
) {
    let top = ui.cursor().top();
    card(ui, t, |ui| {
        ui.horizontal(|ui| {
            section_heading(ui, "Devices");
            let n = scan.map.devices.iter().filter(|d| d.class.is_physical() && d.slaves.is_empty()).count();
            caption(ui, format!("{n} physical {}", if n == 1 { "device" } else { "devices" }));
        });
        if tree.rows.is_empty() {
            ui.add_space(theme::SPACE);
            state_label(
                ui,
                &describe_missing(
                    &Missing::not_present("no block device was found"),
                    &StateHints::thing("block device"),
                ),
            );
            caption(ui, "The scan found no disks. On a machine with storage this means /sys/block could not be read.");
            tree_notes(ui, t, scan, tree);
            return;
        }
        dim(ui, t, "Select a row to see that drive's health, findings and self-tests.");
        ui.add_space(theme::SPACE);
        let area = ui.available_rect_before_wrap();
        // the rows reach into the padding of the card, so that their texts stay in line with the heading; where
        // the list scrolls by itself the bar needs that room at the right
        let pinned = matches!(look, TreeLook::Pinned(_));
        let wide = egui::Rect::from_min_max(
            area.min - vec2(ROW_PAD, 0.0),
            area.max + vec2(if pinned { 0.0 } else { ROW_PAD }, 0.0),
        );
        let mut inner = ui.new_child(UiBuilder::new().max_rect(wide).layout(Layout::top_down(Align::Min)));
        let mut list = |ui: &mut Ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            if look != TreeLook::Blocks {
                tree_head(ui, t);
            }
            for (i, r) in tree.rows.iter().enumerate() {
                if look == TreeLook::Blocks {
                    tree_block(ui, t, r, selected, acts);
                } else {
                    tree_row(ui, t, r, selected, i % 2 == 1, acts);
                }
            }
            egui::Frame::new().inner_margin(egui::Margin::symmetric(ROW_PAD as i8, 0)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = theme::SPACE;
                tree_notes(ui, t, scan, tree);
            });
        };
        match look {
            TreeLook::Pinned(height) => {
                let room = top + height - area.top() - theme::CARD_PADDING - 2.0 * theme::SPACE;
                egui::ScrollArea::vertical()
                    .id_salt("storage-tree")
                    .max_height(room.max(TREE_HEIGHT_MIN))
                    .auto_shrink([false, true])
                    .show(&mut inner, list);
            }
            _ => list(&mut inner),
        }
        let end = inner.min_rect().bottom();
        ui.advance_cursor_after_rect(egui::Rect::from_x_y_ranges(area.x_range(), area.top()..=end));
    });
}

/// What the list leaves out and what the scan could not read.
fn tree_notes(ui: &mut Ui, t: &Tokens, scan: &Scan, tree: &Tree) {
    let hidden = tree.hidden_text(scan.map.hidden_idle_virtual_devices);
    if hidden.is_some() || !scan.map.warnings.is_empty() {
        ui.add_space(theme::SPACE);
    }
    if let Some(text) = hidden {
        small_prose(ui, t.text_dim, text);
    }
    for w in &scan.map.warnings {
        let words = describe_missing(w, &StateHints::default()).words;
        small_prose(ui, t.text_dim, format!("Scan note: {words} \u{2014} {}", sanitize_inline(&w.detail, 200)));
    }
}

/// Draws `add` in the column `x` of the line `line`.
fn tree_cell(ui: &mut Ui, line: egui::Rect, x: Rangef, right: bool, add: impl FnOnce(&mut Ui)) {
    let layout = if right { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) };
    let rect = egui::Rect::from_x_y_ranges(x, line.y_range());
    add(&mut ui.new_child(UiBuilder::new().max_rect(rect).layout(layout)));
}

/// The headings of the device table.
fn tree_head(ui: &mut Ui, t: &Tokens) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
    let line = rect.shrink2(vec2(ROW_PAD, 0.0));
    let titles = ["Name", "Class", "Description", "Size", "Usage"];
    for (title, x) in titles.into_iter().zip(tree_columns(line.x_range())) {
        tree_cell(ui, line, x, title == "Size", |ui| {
            ui.label(RichText::new(title).size(theme::SIZE_CAPTION).strong().color(t.text_dim));
        });
    }
}

/// A row as wide as the list: the whole of it is the click target and the Tab stop, with the tints of a table
/// row. `add` draws the texts into the room inside its padding.
#[allow(clippy::too_many_arguments)]
fn tree_line(
    ui: &mut Ui,
    t: &Tokens,
    r: &TreeRow,
    selected: Option<&str>,
    height: f32,
    stripe: bool,
    acts: &mut Vec<Act>,
    add: impl FnOnce(&mut Ui, egui::Rect),
) {
    let sense = if r.target.is_some() { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), sense);
    let is_selected =
        matches!(r.kind, RowKind::Device | RowKind::Layer) && r.target.is_some() && r.target.as_deref() == selected;
    if let Some(target) = &r.target {
        resp.widget_info(|| {
            // the name alone is the label of the text in the row
            let size = r.size.map(|s| format!(", {}", format_bytes(s as f64))).unwrap_or_default();
            let class = r.class.map(|c| format!(", {}", c.label())).unwrap_or_default();
            let text = format!("{}{class}, {}{size}", r.name, r.description);
            egui::WidgetInfo::selected(egui::Role::Button, true, is_selected, text)
        });
        if resp.clicked() {
            acts.push(Act::Select(target.clone()));
        }
    }
    let visuals = ui.visuals();
    let fill = if is_selected {
        Some(visuals.table_selected_row_fill())
    } else if r.target.is_some() && resp.hovered() {
        Some(visuals.table_hovered_row_fill())
    } else {
        stripe.then_some(visuals.faint_bg_color)
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(rect, egui::CornerRadius::same(3), fill);
    }
    if is_selected {
        let bar = egui::Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
        ui.painter().rect_filled(bar, egui::CornerRadius::same(1), t.accent);
    }
    ui.scope(|ui| {
        // selectable text would swallow the click on the row
        ui.style_mut().interaction.selectable_labels = false;
        add(ui, rect.shrink2(vec2(ROW_PAD, 0.0)));
    });
    if resp.has_focus() {
        row_keys::outline(ui, rect, ui.clip_rect());
    }
}

/// The name of a row in at most `width` points: devices strong, mounts dim.
fn tree_name(ui: &mut Ui, r: &TreeRow, t: &Tokens, width: f32) {
    let text = match r.kind {
        RowKind::Device | RowKind::Layer => RichText::new(&r.name).strong(),
        RowKind::Partition => RichText::new(&r.name),
        RowKind::Mount | RowKind::Other => RichText::new(&r.name).color(t.text_dim),
    };
    ui.scope(|ui| {
        ui.set_max_width(width.max(40.0));
        ui.add(egui::Label::new(text).truncate());
    });
}

fn tree_usage(ui: &mut Ui, t: &Tokens, r: &TreeRow) {
    match &r.usage {
        Some(Reading::Value(u)) => usage_bar(ui, t, u),
        Some(Reading::Unavailable(m)) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("filesystem usage")));
        }
        None => {}
    }
}

/// The class of a device, or that a mount is read-only (a mount has no class, so both have one place).
fn tree_chip(ui: &mut Ui, t: &Tokens, r: &TreeRow) {
    if let Some(c) = r.class {
        class_chip(ui, t, c);
    } else if r.read_only {
        chip(ui, "read-only", t.text_faint, false);
    }
}

/// One entry of the narrow list: name, class and description with the size at the right, the usage under them.
fn tree_block(ui: &mut Ui, t: &Tokens, r: &TreeRow, selected: Option<&str>, acts: &mut Vec<Act>) {
    let height = ROW_HEIGHT + if r.usage.is_some() { USAGE_HEIGHT } else { 0.0 };
    tree_line(ui, t, r, selected, height, false, acts, |ui, line| {
        let line = line.with_min_x(line.left() + r.depth as f32 * 12.0);
        let (head, foot) = line.split_top_bottom_at_y(line.top() + ROW_HEIGHT);
        tree_cell(ui, head, head.x_range(), true, |ui| {
            if let Some(s) = r.size {
                ui.label(RichText::new(format_bytes(s as f64)).monospace());
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let label = r.class.map(DeviceClass::label).or(r.read_only.then_some("read-only"));
                let chip = label.map_or(0.0, |l| text_width(ui, l, &egui::TextStyle::Small) + 26.0);
                tree_name(ui, r, t, ui.available_width() - chip);
                tree_chip(ui, t, r);
                if !r.description.is_empty() && ui.available_width() > 40.0 {
                    let text = RichText::new(&r.description).size(theme::SIZE_CAPTION).color(t.text_dim);
                    ui.add(egui::Label::new(text).truncate());
                }
            });
        });
        if r.usage.is_some() {
            tree_cell(ui, foot.with_max_y(foot.bottom() - 4.0), foot.x_range(), false, |ui| tree_usage(ui, t, r));
        }
    });
}

/// One line of the device table.
fn tree_row(ui: &mut Ui, t: &Tokens, r: &TreeRow, selected: Option<&str>, stripe: bool, acts: &mut Vec<Act>) {
    tree_line(ui, t, r, selected, ROW_HEIGHT, stripe, acts, |ui, line| {
        let [name, class, description, size, usage] = tree_columns(line.x_range());
        let indent = r.depth as f32 * 16.0;
        tree_cell(ui, line, Rangef::new(name.min + indent, name.max), false, |ui| {
            tree_name(ui, r, t, name.span() - indent);
        });
        tree_cell(ui, line, class, false, |ui| tree_chip(ui, t, r));
        tree_cell(ui, line, description, false, |ui| {
            ui.add(egui::Label::new(RichText::new(&r.description).color(t.text_dim)).truncate());
        });
        tree_cell(ui, line, size, true, |ui| {
            if let Some(s) = r.size {
                ui.label(RichText::new(format_bytes(s as f64)).monospace());
            }
        });
        tree_cell(ui, line, usage, false, |ui| tree_usage(ui, t, r));
    });
}

// ---------------------------------------------------------------------------------------------------------
// Detail panels
// ---------------------------------------------------------------------------------------------------------

fn virtual_card(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, map: &StorageMap, name: &str, acts: &mut Vec<Act>) {
    let Some(d) = map.device(name) else { return };
    card(ui, t, |ui| {
        caption(ui, "Selected device");
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, &format!("{} \u{b7} virtual device", sanitize_inline(name, 40)));
            class_chip(ui, t, d.class);
            caption(ui, layer_text(d));
        });
        ui.add_space(theme::SPACE);
        egui::Grid::new("storage-virtual").num_columns(2).spacing([14.0, 6.0]).show(ui, |ui| {
            ui.label(RichText::new("Drive health").color(t.text_dim));
            state_label(
                ui,
                &describe_missing(
                    &Missing::not_present("a virtual device has no SMART data of its own"),
                    &StateHints::thing("SMART data"),
                ),
            );
            ui.end_row();
            ui.label(RichText::new("Size").color(t.text_dim));
            reading_label(ui, &d.size_bytes, &StateHints::default(), |v| format_bytes(*v as f64));
            ui.end_row();
            ui.label(RichText::new("Backed by").color(t.text_dim));
            let disks = physical_disks(map, name);
            ui.horizontal_wrapped(|ui| {
                if disks.is_empty() {
                    ui.label("no physical drive (memory or a file)");
                }
                for disk in &disks {
                    if ui.link(disk).clicked() {
                        acts.push(Act::Select(disk.clone()));
                    }
                }
            });
            ui.end_row();
        });
        let _ = ctx;
        ui.add_space(theme::SPACE);
        caption(ui, "Select a backing drive to see its health, attributes and self-tests.");
    });
}

/// A faint caption that may be long (the free text of a reason), held to the text measure.
fn detail_prose(ui: &mut Ui, text: impl Into<String>) {
    let color = theme::current(ui.ctx()).tokens.text_faint;
    small_prose(ui, color, text);
}

/// Caption-sized running text, held to the text measure.
fn small_prose(ui: &mut Ui, color: egui::Color32, text: impl Into<String>) {
    let w = (text_measure(ui) * theme::SIZE_CAPTION / theme::SIZE_BODY).min(ui.available_width());
    ui.allocate_ui(vec2(w, 0.0), |ui| {
        ui.set_max_width(w);
        ui.add(egui::Label::new(RichText::new(text).size(theme::SIZE_CAPTION).color(color)).wrap());
    });
}

/// The drive's own claim or why there is none, in one line.
fn health_line(ui: &mut Ui, t: &Tokens, detail: &DeviceDetail) {
    ui.horizontal_wrapped(|ui| match detail.health() {
        Some(h) => overall(ui, t, h, &StateHints::thing("drive health")),
        None => {
            if let Some(m) = detail.report.health.missing_reason() {
                caption(ui, "Health");
                state_label(ui, &describe_missing(m, &StateHints::thing("drive health")));
            }
        }
    });
}

/// What Hypsicare found on the drive, as a link to the findings.
fn findings_line(ui: &mut Ui, detail: &DeviceDetail, acts: &mut Vec<Act>) {
    // syslog order: the lowest number is the most severe
    let Some(worst) = detail.findings.iter().min_by_key(|f| f.severity.as_syslog()) else { return };
    let text = format!(
        "{}, most serious: {}",
        count(detail.findings.len(), "finding", "findings"),
        sanitize_inline(&worst.title, 140)
    );
    ui.horizontal_top(|ui| {
        severity_dot(ui, worst.severity);
        // a row keeps its texts on one line by itself, and a title can be longer than a narrow page
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        let link = ui.add(egui::Link::new(RichText::new(text).strong()));
        if link.on_hover_text("Scrolls to the findings").clicked() {
            acts.push(Act::ShowFindings);
        }
    });
}

fn identity_card(
    ui: &mut Ui,
    t: &Tokens,
    map: &StorageMap,
    name: &str,
    detail: Option<&DeviceDetail>,
    acts: &mut Vec<Act>,
) {
    let Some(d) = map.device(name) else { return };
    let health = detail.and_then(DeviceDetail::health);
    card(ui, t, |ui| {
        caption(ui, "Selected drive");
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{} \u{b7} {}", sanitize_inline(name, 40), device_description(d)))
                        .text_style(theme::section_style()),
                )
                .wrap(),
            );
            let class = class_chip(ui, t, d.class);
            if !d.class_reasons.is_empty() {
                class.on_hover_ui(|ui| {
                    ui.label(format!(
                        "Class from: {} ({})",
                        sanitize_inline(&d.class_reasons.join("; "), 160),
                        crate::widgets::chips::confidence_text(d.class_confidence).to_lowercase()
                    ));
                });
            }
            if d.read_only.value() == Some(&true) {
                chip(ui, "read-only", t.text_faint, false);
            }
            if d.removable.value() == Some(&true) {
                chip(ui, "removable", t.text_faint, false);
            }
        });
        // the drive's own claim is in the Health card right below
        if let Some(detail) = detail {
            findings_line(ui, detail, acts);
        }
        ui.add_space(theme::SPACE);
        let compact = WidthClass::of_ui(ui).is_compact();
        let pairs = |ui: &mut Ui| {
            let next = |ui: &mut Ui| {
                if compact {
                    ui.end_row();
                } else {
                    // a value stands nearer to its label than to the next one
                    ui.add_space(12.0);
                }
            };
            ui.label(RichText::new("Size").color(t.text_dim));
            reading_label(ui, &d.size_bytes, &StateHints::default(), |v| format_bytes(*v as f64));
            next(ui);
            let pick = |dev: &Reading<String>, from_drive: Option<&Reading<String>>| -> Reading<String> {
                match from_drive {
                    Some(r) if !dev.is_value() && r.is_value() => r.clone(),
                    _ => dev.clone(),
                }
            };
            let serial = pick(&d.serial, health.map(|h| &h.identity.serial));
            let firmware = pick(&d.firmware, health.map(|h| &h.identity.firmware));
            for (k, r) in [("Serial", &serial), ("Firmware", &firmware)] {
                ui.label(RichText::new(k).color(t.text_dim));
                words_label(ui, r, &StateHints::thing(&k.to_lowercase()), |v| sanitize_inline(v, 60));
                next(ui);
            }
            if let Some(m) = d.media.value() {
                ui.label(RichText::new("Media").color(t.text_dim));
                ui.label(match m {
                    hypsicare_health::storage::MediaKind::Rotational => "rotational",
                    hypsicare_health::storage::MediaKind::SolidState => "solid state",
                });
                next(ui);
            }
        };
        if compact {
            egui::Grid::new("storage-identity").num_columns(2).spacing([14.0, 4.0]).show(ui, pairs);
        } else {
            ui.horizontal_wrapped(pairs);
        }
    });
}

/// A reading whose value is words or a name, which the monospace face of [`reading_label`] is not for.
fn words_label<T>(ui: &mut Ui, r: &Reading<T>, hints: &StateHints<'_>, text: impl FnOnce(&T) -> String) {
    match r {
        Reading::Value(v) => ui.label(text(v)),
        Reading::Unavailable(m) => state_label(ui, &describe_missing(m, hints)),
    };
}

fn loading_or_failed(ui: &mut Ui, t: &Tokens, detail: &Async<DeviceDetail>, acts: &mut Vec<Act>) {
    card(ui, t, |ui| {
        if let Some(e) = detail.error() {
            state_label(ui, &describe_missing(e, &StateHints::thing("drive health")));
            detail_prose(ui, sanitize_inline(&e.detail, 240));
            ui.add_space(theme::SPACE);
            if ui.button("Try again").clicked() {
                acts.push(Act::Refresh);
            }
        } else {
            loading(ui, "Reading the drive's health\u{2026}");
        }
    });
}

fn count_text(v: u64) -> String {
    count(v, "error", "errors")
}

fn sectors_text(v: u64) -> String {
    count(v, "sector", "sectors")
}

fn hours_text(h: u64) -> String {
    if h >= 48 { format!("{h} h ({} days)", h / 24) } else { format!("{h} h") }
}

/// What a health row means in plain words.
fn health_help(label: &str) -> &'static str {
    match label {
        "Wear" => "How much of the drive's rated write endurance is used up",
        "Media errors" => "Times the drive could not read back data it had stored",
        "Reallocated sectors" => "Bad areas the drive has replaced with spare ones",
        "Pending sectors" => "Areas that could not be read and are waiting to be replaced",
        "Unsafe shutdowns" => "Times power was lost without the drive being told first",
        "Interface CRC errors" => "Data damaged on the way between drive and computer, often a cable",
        "Critical warning" => "Warning flags the drive itself raises",
        _ => "",
    }
}

fn row(ui: &mut Ui, t: &Tokens, grid: bool, label: &str, add: impl FnOnce(&mut Ui)) {
    let name = |ui: &mut Ui| {
        let name = ui.label(RichText::new(label).color(t.text_dim));
        let help = health_help(label);
        if !help.is_empty() {
            name.on_hover_text(help);
        }
    };
    if grid {
        name(ui);
        ui.horizontal(add);
        ui.end_row();
    } else {
        // the value stands close under the label it belongs to
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            name(ui);
            ui.horizontal_wrapped(add);
        });
        ui.add_space(theme::SPACE);
    }
}

fn health_card(
    ui: &mut Ui,
    ctx: &mut ViewCtx<'_>,
    t: &Tokens,
    d: &DeviceDetail,
    note: Option<&Note>,
    acts: &mut Vec<Act>,
) {
    let unlock_cmd = d.report.unlock.as_ref().map(HelperInvocation::display);
    let hints = StateHints {
        thing: Some("drive health"),
        tool: Some("smartctl"),
        package: Some("smartmontools"),
        unlock_command: unlock_cmd.as_deref(),
        ..StateHints::default()
    };
    card(ui, t, |ui| {
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, "Health");
            if let Some(h) = d.health() {
                let src = match &h.source {
                    hypsicare_health::smart::HealthSource::Smartctl { .. } => "smartctl",
                    hypsicare_health::smart::HealthSource::NvmeCli => "nvme-cli",
                    hypsicare_health::smart::HealthSource::Helper => "the privileged helper",
                };
                caption(ui, format!("read by {src} \u{b7} {}", format_age_ms(ctx.now_ms() - d.taken_ms)));
            }
        });
        ui.add_space(theme::SPACE);
        let Some(h) = d.health() else {
            let why = d.report.health.missing_reason();
            if let Some(m) = why {
                state_label(ui, &describe_missing(m, &hints));
                if !m.detail.is_empty() {
                    detail_prose(ui, sanitize_inline(&m.detail, 300));
                }
            }
            if let Some(inv) = &d.report.unlock {
                ui.add_space(theme::SPACE);
                ui.horizontal_wrapped(|ui| {
                    if ui.button(UNLOCK_LABEL).clicked() {
                        acts.push(Act::Unlock { device: d.device.clone(), invocation: inv.clone() });
                    }
                    caption(ui, "Asks you to confirm; runs the helper once, read-only.");
                });
                dim(ui, t, format!("Command: {}", inv.display()));
                if let Some(n) = note.filter(|n| !n.ok) {
                    ui.add(egui::Label::new(RichText::new(&n.text).size(theme::SIZE_CAPTION).color(t.crit)).wrap());
                }
            }
            ui.add_space(theme::SPACE);
            prose(ui, "Findings, SMART attributes and self-tests need this reading.");
            if d.report.temperature_c.is_value() {
                ui.add_space(theme::SPACE);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Temperature (from hwmon)").color(t.text_dim));
                    reading_value(ui, &d.report.temperature_c, Unit::Celsius, ctx.prefs(), &hints);
                });
            }
            attempts(ui, t, d);
            return;
        };
        if ui.available_width() < HEALTH_GRID_MIN {
            health_rows(ui, ctx, t, h, d, &hints, false);
        } else {
            egui::Grid::new("storage-health").num_columns(2).spacing([18.0, 6.0]).show(ui, |ui| {
                health_rows(ui, ctx, t, h, d, &hints, true);
            });
        }
        attempts(ui, t, d);
        for m in h.parse_warnings.iter().take(3) {
            dim(ui, t, format!("Parser note: {}", sanitize_inline(m, 200)));
        }
    });
}

/// What the drive says about itself, always with whose claim it is.
fn overall(ui: &mut Ui, t: &Tokens, h: &DriveHealth, hints: &StateHints<'_>) {
    match &h.assessment {
        Reading::Value(SmartAssessment::ReportsPassed) => {
            ui.label("Drive reports: passed");
            caption(ui, "the drive's own self-assessment, not a verdict");
        }
        Reading::Value(SmartAssessment::ReportsFailed) => {
            ui.label(RichText::new("Drive reports: failed").color(t.crit).strong());
            caption(ui, "the drive's own self-assessment; back up what you care about");
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, hints));
        }
    }
}

fn health_rows(
    ui: &mut Ui,
    ctx: &ViewCtx<'_>,
    t: &Tokens,
    h: &DriveHealth,
    d: &DeviceDetail,
    hints: &StateHints<'_>,
    grid: bool,
) {
    let prefs: UnitPrefs = ctx.prefs();
    row(ui, t, grid, "Overall", |ui| overall(ui, t, h, hints));
    row(ui, t, grid, "Temperature", |ui| {
        reading_value(ui, &d.report.temperature_c, Unit::Celsius, prefs, hints);
        let l = &h.temperature_limits;
        let mut parts = Vec::new();
        for (name, r) in [("warning", &l.warning_c), ("critical", &l.critical_c), ("operating max", &l.operating_max_c)]
        {
            if let Some(v) = r.value() {
                parts.push(format!("{name} {}", format_value(Unit::Celsius, *v, prefs)));
            }
        }
        if !parts.is_empty() {
            caption(ui, parts.join(" \u{b7} "));
        }
    });
    row(ui, t, grid, "Wear", |ui| {
        let w = &h.wear;
        let mut any = false;
        if let Some(p) = w.percentage_used.value() {
            ui.label(RichText::new(format!("{p:.0} %")).monospace());
            ui.label("of rated endurance used");
            any = true;
        }
        if let Some(p) = w.available_spare_pct.value() {
            let th = w.spare_threshold_pct.value().map_or(String::new(), |t| format!(" (threshold {t:.0} %)"));
            caption(ui, format!("spare {p:.0} %{th}"));
            any = true;
        }
        if let Some(p) = w.ata_life_remaining_pct.value() {
            let attr = w.ata_wear_attribute.value().map_or(String::new(), |a| format!(" ({})", sanitize_inline(a, 40)));
            ui.label(RichText::new(format!("{p:.0} %")).monospace());
            ui.label(format!("life remaining{attr}"));
            any = true;
        }
        if !any {
            reading_label(ui, &w.percentage_used, hints, |v| format!("{v:.0} %"));
        }
        if let Some(b) = w.bytes_written.value() {
            caption(ui, format!("{} written", format_bytes(*b as f64)));
        }
    });
    row(ui, t, grid, "Media errors", |ui| {
        reading_label(ui, &h.media_errors, hints, |v| count_text(*v));
    });
    row(ui, t, grid, "Reallocated sectors", |ui| {
        reading_label(ui, &h.reallocated_sectors, hints, |v| sectors_text(*v));
    });
    row(ui, t, grid, "Pending sectors", |ui| {
        reading_label(ui, &h.pending_sectors, hints, |v| sectors_text(*v));
    });
    row(ui, t, grid, "Power-on hours", |ui| {
        reading_label(ui, &h.power_on_hours, hints, |v| hours_text(*v));
    });
    row(ui, t, grid, "Unsafe shutdowns", |ui| {
        reading_label(ui, &h.unsafe_shutdowns, hints, |v| v.to_string());
    });
    row(ui, t, grid, "Interface CRC errors", |ui| {
        reading_label(ui, &h.crc_errors, hints, |v| count_text(*v));
    });
    row(ui, t, grid, "Critical warning", |ui| {
        words_label(ui, &h.critical_warning_bits(), hints, |bits| {
            if bits.is_empty() {
                "none set".to_string()
            } else {
                bits.iter().map(|b| b.describe()).collect::<Vec<_>>().join("; ")
            }
        });
    });
}

fn attempts(ui: &mut Ui, t: &Tokens, d: &DeviceDetail) {
    if d.report.attempts.is_empty() {
        return;
    }
    ui.add_space(theme::SPACE);
    egui::CollapsingHeader::new(RichText::new("What was tried").size(theme::SIZE_CAPTION).color(t.text_dim))
        .id_salt(("storage-attempts", &d.device))
        .show(ui, |ui| {
            for a in &d.report.attempts {
                dim(
                    ui,
                    t,
                    format!("{} -> {}", sanitize_inline(&a.argv.join(" "), 160), sanitize_inline(&a.outcome, 120)),
                );
            }
        });
}

fn findings_card(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, d: &DeviceDetail) {
    card(ui, t, |ui| {
        section_heading(ui, "Findings");
        ui.add_space(theme::SPACE);
        if d.findings.is_empty() {
            prose(
                ui,
                "Nothing the drive reported is worth flagging. That is not a certification: a drive can report no \
                 problems and still fail.",
            );
        }
        for (i, f) in d.findings.iter().enumerate() {
            if i > 0 {
                ui.separator();
            }
            finding(ui, ctx, f);
        }
        ui.add_space(theme::SPACE);
        small_prose(ui, t.text_faint, HEALTH_DISCLAIMER);
    });
}

/// One line of the attribute table, formatted once.
#[derive(Debug, Clone)]
struct AttrRow {
    id: String,
    id_n: u32,
    name: String,
    value: String,
    value_n: Option<u64>,
    worst: String,
    threshold: String,
    raw: String,
    raw_n: Option<u64>,
    kind: String,
    failing: bool,
    tool_flag: String,
}

fn num(r: &Reading<u64>) -> (String, Option<u64>) {
    match r {
        Reading::Value(v) => (v.to_string(), Some(*v)),
        Reading::Unavailable(m) => (describe_missing(m, &StateHints::default()).words, None),
    }
}

fn attr_rows(h: &DriveHealth) -> Result<Vec<AttrRow>, Missing> {
    if let Reading::Value(list) = &h.ata_attributes {
        return Ok(list
            .iter()
            .map(|a| {
                let (value, value_n) = num(&a.value);
                let (worst, _) = num(&a.worst);
                let (threshold, _) = num(&a.threshold);
                let (raw_num, raw_n) = num(&a.raw_value);
                let raw = match &a.raw_string {
                    Reading::Value(s) => sanitize_inline(s, 40),
                    Reading::Unavailable(_) => raw_num,
                };
                AttrRow {
                    id: a.id.to_string(),
                    id_n: u32::from(a.id),
                    name: sanitize_inline(&a.name, 48),
                    value,
                    value_n,
                    worst,
                    threshold,
                    raw,
                    raw_n,
                    kind: match a.prefailure {
                        Reading::Value(true) => "pre-fail".to_string(),
                        Reading::Value(false) => "old-age".to_string(),
                        Reading::Unavailable(_) => "not reported".to_string(),
                    },
                    failing: a.when_failed.is_some(),
                    tool_flag: a.when_failed.as_deref().map(|s| sanitize_inline(s, 24)).unwrap_or_default(),
                }
            })
            .collect());
    }
    if let Reading::Value(log) = &h.nvme_log {
        let mut rows = Vec::new();
        let mut push = |name: &str, r: &Reading<u64>, unit: &str| {
            let (v, n) = num(r);
            let shown = if n.is_some() && !unit.is_empty() { format!("{v} {unit}") } else { v };
            rows.push(AttrRow {
                id: String::new(),
                id_n: u32::try_from(rows.len()).unwrap_or(u32::MAX),
                name: name.to_string(),
                value: shown,
                value_n: n,
                worst: String::new(),
                threshold: String::new(),
                raw: String::new(),
                raw_n: None,
                kind: "NVMe SMART log".to_string(),
                failing: false,
                tool_flag: String::new(),
            });
        };
        let f = |r: &Reading<f64>| -> Reading<u64> { r.as_ref().map(|v| v.round().max(0.0) as u64) };
        push("Critical warning", &log.critical_warning.as_ref().map(|v| u64::from(*v)), "");
        push("Temperature", &f(&log.temperature_c), "\u{b0}C");
        push("Available spare", &f(&log.available_spare), "%");
        push("Available spare threshold", &f(&log.available_spare_threshold), "%");
        push("Percentage used", &f(&log.percentage_used), "%");
        push("Data units read", &log.data_units_read, "");
        push("Data units written", &log.data_units_written, "");
        push("Host read commands", &log.host_reads, "");
        push("Host write commands", &log.host_writes, "");
        push("Controller busy time", &log.controller_busy_time_min, "min");
        push("Power cycles", &log.power_cycles, "");
        push("Power-on hours", &log.power_on_hours, "h");
        push("Unsafe shutdowns", &log.unsafe_shutdowns, "");
        push("Media and data integrity errors", &log.media_errors, "");
        push("Error information log entries", &log.num_err_log_entries, "");
        push("Warning composite temperature time", &log.warning_temp_time_min, "min");
        push("Critical composite temperature time", &log.critical_comp_time_min, "min");
        for (i, r) in &log.temperature_sensors_c {
            push(&format!("Temperature sensor {i}"), &f(r), "\u{b0}C");
        }
        return Ok(rows);
    }
    let m = match h.identity.protocol {
        DriveProtocol::Nvme => h.nvme_log.missing_reason(),
        _ => h.ata_attributes.missing_reason(),
    };
    Err(m.cloned().unwrap_or_else(|| Missing::unsupported("no attribute table")))
}

/// The whole line of an attribute, so that nothing is lost when a column is left out.
fn attr_tooltip(r: &AttrRow) -> String {
    let parts = [
        ("ID", &r.id),
        ("Value", &r.value),
        ("Worst", &r.worst),
        ("Threshold", &r.threshold),
        ("Raw", &r.raw),
        ("Type", &r.kind),
    ];
    let list: Vec<String> = parts.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}: {v}")).collect();
    format!("{}\n{}", r.name, list.join("\n"))
}

/// The columns of the attribute table with their priorities and greatest widths. Only ATA drives report an id, a
/// worst value, a threshold and a raw value.
fn attribute_columns(ata: bool) -> (Vec<Column<AttrRow>>, Vec<u8>, Vec<f32>) {
    fn txt(ui: &mut Ui, s: &str, failing: bool) {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        let t = theme::current(ui.ctx()).tokens;
        // a value that is missing is said in words
        let rt =
            if s.starts_with(|c: char| c.is_ascii_digit()) { RichText::new(s).monospace() } else { RichText::new(s) };
        ui.label(if failing { rt.color(t.crit) } else { rt });
    }
    let columns = vec![
        Column {
            title: "ID",
            width: 44.0,
            cmp: Some(|a: &AttrRow, b: &AttrRow| a.id_n.cmp(&b.id_n)),
            cell: |ui: &mut Ui, r: &AttrRow| txt(ui, &r.id, r.failing),
            right: false,
        },
        Column {
            title: "Attribute",
            width: 250.0,
            cmp: Some(|a: &AttrRow, b: &AttrRow| a.name.cmp(&b.name)),
            cell: |ui: &mut Ui, r: &AttrRow| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                let t = theme::current(ui.ctx()).tokens;
                let rt = RichText::new(&r.name);
                ui.label(if r.failing { rt.color(t.crit) } else { rt }).on_hover_ui(|ui| {
                    ui.label(attr_tooltip(r));
                });
                if !r.tool_flag.is_empty() {
                    ui.label(RichText::new(format!("failed: {}", r.tool_flag)).size(theme::SIZE_CAPTION).color(t.crit));
                }
            },
            right: false,
        },
        Column {
            title: "Value",
            width: 110.0,
            cmp: Some(|a: &AttrRow, b: &AttrRow| a.value_n.cmp(&b.value_n)),
            cell: |ui: &mut Ui, r: &AttrRow| txt(ui, &r.value, r.failing),
            right: false,
        },
        Column {
            title: "Worst",
            width: 60.0,
            cmp: None,
            cell: |ui: &mut Ui, r: &AttrRow| txt(ui, &r.worst, false),
            right: false,
        },
        Column {
            title: "Threshold",
            width: 90.0,
            cmp: None,
            cell: |ui: &mut Ui, r: &AttrRow| txt(ui, &r.threshold, false),
            right: false,
        },
        Column {
            title: "Raw",
            width: 150.0,
            cmp: Some(|a: &AttrRow, b: &AttrRow| a.raw_n.cmp(&b.raw_n)),
            cell: |ui: &mut Ui, r: &AttrRow| txt(ui, &r.raw, false),
            right: false,
        },
        Column {
            title: "Type",
            width: 120.0,
            cmp: Some(|a: &AttrRow, b: &AttrRow| a.kind.cmp(&b.kind)),
            cell: |ui: &mut Ui, r: &AttrRow| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                let t = theme::current(ui.ctx()).tokens;
                ui.label(RichText::new(&r.kind).size(theme::SIZE_CAPTION).color(t.text_dim));
            },
            right: false,
        },
    ];
    let layout: [(u8, f32); 7] =
        [(2, 60.0), (u8::MAX, 420.0), (u8::MAX, 260.0), (3, 90.0), (4, 120.0), (5, 280.0), (1, 160.0)];
    let kept =
        columns.into_iter().zip(layout).filter(|(c, _)| ata || ["Attribute", "Value", "Type"].contains(&c.title));
    let (columns, layout): (Vec<_>, Vec<_>) = kept.unzip();
    let (priorities, widths) = layout.into_iter().unzip();
    (columns, priorities, widths)
}

fn attributes_card(
    ui: &mut Ui,
    t: &Tokens,
    d: &DeviceDetail,
    table: &mut Option<VirtualTable<AttrRow>>,
    state: &mut TableState,
    built_for: &mut Option<(String, i64)>,
) {
    let Some(h) = d.health() else { return };
    card(ui, t, |ui| {
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, "SMART attributes");
            if let Some(tb) = table.as_ref()
                && built_for.is_some()
            {
                caption(ui, format!("{} of {} shown", tb.visible_len(), tb.len()));
            }
        });
        ui.add_space(theme::SPACE);
        let key = (d.device.clone(), d.taken_ms);
        if built_for.as_ref() != Some(&key) || table.is_none() {
            let (columns, priorities, widths) = attribute_columns(h.ata_attributes.is_value());
            let mut tb = VirtualTable::new(columns, |r: &AttrRow| format!("{} {} {} {}", r.id, r.name, r.kind, r.raw))
                .with_row_name(|r: &AttrRow| r.name.clone())
                .with_priorities(&priorities)
                .with_max_widths(&widths)
                .with_row_height(ATTR_ROW);
            match attr_rows(h) {
                Ok(rows) => tb.set_rows(rows),
                Err(_) => tb.set_rows(Vec::new()),
            }
            *table = Some(tb);
            *built_for = Some(key);
            *state = TableState::default();
        }
        if table.as_ref().is_some_and(VirtualTable::is_empty)
            && let Err(m) = attr_rows(h)
        {
            state_label(ui, &describe_missing(&m, &StateHints::thing("attribute table")));
            return;
        }
        if h.ata_attributes.is_value() {
            dim(
                ui,
                t,
                "The drive's own table. A Value at or below its Threshold means the drive counts that attribute as \
                 failed; Raw is the vendor's own count.",
            );
        }
        if h.ata_attributes.is_value() && WidthClass::of_ui(ui).is_compact() {
            dim(ui, t, "Point at an attribute name to see the columns that do not fit.");
        }
        ui.horizontal_wrapped(|ui| {
            let width = ui.available_width().min(200.0);
            ui.add(egui::TextEdit::singleline(&mut state.filter).hint_text("Filter attributes").desired_width(width));
            if !state.filter.is_empty() && ui.button("Clear").clicked() {
                state.filter.clear();
            }
        });
        ui.add_space(theme::SPACE);
        if let Some(tb) = table.as_mut() {
            // as tall as all its rows, whatever the filter leaves: the page scrolls, and the card must not jump
            let height = attribute_table_height(ui, tb.len());
            // the line that names the hidden columns comes on top of that
            ui.allocate_ui(vec2(ui.available_width(), height + theme::BUTTON_HEIGHT), |ui| {
                ui.set_min_height(height);
                tb.show(ui, ("storage-attrs", &d.device), state);
            });
        }
    });
}

/// Height of the attribute table with `rows` rows and its header, which is 4 points taller than a row.
fn attribute_table_height(ui: &Ui, rows: usize) -> f32 {
    let style = &ui.visuals().table;
    let lines = style.header_stroke.width + 2.0 * style.outer_stroke.width;
    (ATTR_ROW + style.cell_margin.sum().y) * (rows as f32 + 1.0) + 4.0 + lines
}

fn plural_min(m: u64) -> String {
    format!("about {m} min")
}

fn result_chip(ui: &mut Ui, t: &Tokens, e: &hypsicare_health::smart::SelfTestEntry) {
    match &e.result {
        SelfTestResult::Passed => {
            verdict_chip(ui, &Verdict::CompletedNoErrors);
        }
        SelfTestResult::Aborted(r) => {
            verdict_chip(ui, &Verdict::Interrupted { reason: r.clone() });
        }
        SelfTestResult::Failed(r) => {
            verdict_chip(ui, &Verdict::ProblemsDetected { count: 1 });
            caption(ui, format!("the drive reported: {}", sanitize_inline(r, 80)));
        }
        SelfTestResult::InProgress => {
            chip(ui, "In progress", t.info, false);
        }
        SelfTestResult::Unknown(s) => {
            chip(ui, &format!("Unknown result \u{2014} {}", sanitize_inline(s, 60)), t.text_faint, false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn selftest_card(
    ui: &mut Ui,
    t: &Tokens,
    d: &DeviceDetail,
    info: Option<&Reading<SelfTestInfo>>,
    awaiting_first_poll: bool,
    busy: bool,
    note: Option<&Note>,
    acts: &mut Vec<Act>,
) {
    let Some(h) = d.health() else { return };
    card(ui, t, |ui| {
        section_heading(ui, "Self-test");
        dim(ui, t, "Asks the drive to check itself in the background. It does not write your data.");
        ui.add_space(theme::SPACE);
        let supported = supports_self_test(h.identity.protocol);
        let running = matches!(
            info.and_then(Reading::value).and_then(|i| i.state.value()),
            Some(SelfTestState::InProgress { .. })
        );
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(supported.value() == Some(&true) && !busy, |ui| {
                if ui.button("Short").on_hover_text("The drive's short self-test, usually a few minutes.").clicked() {
                    acts.push(Act::SelfTest(SelfTestKind::Short));
                }
                if ui
                    .button("Extended")
                    .on_hover_text("The drive's extended self-test: a full surface read, can take hours.")
                    .clicked()
                {
                    acts.push(Act::SelfTest(SelfTestKind::Extended));
                }
            });
            ui.add_enabled_ui(supported.value() == Some(&true) && !busy && running, |ui| {
                if ui.button("Abort").on_hover_text("Asks the drive to stop the running self-test.").clicked() {
                    acts.push(Act::SelfTest(SelfTestKind::Abort));
                }
            });
            if busy {
                crate::widgets::spinner(ui);
                caption(ui, "waiting for the helper\u{2026}");
            }
        });
        if let Reading::Unavailable(m) = &supported {
            state_label(ui, &describe_missing(m, &StateHints::thing("self-test")));
        }
        ui.horizontal_wrapped(|ui| {
            for (name, r) in [("Short", &h.self_tests.short_minutes), ("Extended", &h.self_tests.extended_minutes)] {
                ui.label(RichText::new(format!("{name} test duration")).size(theme::SIZE_CAPTION).color(t.text_dim));
                reading_label(ui, r, &StateHints::default(), |m| plural_min(*m));
            }
        });
        if let Some(n) = note {
            ui.add_space(theme::SPACE);
            let color = if n.ok { t.text_dim } else { t.crit };
            ui.add(egui::Label::new(RichText::new(&n.text).size(theme::SIZE_CAPTION).color(color)).wrap());
        }
        ui.add_space(theme::SPACE);
        if awaiting_first_poll {
            loading(ui, "Asking the drive how far the test is\u{2026}");
        }
        match info {
            None => {}
            Some(Reading::Unavailable(m)) => {
                state_label(ui, &describe_missing(m, &StateHints::thing("self-test progress")));
                caption(
                    ui,
                    "Progress is read without privileges; the last known history is shown from the health read.",
                );
            }
            Some(Reading::Value(i)) => progress_and_history(ui, t, i),
        }
    });
}

fn progress_and_history(ui: &mut Ui, t: &Tokens, i: &SelfTestInfo) {
    match &i.state {
        Reading::Value(SelfTestState::InProgress { remaining_percent, kind }) => {
            let done = 100u8.saturating_sub(*remaining_percent);
            let what = match kind {
                Some(SelfTestKind::Short) => "short",
                Some(SelfTestKind::Extended) => "extended",
                _ => "a",
            };
            ui.add(
                egui::ProgressBar::new(f32::from(done) / 100.0)
                    .fill(t.progress_fill(t.accent))
                    .desired_width(ui.available_width().min(380.0))
                    .text(format!("{done} % complete \u{b7} {what} self-test running")),
            );
        }
        Reading::Value(SelfTestState::Idle) => {
            ui.label(RichText::new("No self-test is running.").color(t.text_dim));
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("self-test status")));
        }
    }
    ui.add_space(theme::SPACE);
    ui.label(RichText::new("History").strong().size(theme::SIZE_CAPTION).color(t.text_dim));
    match &i.history {
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("self-test log")));
        }
        Reading::Value(list) if list.is_empty() => {
            ui.label(RichText::new("The drive's self-test log is empty.").color(t.text_dim));
        }
        Reading::Value(list) if ui.available_width() < 620.0 => {
            for e in list.iter().take(20) {
                ui.add_space(theme::SPACE);
                ui.label(sanitize_inline(&e.kind_text, 40));
                ui.horizontal_wrapped(|ui| result_chip(ui, t, e));
                ui.horizontal_wrapped(|ui| {
                    dim(ui, t, "At drive hour");
                    reading_label(ui, &e.lifetime_hours, &StateHints::default(), |v| v.to_string());
                    dim(ui, t, "First failing LBA");
                    reading_label(ui, &e.failing_lba, &StateHints::default(), |v| v.to_string());
                });
            }
        }
        Reading::Value(list) => {
            egui::Grid::new("storage-selftest-history").num_columns(4).spacing([16.0, 4.0]).striped(true).show(
                ui,
                |ui| {
                    for h in ["Test", "Result", "At drive hour", "First failing LBA"] {
                        let r = ui.label(RichText::new(h).size(theme::SIZE_CAPTION).strong().color(t.text_dim));
                        if h == "First failing LBA" {
                            r.on_hover_text("The block address of the first spot the test could not read");
                        }
                    }
                    ui.end_row();
                    for e in list.iter().take(20) {
                        ui.label(sanitize_inline(&e.kind_text, 40));
                        ui.horizontal(|ui| result_chip(ui, t, e));
                        reading_label(ui, &e.lifetime_hours, &StateHints::default(), |v| v.to_string());
                        reading_label(ui, &e.failing_lba, &StateHints::default(), |v| v.to_string());
                        ui.end_row();
                    }
                },
            );
        }
    }
}

fn reason_text(r: MatchReason) -> &'static str {
    match r {
        MatchReason::KernelName => "names the device",
        MatchReason::ScsiAddress => "SCSI address",
        MatchReason::AtaPort => "ATA port (inferred)",
        MatchReason::NvmeController => "NVMe controller",
        MatchReason::PciController => "same controller, may be another drive",
        MatchReason::Holder => "stacked device on this drive",
    }
}

fn events_card(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, d: &DeviceDetail) {
    card(ui, t, |ui| {
        ui.horizontal_wrapped(|ui| {
            section_heading(ui, "Related kernel events");
            caption(ui, "this boot, warning or worse");
        });
        ui.add_space(theme::SPACE);
        match &d.events {
            Reading::Unavailable(m) => {
                state_label(ui, &describe_missing(m, &StateHints::thing("kernel log")));
                caption(ui, "Without the kernel log nothing can be said about drive errors it may contain.");
            }
            Reading::Value(list) if list.is_empty() => {
                ui.label("No kernel message of this boot mentions this drive.");
                caption(ui, "That is not proof the drive had no problems: only warnings and errors are looked at.");
            }
            Reading::Value(list) => {
                if ui.available_width() < 900.0 {
                    for e in list.iter().take(EVENT_ROWS) {
                        event_block(ui, ctx, t, e);
                    }
                } else {
                    let shown = &list[..list.len().min(EVENT_ROWS)];
                    let message = event_message_width(ui, shown);
                    egui::Grid::new(("storage-events", message as i32))
                        .num_columns(5)
                        .min_col_width(0.0)
                        .spacing([EVENT_GAP, theme::SPACE])
                        .striped(true)
                        .show(ui, |ui| {
                            for e in shown {
                                event_row(ui, ctx, t, e, message);
                                ui.end_row();
                            }
                        });
                }
                if list.len() > EVENT_ROWS {
                    caption(ui, format!("{} older events not listed", list.len() - EVENT_ROWS));
                }
            }
        }
    });
}

/// Gap between two columns of the event list.
const EVENT_GAP: f32 = 12.0;

/// The room for a message beside the other columns of the event list: dot, time, how it was matched and link.
fn event_message_width(ui: &Ui, list: &[RelatedEvent]) -> f32 {
    let small = egui::TextStyle::Small;
    let matched = |e: &RelatedEvent| {
        let chip = text_width(ui, crate::widgets::chips::confidence_text(e.reason.confidence()), &small);
        chip + 18.0 + ui.spacing().item_spacing.x + text_width(ui, reason_text(e.reason), &small)
    };
    let matched = list.iter().map(matched).fold(0.0, f32::max);
    let time = text_width(ui, "2026-01-02 03:04:05 UTC", &egui::TextStyle::Monospace);
    let link = text_width(ui, "Open event", &small) + 14.0;
    (ui.available_width() - 14.0 - time - matched - link - 4.0 * EVENT_GAP - 4.0).floor().max(160.0)
}

fn event_row(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, e: &RelatedEvent, message: f32) {
    severity_dot(ui, e.event.severity);
    ui.label(RichText::new(format!("{} UTC", format_utc_datetime(e.event.ts.wall_ms))).monospace().color(t.text_dim));
    ui.horizontal(|ui| {
        ui.set_min_width(message);
        ui.set_max_width(message);
        let text = sanitize_inline(&e.event.message, 200);
        ui.add(egui::Label::new(&text).truncate());
    });
    ui.horizontal(|ui| {
        confidence_chip(ui, e.reason.confidence());
        caption(ui, reason_text(e.reason));
    });
    ctx.evidence_link(ui, "Open event", &EvidenceTarget::Event(e.event.origin.clone()));
}

/// One related event in a narrow card: when and the link, the message, then how it was matched.
fn event_block(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, e: &RelatedEvent) {
    ui.horizontal_wrapped(|ui| {
        severity_dot(ui, e.event.severity);
        ui.label(
            RichText::new(format!("{} UTC", format_utc_datetime(e.event.ts.wall_ms))).monospace().color(t.text_dim),
        );
        ctx.evidence_link(ui, "Open event", &EvidenceTarget::Event(e.event.origin.clone()));
    });
    prose(ui, sanitize_inline(&e.event.message, 200));
    ui.horizontal_wrapped(|ui| {
        confidence_chip(ui, e.reason.confidence());
        caption(ui, reason_text(e.reason));
    });
    ui.add_space(theme::SPACE * 2.0);
}
