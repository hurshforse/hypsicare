//! The Hardware view: what this machine is, exactly. CPU and topology, caches, memory modules and timings,
//! GPUs with their driver block, PCIe devices with the current and the maximum link (a degraded link is
//! flagged), motherboard, BIOS/UEFI, firmware, drives, network adapters, USB, and the kernel, distribution and
//! loaded drivers, all from `hypsicare-inventory`.
//!
//! The inventory is read by a background job (it can run optional tools such as `nvidia-smi`), never on the UI
//! thread. The header offers `Save snapshot` and `Compare with`: a snapshot is the whole inventory written to
//! the snapshot directory, and compare mode lists only what differs from it (old to new), with notable
//! changes such as a new BIOS, microcode, kernel, GPU driver, memory module, PCIe link or drive firmware
//! highlighted.
//!
//! Values that need root (DIMM details, board serial numbers) show as `needs permission`. For the DIMM details
//! the view explains the privileged helper and shows its exact command behind an `Unlock...` button; the button
//! asks for confirmation (the shell's confirm dialog shows the command and the password notice). Where the
//! helper is not installed there is no such button, but the command of a tool that prints the same details. The
//! demo records the call on a fake and starts nothing.

#[path = "hardware/compare.rs"]
mod compare;
#[path = "hardware/demo.rs"]
mod demo;
#[path = "hardware/provider.rs"]
mod provider;
#[path = "hardware/sections.rs"]
mod sections;

use super::{View, ViewCtx};
use crate::nav::ViewId;
use crate::services::jobs::Async;
use crate::units::format_utc_datetime;
use crate::widgets::{
    ConfirmRequest, Glyph, PasswordPrompt, StateHints, caption, chip, describe_missing, page_header, paint_glyph,
    sanitize_inline, state_label, text_width,
};
use compare::Compare;
use egui::containers::menu::MenuButton;
use egui::{Align, Atom, Button, CornerRadius, Frame, Layout, Margin, RichText, ScrollArea, Stroke, Ui, Vec2};
use hypsicare_core::{Missing, Paths, SysRoot};
use hypsicare_inventory::InventorySnapshot;
use provider::{
    DemoHardwareProvider, DemoMode, HardwareProvider, LiveHardwareProvider, StoredSnapshot, dmi_unlock_command,
};
use sections::Action;
use std::sync::Arc;

/// Id of the confirmation for the DIMM unlock.
const UNLOCK_CONFIRM_ID: &str = "hardware-unlock-dmi";

/// Under this height the snapshot buttons scroll with the sections instead of staying above them.
const PINNED_MIN_HEIGHT: f32 = 560.0;
/// Seconds a section is held at the top after "Go to section", while it and its neighbours open.
const JUMP_SECS: f64 = 0.5;

/// The Hardware view.
#[derive(Default)]
pub struct HardwareView {
    provider: Option<Arc<dyn HardwareProvider>>,
    fake: Option<Arc<DemoHardwareProvider>>,
    started: bool,
    scan: Async<InventorySnapshot>,
    scan_error: Option<Missing>,
    current: Option<Arc<InventorySnapshot>>,
    scans: u64,
    list: Async<Vec<StoredSnapshot>>,
    list_error: Option<Missing>,
    stored: Vec<StoredSnapshot>,
    stored_loaded: bool,
    save: Async<StoredSnapshot>,
    cmp_job: Async<Compare>,
    cmp_pending: Option<String>,
    cmp_error: Option<Missing>,
    compare: Option<Compare>,
    notable_only: bool,
    unlock: Async<String>,
    open_all: Option<bool>,
    /// The section asked for with "Go to section", and until when it is held at the top.
    jump: Option<(&'static str, f64)>,
}

impl std::fmt::Debug for HardwareView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardwareView")
            .field("scans", &self.scans)
            .field("stored", &self.stored.len())
            .finish_non_exhaustive()
    }
}

/// `detail (reason)` for a missing reading, with untrusted text cleaned.
fn why(m: &Missing) -> String {
    let d = sanitize_inline(&m.detail, 240);
    if d.is_empty() { m.kind.label().to_string() } else { format!("{d} ({})", m.kind.label()) }
}

/// The side of the caret of a [`caret_menu`].
const CARET: f32 = 10.0;

/// The width of the button of a [`caret_menu`].
fn caret_menu_width(ui: &Ui, label: &str) -> f32 {
    let s = ui.spacing();
    text_width(ui, label, &egui::TextStyle::Button) + s.icon_spacing + CARET + 2.0 * s.button_padding.x + 2.0
}

/// A button that opens a menu, with the caret that says so inside its outline.
fn caret_menu(ui: &mut Ui, label: &str, content: impl FnOnce(&mut Ui)) -> egui::Response {
    let caret = Atom::paint(Vec2::splat(CARET), |ui: &Ui, args| {
        paint_glyph(ui.painter(), args.rect, Glyph::CaretDown, args.fallback_text_color);
    });
    MenuButton::from_button(Button::new((label, caret))).ui(ui, content).0
}

impl HardwareView {
    fn with_provider(p: Arc<dyn HardwareProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    fn with_demo(p: DemoHardwareProvider) -> Self {
        let p = Arc::new(p);
        Self { provider: Some(p.clone()), fake: Some(p), ..Self::default() }
    }

    /// A view over the synthetic demo machine: one baseline snapshot saved two days earlier and one unreadable
    /// snapshot file in the store. Nothing is read from or written to the machine.
    #[must_use]
    pub fn demo() -> Self {
        Self::with_demo(DemoHardwareProvider::new())
    }

    /// The demo machine with an empty snapshot store.
    #[must_use]
    pub fn demo_empty_store() -> Self {
        Self::with_demo(DemoHardwareProvider::with_mode(DemoMode::EmptyStore))
    }

    /// The demo machine without the privileged helper.
    #[must_use]
    pub fn demo_without_helper() -> Self {
        Self::with_demo(DemoHardwareProvider::with_mode(DemoMode::NoHelper))
    }

    /// The demo machine whose inventory scan fails with `why`.
    #[must_use]
    pub fn demo_scan_fails(why: Missing) -> Self {
        Self::with_demo(DemoHardwareProvider::with_mode(DemoMode::CollectFails(why)))
    }

    /// The demo machine whose snapshots cannot be written (`why`).
    #[must_use]
    pub fn demo_save_fails(why: Missing) -> Self {
        Self::with_demo(DemoHardwareProvider::with_mode(DemoMode::SaveFails(why)))
    }

    /// The real collector over a fixture directory tree (no tools are run) with snapshots kept under `paths`.
    #[must_use]
    pub fn over_fixture(root: SysRoot, paths: Paths) -> Self {
        Self::with_provider(Arc::new(LiveHardwareProvider::over_fixture(root, paths)))
    }

    /// The helper commands (as argv) that the user confirmed so far. Only the demo provider records them.
    #[must_use]
    pub fn unlock_calls(&self) -> Vec<Vec<String>> {
        self.fake.as_ref().map(|f| f.unlock_calls()).unwrap_or_default()
    }

    /// Whether a finished inventory scan is on screen.
    #[must_use]
    pub fn has_scan(&self) -> bool {
        self.current.is_some()
    }

    /// How many scans finished so far.
    #[must_use]
    pub fn scans(&self) -> u64 {
        self.scans
    }

    /// The reason of the last failed scan, if the last scan failed.
    #[must_use]
    pub fn scan_error(&self) -> Option<&Missing> {
        self.scan_error.as_ref()
    }

    /// How many snapshots the store listed (readable or not).
    #[must_use]
    pub fn stored_count(&self) -> usize {
        self.stored.len()
    }

    /// Whether the snapshot list was loaded at least once.
    #[must_use]
    pub fn stored_loaded(&self) -> bool {
        self.stored_loaded
    }

    /// Whether compare mode is on and its result is on screen.
    #[must_use]
    pub fn is_comparing(&self) -> bool {
        self.compare.is_some()
    }

    /// The number of lines shown by compare mode, and how many of them are notable.
    #[must_use]
    pub fn compare_counts(&self) -> Option<(usize, usize)> {
        self.compare.as_ref().map(|c| (c.lines.len(), c.lines.iter().filter(|l| l.notable).count()))
    }

    fn ensure_provider(&mut self, ctx: &ViewCtx<'_>) {
        if self.provider.is_none() {
            self.provider = Some(if ctx.state.synthetic {
                let p = Arc::new(DemoHardwareProvider::new());
                self.fake = Some(p.clone());
                p
            } else {
                Arc::new(LiveHardwareProvider::new(ctx.state.paths.clone()))
            });
        }
    }

    fn start_scan(&mut self, ctx: &ViewCtx<'_>) {
        let Some(p) = self.provider.clone() else { return };
        self.scan.start(&ctx.services.jobs, "hardware-scan", move |cancel| p.collect(cancel));
    }

    fn start_list(&mut self, ctx: &ViewCtx<'_>) {
        let Some(p) = self.provider.clone() else { return };
        self.list.start(&ctx.services.jobs, "hardware-snapshots", move |_| p.list());
    }

    fn start_compare(&mut self, ctx: &ViewCtx<'_>, id: String) {
        let (Some(p), Some(cur)) = (self.provider.clone(), self.current.clone()) else { return };
        self.cmp_pending = Some(id.clone());
        self.cmp_error = None;
        self.cmp_job.start(&ctx.services.jobs, "hardware-compare", move |cancel| {
            let old = p.load(&id)?;
            cancel.check().map_err(|_| Missing::error("the comparison was cancelled"))?;
            Ok(Compare::new(id, &old, &cur))
        });
    }

    fn start_save(&mut self, ctx: &ViewCtx<'_>) {
        let (Some(p), Some(cur)) = (self.provider.clone(), self.current.clone()) else { return };
        let snap = InventorySnapshot::clone(&cur);
        self.save.start(&ctx.services.jobs, "hardware-save", move |_| p.save(&snap));
    }

    fn start_unlock(&mut self, ctx: &ViewCtx<'_>) {
        let Some(p) = self.provider.clone() else { return };
        let argv: Vec<String> = provider::DMI_UNLOCK_ARGV.iter().map(|s| (*s).to_string()).collect();
        self.unlock.start(&ctx.services.jobs, "hardware-unlock", move |_| p.unlock(&argv));
    }

    /// Moves finished jobs into the view.
    fn absorb(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.scan.poll() {
            if let Some(snap) = self.scan.take_value() {
                self.current = Some(Arc::new(snap));
                self.scan_error = None;
                self.scans += 1;
                if let Some(id) = self.compare.as_ref().map(|c| c.with.clone()) {
                    self.start_compare(ctx, id);
                }
            } else if let Some(e) = self.scan.error() {
                self.scan_error = Some(e.clone());
            }
        }
        if self.list.poll() {
            if let Some(v) = self.list.take_value() {
                self.stored = v;
                self.list_error = None;
                self.stored_loaded = true;
            } else if let Some(e) = self.list.error() {
                self.list_error = Some(e.clone());
            }
        }
        if self.save.poll() {
            if let Some(s) = self.save.take_value() {
                let when =
                    s.taken.as_ref().map_or_else(|_| s.id.clone(), |ms| format!("{} UTC", format_utc_datetime(*ms)));
                ctx.toast_ok(format!("Snapshot saved ({when})"));
                self.start_list(ctx);
            } else if let Some(e) = self.save.error() {
                ctx.toast_error(format!("Could not save the snapshot: {}", why(e)));
            }
        }
        if self.cmp_job.poll() {
            self.cmp_pending = None;
            if let Some(c) = self.cmp_job.take_value() {
                self.compare = Some(c);
                self.cmp_error = None;
            } else if let Some(e) = self.cmp_job.error() {
                self.cmp_error = Some(e.clone());
                self.compare = None;
            }
        }
        if self.unlock.poll() {
            if let Some(out) = self.unlock.take_value() {
                let _ = out;
                ctx.toast_ok("The helper finished; re-reading the inventory");
                self.start_scan(ctx);
            } else if let Some(e) = self.unlock.error() {
                ctx.toast_warn(format!("Memory details were not unlocked: {}", why(e)));
            }
        }
        if ctx.confirmed(UNLOCK_CONFIRM_ID) == Some(true) {
            self.start_unlock(ctx);
        }
    }

    fn newest_saved_ms(&self) -> Option<i64> {
        self.stored.iter().filter_map(|s| s.taken.as_ref().ok().copied()).max()
    }

    /// The title row, which stays in place: the markers and the way to a section.
    fn title_row(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let demo = self.provider.as_ref().is_some_and(|p| p.origin() == "demo");
        let loading = self.scan.is_loading() && self.current.is_some();
        let failed = self.scan_error.is_some() && self.current.is_some();
        let sections = self.current.is_some() && self.compare.is_none() && self.cmp_pending.is_none();
        let now = ui.input(|i| i.time);
        let can_scan = !self.scan.is_loading();
        let mut rescan = false;
        page_header(ui, &t, "Hardware", "What this machine is made of", |ui| {
            // the spinner's room is kept, so that the header does not move during a refresh
            if loading {
                ui.add(crate::widgets::spinner_sized(14.0));
            } else {
                ui.allocate_space(egui::vec2(14.0, 14.0));
            }
            if demo {
                chip(ui, "demo data", t.info, false)
                    .on_hover_text("Demo mode: this is a made-up machine. Nothing was read from yours.");
            }
            if failed {
                chip(ui, "scan failed", t.warn, true)
                    .on_hover_text("The last refresh failed; the previous scan is shown.");
            }
            if sections {
                caret_menu(ui, "Go to section", |ui| {
                    for name in sections::TITLES {
                        if ui.button(name).clicked() {
                            self.jump = Some((name, now + JUMP_SECS));
                            ui.close();
                        }
                    }
                });
            }
            rescan = ui
                .add_enabled(can_scan, egui::Button::new("Refresh"))
                .on_hover_text("Reads the inventory again.")
                .clicked();
        });
        if rescan {
            self.start_scan(ctx);
        }
    }

    /// The saved snapshot and what can be done with the inventory.
    fn actions(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let store = self.provider.as_ref().map(|p| p.store_description()).unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let saved = if let Some(ms) = self.newest_saved_ms() {
                format!("Snapshot saved {} UTC", format_utc_datetime(ms))
            } else if self.list_error.is_some() {
                "Snapshots unavailable".to_string()
            } else if self.stored_loaded {
                "No snapshot saved yet".to_string()
            } else {
                "Looking for saved snapshots\u{2026}".to_string()
            };
            ui.label(RichText::new(saved).color(t.text));
            let ready = self.current.is_some();
            if ui
                .add_enabled(ready && !self.save.is_loading(), egui::Button::new("Save snapshot"))
                .on_hover_text(format!(
                    "Keeps the inventory shown here for a later comparison.\nFolder: {}",
                    sanitize_inline(&store, 200)
                ))
                .clicked()
            {
                self.start_save(ctx);
            }
            let mut chosen: Option<String> = None;
            // a disabled part of a wrapping row has to be told its width, or it does not wrap
            let size = egui::vec2(caret_menu_width(ui, "Compare with"), ui.spacing().interact_size.y);
            ui.allocate_ui(size, |ui| {
                ui.add_enabled_ui(ready, |ui| {
                    caret_menu(ui, "Compare with", |ui| {
                        if self.stored.is_empty() {
                            ui.label(RichText::new("No saved snapshots").color(t.text_dim));
                        }
                        for s in &self.stored {
                            match &s.taken {
                                Ok(ms) => {
                                    let active = self.compare.as_ref().is_some_and(|c| c.with == s.id);
                                    let label = format!("{} UTC", format_utc_datetime(*ms));
                                    if crate::widgets::selectable_label(ui, active, label).clicked() {
                                        chosen = Some(s.id.clone());
                                        ui.close();
                                    }
                                }
                                Err(e) => {
                                    ui.add_enabled(
                                        false,
                                        egui::Label::new(format!("{} (unreadable)", sanitize_inline(&s.id, 30))),
                                    )
                                    .on_disabled_hover_text(sanitize_inline(e, 200));
                                }
                            }
                        }
                    })
                    .on_hover_text("Lists what changed since a saved snapshot.");
                });
            });
            if let Some(id) = chosen {
                self.start_compare(ctx, id);
            }
            // a comparison has no sections to open
            if self.compare.is_none() && self.cmp_pending.is_none() {
                if ui.button("Expand all").clicked() {
                    self.open_all = Some(true);
                }
                if ui.button("Collapse all").clicked() {
                    self.open_all = Some(false);
                }
            }
        });
        let scanned = self
            .current
            .as_ref()
            .map_or_else(String::new, |s| format!("Scanned {} UTC. ", format_utc_datetime(s.taken_at.wall_ms)));
        caption(ui, format!("{scanned}Nothing here changes the system."));
        ui.add_space(4.0);
    }

    fn failure_box(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, m: &Missing) {
        let t = ctx.tokens();
        let tint = egui::Color32::from_rgba_unmultiplied(t.crit.r(), t.crit.g(), t.crit.b(), 22);
        Frame::new()
            .fill(tint)
            .stroke(Stroke::new(1.0, t.crit))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Could not read the hardware inventory").strong());
                ui.label(RichText::new(why(m)).color(t.text_dim));
                ui.add_space(4.0);
                if ui.button("Try again").clicked() {
                    self.start_scan(ctx);
                }
            });
    }

    fn saved_list(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        let mut compare_with: Option<String> = None;
        egui::CollapsingHeader::new(format!("Saved snapshots ({})", self.stored.len()))
            .id_salt("hardware-saved-snapshots")
            .default_open(false)
            .open(self.open_all.map(|_| false))
            .show(ui, |ui| {
                if let Some(e) = &self.list_error {
                    state_label(ui, &describe_missing(e, &StateHints::thing("snapshot list")));
                }
                if self.stored.is_empty() && self.list_error.is_none() {
                    caption(
                        ui,
                        "Nothing saved yet. Press Save snapshot to keep the current inventory for later comparison.",
                    );
                }
                for s in &self.stored {
                    ui.horizontal(|ui| match &s.taken {
                        Ok(ms) => {
                            ui.label(format!("{} UTC", format_utc_datetime(*ms)));
                            ui.label(RichText::new(sanitize_inline(&s.id, 40)).monospace().color(t.text_faint));
                            if ui.add_enabled(self.current.is_some(), egui::Button::new("Compare")).clicked() {
                                compare_with = Some(s.id.clone());
                            }
                        }
                        Err(e) => {
                            ui.label(RichText::new(sanitize_inline(&s.id, 40)).monospace());
                            let st = crate::widgets::reading::describe_state(
                                crate::widgets::DataState::ReadFailed,
                                Some(e),
                                &StateHints::thing("snapshot"),
                            );
                            state_label(ui, &st);
                        }
                    });
                }
            });
        if let Some(id) = compare_with {
            self.start_compare(ctx, id);
        }
    }

    fn compare_body(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        if let Some(cmp) = self.compare.take() {
            let mut exit = false;
            let old_label = format!("Snapshot of {} UTC", format_utc_datetime(cmp.old_taken_ms));
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Compare mode").strong());
                if self.cmp_pending.is_some() {
                    crate::widgets::spinner(ui);
                }
                exit = ui.button("Exit compare").clicked();
                caption(ui, "Only what differs from the saved snapshot is listed.");
            });
            ui.add_space(4.0);
            if !exit {
                compare::show(ui, &t, &cmp, &mut self.notable_only, &old_label);
                self.compare = Some(cmp);
            }
        } else if self.cmp_pending.is_some() {
            ui.horizontal(|ui| {
                crate::widgets::spinner(ui);
                ui.label("Comparing\u{2026}");
            });
        }
    }

    fn body(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if let Some(e) = self.cmp_error.clone() {
            let t = ctx.tokens();
            ui.horizontal_wrapped(|ui| {
                chip(ui, "compare failed", t.warn, true);
                ui.label(RichText::new(why(&e)).color(t.text_dim));
                if ui.button("Dismiss").clicked() {
                    self.cmp_error = None;
                }
            });
            ui.add_space(4.0);
        }
        self.saved_list(ui, ctx);
        ui.add_space(6.0);
        let Some(cur) = self.current.clone() else {
            if let Some(e) = self.scan_error.clone() {
                self.failure_box(ui, ctx, &e);
            } else {
                crate::widgets::loading(ui, "Reading the hardware inventory\u{2026}");
            }
            return;
        };
        if self.compare.is_some() || self.cmp_pending.is_some() {
            self.compare_body(ui, ctx);
            return;
        }
        if let Some(e) = self.scan_error.clone() {
            let t = ctx.tokens();
            ui.horizontal_wrapped(|ui| {
                chip(ui, "refresh failed", t.warn, true);
                ui.label(RichText::new(why(&e)).color(t.text_dim));
                if ui.button("Try again").clicked() {
                    self.start_scan(ctx);
                }
            });
            ui.add_space(4.0);
        }
        let command = dmi_unlock_command();
        let jump = self.jump.map(|(name, _)| name);
        if let Some((_, until)) = self.jump {
            if ui.input(|i| i.time) >= until {
                self.jump = None;
            }
            ui.ctx().request_repaint();
        }
        let env = sections::Env {
            jump,
            tokens: ctx.tokens(),
            scan_ms: cur.taken_at.wall_ms,
            unlock_command: &command,
            can_unlock: self.provider.as_ref().is_some_and(|p| p.can_unlock()),
            open: self.open_all.take(),
            driver_facts: &|g| match &self.provider {
                Some(p) => p.driver_facts(g),
                None => crate::driver::DriverFacts::from_gpu(g),
            },
        };
        let mut actions = Vec::new();
        sections::show_all(ui, &env, &cur, &mut actions);
        for a in actions {
            match a {
                Action::Unlock => ctx.confirm(ConfirmRequest {
                    id: UNLOCK_CONFIRM_ID.into(),
                    title: "Unlock memory module details".into(),
                    summary: "Runs Hypsicare's read-only helper once to read the SMBIOS memory tables (maker, part number, serial, \
                              voltage, rated speed). It changes nothing on this machine."
                        .into(),
                    command: Some(command.clone()),
                    password: PasswordPrompt::Pkexec,
                    confirm_label: "Run helper".into(),
                    destructive: false,
                }),
            }
        }
    }
}

impl View for HardwareView {
    fn id(&self) -> ViewId {
        ViewId::Hardware
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.ensure_provider(ctx);
        if !self.started {
            self.started = true;
            self.start_scan(ctx);
        }
        self.start_list(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.ensure_provider(ctx);
        if !self.started {
            self.started = true;
            self.start_scan(ctx);
            self.start_list(ctx);
        }
        self.absorb(ctx);
        ui.add_space(crate::theme::SPACE);
        self.title_row(ui, ctx);
        let pinned = ui.available_height() >= PINNED_MIN_HEIGHT;
        if pinned {
            self.actions(ui, ctx);
        }
        ScrollArea::vertical().id_salt("hardware-body").auto_shrink([false, false]).show(ui, |ui| {
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                if !pinned {
                    self.actions(ui, ctx);
                }
                self.body(ui, ctx);
            });
        });
        if self.scan.is_loading()
            || self.list.is_loading()
            || self.cmp_job.is_loading()
            || self.save.is_loading()
            || self.unlock.is_loading()
        {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}
