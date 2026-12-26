//! Snapshot comparison.
//!
//! [`diff`] serialises both snapshots' sections to JSON, flattens them into `path -> text` maps and
//! reports what differs. Design rules:
//!
//! * **Identity, not position.** Lists are keyed by what identifies an item (PCI address, DIMM slot,
//!   drive model + serial, NIC name, module name, ...), so a hot-plugged device never shifts the paths
//!   of the others. Paths read like `pci_devices[0000:08:00.0].link.max_width`.
//! * **Whole entities** that appear or vanish are one `Added`/`Removed` change, not one per field.
//! * **Readings** compare by value; a value that becomes unavailable (or the reverse) is a `Changed`.
//!   Only the *kind* of unavailability is compared, never its free-text detail.
//! * **Coverage is not change.** When a whole list (or a single value) becomes unreadable because of
//!   privilege or tooling (`PermissionDenied`, `ServiceAbsent`, `NotSampled`, `Error`) on one side only, the
//!   result is one non-notable change on that path, never a "removed" entry per device: "the helper ran
//!   for one snapshot but not the other" must not look like hardware changing.
//! * **Volatile fields** ([`VOLATILE_FIELDS`]: error counters, live link speed) are skipped.
//! * **Notable** changes are classified ([`ChangeClass`]).

use crate::InventorySnapshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Whether something was added, removed or changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    /// Present only in the newer snapshot.
    Added,
    /// Present only in the older snapshot.
    Removed,
    /// Present in both with different values.
    Changed,
}

/// Category of a notable change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeClass {
    /// BIOS/UEFI version, date, vendor, firmware mode or Secure Boot.
    Bios,
    /// CPU microcode revision.
    Microcode,
    /// Kernel release, build, command line or taint.
    Kernel,
    /// GPU driver, module or VBIOS version.
    GpuDriver,
    /// DIMM set or total memory.
    MemoryModules,
    /// PCI link width or maximum speed (and, as non-notable context, the live speed).
    PciLink,
    /// Drive firmware revision.
    DriveFirmware,
    /// fwupd device firmware version.
    Firmware,
    /// A PCI device, drive or network adapter appeared or disappeared.
    HardwareSet,
    /// Everything else.
    Other,
}

/// One difference between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// Stable, human-readable location (`gpus[0000:08:00.0].driver.module_version`).
    pub path: String,
    /// Added, removed or changed.
    pub kind: ChangeKind,
    /// Value in the older snapshot (`None` for `Added`).
    pub old: Option<String>,
    /// Value in the newer snapshot (`None` for `Removed`).
    pub new: Option<String>,
    /// Category.
    pub class: ChangeClass,
    /// Whether the change deserves attention (BIOS, microcode, kernel, GPU driver, memory modules, PCI
    /// width/max speed, drive firmware, fwupd firmware, devices appearing or disappearing).
    pub notable: bool,
}

/// Path suffixes (after removing `[key]` parts) that are never reported, because they are live counters
/// or instantaneous link state rather than configuration.
pub const VOLATILE_FIELDS: &[&str] = &[
    "ce_count",
    "ue_count",
    "current_speed_mbps",
    "pci_devices.link.current_speed_mts",
    "pci_devices.link.degraded_speed",
    "pci_devices.link.degraded",
    "pci_devices.link.note",
    "gpus.driver.update_available",
    "gpus.driver.candidate_version",
    "gpus.driver.update_note",
    "gpus.driver.last_module_load",
    "gpus.driver.last_reset.kind",
    "gpus.driver.last_reset.previous_boot",
    "gpus.driver.last_reset.origin_kind",
    "gpus.driver.last_reset.origin_locator",
    "modules.size_bytes",
];

/// `memory.total_bytes` is only a notable change when it moves by more than this (1 GiB).
pub const MEMORY_TOTAL_NOTABLE_BYTES: u64 = 1 << 30;

/// Key function per list path (path with `[key]` parts removed). `None` falls back to the index.
fn list_key(norm_path: &str, item: &Value) -> Option<String> {
    let s = |k: &str| scalar(item.get(k)?);
    match norm_path {
        "cpu.topology" => s("cpu"),
        "cpu.caches" => s("name"),
        "kernel.taint_flags" => s("letter"),
        "memory.modules" => s("slot"),
        "memory.edac" | "memory.edac.dimms" => s("id"),
        "memory.spd" => s("device"),
        "gpus" => s("pci_address"),
        "pci_devices" => s("address"),
        "firmware" => s("device_id"),
        "drives" => match s("serial") {
            Some(serial) => Some(format!("{} {}", s("model").unwrap_or_else(|| s("name").unwrap_or_default()), serial)),
            None => s("name"),
        },
        "network" => s("name"),
        "usb" => s("bus_id"),
        "modules" => s("name"),
        _ => None,
    }
}

/// Text of a scalar or a `Reading::Value(scalar)`; `None` for anything else (including unavailable).
fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Object(o) if o.len() == 1 => scalar(o.get("Value")?),
        _ => None,
    }
}

#[derive(Default)]
struct Flat {
    leaves: BTreeMap<String, String>,
    entities: BTreeMap<String, String>,
}

fn strip_keys(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut depth = 0_u32;
    for c in path.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() { key.to_string() } else { format!("{path}.{key}") }
}

fn is_volatile(path: &str) -> bool {
    let norm = strip_keys(path);
    VOLATILE_FIELDS.iter().any(|v| {
        norm == *v || norm.ends_with(&format!(".{v}")) || (!v.contains('.') && norm.rsplit('.').next() == Some(v))
    })
}

fn summarize(entity: &Value) -> String {
    const PREFERRED: [&str; 14] = [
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
    let mut parts = Vec::new();
    if let Value::Object(o) = entity {
        for k in PREFERRED {
            if let Some(v) = o.get(k).and_then(scalar) {
                parts.push(format!("{k}={v}"));
                if parts.len() == 4 {
                    break;
                }
            }
        }
    }
    parts.join(" ")
}

fn leaf_text(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Array(a) => a.iter().map(leaf_text).collect::<Vec<_>>().join(", "),
        Value::Object(_) => v.to_string(),
    }
}

/// `true` when anything (list entries or sub-fields) lives below `container` in `f`.
fn has_descendants(f: &Flat, container: &str) -> bool {
    let (list, field) = (format!("{container}["), format!("{container}."));
    f.entities.keys().any(|e| e.starts_with(&list))
        || f.leaves.keys().any(|l| l.starts_with(&field) || l.starts_with(&list))
}

/// `true` when `entity` is `container[key]` exactly (not a nested entity below it).
fn direct_child(entity: &str, container: &str) -> bool {
    entity.strip_prefix(container).is_some_and(|r| r.starts_with('[') && r.ends_with(']') && !r.contains("]."))
}

fn flatten(v: &Value, path: &str, out: &mut Flat) {
    match v {
        Value::Object(o) if o.len() == 1 && o.contains_key("Value") => {
            if let Some(inner) = o.get("Value") {
                flatten(inner, path, out);
            }
        }
        Value::Object(o) if o.len() == 1 && o.contains_key("Unavailable") => {
            let kind = o.get("Unavailable").and_then(|m| m.get("kind")).and_then(Value::as_str).unwrap_or("unknown");
            if !is_volatile(path) {
                out.leaves.insert(path.to_string(), format!("<unavailable: {kind}>"));
            }
        }
        Value::Object(o) => {
            for (k, child) in o {
                let p = join(path, k);
                if is_volatile(&p) {
                    continue;
                }
                flatten(child, &p, out);
            }
        }
        Value::Array(items) if items.iter().all(Value::is_object) && !items.is_empty() => {
            let norm = strip_keys(path);
            let mut seen: BTreeMap<String, u32> = BTreeMap::new();
            for (i, item) in items.iter().enumerate() {
                let base = list_key(&norm, item).unwrap_or_else(|| i.to_string());
                let n = seen.entry(base.clone()).or_default();
                let key = if *n == 0 { base } else { format!("{base}#{n}") };
                *n += 1;
                let p = format!("{path}[{key}]");
                out.entities.insert(p.clone(), summarize(item));
                flatten(item, &p, out);
            }
        }
        Value::Array(items) => {
            // Set-like scalar list (flags, GUIDs, speeds, cpu lists): one leaf.
            if !is_volatile(path) {
                let mut texts: Vec<String> = items.iter().map(leaf_text).collect();
                if items.iter().all(|i| i.is_string()) {
                    texts.sort();
                }
                out.leaves.insert(path.to_string(), texts.join(", "));
            }
        }
        scalar => {
            if !is_volatile(path) {
                out.leaves.insert(path.to_string(), leaf_text(scalar));
            }
        }
    }
}

/// `true` for leaf text that means "could not look", as opposed to "looked and found nothing".
fn is_coverage_text(t: &str) -> bool {
    t.strip_prefix("<unavailable: ").is_some_and(|k| {
        ["PermissionDenied", "ServiceAbsent", "NotSampled", "Error", "Unknown"].iter().any(|kind| k.starts_with(kind))
    })
}

fn classify(path: &str) -> (ChangeClass, bool) {
    let norm = strip_keys(path);
    let last = norm.rsplit('.').next().unwrap_or("");
    let entity_level = path.ends_with(']');
    if norm.starts_with("bios.") {
        return (ChangeClass::Bios, true);
    }
    if norm == "cpu.microcode" {
        return (ChangeClass::Microcode, true);
    }
    if norm.starts_with("kernel.") {
        return (ChangeClass::Kernel, true);
    }
    if norm == "gpus.vbios_version" || norm.starts_with("gpus.driver.") {
        return (ChangeClass::GpuDriver, true);
    }
    if norm == "gpus" && entity_level {
        return (ChangeClass::HardwareSet, true);
    }
    // MemTotal moves with kernel image size, crashkernel and firmware reservations: context only here;
    // `diff` promotes it when it moves by more than `MEMORY_TOTAL_NOTABLE_BYTES`.
    if norm == "memory.total_bytes" {
        return (ChangeClass::MemoryModules, false);
    }
    if norm.starts_with("memory.modules") || norm == "memory.slots_total" {
        return (ChangeClass::MemoryModules, true);
    }
    if norm.starts_with("pci_devices.link.") {
        let notable = matches!(
            last,
            "max_speed_mts"
                | "max_width"
                | "current_width"
                | "upstream_max_speed_mts"
                | "upstream_max_width"
                | "upstream_port"
        );
        return (ChangeClass::PciLink, notable);
    }
    if norm == "pci_devices" && entity_level {
        return (ChangeClass::HardwareSet, true);
    }
    if norm == "drives.firmware_rev" {
        return (ChangeClass::DriveFirmware, true);
    }
    if (norm == "drives" || norm == "network") && entity_level {
        return (ChangeClass::HardwareSet, true);
    }
    if norm == "firmware.version" || (norm == "firmware" && entity_level) {
        return (ChangeClass::Firmware, true);
    }
    (ChangeClass::Other, false)
}

/// Compares an older and a newer snapshot. The result is sorted by path and deterministic.
#[must_use]
pub fn diff(older: &InventorySnapshot, newer: &InventorySnapshot) -> Vec<Change> {
    let flat = |s: &InventorySnapshot| {
        let mut f = Flat::default();
        match serde_json::to_value(&s.sections) {
            Ok(v) => flatten(&v, "", &mut f),
            Err(e) => {
                f.leaves.insert("<serialisation>".into(), e.to_string());
            }
        }
        f
    };
    let (a, b) = (flat(older), flat(newer));
    let mut changes = Vec::new();

    // Containers (lists) that one side could not read: handled as a single coverage change.
    let coverage: BTreeSet<&String> = a
        .leaves
        .iter()
        .chain(b.leaves.iter())
        .filter(|(p, t)| is_coverage_text(t) && (has_descendants(&a, p) || has_descendants(&b, p)))
        .map(|(p, _)| p)
        .collect();
    let under_coverage =
        |path: &str| coverage.iter().any(|c| path.starts_with(&format!("{c}[")) || path.starts_with(&format!("{c}.")));
    for c in &coverage {
        let describe = |f: &Flat| match f.leaves.get(*c) {
            Some(t) => t.clone(),
            None => match f.entities.keys().filter(|e| direct_child(e, c)).count() {
                0 => "present".to_string(),
                n => format!("{n} entries"),
            },
        };
        let (old, new) = (describe(&a), describe(&b));
        if old != new {
            let (class, _) = classify(c);
            changes.push(Change {
                path: (*c).clone(),
                kind: ChangeKind::Changed,
                old: Some(old),
                new: Some(new),
                class,
                notable: false,
            });
        }
    }

    let ent_paths: BTreeSet<&String> = a.entities.keys().chain(b.entities.keys()).collect();
    let mut gone_or_new: Vec<(String, ChangeKind)> = Vec::new();
    for p in ent_paths {
        if under_coverage(p) {
            continue;
        }
        match (a.entities.get(p), b.entities.get(p)) {
            (Some(old), None) => {
                let (class, notable) = classify(p);
                changes.push(Change {
                    path: p.clone(),
                    kind: ChangeKind::Removed,
                    old: Some(old.clone()),
                    new: None,
                    class,
                    notable,
                });
                gone_or_new.push((p.clone(), ChangeKind::Removed));
            }
            (None, Some(new)) => {
                let (class, notable) = classify(p);
                changes.push(Change {
                    path: p.clone(),
                    kind: ChangeKind::Added,
                    old: None,
                    new: Some(new.clone()),
                    class,
                    notable,
                });
                gone_or_new.push((p.clone(), ChangeKind::Added));
            }
            _ => {}
        }
    }
    let covered = |leaf: &str| gone_or_new.iter().any(|(e, _)| leaf.starts_with(&format!("{e}.")) || leaf == e);

    let leaf_paths: BTreeSet<&String> = a.leaves.keys().chain(b.leaves.keys()).collect();
    for p in leaf_paths {
        if covered(p) || under_coverage(p) || coverage.contains(p) {
            continue;
        }
        // "<unavailable: NotPresent>" next to a list that has entries on the other side: the entity
        // changes already say everything.
        if (a.leaves.contains_key(p) || b.leaves.contains_key(p))
            && (a.entities.keys().chain(b.entities.keys())).any(|e| e.starts_with(&format!("{p}[")))
        {
            continue;
        }
        let (kind, old, new) = match (a.leaves.get(p), b.leaves.get(p)) {
            (Some(o), Some(n)) if o != n => (ChangeKind::Changed, Some(o.clone()), Some(n.clone())),
            (Some(o), None) => (ChangeKind::Removed, Some(o.clone()), None),
            (None, Some(n)) => (ChangeKind::Added, None, Some(n.clone())),
            _ => continue,
        };
        let (class, mut notable) = classify(p);
        // A value that merely became unreadable (or readable) is a coverage change, not a hardware change.
        if old.as_deref().is_some_and(is_coverage_text) || new.as_deref().is_some_and(is_coverage_text) {
            notable = false;
        }
        if p == "memory.total_bytes"
            && let (Some(o), Some(n)) =
                (old.as_deref().and_then(|t| t.parse::<u64>().ok()), new.as_deref().and_then(|t| t.parse::<u64>().ok()))
        {
            notable = o.abs_diff(n) > MEMORY_TOTAL_NOTABLE_BYTES;
        }
        changes.push(Change { path: p.clone(), kind, old, new, class, notable });
    }
    changes.sort_by(|x, y| x.path.cmp(&y.path));
    changes
}

/// Filters to the notable changes.
pub fn notable(changes: &[Change]) -> impl Iterator<Item = &Change> {
    changes.iter().filter(|c| c.notable)
}
