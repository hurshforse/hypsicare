//! Compare mode of the Hardware view: only what changed between a saved snapshot and the current scan, grouped
//! by section, old value then new value, notable changes (BIOS, microcode, kernel, GPU driver, memory modules,
//! PCIe link, drive firmware) highlighted.
//!
//! The inventory's diff speaks of field paths and stored values. [`Compare::new`] turns it, in the comparing job,
//! into the lines that are drawn: with the words of the sections, one line per device that came or went, and the
//! changes that say the same thing (a driver update shows in many fields) on one line.

use super::sections::{display_server_word, flavour_word, init_word, mode_word, net_kind_word, transport_word};
use crate::theme::{self, Tokens};
use crate::widgets::{caption, chip, sanitize_inline, text_width};
use egui::{Color32, CornerRadius, Frame, Label, Margin, RichText, Sense, Shape, Stroke, Ui, vec2};
use hypsicare_core::Reading;
use hypsicare_inventory::{Change, ChangeClass, ChangeKind, InventorySnapshot};
use serde::de::value::{Error as WordError, StrDeserializer};
use serde::de::{Deserialize, IntoDeserializer};

/// The result of comparing one saved snapshot with the current scan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Compare {
    /// Id of the saved snapshot.
    pub(crate) with: String,
    /// When the saved snapshot was taken (unix ms).
    pub(crate) old_taken_ms: i64,
    /// What changed, in the order it is drawn.
    pub(crate) lines: Vec<Line>,
}

impl Compare {
    /// Compares the snapshot `with` to the scan `cur`.
    pub(crate) fn new(with: String, old: &InventorySnapshot, cur: &InventorySnapshot) -> Self {
        let changes = hypsicare_inventory::diff(old, cur);
        let name = |list: &str, key: &str| item_name(cur, list, key).or_else(|| item_name(old, list, key));
        Self { with, old_taken_ms: old.taken_at.wall_ms, lines: lines(&changes, &name) }
    }
}

/// A value as it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shown {
    text: String,
    /// A value that was read, as opposed to a data state.
    real: bool,
    /// The whole text of a value that had to be cut.
    full: Option<String>,
}

/// An item of a list that a line is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Subject {
    /// Its path in the inventory, which tells two devices with one name apart.
    item: String,
    name: String,
    /// Where it is (its address or port), if its name does not say it.
    place: Option<String>,
}

/// One line of the comparison.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Line {
    pub(crate) section: &'static str,
    pub(crate) kind: ChangeKind,
    pub(crate) class: ChangeClass,
    pub(crate) notable: bool,
    /// The devices this is about, none for the machine itself.
    pub(crate) subjects: Vec<Subject>,
    /// The fields that changed.
    pub(crate) labels: Vec<String>,
    old: Option<Shown>,
    new: Option<Shown>,
}

impl Line {
    /// The devices this is about as they are shown, and where the one device is. Of several devices only those
    /// that share a name have their places with it: the places of all would be a list of numbers.
    fn who(&self) -> (String, Option<&str>) {
        if let [one] = &self.subjects[..] {
            return (one.name.clone(), one.place.as_deref());
        }
        let mut names: Vec<String> = Vec::new();
        for s in &self.subjects {
            let same: Vec<&Subject> = self.subjects.iter().filter(|o| o.name == s.name).collect();
            if same[0] != s {
                continue;
            }
            let places: Vec<&str> = same.iter().filter_map(|o| o.place.as_deref()).collect();
            names.push(match same.len() {
                1 => s.name.clone(),
                n if places.is_empty() => format!("{} ({})", s.name, crate::widgets::count(n, "device", "devices")),
                _ => format!("{} ({})", s.name, places.join(", ")),
            });
        }
        (names.join(", "), None)
    }
}

/// Counts shown in the summary line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Summary {
    pub(crate) total: usize,
    pub(crate) notable: usize,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) changed: usize,
}

/// Counts the lines.
pub(crate) fn summarize(lines: &[Line]) -> Summary {
    let mut s = Summary { total: lines.len(), ..Summary::default() };
    for c in lines {
        s.notable += usize::from(c.notable);
        match c.kind {
            ChangeKind::Added => s.added += 1,
            ChangeKind::Removed => s.removed += 1,
            ChangeKind::Changed => s.changed += 1,
        }
    }
    s
}

/// The summary sentence: `7 changes · 4 notable · 5 changed · 1 added · 1 removed`.
pub(crate) fn summary_text(s: &Summary) -> String {
    if s.total == 0 {
        return "No changes".to_string();
    }
    let mut parts = vec![crate::widgets::count(s.total, "change", "changes")];
    if s.notable > 0 {
        parts.push(format!("{} notable", s.notable));
    }
    for (n, word) in [(s.changed, "changed"), (s.added, "added"), (s.removed, "removed")] {
        if n > 0 {
            parts.push(format!("{n} {word}"));
        }
    }
    parts.join(" \u{b7} ")
}

/// The heading of the section a diff path belongs to.
pub(crate) fn section_of(path: &str) -> &'static str {
    let key = path.split(['.', '[']).next().unwrap_or("");
    match key {
        "cpu" => "CPU & topology",
        "memory" => "Memory",
        "gpus" => "GPU",
        "pci_devices" => "PCIe devices",
        "board" => "Motherboard",
        "bios" => "BIOS/UEFI",
        "firmware" => "Firmware",
        "drives" => "Drives",
        "network" => "Network adapters",
        "usb" => "USB devices",
        "kernel" | "os" | "modules" => "Kernel, distribution & drivers",
        _ => "Host",
    }
}

/// Order the sections are listed in.
const SECTION_ORDER: [&str; 12] = [
    "CPU & topology",
    "Memory",
    "GPU",
    "PCIe devices",
    "Motherboard",
    "BIOS/UEFI",
    "Firmware",
    "Drives",
    "Network adapters",
    "USB devices",
    "Kernel, distribution & drivers",
    "Host",
];

// ---- words -------------------------------------------------------------------------------------------------

/// Turns a stored value into the text shown for it. `None`: it is not what was expected, and is shown as it is.
type Format = fn(&str) -> Option<String>;

fn plain(v: &str) -> Option<String> {
    Some(v.to_string())
}

fn bytes(v: &str) -> Option<String> {
    v.parse::<u64>().ok().map(|n| crate::units::format_bytes(n as f64))
}

fn megabytes(v: &str) -> Option<String> {
    v.parse::<u64>().ok().map(|n| crate::units::format_bytes(n as f64 * 1024.0 * 1024.0))
}

fn ghz(v: &str) -> Option<String> {
    v.parse::<u64>().ok().map(|n| format!("{:.2} GHz", n as f64 / 1_000_000.0))
}

fn volts(v: &str) -> Option<String> {
    v.parse::<u32>().ok().map(|n| format!("{:.2} V", f64::from(n) / 1000.0))
}

fn mts(v: &str) -> Option<String> {
    Some(format!("{v} MT/s"))
}

fn mbps(v: &str) -> Option<String> {
    Some(format!("{v} Mb/s"))
}

fn picoseconds(v: &str) -> Option<String> {
    Some(format!("{v} ps"))
}

fn byte_count(v: &str) -> Option<String> {
    Some(format!("{v} B"))
}

fn lanes(v: &str) -> Option<String> {
    Some(format!("x{v}"))
}

fn level(v: &str) -> Option<String> {
    Some(format!("L{v}"))
}

fn hex(v: &str) -> Option<String> {
    v.parse::<u32>().ok().map(|n| format!("{n:#08x}"))
}

fn yes_no(v: &str) -> Option<String> {
    v.parse().ok().map(|b| if b { "yes" } else { "no" }.to_string())
}

fn enabled(v: &str) -> Option<String> {
    v.parse().ok().map(|b| if b { "enabled" } else { "disabled" }.to_string())
}

fn disk_kind(v: &str) -> Option<String> {
    v.parse().ok().map(|b| if b { "hard disk" } else { "solid state" }.to_string())
}

fn origin(v: &str) -> Option<String> {
    v.parse().ok().map(|b| if b { "in-tree" } else { "out-of-tree" }.to_string())
}

fn lower(v: &str) -> Option<String> {
    Some(v.to_lowercase())
}

/// The word the sections use for a stored variant name (`OpenKernelModule`).
fn variant<T: for<'de> Deserialize<'de>>(v: &str, word: impl Fn(&T) -> String) -> Option<String> {
    let d: StrDeserializer<'_, WordError> = v.into_deserializer();
    T::deserialize(d).ok().map(|t| word(&t))
}

fn flavour(v: &str) -> Option<String> {
    variant(v, |f| flavour_word(f).to_string())
}

fn boot_mode(v: &str) -> Option<String> {
    variant(v, mode_word)
}

fn transport(v: &str) -> Option<String> {
    variant(v, transport_word)
}

fn net_kind(v: &str) -> Option<String> {
    variant(v, net_kind_word)
}

fn display_server(v: &str) -> Option<String> {
    variant(v, display_server_word)
}

fn init_system(v: &str) -> Option<String> {
    variant(v, init_word)
}

/// The name and the format of every field, with the words of the sections. A field that is not here (from a
/// newer inventory) is shown under its own name.
const FIELDS: &[(&str, &str, Format)] = &[
    ("cpu.vendor", "Vendor", plain),
    ("cpu.model_name", "Model", plain),
    ("cpu.family", "Family", plain),
    ("cpu.model", "Model number", plain),
    ("cpu.stepping", "Stepping", plain),
    ("cpu.microcode", "Microcode", plain),
    ("cpu.sockets", "Sockets", plain),
    ("cpu.physical_cores", "Physical cores", plain),
    ("cpu.threads", "Threads", plain),
    ("cpu.smt_active", "SMT", enabled),
    ("cpu.hybrid", "Hybrid cores", plain),
    ("cpu.hybrid.performance_cpus", "Performance cores", plain),
    ("cpu.hybrid.efficiency_cpus", "Efficiency cores", plain),
    ("cpu.freq_base_khz", "Base frequency", ghz),
    ("cpu.freq_min_khz", "Minimum frequency", ghz),
    ("cpu.freq_max_khz", "Maximum frequency", ghz),
    ("cpu.flags_of_interest", "Instruction set and virtualisation flags", plain),
    ("cpu.topology", "Topology", plain),
    ("cpu.topology.cpu", "CPU", plain),
    ("cpu.topology.online", "Online", yes_no),
    ("cpu.topology.package", "Package", plain),
    ("cpu.topology.die", "Die", plain),
    ("cpu.topology.core_id", "Core", plain),
    ("cpu.topology.smt_siblings", "SMT siblings", plain),
    ("cpu.topology.numa_node", "NUMA node", plain),
    ("cpu.caches", "Caches", plain),
    ("cpu.caches.name", "Name", plain),
    ("cpu.caches.level", "Level", level),
    ("cpu.caches.kind", "Type", lower),
    ("cpu.caches.size_bytes", "Size", bytes),
    ("cpu.caches.line_size", "Line", byte_count),
    ("cpu.caches.ways", "Ways", plain),
    ("cpu.caches.shared_cpus", "Shared by CPUs", plain),
    ("memory.total_bytes", "Installed RAM", bytes),
    ("memory.swap_total_bytes", "Swap", bytes),
    ("memory.slots_total", "Memory slots", plain),
    ("memory.ecc_type", "ECC", plain),
    ("memory.modules", "Memory modules", plain),
    ("memory.modules.slot", "Slot", plain),
    ("memory.modules.locator", "Slot name", plain),
    ("memory.modules.bank_locator", "Bank", plain),
    ("memory.modules.size_bytes", "Size", bytes),
    ("memory.modules.mem_type", "Type", plain),
    ("memory.modules.form_factor", "Form factor", plain),
    ("memory.modules.speed_mts", "Rated speed", mts),
    ("memory.modules.configured_speed_mts", "Set speed", mts),
    ("memory.modules.configured_voltage_mv", "Voltage", volts),
    ("memory.modules.min_voltage_mv", "Minimum voltage", volts),
    ("memory.modules.max_voltage_mv", "Maximum voltage", volts),
    ("memory.modules.manufacturer", "Maker", plain),
    ("memory.modules.part_number", "Part number", plain),
    ("memory.modules.serial_number", "Serial", plain),
    ("memory.modules.rank", "Rank", plain),
    ("memory.modules.data_width_bits", "Data width (bits)", plain),
    ("memory.modules.total_width_bits", "Total width (bits)", plain),
    ("memory.edac", "ECC error counters", plain),
    ("memory.edac.mc_name", "Controller", plain),
    ("memory.edac.size_mb", "Size", megabytes),
    ("memory.edac.dimms", "Modules seen by the controller", plain),
    ("memory.edac.dimms.label", "Label", plain),
    ("memory.edac.dimms.location", "Location", plain),
    ("memory.edac.dimms.size_mb", "Size", megabytes),
    ("memory.edac.dimms.mem_type", "Type", plain),
    ("memory.edac.dimms.edac_mode", "ECC mode", plain),
    ("memory.spd", "Module timings (SPD)", plain),
    ("memory.spd.mem_type", "Type", plain),
    ("memory.spd.timings", "Module timings", plain),
    ("memory.spd.timings.tck_min_ps", "tCK", picoseconds),
    ("memory.spd.timings.cas_latencies", "CL", plain),
    ("memory.spd.timings.taa_min_ps", "tAA", picoseconds),
    ("memory.spd.timings.trcd_min_ps", "tRCD", picoseconds),
    ("memory.spd.timings.trp_min_ps", "tRP", picoseconds),
    ("memory.spd.timings.tras_min_ps", "tRAS", picoseconds),
    ("memory.spd.timings.trc_min_ps", "tRC", picoseconds),
    ("gpus", "GPUs", plain),
    ("gpus.pci_address", "PCI address", plain),
    ("gpus.vendor_id", "Vendor ID", plain),
    ("gpus.device_id", "Device ID", plain),
    ("gpus.vendor_name", "Vendor", plain),
    ("gpus.device_name", "Device", plain),
    ("gpus.subsystem_name", "Board", plain),
    ("gpus.model", "Model", plain),
    ("gpus.vram_total_bytes", "Video memory", bytes),
    ("gpus.vbios_version", "Video BIOS", plain),
    ("gpus.drm_card", "DRM card", plain),
    ("gpus.boot_vga", "Primary display", yes_no),
    ("gpus.driver.kernel_driver", "Kernel driver", plain),
    ("gpus.driver.module_version", "Module version", plain),
    ("gpus.driver.module_srcversion", "Module source hash", plain),
    ("gpus.driver.in_tree", "Driver origin", origin),
    ("gpus.driver.module_taint", "Kernel taint", plain),
    ("gpus.driver.nvidia_flavor", "Driver kind", flavour),
    ("gpus.driver.nvidia_driver_version", "NVIDIA driver", plain),
    ("gpus.driver.nvml_driver_version", "NVIDIA library (NVML)", plain),
    ("gpus.driver.mesa_version", "Mesa", plain),
    ("gpus.driver.vulkan", "Vulkan", plain),
    ("gpus.driver.vulkan.device_name", "Vulkan device", plain),
    ("gpus.driver.vulkan.driver_name", "Vulkan driver", plain),
    ("gpus.driver.vulkan.driver_info", "Vulkan driver version", plain),
    ("gpus.driver.vulkan.api_version", "Vulkan API", plain),
    ("gpus.driver.vulkan.conformance_version", "Vulkan conformance", plain),
    ("gpus.driver.opengl_renderer", "OpenGL renderer", plain),
    ("gpus.driver.firmware_files", "Firmware files", plain),
    ("gpus.driver.cmdline_params", "Kernel parameters", plain),
    ("gpus.driver.package", "Package", plain),
    ("gpus.driver.package_version", "Package version", plain),
    ("gpus.driver.last_reset", "Last driver reset", plain),
    ("gpus.driver.last_reset.what", "Last driver reset", plain),
    ("gpus.driver.last_reset.message", "Message of the last reset", plain),
    ("pci_devices", "PCI devices", plain),
    ("pci_devices.vendor_id", "Vendor ID", plain),
    ("pci_devices.device_id", "Device ID", plain),
    ("pci_devices.subsystem_vendor_id", "Board vendor ID", plain),
    ("pci_devices.subsystem_device_id", "Board device ID", plain),
    ("pci_devices.revision", "Revision", plain),
    ("pci_devices.class_code", "Class code", hex),
    ("pci_devices.class_name", "Class", plain),
    ("pci_devices.vendor_name", "Vendor", plain),
    ("pci_devices.device_name", "Device", plain),
    ("pci_devices.subsystem_name", "Board", plain),
    ("pci_devices.driver", "Driver", plain),
    ("pci_devices.link", "Link", plain),
    ("pci_devices.link.current_width", "Link width", lanes),
    ("pci_devices.link.max_width", "Maximum link width", lanes),
    ("pci_devices.link.max_speed_mts", "Maximum link speed", mts),
    ("pci_devices.link.upstream_port", "Port", plain),
    ("pci_devices.link.upstream_max_width", "Maximum width of the port", lanes),
    ("pci_devices.link.upstream_max_speed_mts", "Maximum speed of the port", mts),
    ("pci_devices.link.degraded_width", "Link narrower than it could be", yes_no),
    ("board.system_vendor", "System vendor", plain),
    ("board.product_name", "Product", plain),
    ("board.product_family", "Product family", plain),
    ("board.product_version", "Product version", plain),
    ("board.product_sku", "Product SKU", plain),
    ("board.product_serial", "Product serial", plain),
    ("board.product_uuid", "Machine UUID", plain),
    ("board.board_vendor", "Board vendor", plain),
    ("board.board_name", "Board", plain),
    ("board.board_version", "Board version", plain),
    ("board.board_serial", "Board serial", plain),
    ("board.chassis_type", "Chassis type", plain),
    ("board.chassis_vendor", "Chassis vendor", plain),
    ("board.chassis_serial", "Chassis serial", plain),
    ("bios.vendor", "Vendor", plain),
    ("bios.version", "Version", plain),
    ("bios.date", "Date", plain),
    ("bios.release", "Release", plain),
    ("bios.firmware_mode", "Boot mode", boot_mode),
    ("bios.secure_boot", "Secure Boot", enabled),
    ("bios.setup_mode", "Setup mode", enabled),
    ("firmware", "Firmware devices", plain),
    ("firmware.name", "Device", plain),
    ("firmware.vendor", "Vendor", plain),
    ("firmware.version", "Version", plain),
    ("firmware.plugin", "Plugin", plain),
    ("firmware.guids", "GUIDs", plain),
    ("firmware.updatable", "Updatable", yes_no),
    ("drives", "Drives", plain),
    ("drives.name", "Name", plain),
    ("drives.model", "Model", plain),
    ("drives.vendor", "Vendor", plain),
    ("drives.serial", "Serial", plain),
    ("drives.firmware_rev", "Firmware", plain),
    ("drives.wwid", "World wide ID", plain),
    ("drives.size_bytes", "Capacity", bytes),
    ("drives.rotational", "Kind", disk_kind),
    ("drives.transport", "Bus", transport),
    ("drives.logical_block_size", "Logical block size", byte_count),
    ("drives.physical_block_size", "Physical block size", byte_count),
    ("drives.removable", "Removable", yes_no),
    ("network", "Network adapters", plain),
    ("network.name", "Name", plain),
    ("network.kind", "Type", net_kind),
    ("network.mac", "MAC", plain),
    ("network.driver", "Driver", plain),
    ("network.bus", "Bus", plain),
    ("network.bus_address", "Bus address", plain),
    ("network.supported_speeds_mbps", "Link speeds", mbps),
    ("network.driver_version", "Driver version", plain),
    ("network.firmware_version", "Firmware", plain),
    ("usb", "USB devices", plain),
    ("usb.vendor_id", "Vendor ID", plain),
    ("usb.product_id", "Product ID", plain),
    ("usb.manufacturer", "Maker", plain),
    ("usb.product", "Product", plain),
    ("usb.serial", "Serial", plain),
    ("usb.usb_version", "USB version", plain),
    ("usb.speed_mbps", "Speed", mbps),
    ("usb.device_class", "Class", plain),
    ("usb.max_power", "Maximum power", plain),
    ("kernel.release", "Kernel", plain),
    ("kernel.version", "Kernel build", plain),
    ("kernel.cmdline", "Kernel command line", plain),
    ("kernel.taint_mask", "Kernel taint mask", plain),
    ("kernel.taint_flags", "Kernel taint", plain),
    ("kernel.lockdown", "Kernel lockdown", plain),
    ("os.distro.id", "Distribution id", plain),
    ("os.distro.id_like", "Related distributions", plain),
    ("os.distro.name", "Distribution name", plain),
    ("os.distro.pretty_name", "Distribution", plain),
    ("os.distro.version", "Distribution version", plain),
    ("os.distro.version_id", "Distribution version id", plain),
    ("os.distro.variant_id", "Distribution variant", plain),
    ("os.distro.build_id", "Distribution build", plain),
    ("os.display.server", "Display server", display_server),
    ("os.display.desktop", "Desktop", plain),
    ("os.init", "Init system", init_system),
    ("modules", "Loaded drivers", plain),
    ("modules.version", "Version", plain),
    ("modules.srcversion", "Source hash", plain),
    ("modules.in_tree", "Origin", origin),
    ("modules.taint", "Taint", plain),
];

/// Splits `gpus[0000:08:00.0].driver.module_version` into the path of its field
/// (`gpus.driver.module_version`) and the items on the way (`0000:08:00.0`).
fn split_path(path: &str) -> (String, Vec<String>) {
    let (mut field, mut keys, mut depth) = (String::with_capacity(path.len()), Vec::<String>::new(), 0_u32);
    for c in path.chars() {
        match c {
            '[' => {
                depth += 1;
                if depth == 1 {
                    keys.push(String::new());
                    continue;
                }
            }
            ']' if depth > 0 => depth -= 1,
            _ => {}
        }
        match keys.last_mut() {
            Some(k) if depth > 0 => k.push(c),
            _ if c != ']' => field.push(c),
            _ => {}
        }
    }
    if depth > 0 { (path.to_string(), Vec::new()) } else { (field, keys) }
}

/// The label and the format of a field; one that is not known keeps its own name, without the section.
fn field_words(field: &str) -> (String, Format) {
    if let Some((_, label, format)) = FIELDS.iter().find(|(f, _, _)| *f == field) {
        return ((*label).to_string(), *format);
    }
    let rest = field.split_once('.').map_or(field, |(_, r)| r);
    (rest.replace('.', " \u{b7} ").replace('_', " "), plain)
}

/// What an item of a list is called, for the lists whose keys are addresses or ids.
fn item_name(snap: &InventorySnapshot, list: &str, key: &str) -> Option<String> {
    let s = &snap.sections;
    let known = |r: &Reading<String>| r.value().filter(|n| !n.trim().is_empty()).cloned();
    match list {
        "gpus" => {
            let g = s.gpus.value()?.iter().find(|g| g.pci_address == key)?;
            known(&g.model).or_else(|| known(&g.device_name))
        }
        "pci_devices" => known(&s.pci_devices.value()?.iter().find(|d| d.address == key)?.device_name),
        "firmware" => known(&s.firmware.value()?.iter().find(|d| d.device_id == key)?.name),
        "usb" => known(&s.usb.value()?.iter().find(|d| d.bus_id == key)?.product),
        _ => None,
    }
}

/// The word in front of an item that has no name and whose key is a bare letter, number or bus address.
fn item_word(list: &str) -> Option<&'static str> {
    match list {
        "cpu.topology" => Some("CPU"),
        "kernel.taint_flags" => Some("Kernel taint"),
        "memory.edac" => Some("ECC error counters"),
        "memory.spd" => Some("Module timings (SPD)"),
        _ => None,
    }
}

/// The keys that the diff describes an item with, in its order. The ids among them say nothing beside a name.
const ITEM_KEYS: [&str; 14] = [
    "name",
    "model",
    "product",
    "device_name",
    "part_number",
    "manufacturer",
    "size_bytes",
    "mem_type",
    "version",
    "vendor_id",
    "product_id",
    "device_id",
    "class_name",
    "description",
];

/// Splits `name=nvme0n1 model=DEMO NVMe size_bytes=2` at its known keys, as the values have spaces too.
fn item_values(text: &str) -> Vec<(&'static str, &str)> {
    let mut out = Vec::new();
    let mut rest = text;
    let mut keys = &ITEM_KEYS[..];
    while let Some(at) = keys.iter().position(|k| rest.strip_prefix(k).is_some_and(|r| r.starts_with('='))) {
        let value = &rest[keys[at].len() + 1..];
        let key = keys[at];
        keys = &keys[at + 1..];
        let end = keys.iter().filter_map(|k| value.find(&format!(" {k}="))).min();
        out.push((key, end.map_or(value, |e| &value[..e])));
        rest = end.map_or("", |e| &value[e + 1..]);
    }
    out
}

/// What an item that came or went is, in one line without what `subject` and `place` say already. The ids are
/// all there is to look up an item that is not `named`.
fn item_text(text: &str, subject: &str, place: Option<&str>, named: bool) -> String {
    let values = item_values(text);
    if values.is_empty() {
        return text.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for (key, v) in &values {
        let v = match *key {
            "vendor_id" | "product_id" | "device_id" => continue,
            "size_bytes" => bytes(v).unwrap_or_else(|| (*v).to_string()),
            _ => (*v).to_string(),
        };
        if !v.trim().is_empty() && v != subject && Some(v.as_str()) != place && !parts.contains(&v) {
            parts.push(v);
        }
    }
    if !named {
        // fwupd's id is the key of the item, and with that the subject
        let ids = values.iter().filter(|(k, v)| k.ends_with("_id") && *v != subject);
        let ids: Vec<&str> = ids.map(|(_, v)| *v).collect();
        parts.extend((!ids.is_empty()).then(|| ids.join(":")));
    }
    parts.join(" \u{b7} ")
}

/// The words for the kind of an unavailable value in a diff (`<unavailable: PermissionDenied>`).
fn unavailable_words(kind: &str) -> String {
    match kind.trim() {
        "PermissionDenied" | "permission denied" => "needs permission".into(),
        "NotPresent" | "not present" => "not present".into(),
        "Unsupported" | "unsupported" => "unsupported".into(),
        "ServiceAbsent" | "service absent" => "tool not available".into(),
        "NotSampled" | "not sampled yet" => "waiting".into(),
        "Asleep" | "asleep" => "asleep".into(),
        "Error" | "read error" => "read failed".into(),
        other => sanitize_inline(other, 40),
    }
}

/// Longest value shown in a line; the full text is the tooltip.
const VALUE_MAX: usize = 110;

/// How a value of a change is shown.
fn shown(v: &str, format: Format) -> Shown {
    let state = |text: String| Shown { text, real: false, full: None };
    if let Some(kind) = v.strip_prefix("<unavailable: ").and_then(|r| r.strip_suffix('>')) {
        return state(unavailable_words(kind));
    }
    if v.trim().is_empty() {
        return state("(empty)".into());
    }
    let text = format(v).unwrap_or_else(|| v.to_string());
    let full = (text.chars().count() > VALUE_MAX).then(|| sanitize_inline(&text, 1000));
    Shown { text: sanitize_inline(&text, VALUE_MAX), real: true, full }
}

/// The lines of `changes`. `name` finds what an item of a list is called.
fn lines(changes: &[Change], name: &dyn Fn(&str, &str) -> Option<String>) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for c in changes {
        let (field, keys) = split_path(&c.path);
        // a graphics card is a PCI device too: it came or went once
        let is_item = c.path.ends_with(']') && !keys.is_empty();
        if is_item
            && field == "pci_devices"
            && changes
                .iter()
                .any(|o| o.kind == c.kind && Some(&o.path[..]) == keys.first().map(|k| format!("gpus[{k}]")).as_deref())
        {
            continue;
        }
        let list = c.path.split('[').next().unwrap_or_default();
        let known = keys.first().and_then(|k| name(list, k));
        let named = known.is_some();
        let place = match (&known, list) {
            // fwupd's ids are long numbers
            (Some(_), "firmware") | (None, _) => None,
            (Some(_), _) => Some(sanitize_inline(&keys.join(" \u{b7} "), 60)),
        };
        let subject = c.path.rfind(']').filter(|_| !keys.is_empty()).map(|end| {
            let name = known.unwrap_or_else(|| {
                let key = keys.join(" \u{b7} ");
                item_word(list).map_or_else(|| key.clone(), |word| format!("{word} {key}"))
            });
            let name = sanitize_inline(&name, 80);
            Subject { item: c.path[..=end].to_string(), name, place }
        });
        let (label, format) = if is_item { (String::new(), plain as Format) } else { field_words(&field) };
        let value = |v: &Option<String>| {
            v.as_deref().map(|v| {
                if !is_item {
                    return shown(v, format);
                }
                let (name, place) = subject.as_ref().map_or(("", None), |s| (&s.name[..], s.place.as_deref()));
                let text = item_text(v, name, place, named);
                Shown { real: true, full: None, text: sanitize_inline(&text, 200) }
            })
        };
        let line = Line {
            section: section_of(&c.path),
            kind: c.kind,
            class: c.class,
            notable: c.notable,
            labels: Some(label).filter(|l| !l.is_empty()).into_iter().collect(),
            old: value(&c.old),
            new: value(&c.new),
            subjects: subject.into_iter().collect(),
        };
        if !is_item && let Some(same) = out.iter_mut().find(|o| same_change(o, &line)) {
            merge(same, line);
        } else {
            out.push(line);
        }
    }
    out.sort_by_key(|l| SECTION_ORDER.iter().position(|s| *s == l.section));
    out
}

/// Whether `new` says about the same device, or in the same field, what `old` already says.
fn same_change(old: &Line, new: &Line) -> bool {
    let one_subject = old.subjects == new.subjects;
    let one_field = old.labels == new.labels && !old.subjects.is_empty() && !new.subjects.is_empty();
    (old.section, old.kind, old.class, old.notable) == (new.section, new.kind, new.class, new.notable)
        && !old.labels.is_empty()
        && (&old.old, &old.new) == (&new.old, &new.new)
        && (one_subject || one_field)
}

/// Adds the fields and the devices of `more` that `line` does not have yet.
fn merge(line: &mut Line, more: Line) {
    for l in more.labels {
        if !line.labels.contains(&l) {
            line.labels.push(l);
        }
    }
    for s in more.subjects {
        if !line.subjects.contains(&s) {
            line.subjects.push(s);
        }
    }
}

/// A short name for a class of notable change.
pub(crate) fn class_label(c: ChangeClass) -> &'static str {
    match c {
        ChangeClass::Bios => "BIOS",
        ChangeClass::Microcode => "microcode",
        ChangeClass::Kernel => "kernel",
        ChangeClass::GpuDriver => "GPU driver",
        ChangeClass::MemoryModules => "memory modules",
        ChangeClass::PciLink => "PCIe link",
        ChangeClass::DriveFirmware => "drive firmware",
        ChangeClass::Firmware => "firmware",
        ChangeClass::HardwareSet => "hardware",
        ChangeClass::Other => "other",
    }
}

// ---- drawing -----------------------------------------------------------------------------------------------

/// The room of the arrow between the old value and the new one.
const ARROW: f32 = 20.0;

fn paint_arrow(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ARROW, 12.0), Sense::hover());
    let y = rect.center().y;
    let (x0, x1) = (rect.left() + 2.0, rect.right() - 2.0);
    let stroke = Stroke::new(1.4, color);
    let p = ui.painter();
    p.line_segment([egui::pos2(x0, y), egui::pos2(x1, y)], stroke);
    p.add(Shape::line(vec![egui::pos2(x1 - 4.0, y - 3.5), egui::pos2(x1, y), egui::pos2(x1 - 4.0, y + 3.5)], stroke));
}

fn show_value(ui: &mut Ui, t: &Tokens, v: Option<&Shown>, mono: bool, strong: bool) {
    let (text, real, full) = v.map_or(("(none)", false, None), |v| (&v.text[..], v.real, v.full.as_deref()));
    let mut rt = RichText::new(text).color(match (real, strong) {
        (true, true) => t.text,
        (true, false) => t.text_dim,
        (false, _) => t.text_faint,
    });
    if real && mono {
        rt = rt.monospace();
    }
    let r = ui.label(rt);
    if let Some(full) = full {
        r.on_hover_text(full);
    }
}

fn kind_word(k: ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Changed => "changed",
    }
}

fn kind_color(k: ChangeKind, t: &Tokens) -> Color32 {
    match k {
        ChangeKind::Added => t.ok,
        ChangeKind::Removed => t.crit,
        ChangeKind::Changed => t.info,
    }
}

fn show_values(ui: &mut Ui, t: &Tokens, c: &Line) {
    // what a device is reads as words; the value of a field as a value
    let mono = !c.labels.is_empty();
    match c.kind {
        ChangeKind::Added => show_value(ui, t, c.new.as_ref(), mono, true),
        ChangeKind::Removed => show_value(ui, t, c.old.as_ref(), mono, false),
        ChangeKind::Changed => {
            show_value(ui, t, c.old.as_ref(), mono, false);
            paint_arrow(ui, t.text_dim);
            show_value(ui, t, c.new.as_ref(), mono, true);
        }
    }
}

/// How wide [`show_values`] draws on one line.
fn values_width(ui: &Ui, c: &Line) -> f32 {
    let style = if c.labels.is_empty() { egui::TextStyle::Body } else { egui::TextStyle::Monospace };
    let width = |v: &Option<Shown>| v.as_ref().map_or(0.0, |v| text_width(ui, &v.text, &style));
    let arrow = if c.kind == ChangeKind::Changed { ARROW + 2.0 * ui.spacing().item_spacing.x } else { 0.0 };
    width(&c.old) + arrow + width(&c.new)
}

/// The room of the longest word of [`kind_word`], so that what follows starts in one column.
const KIND_COLUMN: f32 = 52.0;

fn show_line(ui: &mut Ui, t: &Tokens, c: &Line) {
    let tint = |a: u8| Color32::from_rgba_unmultiplied(t.warn.r(), t.warn.g(), t.warn.b(), a);
    let (fill, line) = if c.notable { (tint(22), tint(110)) } else { (t.bg_raised, t.line) };
    // short values share the line with the name; long ones get their own line (so they never overlap it)
    let chars = |v: &Option<Shown>| v.as_ref().map_or(0, |v| v.text.chars().count());
    let short = chars(&c.old) + chars(&c.new) <= 56;
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, line))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let start = ui.cursor().min.x;
                ui.label(RichText::new(kind_word(c.kind)).color(kind_color(c.kind, t)).size(theme::SIZE_CAPTION));
                ui.add_space((start + KIND_COLUMN - ui.cursor().min.x).max(0.0));
                if c.notable {
                    chip(ui, class_label(c.class), t.warn, false);
                }
                let (who, place) = c.who();
                if !who.is_empty() {
                    ui.label(RichText::new(who).strong());
                }
                if let Some(p) = place {
                    ui.label(RichText::new(p).color(t.text_faint).monospace());
                }
                if !c.labels.is_empty() {
                    ui.label(RichText::new(c.labels.join(", ")).color(t.text_dim));
                }
                if short {
                    // the old and the new value stay together: on the next line where this one has no room
                    if ui.cursor().min.x + theme::SPACE + values_width(ui, c) > ui.max_rect().max.x {
                        ui.end_row();
                    } else {
                        ui.add_space(6.0);
                    }
                    show_values(ui, t, c);
                }
            });
            if !short {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    show_values(ui, t, c);
                });
            }
        });
}

/// Draws the compare result: summary, the "Notable only" filter and the changes.
pub(crate) fn show(ui: &mut Ui, t: &Tokens, cmp: &Compare, notable_only: &mut bool, old_label: &str) {
    let sum = summarize(&cmp.lines);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(summary_text(&sum)).strong());
        ui.label(RichText::new(format!("\u{b7} {old_label} against the current scan")).color(t.text_dim));
    });
    if sum.total == 0 {
        ui.add_space(6.0);
        ui.label(RichText::new("Nothing differs from that snapshot.").color(t.text));
        caption(ui, "Counters and live link speeds are ignored; only the hardware and software identity is compared.");
        return;
    }
    ui.checkbox(notable_only, "Notable only");
    if *notable_only && sum.notable == 0 {
        ui.add_space(4.0);
        ui.label(RichText::new("No notable changes. Untick \"Notable only\" to see the rest.").color(t.text_dim));
        return;
    }
    let mut section = "";
    for c in cmp.lines.iter().filter(|c| c.notable || !*notable_only) {
        if c.section != section {
            section = c.section;
            ui.add_space(theme::SPACE);
            ui.add(Label::new(RichText::new(section).text_style(theme::section_style()).strong()));
        }
        show_line(ui, t, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: ChangeKind, notable: bool, old: Option<&str>, new: Option<&str>) -> Change {
        Change {
            path: path.into(),
            kind,
            old: old.map(Into::into),
            new: new.map(Into::into),
            class: if notable { ChangeClass::Bios } else { ChangeClass::Other },
            notable,
        }
    }

    fn changed(path: &str, old: &str, new: &str) -> Change {
        change(path, ChangeKind::Changed, false, Some(old), Some(new))
    }

    fn unnamed(_: &str, _: &str) -> Option<String> {
        None
    }

    /// A line as words: subjects, labels, old and new value.
    fn words(l: &Line) -> String {
        let v = |v: &Option<Shown>| v.as_ref().map_or("-", |v| &v.text[..]).to_string();
        format!("{} | {} | {} | {}", l.who().0, l.labels.join(", "), v(&l.old), v(&l.new))
    }

    #[test]
    fn paths_split_into_field_and_items() {
        let split = |p: &str| split_path(p);
        assert_eq!(
            split("gpus[0000:08:00.0].driver.module_version"),
            ("gpus.driver.module_version".into(), vec!["0000:08:00.0".into()])
        );
        assert_eq!(split("bios.version"), ("bios.version".into(), vec![]));
        assert_eq!(split("usb[3-5]"), ("usb".into(), vec!["3-5".into()]));
        assert_eq!(
            split("memory.edac[mc0].dimms[1].label"),
            ("memory.edac.dimms.label".into(), vec!["mc0".into(), "1".into()])
        );
        assert_eq!(split(""), (String::new(), vec![]));
        assert_eq!(split("x[unclosed"), ("x[unclosed".into(), vec![]));
    }

    #[test]
    fn fields_have_the_words_of_the_sections_and_unknown_ones_their_own() {
        let l = lines(
            &[
                changed("bios.firmware_mode", "LegacyBios", "Uefi"),
                changed("bios.secure_boot", "false", "true"),
                changed("drives[X 1].size_bytes", "1000000000000", "2000398934016"),
                changed("drives[X 1].transport", "Sata", "Nvme"),
                changed("gpus[a].driver.nvidia_flavor", "Proprietary", "OpenKernelModule"),
                changed("network[eth0].kind", "Unknown", "Wireless"),
                changed("os.init", "OpenRc", "Systemd"),
                changed("pci_devices[a].link.current_width", "16", "8"),
                changed("usb[1-1].new_field.of_tomorrow", "1", "2"),
            ],
            &unnamed,
        );
        let text: Vec<String> = l.iter().map(words).collect();
        let bytes = crate::units::format_bytes;
        assert_eq!(
            text,
            [
                "a | Driver kind | proprietary | open kernel module".to_string(),
                "a | Link width | x16 | x8".into(),
                " | Boot mode | legacy BIOS | UEFI".into(),
                " | Secure Boot | disabled | enabled".into(),
                format!("X 1 | Capacity | {} | {}", bytes(1e12), bytes(2_000_398_934_016.0)),
                "X 1 | Bus | SATA | NVMe".into(),
                "eth0 | Type | unknown | Wi-Fi".into(),
                "1-1 | new field \u{b7} of tomorrow | 1 | 2".into(),
                " | Init system | OpenRC | systemd".into(),
            ]
        );
    }

    #[test]
    fn one_driver_update_is_one_line_per_section() {
        let l = lines(
            &[
                changed("gpus[a].driver.module_version", "615.70", "615.78"),
                changed("gpus[a].driver.nvidia_driver_version", "615.70", "615.78"),
                changed("gpus[a].driver.nvml_driver_version", "615.70", "615.78"),
                changed("gpus[a].driver.mesa_version", "1", "2"),
                changed("modules[nvidia].version", "615.70", "615.78"),
                changed("modules[nvidia_drm].version", "615.70", "615.78"),
                changed("modules[other].srcversion", "615.70", "615.78"),
            ],
            &unnamed,
        );
        let text: Vec<String> = l.iter().map(words).collect();
        assert_eq!(
            text,
            [
                "a | Module version, NVIDIA driver, NVIDIA library (NVML) | 615.70 | 615.78",
                "a | Mesa | 1 | 2",
                "nvidia, nvidia_drm | Version | 615.70 | 615.78",
                "other | Source hash | 615.70 | 615.78",
            ]
        );
    }

    #[test]
    fn a_device_that_came_or_went_is_one_line_in_words() {
        let gpu = "model=Demo iGPU (synthetic) device_name=Demo Graphics vendor_id=ffff device_id=0001";
        let pci = "device_name=Demo Graphics vendor_id=ffff device_id=0001 class_name=VGA compatible controller";
        let added = |path: &str, v: &str| change(path, ChangeKind::Added, true, None, Some(v));
        let name = |list: &str, _: &str| (list == "gpus").then(|| "Demo iGPU (synthetic)".to_string());
        let l = lines(
            &[
                added("drives[nvme0n1]", "name=nvme0n1 model=DEMO NVMe 2TB size_bytes=2000398934016"),
                added("gpus[0000:0a:00.0]", gpu),
                added("pci_devices[0000:0a:00.0]", pci),
                added("pci_devices[0000:0b:00.0]", "vendor_id=ffff device_id=0002"),
                change("usb[3-5]", ChangeKind::Removed, false, Some("product=Stick manufacturer=Demo"), None),
            ],
            &name,
        );
        let text: Vec<String> = l.iter().map(words).collect();
        assert_eq!(
            text,
            [
                "Demo iGPU (synthetic) |  | - | Demo Graphics".to_string(),
                "0000:0b:00.0 |  | - | ffff:0002".into(),
                format!("nvme0n1 |  | - | DEMO NVMe 2TB \u{b7} {}", crate::units::format_bytes(2_000_398_934_016.0)),
                "3-5 |  | Stick \u{b7} Demo | -".into(),
            ]
        );
        assert_eq!(l[0].who().1, Some("0000:0a:00.0"));
    }

    #[test]
    fn two_devices_with_one_name_are_both_named_with_their_places() {
        let name = |list: &str, _: &str| Some(if list == "firmware" { "Demo SSD" } else { "Demo Port" }.to_string());
        let l = lines(
            &[
                changed("firmware[a1].version", "1", "2"),
                changed("firmware[b2].version", "1", "2"),
                changed("gpus[0000:41:00.0].driver.module_version", "615.70", "615.78"),
                changed("gpus[0000:41:00.0].driver.nvidia_driver_version", "615.70", "615.78"),
                changed("gpus[0000:42:00.0].driver.module_version", "615.70", "615.78"),
                changed("gpus[0000:42:00.0].driver.nvidia_driver_version", "615.70", "615.78"),
                changed("pci_devices[0000:00:01.3].link.current_width", "4", "1"),
                changed("pci_devices[0000:00:01.3].link.max_width", "4", "1"),
                changed("pci_devices[0000:41:00.0].link.max_width", "4", "1"),
                changed("usb[1-1].speed_mbps", "480", "12"),
                changed("usb[1-2].speed_mbps", "480", "12"),
            ],
            &name,
        );
        let text: Vec<_> = l.iter().map(|l| (words(l), l.who().1.unwrap_or_default().to_string())).collect();
        let line = |w: &str, place: &str| (w.to_string(), place.to_string());
        assert_eq!(
            text,
            [
                line("Demo Port | Module version, NVIDIA driver | 615.70 | 615.78", "0000:41:00.0"),
                line("Demo Port | Module version, NVIDIA driver | 615.70 | 615.78", "0000:42:00.0"),
                line("Demo Port | Link width, Maximum link width | x4 | x1", "0000:00:01.3"),
                line("Demo Port | Maximum link width | x4 | x1", "0000:41:00.0"),
                line("Demo SSD (2 devices) | Version | 1 | 2", ""),
                line("Demo Port (1-1, 1-2) | Speed | 480 Mb/s | 12 Mb/s", ""),
            ]
        );
    }

    /// The demo machine before and after: an unsigned module was loaded, a CPU is gone, a USB device without a
    /// name was plugged in, and the links of two ports with one name lost lanes.
    fn changed_machine() -> (InventorySnapshot, InventorySnapshot) {
        let mut old = super::super::demo::current(1);
        let mut new = old.clone();
        fn items<T>(r: &mut Reading<Vec<T>>) -> &mut Vec<T> {
            let Reading::Value(v) = r else { panic!("the demo has this list") };
            v
        }
        items(&mut old.sections.kernel.taint_flags).retain(|f| f.letter != "E");
        let mut cpu = items(&mut old.sections.cpu.topology)[0].clone();
        cpu.cpu = 8;
        items(&mut old.sections.cpu.topology).push(cpu);
        let mut stick = items(&mut new.sections.usb)[0].clone();
        stick.bus_id = "9-9".into();
        (stick.vendor_id, stick.product_id) = (Reading::Value("ffff".into()), Reading::Value("0003".into()));
        (stick.product, stick.manufacturer) = (Reading::not_sampled(), Reading::not_sampled());
        items(&mut new.sections.usb).push(stick);
        for s in [&mut old, &mut new] {
            let mut port = items(&mut s.sections.pci_devices)
                .iter()
                .find(|d| d.address == "0000:00:01.3")
                .expect("the demo has this port")
                .clone();
            port.address = "0000:41:00.0".into();
            items(&mut s.sections.pci_devices).push(port);
        }
        for d in items(&mut new.sections.pci_devices) {
            if let Reading::Value(link) = &mut d.link
                && ["0000:00:01.3", "0000:41:00.0"].contains(&&d.address[..])
            {
                link.current_width = Reading::Value(1);
            }
        }
        (old, new)
    }

    #[test]
    fn what_has_no_name_is_told_by_a_word_or_its_ids() {
        let (old, new) = changed_machine();
        let c = Compare::new("saved".into(), &old, &new);
        let text: Vec<String> = c.lines.iter().map(words).collect();
        assert_eq!(
            text,
            [
                "CPU 8 |  |  | -",
                "Matisse GPP Bridge (0000:00:01.3, 0000:41:00.0) | Link width | x4 | x1",
                "9-9 |  | - | ffff:0003",
                "Kernel taint E |  | - | unsigned module was loaded",
            ]
        );
        assert!(c.lines.iter().all(|l| l.who().1.is_none()));
        let l = lines(
            &[
                changed("cpu.topology[3].online", "true", "false"),
                change("memory.edac[mc0]", ChangeKind::Added, false, None, Some("")),
                change("memory.edac[mc0].dimms[dimm1]", ChangeKind::Added, false, None, Some("mem_type=DDR4")),
                change("memory.spd[0-0050]", ChangeKind::Added, false, None, Some("mem_type=DDR4")),
                change(
                    "pci_devices[0000:0b:00.0]",
                    ChangeKind::Added,
                    true,
                    None,
                    Some("vendor_id=ffff device_id=0002 class_name=Ethernet controller"),
                ),
                change("firmware[a1b2]", ChangeKind::Added, true, None, Some("version=3 device_id=a1b2")),
            ],
            &unnamed,
        );
        let text: Vec<String> = l.iter().map(words).collect();
        assert_eq!(
            text,
            [
                "CPU 3 | Online | yes | no",
                "ECC error counters mc0 |  | - | ",
                "ECC error counters mc0 \u{b7} dimm1 |  | - | DDR4",
                "Module timings (SPD) 0-0050 |  | - | DDR4",
                "0000:0b:00.0 |  | - | Ethernet controller \u{b7} ffff:0002",
                "a1b2 |  | - | 3",
            ]
        );
    }

    #[test]
    fn sections_keep_a_fixed_order() {
        let l = lines(
            &[
                changed("usb[1].serial", "a", "b"),
                changed("bios.version", "a", "b"),
                changed("kernel.release", "a", "b"),
                changed("mystery.thing", "a", "b"),
            ],
            &unnamed,
        );
        let sections: Vec<_> = l.iter().map(|l| l.section).collect();
        assert_eq!(sections, ["BIOS/UEFI", "USB devices", "Kernel, distribution & drivers", "Host"]);
    }

    #[test]
    fn the_summary_counts_the_lines_and_words() {
        let all = lines(
            &[
                change("bios.version", ChangeKind::Changed, true, Some("a"), Some("b")),
                change("usb[1]", ChangeKind::Added, false, None, Some("product=x")),
            ],
            &unnamed,
        );
        assert_eq!(summary_text(&summarize(&all)), "2 changes \u{b7} 1 notable \u{b7} 1 changed \u{b7} 1 added");
        assert_eq!(summary_text(&summarize(&[])), "No changes");
        assert_eq!(summary_text(&summarize(&all[..1])), "1 change \u{b7} 1 notable \u{b7} 1 changed");
    }

    #[test]
    fn unavailable_values_are_words_never_numbers() {
        let text = |v: &str| shown(v, bytes).text;
        assert_eq!(text("<unavailable: PermissionDenied>"), "needs permission");
        assert_eq!(text("<unavailable: permission denied>"), "needs permission");
        assert_eq!(text("<unavailable: Weird>"), "Weird");
        assert!(!shown("<unavailable: Weird>", plain).real);
        assert_eq!(text(""), "(empty)");
        assert_eq!(text("F53d"), "F53d", "a value of another kind than expected is shown as it is");
        let long = shown(&"x".repeat(500), plain);
        assert!(long.text.chars().count() <= VALUE_MAX + 1 && long.full.is_some());
    }

    /// Every label of the table is reachable: a path that no snapshot has would hide a typing error.
    #[test]
    fn the_field_table_names_real_fields() {
        let json = serde_json::to_value(&super::super::demo::current(1).sections).expect("json");
        for (path, _, _) in FIELDS {
            let mut at = Some(&json);
            for part in path.split('.') {
                at = at
                    .and_then(|v| v.get("Value").or(Some(v)))
                    .and_then(|v| v.get(0).or(Some(v)))
                    .and_then(|v| v.get(part));
                // below a value that the demo cannot read there is nothing to look at
                if at.is_some_and(|v| v.get("Unavailable").is_some()) {
                    break;
                }
            }
            assert!(at.is_some(), "{path} is not a field of the inventory");
        }
    }
}
