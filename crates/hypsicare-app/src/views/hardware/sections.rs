//! The collapsible sections of the Hardware view. Every leaf is a [`Reading`] drawn through the shared
//! widgets, so a value that could not be read says why (`needs permission`, `not present`, `asleep`, ...)
//! and is never shown as `0` or blank.

use crate::theme::{self, Tokens};
use crate::widgets::reading::describe_state;
use crate::widgets::{DataState, StateHints, caption, chip, reading_label, sanitize_inline, state_label};
use egui::{CollapsingHeader, Color32, CornerRadius, Frame, Grid, Margin, RichText, ScrollArea, Stroke, Ui, vec2};
use hypsicare_core::{Reading, Unavailable};
use hypsicare_inventory::{
    CacheKind, Drive, FirmwareDevice, FirmwareMode, Gpu, InventorySnapshot, KernelModule, MemoryModule, NetAdapter,
    NetKind, NvidiaFlavor, PciDevice, Transport, UsbDevice,
};

/// What the sections need from the view.
pub(crate) struct Env<'a> {
    pub(crate) tokens: Tokens,
    /// The exact helper command shown by the unlock block.
    pub(crate) unlock_command: &'a str,
    /// Whether `Unlock...` can run the helper from this window (the demo's fake can; the live provider cannot yet).
    pub(crate) can_unlock: bool,
    /// Forces every section open or closed for this frame (Expand all / Collapse all).
    pub(crate) open: Option<bool>,
    /// Package, update and last reset of a GPU's driver, from the view's provider.
    pub(crate) driver_facts: &'a dyn Fn(&Gpu) -> crate::driver::DriverFacts,
}

/// Something the user asked for inside a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Pressed `Unlock...` on the DIMM details.
    Unlock,
}

fn rv<T>(ui: &mut Ui, r: &Reading<T>, thing: &str, f: impl FnOnce(&T) -> String) {
    reading_label(ui, r, &StateHints::thing(thing), |v| sanitize_inline(&f(v), 200));
}

fn rv_h<T>(ui: &mut Ui, r: &Reading<T>, hints: &StateHints<'_>, f: impl FnOnce(&T) -> String) {
    reading_label(ui, r, hints, |v| sanitize_inline(&f(v), 200));
}

fn key(ui: &mut Ui, env: &Env<'_>, label: &str) {
    ui.label(RichText::new(label).color(env.tokens.text_dim));
}

/// One `label  value` row of a grid.
fn kv<T>(ui: &mut Ui, env: &Env<'_>, label: &str, r: &Reading<T>, f: impl FnOnce(&T) -> String) {
    key(ui, env, label);
    rv(ui, r, &label.to_lowercase(), f);
    ui.end_row();
}

fn kv_h<T>(
    ui: &mut Ui,
    env: &Env<'_>,
    label: &str,
    r: &Reading<T>,
    hints: &StateHints<'_>,
    f: impl FnOnce(&T) -> String,
) {
    key(ui, env, label);
    rv_h(ui, r, hints, f);
    ui.end_row();
}

// the signature must match `Fn(&String)`, the value type of the text readings
#[allow(clippy::ptr_arg)]
fn text(s: &String) -> String {
    nonblank(s.clone())
}

/// A text that is never blank: an empty value reads `(empty)`.
fn nonblank(s: String) -> String {
    if s.trim().is_empty() { "(empty)".to_string() } else { s }
}

/// The items joined, or `none` for an empty list.
fn list<T: ToString>(items: &[T], sep: &str) -> String {
    if items.is_empty() { "none".to_string() } else { items.iter().map(T::to_string).collect::<Vec<_>>().join(sep) }
}

fn bytes(v: &u64) -> String {
    crate::units::format_bytes(*v as f64)
}

fn number<T: std::fmt::Display>(v: &T) -> String {
    v.to_string()
}

fn yes_no(v: &bool) -> String {
    if *v { "yes" } else { "no" }.to_string()
}

fn enabled(v: &bool) -> String {
    if *v { "enabled" } else { "disabled" }.to_string()
}

fn ghz(khz: &u64) -> String {
    format!("{:.2} GHz", *khz as f64 / 1_000_000.0)
}

fn mts(v: &u32) -> String {
    format!("{v} MT/s")
}

fn grid(ui: &mut Ui, id: impl std::hash::Hash + std::fmt::Debug, add: impl FnOnce(&mut Ui)) {
    Grid::new(id).num_columns(2).spacing(vec2(18.0, 4.0)).show(ui, add);
}

fn section(ui: &mut Ui, env: &Env<'_>, title: &str, default_open: bool, add: impl FnOnce(&mut Ui)) {
    let header = RichText::new(title).text_style(theme::section_style());
    CollapsingHeader::new(header).id_salt(("hardware-section", title)).default_open(default_open).open(env.open).show(
        ui,
        |ui| {
            ui.add_space(2.0);
            add(ui);
            ui.add_space(4.0);
        },
    );
}

fn scrolled(ui: &mut Ui, id: &str, max_height: f32, add: impl FnOnce(&mut Ui)) {
    ScrollArea::both().id_salt(id).max_height(max_height).auto_shrink([false, true]).show(ui, add);
}

fn head(ui: &mut Ui, env: &Env<'_>, label: &str) {
    ui.label(RichText::new(label).color(env.tokens.text_dim).strong());
}

/// A proportional table cell, shortened to `max` characters (the full text is the tooltip).
fn plain(ui: &mut Ui, s: &str, max: usize) {
    let short = nonblank(sanitize_inline(s, max));
    let r = ui.label(&short);
    if s.chars().count() > max {
        r.on_hover_text(sanitize_inline(s, 400));
    }
}

fn mono(ui: &mut Ui, s: &str) {
    ui.label(RichText::new(nonblank(sanitize_inline(s, 120))).monospace());
}

fn state_only(ui: &mut Ui, m: &hypsicare_core::Missing, hints: &StateHints<'_>) {
    state_label(ui, &crate::widgets::describe_missing(m, hints));
}

/// A whole `Reading<Vec<_>>` section that has nothing to list: the state, or `No <thing>` for an empty list.
fn nothing(ui: &mut Ui, thing: &str) {
    state_label(ui, &describe_state(DataState::NotPresent, None, &StateHints::thing(thing)));
}

/// Draws every section of `snap`. Returns what the user asked for.
pub(crate) fn show_all(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot, out: &mut Vec<Action>) {
    cpu(ui, env, snap);
    caches(ui, env, snap);
    memory(ui, env, snap, out);
    gpus(ui, env, snap);
    pci(ui, env, snap);
    board(ui, env, snap);
    bios(ui, env, snap);
    firmware(ui, env, snap);
    drives(ui, env, snap);
    network(ui, env, snap);
    usb(ui, env, snap);
    kernel(ui, env, snap);
}

// ---- CPU ---------------------------------------------------------------------------------------------------

fn cpu(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    let c = &snap.sections.cpu;
    section(ui, env, "CPU & topology", false, |ui| {
        grid(ui, "hw-cpu", |ui| {
            kv(ui, env, "Model", &c.model_name, text);
            kv(ui, env, "Vendor", &c.vendor, text);
            kv(ui, env, "Family", &c.family, number);
            kv(ui, env, "Model number", &c.model, number);
            kv(ui, env, "Stepping", &c.stepping, number);
            kv(ui, env, "Microcode", &c.microcode, text);
            kv(ui, env, "Sockets", &c.sockets, number);
            kv(ui, env, "Physical cores", &c.physical_cores, number);
            kv(ui, env, "Threads", &c.threads, number);
            kv(ui, env, "SMT", &c.smt_active, enabled);
            kv(ui, env, "Hybrid cores", &c.hybrid, |h| {
                format!("{} performance, {} efficiency", h.performance_cpus.len(), h.efficiency_cpus.len())
            });
            kv(ui, env, "Base frequency", &c.freq_base_khz, ghz);
            kv(ui, env, "Minimum frequency", &c.freq_min_khz, ghz);
            kv(ui, env, "Maximum frequency", &c.freq_max_khz, ghz);
        });
        ui.add_space(4.0);
        match &c.flags_of_interest {
            Reading::Value(flags) => {
                ui.label(RichText::new("Instruction set and virtualisation flags").color(env.tokens.text_dim));
                ui.label(
                    RichText::new(nonblank(sanitize_inline(&flags.join(" "), 600)))
                        .monospace()
                        .size(theme::SIZE_CAPTION + 1.0),
                );
            }
            Reading::Unavailable(m) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Flags").color(env.tokens.text_dim));
                    state_only(ui, m, &StateHints::thing("CPU flags"));
                });
            }
        }
        ui.add_space(4.0);
        match &c.topology {
            Reading::Value(threads) => {
                CollapsingHeader::new(format!("Topology ({} threads)", threads.len()))
                    .id_salt("hw-cpu-topology")
                    .default_open(false)
                    .open(env.open.map(|_| false))
                    .show(ui, |ui| {
                        scrolled(ui, "hw-cpu-topology-scroll", 220.0, |ui| {
                            Grid::new("hw-cpu-topology-grid").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                                for h in ["CPU", "Core", "Package", "Die", "NUMA node", "SMT siblings", "Online"] {
                                    head(ui, env, h);
                                }
                                ui.end_row();
                                for t in threads {
                                    mono(ui, &t.cpu.to_string());
                                    rv(ui, &t.core_id, "core", number);
                                    rv(ui, &t.package, "package", number);
                                    rv(ui, &t.die, "die", number);
                                    rv(ui, &t.numa_node, "NUMA node", number);
                                    rv(ui, &t.smt_siblings, "SMT siblings", |v| list(v, ", "));
                                    rv(ui, &t.online, "online state", yes_no);
                                    ui.end_row();
                                }
                            });
                        });
                    });
            }
            Reading::Unavailable(m) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Topology").color(env.tokens.text_dim));
                    state_only(ui, m, &StateHints::thing("topology information"));
                });
            }
        }
    });
}

fn caches(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "Caches", false, |ui| match &snap.sections.cpu.caches {
        Reading::Value(list) if list.is_empty() => nothing(ui, "cache information"),
        Reading::Value(list) => {
            scrolled(ui, "hw-caches-scroll", 260.0, |ui| {
                Grid::new("hw-caches").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                    for h in ["Cache", "Level", "Type", "Size", "Line", "Ways", "Shared by CPUs"] {
                        head(ui, env, h);
                    }
                    ui.end_row();
                    for c in list {
                        mono(ui, &c.name);
                        rv(ui, &c.level, "cache level", |v| format!("L{v}"));
                        rv(ui, &c.kind, "cache type", |k| {
                            match k {
                                CacheKind::Data => "data",
                                CacheKind::Instruction => "instruction",
                                CacheKind::Unified => "unified",
                                CacheKind::Unknown => "unknown",
                            }
                            .to_string()
                        });
                        rv(ui, &c.size_bytes, "cache size", bytes);
                        rv(ui, &c.line_size, "line size", |v| format!("{v} B"));
                        rv(ui, &c.ways, "associativity", number);
                        rv(ui, &c.shared_cpus, "shared CPUs", text);
                        ui.end_row();
                    }
                });
            });
        }
        Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("cache information")),
    });
}

// ---- memory ------------------------------------------------------------------------------------------------

fn dimm_rows(ui: &mut Ui, env: &Env<'_>, modules: &[MemoryModule]) {
    scrolled(ui, "hw-dimms-scroll", 280.0, |ui| {
        Grid::new("hw-dimms").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
            for h in
                ["Slot", "Size", "Type", "Speed (set / rated)", "Voltage", "Maker", "Part number", "Serial", "Rank"]
            {
                head(ui, env, h);
            }
            ui.end_row();
            for m in modules {
                mono(ui, &m.slot);
                rv(ui, &m.size_bytes, "module size", bytes);
                rv(ui, &m.mem_type, "memory type", text);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    rv(ui, &m.configured_speed_mts, "configured speed", mts);
                    ui.label(RichText::new("/").color(env.tokens.text_faint));
                    rv(ui, &m.speed_mts, "rated speed", mts);
                });
                rv(ui, &m.configured_voltage_mv, "voltage", |v| format!("{:.2} V", f64::from(*v) / 1000.0));
                rv(ui, &m.manufacturer, "manufacturer", text);
                rv(ui, &m.part_number, "part number", text);
                rv(ui, &m.serial_number, "serial number", text);
                rv(ui, &m.rank, "rank", number);
                ui.end_row();
            }
        });
    });
}

/// The block that explains how to unlock root-only DIMM details and shows the exact helper command.
fn unlock_block(ui: &mut Ui, env: &Env<'_>, out: &mut Vec<Action>) {
    let t = &env.tokens;
    let tint = Color32::from_rgba_unmultiplied(t.warn.r(), t.warn.g(), t.warn.b(), 22);
    let line = Color32::from_rgba_unmultiplied(t.warn.r(), t.warn.g(), t.warn.b(), 110);
    Frame::new()
        .fill(tint)
        .stroke(Stroke::new(1.0, line))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Memory module details need permission").strong());
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "The SMBIOS memory tables (maker, part number, serial, voltage, rated speed) are readable by root only. \
                     Hypsicare can read them through its small read-only helper. You confirm the exact command first and the \
                     system asks for your password; Hypsicare never sees it.",
                )
                .color(t.text_dim),
            );
            if !env.can_unlock {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "Running the helper from this window is not connected in this build. Copy the command and run it in a \
                         terminal; this view does not run anything.",
                    )
                    .color(t.text_dim),
                );
            }
            ui.add_space(4.0);
            ui.label(RichText::new("Command that will run").color(t.text_dim).size(theme::SIZE_CAPTION));
            ui.label(RichText::new(env.unlock_command).monospace());
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let unlock = ui
                    .add_enabled(env.can_unlock, egui::Button::new("Unlock\u{2026}"))
                    .on_hover_text("Shows the command and asks you to confirm")
                    .on_disabled_hover_text("Not connected in this build: copy the command and run it in a terminal.");
                if unlock.clicked() {
                    out.push(Action::Unlock);
                }
                if ui.button("Copy command").clicked() {
                    ui.ctx().copy_text(env.unlock_command.to_string());
                }
            });
        });
}

fn memory(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot, out: &mut Vec<Action>) {
    let m = &snap.sections.memory;
    section(ui, env, "Memory modules & timings", true, |ui| {
        grid(ui, "hw-mem", |ui| {
            kv(ui, env, "Installed RAM", &m.total_bytes, bytes);
            kv(ui, env, "Swap", &m.swap_total_bytes, bytes);
            kv(ui, env, "Memory slots", &m.slots_total, number);
            kv(ui, env, "ECC", &m.ecc_type, text);
        });
        ui.add_space(6.0);
        match &m.modules {
            Reading::Value(list) if list.is_empty() => nothing(ui, "memory module"),
            Reading::Value(list) => dimm_rows(ui, env, list),
            Reading::Unavailable(miss) => {
                let hints = StateHints {
                    thing: Some("memory module details"),
                    unlock_command: Some(env.unlock_command),
                    ..StateHints::default()
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Memory modules").color(env.tokens.text_dim));
                    state_only(ui, miss, &hints);
                });
                if miss.kind == Unavailable::PermissionDenied {
                    ui.add_space(4.0);
                    unlock_block(ui, env, out);
                }
            }
        }
        ui.add_space(6.0);
        match &m.edac {
            Reading::Value(ctls) => {
                ui.label(RichText::new("Error-correction counters (EDAC)").color(env.tokens.text_dim));
                for c in ctls {
                    grid(ui, ("hw-edac", &c.id), |ui| {
                        kv(ui, env, &format!("Controller {}", sanitize_inline(&c.id, 20)), &c.mc_name, text);
                        kv(ui, env, "Corrected errors", &c.ce_count, number);
                        kv(ui, env, "Uncorrected errors", &c.ue_count, number);
                    });
                }
            }
            Reading::Unavailable(miss) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("ECC error counters").color(env.tokens.text_dim));
                    state_only(ui, miss, &StateHints::thing("ECC error counters"));
                });
            }
        }
        ui.add_space(2.0);
        match &m.spd {
            Reading::Value(devs) => {
                ui.label(RichText::new("Module timings (SPD)").color(env.tokens.text_dim));
                for d in devs {
                    ui.horizontal(|ui| {
                        mono(ui, &d.device);
                        rv(ui, &d.timings, "module timings", |t| {
                            let cl: Vec<String> = t.cas_latencies.iter().map(u32::to_string).collect();
                            format!(
                                "tCK {} ps, tAA {} ps, tRCD {} ps, tRP {} ps, tRAS {} ps, CL {}",
                                t.tck_min_ps,
                                t.taa_min_ps,
                                t.trcd_min_ps,
                                t.trp_min_ps,
                                t.tras_min_ps,
                                cl.join("/")
                            )
                        });
                    });
                }
            }
            Reading::Unavailable(miss) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Module timings (SPD)").color(env.tokens.text_dim));
                    state_only(ui, miss, &StateHints::thing("module timings"));
                });
            }
        }
    });
}

// ---- GPU ---------------------------------------------------------------------------------------------------

fn flavour_word(f: &NvidiaFlavor) -> &'static str {
    match f {
        NvidiaFlavor::Proprietary => "proprietary",
        NvidiaFlavor::OpenKernelModule => "open kernel module",
        NvidiaFlavor::Unknown => "unknown flavour",
    }
}

/// The classification chips of a driver: proprietary or open, in-tree or out-of-tree, tainting.
fn driver_chips(ui: &mut Ui, env: &Env<'_>, g: &Gpu) {
    let t = &env.tokens;
    ui.horizontal_wrapped(|ui| {
        if let Reading::Value(f) = &g.driver.nvidia_flavor {
            chip(ui, flavour_word(f), t.accent_2, false);
        }
        match &g.driver.in_tree {
            Reading::Value(true) => {
                chip(ui, "in-tree", t.ok, false);
            }
            Reading::Value(false) => {
                chip(ui, "out-of-tree", t.warn, false).on_hover_text(
                    "Built outside the kernel tree; it taints the kernel and must be rebuilt for each kernel.",
                );
            }
            Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("driver origin")),
        }
        if let Reading::Value(taint) = &g.driver.module_taint
            && !taint.is_empty()
        {
            chip(ui, &format!("taints kernel ({})", sanitize_inline(taint, 12)), t.warn, true);
        }
    });
}

fn vulkan_text(v: &hypsicare_inventory::VulkanDriver) -> String {
    let part = |r: &Reading<String>| r.value().map(|s| sanitize_inline(s, 80));
    let mut parts = Vec::new();
    if let Some(n) = part(&v.driver_name) {
        parts.push(n);
    }
    if let Some(i) = part(&v.driver_info) {
        parts.push(i);
    }
    if let Some(a) = part(&v.api_version) {
        parts.push(format!("API {a}"));
    }
    if let Some(c) = part(&v.conformance_version) {
        parts.push(format!("conformance {c}"));
    }
    if parts.is_empty() { "reported with no details".to_string() } else { parts.join(" \u{b7} ") }
}

fn gpu_card(ui: &mut Ui, env: &Env<'_>, idx: usize, g: &Gpu) {
    let t = &env.tokens;
    let title = g
        .model
        .value()
        .or_else(|| g.device_name.value())
        .map_or_else(|| "Unnamed GPU".to_string(), |s| sanitize_inline(s, 80));
    Frame::new()
        .fill(t.bg_raised)
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(title).strong().size(theme::SIZE_SECTION - 1.0));
                if g.boot_vga.value() == Some(&true) {
                    chip(ui, "primary display", t.accent, true);
                }
            });
            ui.add_space(2.0);
            grid(ui, ("hw-gpu", idx), |ui| {
                key(ui, env, "PCI address");
                mono(ui, &g.pci_address);
                ui.end_row();
                kv(ui, env, "Vendor", &g.vendor_name, text);
                kv(ui, env, "Device", &g.device_name, text);
                kv(ui, env, "Board", &g.subsystem_name, text);
                kv(ui, env, "Video memory", &g.vram_total_bytes, bytes);
                kv(ui, env, "Video BIOS", &g.vbios_version, text);
                kv(ui, env, "DRM card", &g.drm_card, text);
            });
            ui.add_space(6.0);
            ui.label(RichText::new("Driver").strong());
            driver_chips(ui, env, g);
            let d = &g.driver;
            grid(ui, ("hw-gpu-driver", idx), |ui| {
                kv(ui, env, "Kernel driver", &d.kernel_driver, text);
                kv(ui, env, "Module version", &d.module_version, text);
                kv(ui, env, "Module source hash", &d.module_srcversion, text);
                kv(ui, env, "NVIDIA driver", &d.nvidia_driver_version, text);
                kv(ui, env, "NVIDIA library (NVML)", &d.nvml_driver_version, text);
                kv(ui, env, "Mesa", &d.mesa_version, text);
                kv_h(
                    ui,
                    env,
                    "Vulkan",
                    &d.vulkan,
                    &StateHints {
                        thing: Some("Vulkan driver"),
                        tool: Some("vulkaninfo"),
                        package: Some("vulkan-tools"),
                        ..StateHints::default()
                    },
                    vulkan_text,
                );
                kv(ui, env, "OpenGL renderer", &d.opengl_renderer, text);
                kv(ui, env, "Firmware files", &d.firmware_files, |v| list(v, ", "));
                kv(ui, env, "Kernel parameters", &d.cmdline_params, |v| list(v, " "));
                let facts = (env.driver_facts)(g);
                kv(ui, env, "Package", &facts.package, text);
                kv(ui, env, "Update available", &facts.update_available, yes_no);
                kv(ui, env, "Last driver reset", &facts.last_reset, text);
            });
        });
}

fn gpus(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "GPU", true, |ui| match &snap.sections.gpus {
        Reading::Value(list) if list.is_empty() => nothing(ui, "GPU"),
        Reading::Value(list) => {
            for (i, g) in list.iter().enumerate() {
                gpu_card(ui, env, i, g);
                ui.add_space(6.0);
            }
        }
        Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("GPU information")),
    });
}

// ---- PCIe --------------------------------------------------------------------------------------------------

fn link_text(width: &Reading<u32>, speed: &Reading<u32>) -> Option<String> {
    match (width.value(), speed.value()) {
        (Some(w), Some(s)) => Some(format!("x{w} @ {s} MT/s")),
        (Some(w), None) => Some(format!("x{w}")),
        (None, Some(s)) => Some(format!("{s} MT/s")),
        (None, None) => None,
    }
}

fn is_degraded(d: &PciDevice) -> bool {
    d.link.value().is_some_and(|l| l.degraded.value() == Some(&true))
}

fn pci(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "PCIe devices", true, |ui| match &snap.sections.pci_devices {
        Reading::Value(list) if list.is_empty() => nothing(ui, "PCI device"),
        Reading::Value(list) => {
            let bad: Vec<&PciDevice> = list.iter().filter(|d| is_degraded(d)).collect();
            let summary = if bad.is_empty() {
                format!("{} devices, no degraded link", list.len())
            } else {
                format!("{} devices, {} with a degraded link", list.len(), bad.len())
            };
            caption(ui, summary);
            scrolled(ui, "hw-pci-scroll", 320.0, |ui| {
                Grid::new("hw-pci").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                    for h in ["Address", "Class", "Device", "Driver", "Link now", "Link max", "Status"] {
                        head(ui, env, h);
                    }
                    ui.end_row();
                    for d in list {
                        let degraded = is_degraded(d);
                        mono(ui, &d.address);
                        match d.class_name.value() {
                            Some(c) => plain(ui, c, 22),
                            None => rv(ui, &d.class_name, "device class", text),
                        }
                        let name = d.device_name.value().map_or("unknown device", String::as_str);
                        let short = sanitize_inline(name, 38);
                        let mut rt = RichText::new(short);
                        if degraded {
                            rt = rt.color(env.tokens.warn).strong();
                        }
                        let r = ui.label(rt);
                        if name.chars().count() > 38 {
                            r.on_hover_text(sanitize_inline(name, 400));
                        }
                        rv(ui, &d.driver, "bound driver", text);
                        match &d.link {
                            Reading::Value(l) => {
                                let now = link_text(&l.current_width, &l.current_speed_mts);
                                let max = link_text(&l.max_width, &l.max_speed_mts);
                                match now {
                                    Some(s) => mono(ui, &s),
                                    None => rv(ui, &l.current_width, "current link", number),
                                }
                                match max {
                                    Some(s) => mono(ui, &s),
                                    None => rv(ui, &l.max_width, "maximum link", number),
                                }
                                match &l.degraded {
                                    Reading::Value(true) => {
                                        let r = chip(ui, "degraded", env.tokens.warn, false);
                                        let note = l.note.value().map_or(
                                            "The link runs below what the device and slot support.",
                                            String::as_str,
                                        );
                                        r.on_hover_text(sanitize_inline(note, 300));
                                    }
                                    Reading::Value(false) => {
                                        ui.label(RichText::new("full link").color(env.tokens.text_dim));
                                    }
                                    Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("link health")),
                                }
                            }
                            Reading::Unavailable(m) => {
                                state_only(ui, m, &StateHints::thing("PCIe link"));
                                ui.label("");
                                ui.label("");
                            }
                        }
                        ui.end_row();
                    }
                });
            });
            for d in bad {
                let note = d
                    .link
                    .value()
                    .and_then(|l| l.note.value())
                    .map_or("link below what the device supports", String::as_str);
                let name = d.device_name.value().map_or("device", String::as_str);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    chip(ui, "warn", env.tokens.warn, true);
                    ui.label(
                        RichText::new(format!(
                            "{} {}: {}",
                            sanitize_inline(&d.address, 20),
                            sanitize_inline(name, 60),
                            sanitize_inline(note, 240)
                        ))
                        .color(env.tokens.text),
                    );
                });
            }
        }
        Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("PCI device list")),
    });
}

// ---- board, BIOS, firmware ---------------------------------------------------------------------------------

fn board(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    let b = &snap.sections.board;
    section(ui, env, "Motherboard", false, |ui| {
        grid(ui, "hw-board", |ui| {
            kv(ui, env, "System vendor", &b.system_vendor, text);
            kv(ui, env, "Product", &b.product_name, text);
            kv(ui, env, "Product family", &b.product_family, text);
            kv(ui, env, "Product version", &b.product_version, text);
            kv(ui, env, "Product SKU", &b.product_sku, text);
            kv(ui, env, "Product serial", &b.product_serial, text);
            kv(ui, env, "Machine UUID", &b.product_uuid, text);
            kv(ui, env, "Board vendor", &b.board_vendor, text);
            kv(ui, env, "Board", &b.board_name, text);
            kv(ui, env, "Board version", &b.board_version, text);
            kv(ui, env, "Board serial", &b.board_serial, text);
            kv(ui, env, "Chassis type", &b.chassis_type, text);
            kv(ui, env, "Chassis vendor", &b.chassis_vendor, text);
            kv(ui, env, "Chassis serial", &b.chassis_serial, text);
        });
        let denied = [&b.product_serial, &b.board_serial, &b.chassis_serial, &b.product_uuid]
            .iter()
            .any(|r| r.missing_reason().is_some_and(|m| m.kind == Unavailable::PermissionDenied));
        if denied {
            ui.add_space(4.0);
            caption(
                ui,
                "Serial numbers and the machine UUID are readable by root only. The privileged helper has no command for them yet, so there is nothing to unlock here.",
            );
        }
    });
}

fn mode_word(m: &FirmwareMode) -> String {
    match m {
        FirmwareMode::Uefi => "UEFI",
        FirmwareMode::LegacyBios => "legacy BIOS",
        FirmwareMode::Unknown => "unknown",
    }
    .to_string()
}

fn bios(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    let b = &snap.sections.bios;
    section(ui, env, "BIOS/UEFI", false, |ui| {
        grid(ui, "hw-bios", |ui| {
            kv(ui, env, "Vendor", &b.vendor, text);
            kv(ui, env, "Version", &b.version, text);
            kv(ui, env, "Date", &b.date, text);
            kv(ui, env, "Release", &b.release, text);
            kv(ui, env, "Boot mode", &b.firmware_mode, mode_word);
            kv(ui, env, "Secure Boot", &b.secure_boot, enabled);
            kv(ui, env, "Setup mode", &b.setup_mode, enabled);
        });
    });
}

fn firmware_row(ui: &mut Ui, env: &Env<'_>, d: &FirmwareDevice) {
    rv(ui, &d.name, "device name", text);
    rv(ui, &d.vendor, "vendor", text);
    rv(ui, &d.version, "firmware version", text);
    rv(ui, &d.plugin, "update plugin", text);
    rv(ui, &d.updatable, "update support", yes_no);
    let _ = env;
    ui.end_row();
}

fn firmware(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "Firmware", false, |ui| match &snap.sections.firmware {
        Reading::Value(list) if list.is_empty() => nothing(ui, "firmware device managed by fwupd"),
        Reading::Value(list) => {
            Grid::new("hw-firmware").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                for h in ["Device", "Vendor", "Version", "Plugin", "Updatable"] {
                    head(ui, env, h);
                }
                ui.end_row();
                for d in list {
                    firmware_row(ui, env, d);
                }
            });
        }
        Reading::Unavailable(m) => {
            let hints = StateHints {
                thing: Some("firmware device list"),
                tool: Some("fwupd"),
                package: Some("fwupd"),
                ..StateHints::default()
            };
            state_only(ui, m, &hints);
            ui.add_space(2.0);
            caption(ui, "Hypsicare asks fwupd only when it is already running; it never starts it.");
        }
    });
}

// ---- drives, network, USB ----------------------------------------------------------------------------------

fn transport_word(t: &Transport) -> String {
    match t {
        Transport::Sata => "SATA".into(),
        Transport::Nvme => "NVMe".into(),
        Transport::Usb => "USB".into(),
        Transport::Mmc => "MMC".into(),
        Transport::Virtio => "virtio".into(),
        Transport::Scsi => "SCSI".into(),
        Transport::Other(s) => sanitize_inline(s, 20),
        Transport::Unknown => "unknown".into(),
    }
}

fn drive_row(ui: &mut Ui, d: &Drive) {
    mono(ui, &d.name);
    match d.model.value() {
        Some(m) => plain(ui, m, 34),
        None => rv(ui, &d.model, "model", text),
    }
    rv(ui, &d.transport, "transport", transport_word);
    rv(ui, &d.size_bytes, "capacity", bytes);
    rv(ui, &d.rotational, "drive kind", |r| if *r { "hard disk" } else { "solid state" }.to_string());
    rv(ui, &d.firmware_rev, "firmware revision", text);
    rv(ui, &d.serial, "serial number", text);
    rv(ui, &d.removable, "removable flag", yes_no);
    ui.end_row();
}

fn drives(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "Drives", false, |ui| match &snap.sections.drives {
        Reading::Value(list) if list.is_empty() => nothing(ui, "drive"),
        Reading::Value(list) => {
            Grid::new("hw-drives").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                for h in ["Name", "Model", "Bus", "Capacity", "Kind", "Firmware", "Serial", "Removable"] {
                    head(ui, env, h);
                }
                ui.end_row();
                for d in list {
                    drive_row(ui, d);
                }
            });
        }
        Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("drive list")),
    });
}

fn net_row(ui: &mut Ui, a: &NetAdapter) {
    mono(ui, &a.name);
    rv(ui, &a.kind, "adapter type", |k| {
        match k {
            NetKind::Ethernet => "Ethernet",
            NetKind::Wireless => "Wi-Fi",
            NetKind::Unknown => "unknown",
        }
        .to_string()
    });
    rv(ui, &a.driver, "driver", text);
    rv(ui, &a.bus_address, "bus address", text);
    rv(ui, &a.mac, "MAC address", text);
    rv(ui, &a.current_speed_mbps, "link speed", |v| format!("{v} Mb/s"));
    rv(ui, &a.firmware_version, "firmware version", text);
    ui.end_row();
}

fn network(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "Network adapters", false, |ui| match &snap.sections.network {
        Reading::Value(list) if list.is_empty() => nothing(ui, "network adapter"),
        Reading::Value(list) => {
            Grid::new("hw-net").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                for h in ["Name", "Type", "Driver", "Bus address", "MAC", "Link speed", "Firmware"] {
                    head(ui, env, h);
                }
                ui.end_row();
                for a in list {
                    net_row(ui, a);
                }
            });
        }
        Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("network adapter list")),
    });
}

fn usb_row(ui: &mut Ui, u: &UsbDevice) {
    mono(ui, &u.bus_id);
    let ids = match (u.vendor_id.value(), u.product_id.value()) {
        (Some(v), Some(p)) => format!("{v}:{p}"),
        _ => "unknown ids".to_string(),
    };
    mono(ui, &ids);
    rv(ui, &u.manufacturer, "manufacturer", text);
    rv(ui, &u.product, "product name", text);
    rv(ui, &u.speed_mbps, "bus speed", |v| format!("{v} Mb/s"));
    rv(ui, &u.serial, "serial number", text);
    ui.end_row();
}

fn usb(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    section(ui, env, "USB devices", false, |ui| match &snap.sections.usb {
        Reading::Value(list) if list.is_empty() => nothing(ui, "USB device"),
        Reading::Value(list) => {
            scrolled(ui, "hw-usb-scroll", 240.0, |ui| {
                Grid::new("hw-usb").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                    for h in ["Port", "ID", "Maker", "Product", "Speed", "Serial"] {
                        head(ui, env, h);
                    }
                    ui.end_row();
                    for u in list {
                        usb_row(ui, u);
                    }
                });
            });
        }
        Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("USB device list")),
    });
}

// ---- kernel, distribution, drivers -------------------------------------------------------------------------

fn module_row(ui: &mut Ui, env: &Env<'_>, m: &KernelModule) {
    mono(ui, &m.name);
    rv(ui, &m.size_bytes, "module size", bytes);
    rv(ui, &m.version, "module version", |v| if v.is_empty() { "(none)".to_string() } else { v.clone() });
    match &m.in_tree {
        Reading::Value(true) => {
            ui.label(RichText::new("in-tree").color(env.tokens.text_dim));
        }
        Reading::Value(false) => {
            chip(ui, "out-of-tree", env.tokens.warn, false);
        }
        Reading::Unavailable(miss) => state_only(ui, miss, &StateHints::thing("module origin")),
    }
    rv(ui, &m.taint, "taint flags", |v| if v.is_empty() { "none".to_string() } else { v.clone() });
    ui.end_row();
}

fn kernel(ui: &mut Ui, env: &Env<'_>, snap: &InventorySnapshot) {
    let k = &snap.sections.kernel;
    let os = &snap.sections.os;
    section(ui, env, "Kernel, distribution & drivers", false, |ui| {
        grid(ui, "hw-kernel", |ui| {
            kv(ui, env, "Distribution", &os.distro.pretty_name, text);
            kv(ui, env, "Distribution id", &os.distro.id, text);
            kv(ui, env, "Kernel", &k.release, text);
            kv(ui, env, "Kernel build", &k.version, text);
            kv(ui, env, "Kernel lockdown", &k.lockdown, text);
            kv(ui, env, "Display server", &os.display.server, |s| {
                match s {
                    hypsicare_inventory::DisplayServer::Wayland => "Wayland",
                    hypsicare_inventory::DisplayServer::X11 => "X11",
                    hypsicare_inventory::DisplayServer::Tty => "text console",
                    hypsicare_inventory::DisplayServer::Unknown => "unknown",
                }
                .to_string()
            });
            kv(ui, env, "Desktop", &os.display.desktop, text);
            kv(ui, env, "Init system", &os.init, |i| match i {
                hypsicare_inventory::InitSystem::Systemd => "systemd".to_string(),
                hypsicare_inventory::InitSystem::OpenRc => "OpenRC".to_string(),
                hypsicare_inventory::InitSystem::Runit => "runit".to_string(),
                hypsicare_inventory::InitSystem::S6 => "s6".to_string(),
                hypsicare_inventory::InitSystem::Other(s) => sanitize_inline(s, 30),
                hypsicare_inventory::InitSystem::Unknown => "unknown".to_string(),
            });
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Kernel taint").color(env.tokens.text_dim));
            match &k.taint_flags {
                Reading::Value(flags) if flags.is_empty() => {
                    chip(ui, "not tainted", env.tokens.ok, false);
                }
                Reading::Value(flags) => {
                    for f in flags {
                        let label =
                            format!("{} {}", sanitize_inline(&f.letter, 4), sanitize_inline(&f.description, 60));
                        chip(ui, &label, env.tokens.warn, false).on_hover_text(format!("Taint bit {}", f.bit));
                    }
                }
                Reading::Unavailable(m) => state_only(ui, m, &StateHints::thing("kernel taint")),
            }
        });
        ui.add_space(4.0);
        match &k.cmdline {
            Reading::Value(c) => {
                ui.label(RichText::new("Kernel command line").color(env.tokens.text_dim));
                ui.label(RichText::new(sanitize_inline(c, 1200)).monospace().size(theme::SIZE_CAPTION + 1.0));
            }
            Reading::Unavailable(m) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Kernel command line").color(env.tokens.text_dim));
                    state_only(ui, m, &StateHints::thing("kernel command line"));
                });
            }
        }
        ui.add_space(6.0);
        match &snap.sections.modules {
            Reading::Value(mods) if mods.is_empty() => nothing(ui, "loaded kernel module"),
            Reading::Value(mods) => {
                let mut sorted: Vec<&KernelModule> = mods.iter().collect();
                sorted.sort_by(|a, b| {
                    let out = |m: &KernelModule| m.in_tree.value() == Some(&false);
                    out(b).cmp(&out(a)).then_with(|| a.name.cmp(&b.name))
                });
                let out_of_tree = sorted.iter().filter(|m| m.in_tree.value() == Some(&false)).count();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Loaded drivers").strong());
                    caption(ui, format!("{} modules, {} out-of-tree", mods.len(), out_of_tree));
                });
                scrolled(ui, "hw-modules-scroll", 260.0, |ui| {
                    Grid::new("hw-modules").spacing(vec2(18.0, 3.0)).striped(true).show(ui, |ui| {
                        for h in ["Module", "Size", "Version", "Origin", "Taint"] {
                            head(ui, env, h);
                        }
                        ui.end_row();
                        for m in sorted {
                            module_row(ui, env, m);
                        }
                    });
                });
            }
            Reading::Unavailable(m) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Loaded drivers").strong());
                    state_only(ui, m, &StateHints::thing("loaded module list"));
                });
            }
        }
    });
}
