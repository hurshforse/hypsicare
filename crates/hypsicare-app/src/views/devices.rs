//! The Devices view: devices with their bus address, driver, module, firmware and state, filter chips for
//! the problems the analysis found, and a detail panel with the evidence events and the proposed changes
//! (`docs/UI_DESIGN.md` section 5).
//!
//! Data comes through [`DevicesProvider`]: the real one scans `/sys` and the kernel log through
//! `hypsicare-sysmgmt`, the demo one is a fixed synthetic machine. Every call runs as a job. Proposed
//! changes are shown with their exact command and a Copy button. **Hypsicare does not apply driver changes
//! in this version**: the Apply button is disabled and says so. The confirmation flow behind it (dialog,
//! then the provider) is kept for the day the helper has a verb and is exercised in tests by a provider that
//! records the command; the real provider refuses.

/// Said next to every proposed change and on the disabled Apply button.
pub(crate) const APPLY_NOT_PROVIDED: &str = "Hypsicare does not apply driver changes in this version.";

pub(in crate::views) mod demo;

use super::services::ui::{
    card, command_block, event_line, hidden_note, kv, kv_text, refresh_spinner, tag, toggle_button,
};
use super::{View, ViewCtx};
use crate::nav::{Badge, EvidenceTarget, ViewId};
use crate::services::jobs::Async;
use crate::services::source::package_answers;
use crate::theme::{self, Tokens};
use crate::widgets::{
    Column, ConfirmRequest, MasterDetail, Pane, PasswordPrompt, StateHints, TableState, VirtualTable, caption,
    confidence_chip, describe_missing, master_detail, page_header, page_scroll, reading_label, sanitize_inline,
    section_heading, severity_dot, state_label,
};
use egui::{RichText, Ui};
use hypsicare_core::Unavailable;
use hypsicare_core::{CancelToken, Event, EventOrigin, Finding, Missing, Reading, RealCommandRunner, SysRoot};
use hypsicare_sysmgmt::ProposedChange;
use hypsicare_sysmgmt::devices::{
    DeviceAnalysis, DeviceFinding, DeviceIssueKind, DeviceRecord, DeviceScanOptions, DeviceScanner, DeviceSnapshot,
    DriverBinding, FirmwareOutcome, ModuleRecord, PackageUpdateInfo, UpdateStatus, analyze_devices,
};
use hypsicare_sysmgmt::events::{EventQuery, JournalReader, KmsgReader, UnifiedEvents};
use std::collections::HashMap;
use std::sync::Arc;

/// Newest kernel log lines read for the analysis.
const EVENT_LIMIT: usize = 8000;
/// Modules asked for package updates.
const UPDATE_LIMIT: usize = 24;
/// Related events listed in the detail panel.
const SHOWN_EVENTS: usize = 8;

/// Everything one scan produced.
#[derive(Debug, Clone)]
pub(crate) struct DevicesData {
    /// Devices, drivers and modules.
    pub snapshot: DeviceSnapshot,
    /// Findings and the events related to each device.
    pub analysis: DeviceAnalysis,
    /// Package information per module.
    pub updates: Vec<PackageUpdateInfo>,
    /// The kernel log lines the analysis looked at.
    pub events: Vec<Event>,
    /// Why there are none, when the log could not be read: then nothing is known about failed loads.
    pub log_gap: Option<Missing>,
}

/// What the Devices view needs from the system.
pub(crate) trait DevicesProvider: Send + Sync {
    /// Scans devices and analyses them. `Err` says why nothing could be read.
    fn load(&self, cancel: &CancelToken) -> Result<DevicesData, Missing>;
    /// How many problems [`Self::load`] would find, for the rail badge: without the parts only the page shows.
    fn problems(&self, cancel: &CancelToken) -> Result<usize, Missing> {
        self.load(cancel).map(|d| count_problems(&d.analysis))
    }
    /// Makes the next [`Self::load`] ask anew for what is remembered (the package manager's list of updates).
    fn forget(&self) {}
    /// Why changes cannot be applied from here (`None` when they can).
    fn apply_blocker(&self) -> Option<String>;
    /// Applies an approved change. Only called after the confirmation dialog was accepted.
    fn apply(&self, change: &ProposedChange, cancel: &CancelToken) -> Result<String, String>;
    /// `true` for the synthetic provider.
    fn is_demo(&self) -> bool;
    /// The commands applied so far (recorded by the demo provider).
    fn applied(&self) -> Vec<String>;
}

/// The real machine.
struct RealDevices;

/// The kernel log lines of this boot, or why they could not be read.
fn kernel_log(
    runner: Arc<dyn hypsicare_core::CommandRunner>,
    root: &SysRoot,
    cancel: &CancelToken,
) -> (Vec<Event>, Option<Missing>) {
    let query = EventQuery {
        boot: hypsicare_sysmgmt::events::BootSelector::Current,
        kernel_only: true,
        limit: EVENT_LIMIT,
        ..EventQuery::default()
    };
    let unified = UnifiedEvents::new()
        .with_source(Box::new(JournalReader::new(runner)))
        .add_fallback(Box::new(KmsgReader::new(root)));
    let read = unified.read(&query, cancel);
    let gaps: Vec<String> =
        read.sources.iter().filter_map(|s| s.unavailable.as_ref().map(|m| format!("{}: {m}", s.source))).collect();
    let gap = (read.events.is_empty() && !gaps.is_empty()).then(|| Missing::error(gaps.join("; ")));
    (read.events, gap)
}

impl RealDevices {
    /// The scan, and the kernel log lines of this boot or why they could not be read.
    fn read(
        &self,
        root: &SysRoot,
        scanner: &DeviceScanner,
        options: &DeviceScanOptions,
        cancel: &CancelToken,
    ) -> Result<(DeviceSnapshot, Vec<Event>, Option<Missing>), Missing> {
        let snapshot = scanner.scan(options, cancel);
        if snapshot.devices.is_empty() && !snapshot.notes.is_empty() {
            return Err(Missing::error(snapshot.notes.join("; ")));
        }
        let (events, log_gap) = kernel_log(Arc::new(RealCommandRunner), root, cancel);
        Ok((snapshot, events, log_gap))
    }
}

impl DevicesProvider for RealDevices {
    fn load(&self, cancel: &CancelToken) -> Result<DevicesData, Missing> {
        let root = SysRoot::real();
        let scanner = DeviceScanner::new(&root, package_answers());
        let (snapshot, events, log_gap) = self.read(&root, &scanner, &DeviceScanOptions::default(), cancel)?;
        let updates = scanner.check_updates(&snapshot, UPDATE_LIMIT, cancel);
        let analysis = analyze_devices(&snapshot, &events, &updates);
        Ok(DevicesData { snapshot, analysis, updates, events, log_gap })
    }

    /// No `modinfo` and no package manager: neither versions nor updates are problems.
    fn problems(&self, cancel: &CancelToken) -> Result<usize, Missing> {
        let root = SysRoot::real();
        let scanner = DeviceScanner::new(&root, Arc::new(RealCommandRunner));
        let options = DeviceScanOptions { run_modinfo: false, ..DeviceScanOptions::default() };
        let (snapshot, events, log_gap) = self.read(&root, &scanner, &options, cancel)?;
        known_problems(count_problems(&analyze_devices(&snapshot, &events, &[])), log_gap.as_ref())
    }

    fn forget(&self) {
        package_answers().forget();
    }

    fn apply_blocker(&self) -> Option<String> {
        Some(APPLY_NOT_PROVIDED.into())
    }

    fn apply(&self, _change: &ProposedChange, _cancel: &CancelToken) -> Result<String, String> {
        Err(APPLY_NOT_PROVIDED.into())
    }

    fn is_demo(&self) -> bool {
        false
    }

    fn applied(&self) -> Vec<String> {
        Vec::new()
    }
}

// ---- rows ---------------------------------------------------------------------------------------------------

/// The driver column.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Driver {
    Bound(String),
    None,
}

/// The firmware column.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fw {
    /// Declared files all present.
    Present(usize),
    /// Some declared files are missing on disk.
    MissingFiles(usize),
    /// The module declares no firmware.
    NoneNeeded,
    /// The log shows a failed load for this device.
    LoadFailed,
}

/// One table row: a device, or a module/kernel finding that belongs to no device.
#[derive(Debug, Clone)]
struct Row {
    key: String,
    device: String,
    class: String,
    addr: String,
    driver: Driver,
    module: Reading<String>,
    module_name: Option<String>,
    firmware: Reading<Fw>,
    version: Reading<String>,
    issues: Vec<DeviceIssueKind>,
    findings: Vec<usize>,
    device_index: Option<usize>,
    candidates: Option<(Vec<String>, bool)>,
}

fn pci_class(code: u32) -> &'static str {
    match code >> 16 {
        0x01 => "Storage",
        0x02 => "Network",
        0x03 => "Display",
        0x04 => "Multimedia",
        0x06 => "Bridge",
        0x07 => "Communication",
        0x08 => "System",
        0x0c => "Serial bus",
        0x0d => "Wireless",
        _ => "PCI device",
    }
}

/// What a device is, in words. A class name of the kernel ("i2c-dev") is shown only where nothing better is known;
/// "wakeup" and "pci_bus" say nothing about the device.
fn class_name(d: &DeviceRecord) -> String {
    let word = |c: &str| match c {
        "drm" => Some("Display"),
        "net" => Some("Network"),
        "nvme" | "block" => Some("Storage"),
        "sound" => Some("Audio"),
        "video4linux" => Some("Camera"),
        "bluetooth" => Some("Bluetooth"),
        _ => None,
    };
    if let Some(w) = d.class_devices.iter().find_map(|c| word(&c.class)) {
        return w.into();
    }
    match (d.bus.as_str(), d.class_code) {
        ("pci", Some(c)) => pci_class(c).into(),
        ("usb", _) => "USB device".into(),
        (b, _) => {
            let other = d.class_devices.iter().map(|c| c.class.as_str()).find(|c| !matches!(*c, "wakeup" | "pci_bus"));
            sanitize_inline(other.unwrap_or(b), 16)
        }
    }
}

fn issue_rank(k: DeviceIssueKind) -> u8 {
    match k {
        DeviceIssueKind::ModuleLoadFailed => 0,
        DeviceIssueKind::FirmwareLoadFailed => 1,
        DeviceIssueKind::SuspectedConflict => 2,
        DeviceIssueKind::NoDriver => 3,
        DeviceIssueKind::UpdateAvailable => 4,
        DeviceIssueKind::KernelTaint => 5,
    }
}

fn issue_word(k: DeviceIssueKind) -> &'static str {
    match k {
        DeviceIssueKind::NoDriver => "no driver",
        DeviceIssueKind::ModuleLoadFailed => "load failed",
        DeviceIssueKind::FirmwareLoadFailed => "firmware failed",
        DeviceIssueKind::KernelTaint => "tainted",
        DeviceIssueKind::SuspectedConflict => "conflict",
        DeviceIssueKind::UpdateAvailable => "update",
    }
}

fn issue_color(k: DeviceIssueKind, t: &Tokens) -> egui::Color32 {
    match k {
        DeviceIssueKind::ModuleLoadFailed | DeviceIssueKind::FirmwareLoadFailed => t.crit,
        _ if is_problem(k) => t.warn,
        _ => t.info,
    }
}

fn is_problem(k: DeviceIssueKind) -> bool {
    matches!(
        k,
        DeviceIssueKind::NoDriver
            | DeviceIssueKind::ModuleLoadFailed
            | DeviceIssueKind::FirmwareLoadFailed
            | DeviceIssueKind::SuspectedConflict
    )
}

fn count_problems(a: &DeviceAnalysis) -> usize {
    a.findings.iter().filter(|f| is_problem(f.kind)).count()
}

/// The number of problems found, unless that is none and the kernel log could not be read: failed loads are only seen
/// there, so "no problems" would be a guess.
fn known_problems(found: usize, log_gap: Option<&Missing>) -> Result<usize, Missing> {
    match log_gap {
        Some(m) if found == 0 => Err(m.clone()),
        _ => Ok(found),
    }
}

fn badge_for(problems: usize) -> Option<Badge> {
    u32::try_from(problems).ok().filter(|n| *n > 0).map(Badge::Count)
}

fn names_in(subject: &str) -> Vec<&str> {
    subject.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// Why no candidate module is named for a device without a driver.
fn no_candidates(modalias: &Reading<String>, list_read: bool) -> Missing {
    match modalias {
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
            Missing::not_present("the device reports no modalias")
        }
        Reading::Unavailable(_) => Missing::error("the modalias of the device could not be read"),
        Reading::Value(_) if list_read => Missing::not_present("no module claims this device"),
        Reading::Value(_) => Missing::error("the module alias list could not be read"),
    }
}

/// Where a row stands before the user sorts the list: what is wrong first, then what a person plugs in or
/// buys, and the firmware's own objects, of which a computer has hundreds, last.
fn row_order(r: &Row) -> (u8, u8, String) {
    let issue = r.issues.first().map_or(u8::MAX, |k| issue_rank(*k));
    let bus = match r.key.split(':').next().unwrap_or_default() {
        "pci" => 0,
        "usb" => 1,
        "acpi" | "platform" | "pnp" => 3,
        _ => 2,
    };
    (issue, bus, r.device.to_lowercase())
}

/// Turns a scan into table rows with the findings linked to them, in [`row_order`]. Pure.
fn build_rows(data: &DevicesData) -> Vec<Row> {
    let snap = &data.snapshot;
    let an = &data.analysis;
    let mut rows: Vec<Row> = Vec::new();
    for (i, d) in snap.devices.iter().enumerate() {
        let key = format!("{}:{}", d.bus, d.name);
        let (driver, module_name, candidates) = match &d.binding {
            DriverBinding::Bound { driver, module, .. } => (Driver::Bound(driver.clone()), module.clone(), None),
            DriverBinding::Unbound { candidates, candidates_known } => (
                Driver::None,
                None,
                Some((candidates.iter().map(|c| c.module.clone()).collect::<Vec<_>>(), *candidates_known)),
            ),
        };
        let module: Reading<String> = match (&d.binding, &module_name, &candidates) {
            (_, Some(m), _) => Reading::Value(m.clone()),
            (DriverBinding::Bound { .. }, None, _) => Reading::Value("built in".into()),
            (DriverBinding::Unbound { candidates, candidates_known: true }, ..) if !candidates.is_empty() => {
                let c = &candidates[0];
                Reading::Value(format!("{} ({})", c.module, if c.loaded { "loaded" } else { "not loaded" }))
            }
            (_, _, Some((_, known))) => Reading::Unavailable(no_candidates(&d.modalias, *known)),
            _ => Reading::Unavailable(Missing::not_present("no module claims this device")),
        };
        let mrec: Option<&ModuleRecord> = module_name.as_deref().and_then(|m| snap.module(m));
        let version = match (&module_name, mrec) {
            (Some(_), Some(m)) => m.version.clone(),
            (Some(_), None) => Reading::Unavailable(Missing::unsupported("the module was not inspected")),
            _ => Reading::Unavailable(Missing::not_present("no module is bound")),
        };
        let observed_failed = an
            .firmware
            .iter()
            .any(|f| f.device.as_deref() == Some(key.as_str()) && matches!(f.outcome, FirmwareOutcome::Failed { .. }));
        let firmware = if observed_failed {
            Reading::Value(Fw::LoadFailed)
        } else {
            match mrec {
                Some(m) => m.firmware_on_disk.clone().map(|(p, miss)| match (p, miss) {
                    (_, n) if n > 0 => Fw::MissingFiles(n),
                    (0, 0) => Fw::NoneNeeded,
                    (p, _) => Fw::Present(p),
                }),
                None => Reading::Unavailable(Missing::not_present("no module is bound")),
            }
        };
        rows.push(Row {
            key,
            device: d
                .description
                .as_deref()
                .map_or_else(|| format!("{}:{}", d.bus, d.name), |s| sanitize_inline(s, 60)),
            class: class_name(d),
            addr: format!("{}:{}", d.bus, d.name),
            driver,
            module,
            module_name,
            firmware,
            version,
            issues: Vec::new(),
            findings: Vec::new(),
            device_index: Some(i),
            candidates,
        });
    }
    // link findings to rows; the ones that belong to no device become rows of their own
    for (fi, f) in an.findings.iter().enumerate() {
        let mut linked = false;
        for r in &mut rows {
            let hit = match f.kind {
                DeviceIssueKind::UpdateAvailable => data.updates.iter().any(|u| {
                    u.package.value().is_some_and(|p| *p == f.subject) && Some(&u.module) == r.module_name.as_ref()
                }),
                DeviceIssueKind::SuspectedConflict => {
                    let names = names_in(&f.subject);
                    let rivals: Vec<String> = r
                        .device_index
                        .and_then(|i| snap.devices.get(i))
                        .map(|d| match &d.binding {
                            DriverBinding::Bound { rivals, .. } => rivals.iter().map(|c| c.module.clone()).collect(),
                            DriverBinding::Unbound { .. } => Vec::new(),
                        })
                        .unwrap_or_default();
                    r.module_name.as_deref().is_some_and(|m| names.contains(&m))
                        && (rivals.iter().any(|x| names.contains(&x.as_str())) || names.len() > 1)
                }
                DeviceIssueKind::KernelTaint => false,
                _ => f.subject == r.key || r.module_name.as_deref() == Some(f.subject.as_str()),
            };
            if hit {
                r.findings.push(fi);
                r.issues.push(f.kind);
                linked = true;
            }
        }
        if !linked {
            let (class, device) = match f.kind {
                DeviceIssueKind::KernelTaint => ("Kernel", "Kernel taint".to_string()),
                _ => ("Module", sanitize_inline(&f.subject, 60)),
            };
            rows.push(Row {
                key: format!("finding:{fi}"),
                device,
                class: class.into(),
                addr: String::new(),
                driver: Driver::None,
                module: Reading::Unavailable(Missing::not_present("not a device")),
                module_name: None,
                firmware: Reading::Unavailable(Missing::not_present("not a device")),
                version: Reading::Unavailable(Missing::not_present("not a device")),
                issues: vec![f.kind],
                findings: vec![fi],
                device_index: None,
                candidates: None,
            });
        }
    }
    for r in &mut rows {
        r.issues.sort_by_key(|k| issue_rank(*k));
        r.issues.dedup();
    }
    rows.sort_by_cached_key(row_order);
    rows
}

fn driver_cell(ui: &mut Ui, r: &Row) {
    let t = theme::current(ui.ctx()).tokens;
    match &r.driver {
        Driver::Bound(d) => {
            ui.add(egui::Label::new(RichText::new(sanitize_inline(d, 40)).color(t.text)).truncate());
        }
        Driver::None if r.issues.contains(&DeviceIssueKind::NoDriver) => {
            ui.label(RichText::new("none bound").color(t.warn)).on_hover_text("No driver is bound to this device.");
        }
        Driver::None if r.device_index.is_some() => {
            ui.label(RichText::new("none").color(t.text_dim)).on_hover_text("No driver is bound; none is expected.");
        }
        Driver::None => {}
    }
}

fn module_cell(ui: &mut Ui, r: &Row) {
    // most drivers have the name of their module: said once, the few that differ stand out
    if let (Driver::Bound(d), Some(m)) = (&r.driver, &r.module_name)
        && d == m
    {
        let t = theme::current(ui.ctx()).tokens;
        ui.label(RichText::new("same").color(t.text_faint))
            .on_hover_text(format!("The module has the name of the driver: {}", sanitize_inline(m, 40)));
        return;
    }
    reading_label(ui, &r.module, &StateHints::thing("kernel module"), |v| sanitize_inline(v, 40));
}

fn firmware_cell(ui: &mut Ui, r: &Row) {
    let t = theme::current(ui.ctx()).tokens;
    match &r.firmware {
        Reading::Value(Fw::LoadFailed) => {
            ui.label(RichText::new("load failed").color(t.crit))
                .on_hover_text("The kernel log shows a failed firmware load.");
        }
        Reading::Value(Fw::MissingFiles(n)) => {
            ui.label(RichText::new(format!("{n} missing")).color(t.warn))
                .on_hover_text("Declared firmware files not found under /lib/firmware.");
        }
        Reading::Value(Fw::Present(n)) => {
            ui.label(RichText::new(format!("{n} present")).color(t.text));
        }
        Reading::Value(Fw::NoneNeeded) => {
            ui.label(RichText::new("none").color(t.text_dim));
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("firmware information")));
        }
    }
}

fn version_cell(ui: &mut Ui, r: &Row) {
    reading_label(ui, &r.version, &StateHints::thing("module version"), |v| sanitize_inline(v, 24));
}

fn state_cell(ui: &mut Ui, r: &Row) {
    let t = theme::current(ui.ctx()).tokens;
    if r.issues.is_empty() {
        ui.label(RichText::new("ok").color(t.accent_2));
        return;
    }
    let Some(k) = r.issues.first() else { return };
    let color = issue_color(*k, &t);
    // the count of further issues keeps its room; the word truncates in what is left
    let more = r.issues.len() - 1;
    if more == 0 {
        state_word(ui, *k, color);
        return;
    }
    let width = (ui.available_width() - 28.0).max(0.0);
    ui.allocate_ui_with_layout(
        egui::vec2(width, ui.available_height()),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| state_word(ui, *k, color),
    );
    ui.label(RichText::new(format!("+{more}")).color(t.text_faint)).on_hover_ui(|ui| {
        let words: Vec<&str> = r.issues.iter().skip(1).map(|k| issue_word(*k)).collect();
        ui.label(format!("Also: {}", words.join(", ")));
    });
}

fn state_word(ui: &mut Ui, k: DeviceIssueKind, color: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(issue_word(k)).color(color)).truncate())
        .on_hover_text(format!("{}\nSee the detail panel for the evidence and the proposed change.", issue_word(k)));
}

/// Which columns go first on a narrow list: Module (which mostly repeats the driver), Version, Firmware, Class,
/// Address, Driver. Device and State always stay; everything dropped is in the details panel.
const COLUMN_PRIORITIES: [u8; 8] = [u8::MAX, 4, 5, 6, 1, 3, 2, u8::MAX];

/// The name is what a device is found by: the other columns go before it gets narrower than this.
const COLUMN_MIN_WIDTHS: [f32; 8] = [200.0, 72.0, 122.0, 88.0, 90.0, 100.0, 84.0, 100.0];

/// How wide the columns may get on a wide window: the long names first. State takes the rest.
const COLUMN_MAX_WIDTHS: [f32; 8] = [400.0, 110.0, 180.0, 160.0, 330.0, 130.0, 160.0, 124.0];

fn columns() -> Vec<Column<Row>> {
    vec![
        Column {
            title: "Device",
            width: 200.0,
            cmp: Some(|a: &Row, b: &Row| a.device.cmp(&b.device)),
            cell: |ui: &mut Ui, r: &Row| {
                let t = theme::current(ui.ctx()).tokens;
                ui.add(egui::Label::new(RichText::new(&r.device).color(t.text)).truncate());
            },
            right: false,
        },
        Column {
            title: "Class",
            width: 72.0,
            cmp: Some(|a: &Row, b: &Row| a.class.cmp(&b.class)),
            cell: |ui: &mut Ui, r: &Row| {
                let t = theme::current(ui.ctx()).tokens;
                ui.add(egui::Label::new(RichText::new(&r.class).color(t.text_dim)).truncate());
            },
            right: false,
        },
        Column {
            title: "Address",
            width: 124.0,
            cmp: Some(|a: &Row, b: &Row| a.addr.cmp(&b.addr)),
            cell: |ui: &mut Ui, r: &Row| {
                let t = theme::current(ui.ctx()).tokens;
                // a device without a name is called by its address, which then says nothing new
                let color = if r.addr == r.device { t.text_faint } else { t.text_dim };
                ui.add(egui::Label::new(RichText::new(&r.addr).monospace().color(color)).truncate());
            },
            right: false,
        },
        Column {
            title: "Driver",
            width: 88.0,
            cmp: Some(|a: &Row, b: &Row| format!("{:?}", a.driver).cmp(&format!("{:?}", b.driver))),
            cell: driver_cell,
            right: false,
        },
        Column {
            title: "Module",
            width: 90.0,
            cmp: Some(|a: &Row, b: &Row| a.module.value().cmp(&b.module.value())),
            cell: module_cell,
            right: false,
        },
        Column { title: "Firmware", width: 100.0, cmp: None, cell: firmware_cell, right: false },
        Column {
            title: "Version",
            width: 84.0,
            cmp: Some(|a: &Row, b: &Row| a.version.value().cmp(&b.version.value())),
            cell: version_cell,
            right: false,
        },
        Column {
            title: "State",
            width: 124.0,
            cmp: Some(|a: &Row, b: &Row| {
                a.issues
                    .first()
                    .map(|k| issue_rank(*k))
                    .unwrap_or(9)
                    .cmp(&b.issues.first().map(|k| issue_rank(*k)).unwrap_or(9))
            }),
            cell: state_cell,
            right: false,
        },
    ]
}

fn search_text(r: &Row) -> String {
    format!("{} {} {} {}", r.device, r.class, r.addr, r.module.value().cloned().unwrap_or_default())
}

// ---- the view -----------------------------------------------------------------------------------------------

/// A change waiting for the answer of the confirmation dialog.
#[derive(Debug, Clone)]
struct PendingApply {
    change: ProposedChange,
}

/// The Devices view.
pub struct DevicesView {
    badge_probe: super::BadgeProbe,
    provider: Option<Arc<dyn DevicesProvider>>,
    load: Async<DevicesData>,
    load_error: Option<Missing>,
    rows: Vec<Row>,
    ev_index: HashMap<EventOrigin, usize>,
    search: String,
    f_nodriver: bool,
    f_load: bool,
    f_conflict: bool,
    f_update: bool,
    table: VirtualTable<Row>,
    tstate: TableState,
    rows_dirty: bool,
    /// The search or a filter changed: the narrow layout goes back to the list, which is what changed.
    to_list: bool,
    selected: Option<String>,
    apply: Async<(String, String)>,
    pending: Option<PendingApply>,
    running: Option<String>,
    last_outcome: Option<(String, Result<String, String>)>,
    loaded_once: bool,
}

impl std::fmt::Debug for DevicesView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevicesView").field("selected", &self.selected).finish_non_exhaustive()
    }
}

impl Default for DevicesView {
    fn default() -> Self {
        Self {
            badge_probe: super::BadgeProbe::default(),
            provider: None,
            load: Async::default(),
            load_error: None,
            rows: Vec::new(),
            ev_index: HashMap::new(),
            search: String::new(),
            f_nodriver: false,
            f_load: false,
            f_conflict: false,
            f_update: false,
            table: VirtualTable::new(columns(), search_text)
                .with_row_name(|r: &Row| r.device.clone())
                .with_priorities(&COLUMN_PRIORITIES)
                .with_min_widths(&COLUMN_MIN_WIDTHS)
                .with_max_widths(&COLUMN_MAX_WIDTHS),
            tstate: TableState::default(),
            rows_dirty: false,
            to_list: false,
            selected: None,
            apply: Async::default(),
            pending: None,
            running: None,
            last_outcome: None,
            loaded_once: false,
        }
    }
}

impl DevicesView {
    fn with_provider(p: Arc<dyn DevicesProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    /// A view on the synthetic demo machine (what `--demo` shows).
    #[must_use]
    pub fn demo() -> Self {
        Self::with_provider(Arc::new(demo::DemoDevices::new(hypsicare_core::Timestamp::now().wall_ms)))
    }

    /// A demo view whose Apply works synthetically (the confirmation flow, for tests).
    #[must_use]
    pub fn demo_applying() -> Self {
        Self::with_provider(Arc::new(demo::DemoDevices::applying(hypsicare_core::Timestamp::now().wall_ms)))
    }

    /// A demo view whose applied changes fail.
    #[must_use]
    pub fn demo_failing_apply() -> Self {
        Self::with_provider(Arc::new(demo::DemoDevices::failing(hypsicare_core::Timestamp::now().wall_ms)))
    }

    /// A demo view whose scan fails.
    #[must_use]
    pub fn demo_scan_error() -> Self {
        Self::with_provider(Arc::new(demo::FailingDevices))
    }

    /// A demo view of a machine without devices.
    #[must_use]
    pub fn demo_empty() -> Self {
        Self::with_provider(Arc::new(demo::EmptyDevices))
    }

    /// The commands a demo provider recorded as applied (always empty on the real system).
    #[must_use]
    pub fn applied_commands(&self) -> Vec<String> {
        self.provider.as_ref().map(|p| p.applied()).unwrap_or_default()
    }

    /// The key of the selected row (`bus:address`).
    #[must_use]
    pub fn selected_key(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn DevicesProvider> {
        if let Some(p) = &self.provider {
            return Arc::clone(p);
        }
        let p: Arc<dyn DevicesProvider> =
            if ctx.state.synthetic { Arc::new(demo::DemoDevices::new(ctx.now_ms())) } else { Arc::new(RealDevices) };
        self.provider = Some(Arc::clone(&p));
        p
    }

    fn start_load(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        self.badge_probe.yield_to_view();
        self.load.start(&ctx.services.jobs, "devices-scan", move |cancel| p.load(cancel));
    }

    fn badge(&mut self, ctx: &mut ViewCtx<'_>) {
        // a scan that failed says nothing about problems: the badge stays as it was
        if self.load.error().is_none()
            && let Some(d) = self.load.value()
            && let Ok(n) = known_problems(count_problems(&d.analysis), d.log_gap.as_ref())
        {
            ctx.state.set_badge(ViewId::Devices, badge_for(n));
            self.badge_probe.answered(super::BADGE_DEVICES);
        }
    }

    fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.load.poll() {
            self.load_error = self.load.error().cloned();
            match self.load.value() {
                Some(d) => {
                    self.rows = build_rows(d);
                    self.ev_index = d.events.iter().enumerate().map(|(i, e)| (e.origin.clone(), i)).collect();
                }
                None => self.rows.clear(),
            }
            self.rows_dirty = true;
            self.loaded_once = true;
            self.badge(ctx);
            if self.selected.as_ref().is_none_or(|k| !self.rows.iter().any(|r| &r.key == k)) {
                // land on the first problem
                let first = self.rows.iter().find(|r| r.issues.iter().any(|k| is_problem(*k))).map(|r| r.key.clone());
                self.selected = first;
            }
        }
        if self.apply.poll() {
            let (cmd, res) = match self.apply.value() {
                Some((c, out)) => (c.clone(), Ok(out.clone())),
                None => (
                    self.running.clone().unwrap_or_default(),
                    Err(self.apply.error().map(|m| m.to_string()).unwrap_or_default()),
                ),
            };
            match &res {
                Ok(_) => ctx.toast_ok(format!("Done: {cmd}")),
                Err(e) => ctx.toast_error(format!("{cmd} failed: {}", sanitize_inline(e, 160))),
            }
            self.last_outcome = Some((cmd, res));
            self.running = None;
            self.apply.clear();
            self.start_load(ctx);
        }
        if self.pending.is_some()
            && let Some(answer) = ctx.confirmed("devices-apply")
        {
            let p = self.pending.take();
            if answer && let Some(p) = p {
                let prov = self.provider(ctx);
                let cmd = p.change.display_command();
                self.running = Some(cmd.clone());
                let change = p.change;
                self.apply.start(&ctx.services.jobs, "devices-apply", move |cancel| {
                    prov.apply(&change, cancel).map(|out| (cmd.clone(), out)).map_err(Missing::error)
                });
            }
        }
        if self.rows_dirty {
            self.build_table();
        }
    }

    fn passes(&self, r: &Row) -> bool {
        let q = self.search.trim().to_lowercase();
        let has = |f: &dyn Fn(DeviceIssueKind) -> bool| r.issues.iter().any(|k| f(*k));
        (q.is_empty() || search_text(r).to_lowercase().contains(&q))
            && (!self.f_nodriver || has(&|k| k == DeviceIssueKind::NoDriver))
            && (!self.f_load
                || has(&|k| matches!(k, DeviceIssueKind::ModuleLoadFailed | DeviceIssueKind::FirmwareLoadFailed)))
            && (!self.f_conflict || has(&|k| k == DeviceIssueKind::SuspectedConflict))
            && (!self.f_update || has(&|k| k == DeviceIssueKind::UpdateAvailable))
    }

    fn build_table(&mut self) {
        self.rows_dirty = false;
        let rows: Vec<Row> = self.rows.iter().filter(|r| self.passes(r)).cloned().collect();
        self.table.set_rows(rows);
        self.sync_selection_index();
    }

    /// `rows` is a list that was read, now or before a refresh that failed: only then do its counts mean anything.
    fn listed(&self) -> bool {
        self.loaded_once && self.load.value().is_some()
    }

    fn sync_selection_index(&mut self) {
        self.tstate.selected = self
            .selected
            .as_ref()
            .and_then(|k| (0..self.table.len()).find(|&i| self.table.row(i).is_some_and(|r| &r.key == k)));
    }

    fn count(&self, f: impl Fn(DeviceIssueKind) -> bool) -> usize {
        self.rows.iter().filter(|r| r.issues.iter().any(|k| f(*k))).count()
    }

    fn request_apply(&mut self, ctx: &mut ViewCtx<'_>, change: &ProposedChange) {
        ctx.confirm(ConfirmRequest {
            id: "devices-apply".into(),
            title: "Apply this change?".into(),
            summary: change.description.clone(),
            command: Some(change.display_command()),
            password: if change.requires_privilege { PasswordPrompt::Pkexec } else { PasswordPrompt::None },
            confirm_label: "Apply".into(),
            destructive: false,
        });
        self.pending = Some(PendingApply { change: change.clone() });
    }

    // ---- drawing -----------------------------------------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let summary = self.load.value().map_or_else(String::new, |d| {
            let kernel = match &d.snapshot.kernel_release {
                Reading::Value(k) => format!("kernel {}", sanitize_inline(k, 40)),
                Reading::Unavailable(_) => "kernel version unknown".into(),
            };
            let taint = match &d.snapshot.taint {
                Reading::Value(ti) if !ti.flags.is_empty() => {
                    let letters: Vec<String> = ti.flags.iter().map(|f| f.letter.to_string()).collect();
                    format!(" \u{b7} tainted ({})", letters.join(", "))
                }
                _ => String::new(),
            };
            format!("{} devices \u{b7} {kernel}{taint}", d.snapshot.devices.len())
        });
        page_header(ui, &t, "Devices", &summary, |ui| {
            refresh_spinner(ui, self.load.is_loading() && self.listed());
            if ui.button("Refresh").on_hover_text("Reads devices, drivers and the kernel log again").clicked() {
                self.provider(ctx).forget();
                self.start_load(ctx);
            }
        });
    }

    fn filter_bar(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        let focus_search = ctx.state.focus_search;
        let listed = self.listed();
        let count = |f: fn(DeviceIssueKind) -> bool| listed.then(|| self.count(f));
        let counts = [
            count(|k| k == DeviceIssueKind::NoDriver),
            count(|k| matches!(k, DeviceIssueKind::ModuleLoadFailed | DeviceIssueKind::FirmwareLoadFailed)),
            count(|k| k == DeviceIssueKind::SuspectedConflict),
            count(|k| k == DeviceIssueKind::UpdateAvailable),
        ];
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            let width = ui.available_width().min(190.0);
            let r =
                ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search devices").desired_width(width));
            if focus_search {
                r.request_focus();
            }
            changed |= r.changed();
            let chips: [(&str, &mut bool, Option<usize>); 4] = [
                ("No driver bound", &mut self.f_nodriver, counts[0]),
                ("Load failures", &mut self.f_load, counts[1]),
                ("Suspected conflicts", &mut self.f_conflict, counts[2]),
                ("Updates available", &mut self.f_update, counts[3]),
            ];
            for (label, on, count) in chips {
                let r = ui.add_enabled(listed, toggle_button(&t, label, *on, count));
                if r.on_disabled_hover_text("The device list has not been read").clicked() {
                    *on = !*on;
                    changed = true;
                }
            }
            // a list without a match has the same button under its sentence
            let nothing = listed && self.table.is_empty();
            if (self.f_nodriver || self.f_load || self.f_conflict || self.f_update || !self.search.is_empty())
                && !nothing
                && ui.button("Clear filters").clicked()
            {
                self.clear_filters();
            }
        });
        if changed {
            self.rows_dirty = true;
            self.to_list = true;
        }
    }

    fn clear_filters(&mut self) {
        self.f_nodriver = false;
        self.f_load = false;
        self.f_conflict = false;
        self.f_update = false;
        self.search.clear();
        self.rows_dirty = true;
        self.to_list = true;
    }

    /// Draws the list. Returns `true` when the user clicked a row.
    fn table_area(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) -> bool {
        if self.load.is_loading() && !self.listed() {
            ui.add_space(16.0);
            crate::widgets::loading(ui, "Reading the device list\u{2026}");
            return false;
        }
        if let Some(m) = self.load_error.as_ref().filter(|_| self.load.value().is_none()) {
            ui.add_space(8.0);
            state_label(ui, &describe_missing(m, &StateHints::thing("device list")));
            if !m.detail.is_empty() {
                caption(ui, sanitize_inline(&m.detail, 240));
            }
            if ui.button("Try again").clicked() {
                self.start_load(ctx);
            }
            return false;
        }
        if self.rows.is_empty() {
            ui.add_space(8.0);
            caption(ui, "No devices were found under /sys/bus.");
            return false;
        }
        if self.table.is_empty() {
            ui.add_space(8.0);
            ui.label("No device matches the search and filters.");
            if ui.button("Clear search and filters").clicked() {
                self.clear_filters();
            }
            return false;
        }
        let r = ui
            .scope(|ui| {
                ui.style_mut().interaction.selectable_labels = false;
                self.table.show(ui, "devices-table", &mut self.tstate)
            })
            .inner;
        if let Some(i) = r.clicked {
            self.selected = self.table.row(i).map(|r| r.key.clone());
            self.last_outcome = None;
        }
        r.clicked.is_some()
    }

    fn detail_panel(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let Some(row) = self.selected.as_ref().and_then(|k| self.rows.iter().find(|r| &r.key == k)).cloned() else {
            ui.add_space(6.0);
            caption(ui, "Select a device to see its evidence and the changes that could help.");
            return;
        };
        let Some(data) = self.load.value() else { return };
        let findings: Vec<DeviceFinding> =
            row.findings.iter().filter_map(|i| data.analysis.findings.get(*i)).cloned().collect();
        let device: Option<DeviceRecord> = row.device_index.and_then(|i| data.snapshot.devices.get(i)).cloned();
        let module: Option<ModuleRecord> = row.module_name.as_deref().and_then(|m| data.snapshot.module(m)).cloned();
        let related: Vec<(EventOrigin, Option<Event>)> = device
            .as_ref()
            .and_then(|d| data.analysis.device_events.get(&format!("{}:{}", d.bus, d.name)))
            .map(|v| {
                v.iter()
                    .take(SHOWN_EVENTS)
                    .map(|o| (o.clone(), self.ev_index.get(o).and_then(|i| data.events.get(*i)).cloned()))
                    .collect()
            })
            .unwrap_or_default();
        let updates: Vec<PackageUpdateInfo> =
            data.updates.iter().filter(|u| Some(&u.module) == row.module_name.as_ref()).cloned().collect();
        let blocker = self.provider.as_ref().and_then(|p| p.apply_blocker());
        let mut to_apply: Option<ProposedChange> = None;
        let busy = self.running.is_some();
        let hidden = self.tstate.selected.is_none();

        egui::ScrollArea::vertical().id_salt("devices-detail").auto_shrink([false, false]).show(ui, |ui| {
            if hidden {
                hidden_note(ui);
            }
            ui.add(egui::Label::new(RichText::new(&row.device).text_style(theme::section_style())).wrap());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&row.class).color(t.text_dim));
                if !row.addr.is_empty() {
                    ui.label(RichText::new(&row.addr).monospace().color(t.text_dim));
                }
            });
            if !row.issues.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for k in &row.issues {
                        tag(ui, issue_word(*k), issue_color(*k, &t), "A finding of the analysis");
                    }
                });
            }
            // what is wrong comes before what could be done about it
            for f in &findings {
                ui.add_space(8.0);
                finding_card(ui, ctx, &t, &f.finding);
            }
            let proposals: Vec<&ProposedChange> = findings.iter().flat_map(|f| f.proposed.iter()).collect();
            if !proposals.is_empty() {
                ui.add_space(8.0);
                section_heading(ui, "Proposed changes");
                if let Some(b) = &blocker {
                    ui.add(egui::Label::new(RichText::new(b.as_str()).color(t.text)).wrap());
                    caption(ui, "To make a change, copy the command and run it yourself in a terminal.");
                } else {
                    caption(ui, "Nothing runs until you confirm. Hypsicare shows the exact command first.");
                    if self.provider.as_ref().is_some_and(|p| p.is_demo()) {
                        caption(ui, "Test provider: Apply is simulated and changes nothing.");
                    }
                }
                for p in proposals {
                    card(ui, &t, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(sanitize_inline(&p.description, 300)).color(t.text)).wrap(),
                        );
                        command_block(ui, &t, &p.display_command());
                        ui.horizontal_wrapped(|ui| {
                            let resp = ui.add_enabled(blocker.is_none() && !busy, egui::Button::new("Apply\u{2026}"));
                            let resp = match &blocker {
                                Some(b) => resp.on_disabled_hover_text(b.clone()),
                                None => resp.on_hover_text("Opens a confirmation first"),
                            };
                            if resp.clicked() {
                                to_apply = Some(p.clone());
                            }
                            if p.requires_privilege {
                                ui.label(
                                    RichText::new("the command needs root")
                                        .color(t.text_faint)
                                        .size(theme::SIZE_CAPTION),
                                );
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            }
            if let Some((cmd, res)) = &self.last_outcome {
                ui.add_space(4.0);
                match res {
                    Ok(o) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Done: {}", sanitize_inline(cmd, 160))).color(t.accent_2),
                            )
                            .wrap(),
                        );
                        caption(ui, sanitize_inline(o, 200));
                    }
                    Err(e) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Failed: {}", sanitize_inline(cmd, 160))).color(t.crit),
                            )
                            .wrap(),
                        );
                        caption(ui, sanitize_inline(e, 240));
                    }
                }
            }
            if self.running.is_some() {
                ui.horizontal(|ui| {
                    crate::widgets::spinner(ui);
                    caption(ui, "Applying\u{2026}");
                });
            }
            if !related.is_empty() {
                ui.add_space(8.0);
                section_heading(ui, "Related events");
                for (origin, e) in &related {
                    event_line(ui, ctx, origin, e.as_ref());
                }
            }

            if device.is_none() && module.is_none() && updates.is_empty() {
                return;
            }
            ui.add_space(8.0);
            egui::CollapsingHeader::new(RichText::new("Device details").strong()).default_open(true).show(ui, |ui| {
                if let Some(d) = &device {
                    match &d.modalias {
                        Reading::Value(v) => kv_text(ui, &t, "Modalias", v, 120),
                        Reading::Unavailable(m) => kv(ui, &t, "Modalias", |ui| {
                            state_label(ui, &describe_missing(m, &StateHints::thing("modalias")));
                        }),
                    }
                    if let (Some(v), Some(i)) = (&d.vendor_id, &d.device_id) {
                        kv_text(ui, &t, "Vendor:device", &format!("{v}:{i}"), 20);
                    }
                    if let Some(c) = d.class_code {
                        kv_text(ui, &t, "Class code", &format!("{c:#08x}"), 12);
                    }
                    if !d.class_devices.is_empty() {
                        let names: Vec<String> =
                            d.class_devices.iter().map(|c| format!("{}/{}", c.class, c.name)).collect();
                        kv_text(ui, &t, "Class devices", &names.join(", "), 120);
                    }
                    kv_text(ui, &t, "Syspath", &d.syspath, 120);
                    match &d.binding {
                        DriverBinding::Bound { driver, rivals, .. } => {
                            kv_text(ui, &t, "Driver", driver, 40);
                            for c in rivals {
                                let state = if c.loaded { "loaded" } else { "not loaded" };
                                let block = c.blocked_by.as_ref().map_or(String::new(), |b| {
                                    format!(", blocked by {}", sanitize_inline(&b.source, 80))
                                });
                                kv_text(ui, &t, "Also claims it", &format!("{} ({state}{block})", c.module), 140);
                            }
                        }
                        DriverBinding::Unbound { .. } => match &row.candidates {
                            Some((c, true)) if !c.is_empty() => {
                                kv_text(ui, &t, "Candidate modules", &c.join(", "), 120)
                            }
                            other => {
                                let known = other.as_ref().is_some_and(|(_, k)| *k);
                                let thing = if known { "matching module" } else { "module aliases" };
                                kv(ui, &t, "Candidate modules", |ui| {
                                    state_label(
                                        ui,
                                        &describe_missing(
                                            &no_candidates(&d.modalias, known),
                                            &StateHints::thing(thing),
                                        ),
                                    );
                                })
                            }
                        },
                    }
                }
                if let Some(m) = &module {
                    ui.add_space(4.0);
                    section_heading(ui, "Module");
                    kv(ui, &t, "Name", |ui| {
                        ui.label(RichText::new(&m.name).monospace());
                    });
                    kv(ui, &t, "Version", |ui| {
                        reading_label(ui, &m.version, &StateHints::thing("module version"), |v| sanitize_inline(v, 40));
                    });
                    kv(ui, &t, "Source", |ui| {
                        reading_label(ui, &m.in_tree, &StateHints::thing("in-tree state"), |v| {
                            if *v { "in the kernel tree".into() } else { "out of tree".into() }
                        });
                    });
                    if let Reading::Value(tn) = &m.taint
                        && !tn.is_empty()
                    {
                        kv_text(ui, &t, "Taints with", tn, 20);
                    }
                    kv(ui, &t, "Firmware files", |ui| {
                        reading_label(ui, &m.firmware_on_disk, &StateHints::thing("firmware list"), |(p, miss)| {
                            format!("{p} present, {miss} missing")
                        });
                    });
                }
                for u in &updates {
                    kv(ui, &t, "Package", |ui| {
                        reading_label(ui, &u.package, &StateHints::thing("owning package"), |v| sanitize_inline(v, 60));
                        reading_label(ui, &u.installed, &StateHints::thing("installed version"), |v| {
                            sanitize_inline(v, 30)
                        });
                        reading_label(ui, &u.update, &StateHints::thing("update state"), |s| match s {
                            UpdateStatus::Available { version } => {
                                format!("update to {}", sanitize_inline(version, 30))
                            }
                            UpdateStatus::UpToDate => "up to date".into(),
                        });
                    });
                }
            });
        });
        if let Some(p) = to_apply {
            self.request_apply(ctx, &p);
        }
    }
}

fn finding_card(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens, f: &Finding) {
    card(ui, t, |ui| {
        ui.horizontal_wrapped(|ui| {
            severity_dot(ui, f.severity);
            confidence_chip(ui, f.confidence);
        });
        ui.add(egui::Label::new(RichText::new(sanitize_inline(&f.title, 160)).strong().color(t.text)).wrap());
        ui.add(egui::Label::new(RichText::new(sanitize_inline(&f.summary, 400)).color(t.text_dim)).wrap());
        for e in &f.evidence {
            ui.add_space(2.0);
            caption(ui, format!("Evidence: {}", sanitize_inline(&e.description, 200)));
            if !e.events.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for (i, o) in e.events.iter().enumerate() {
                        ctx.evidence_link(ui, &format!("Event {}", i + 1), &EvidenceTarget::Event(o.clone()));
                    }
                });
            }
        }
        for m in &f.missing {
            caption(ui, format!("Missing: {}", sanitize_inline(m, 200)));
        }
        for n in &f.next_tests {
            caption(ui, format!("Next test: {}", sanitize_inline(n, 200)));
        }
    });
}

impl View for DevicesView {
    fn id(&self) -> ViewId {
        ViewId::Devices
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.start_load(ctx);
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {}

    fn background_tick(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.provider(ctx);
        let mut probe = std::mem::take(&mut self.badge_probe);
        probe.tick(ctx, ViewId::Devices, super::BADGE_DEVICES, move |_| {
            Some(Box::new(move |cancel| p.problems(cancel).map(badge_for)))
        });
        self.badge_probe = probe;
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.poll(ctx);
        if self.load.is_loading() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
        }
        let t = ctx.tokens();
        page_scroll(ui, "devices-page", 440.0, |ui| {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx);
            ui.add_space(4.0);
            self.filter_bar(ui, ctx);
            ui.add_space(4.0);
            if let Some(d) = self.load.value() {
                if let Some(m) = &self.load_error {
                    super::services::ui::earlier_result(ui, &t, m);
                    ui.add_space(4.0);
                }
                if let Some(m) = &d.log_gap {
                    let why = sanitize_inline(&m.to_string(), 240);
                    let text = format!(
                        "Failed firmware and module loads are not listed: the kernel log could not be read. {why}"
                    );
                    super::services::ui::notice(ui, t.warn, |ui| {
                        ui.add(egui::Label::new(RichText::new(text).color(t.text)).wrap())
                    });
                    ui.add_space(4.0);
                }
            }
            let name =
                self.selected.as_ref().and_then(|k| self.rows.iter().find(|r| &r.key == k)).map(|r| r.device.clone());
            let layout = MasterDetail::new("devices", name.as_deref()).panel_width(272.0).min_list_width(520.0);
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
