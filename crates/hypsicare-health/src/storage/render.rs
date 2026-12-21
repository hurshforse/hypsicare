//! Plain-text rendering of a [`StorageMap`] (used by the example and handy for reports and logs).

use super::model::{BlockDevice, Filesystem, LayerKind, Partition, StorageMap};
use hypsicare_core::Reading;
use std::fmt::Write as _;

/// Formats a byte count with binary units.
#[must_use]
pub fn format_bytes(b: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

fn size_text(r: &Reading<u64>) -> String {
    match r {
        Reading::Value(v) => format_bytes(*v),
        Reading::Unavailable(m) => format!("size {}", m.kind.label()),
    }
}

fn fs_text(map: &StorageMap, id: &Option<String>) -> String {
    let Some(fs) = id.as_deref().and_then(|i| map.filesystem(i)) else { return String::new() };
    let mut s = format!("  fs={}", fs.fs_type);
    if let Reading::Value(l) = &fs.label {
        let _ = write!(s, " label={l:?}");
    }
    if fs.devices.len() > 1 {
        let _ = write!(s, " (spans {})", fs.devices.join("+"));
    }
    for m in &fs.mounts {
        let sub = if m.root == "/" { String::new() } else { format!(" [{}]", m.root) };
        let use_txt = match &m.usage {
            Reading::Value(u) => format!(
                " {} used of {}",
                u.used_percent().map_or_else(|| "n/a".to_string(), |p| format!("{p:.0}%")),
                format_bytes(u.total_bytes)
            ),
            Reading::Unavailable(m) => format!(" usage {}", m.kind.label()),
        };
        let _ = write!(s, "  -> {}{}{}{}", m.mount_point, sub, if m.read_only { " (ro)" } else { "" }, use_txt);
    }
    s
}

fn layer_text(l: &Option<LayerKind>) -> String {
    match l {
        Some(LayerKind::Luks { version }) => format!(" LUKS{}", version.map_or(String::new(), |v| format!("{v}"))),
        Some(LayerKind::Lvm) => " LVM".into(),
        Some(LayerKind::Multipath) => " multipath".into(),
        Some(LayerKind::DeviceMapper { .. }) => " device-mapper".into(),
        Some(LayerKind::MdRaid { level, state, in_sync_disks, raid_disks, .. }) => format!(
            " md-{} state={} in_sync={}/{}",
            level.value().map_or("?", String::as_str),
            state.value().map_or("?", String::as_str),
            in_sync_disks.value().map_or("?".to_string(), ToString::to_string),
            raid_disks.value().map_or("?".to_string(), ToString::to_string)
        ),
        None => String::new(),
    }
}

fn stacked(map: &StorageMap, name: &str, depth: usize, out: &mut String, guard: &mut Vec<String>) {
    for up in map.stacked_on(name) {
        if guard.contains(&up.name) {
            continue; // cyclic sysfs data must never loop forever
        }
        guard.push(up.name.clone());
        let _ = writeln!(
            out,
            "{}└─{} [{}{}] {}{}{}",
            "  ".repeat(depth),
            up.name,
            up.dm_name.value().map_or(String::new(), |n| format!("{n}; ")),
            up.class.label(),
            size_text(&up.size_bytes),
            layer_text(&up.layer),
            fs_text(map, &up.filesystem)
        );
        stacked(map, &up.name, depth + 1, out, guard);
    }
}

fn partition_line(map: &StorageMap, p: &Partition, out: &mut String, guard: &mut Vec<String>) {
    let sig = p.signature.value().map_or(String::new(), |s| format!(" [{}]", s.fs_type));
    let _ = writeln!(out, "  ├─{} {}{}{}", p.name, size_text(&p.size_bytes), sig, fs_text(map, &p.filesystem));
    stacked(map, &p.name, 2, out, guard);
}

fn device_line(map: &StorageMap, d: &BlockDevice, out: &mut String, guard: &mut Vec<String>) {
    let model = [d.vendor.value(), d.model.value()].iter().flatten().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
    let _ = writeln!(
        out,
        "{} [{}{}] {}{}{}{}{}",
        d.name,
        d.class.label(),
        if d.class_confidence == hypsicare_core::Confidence::Verified { "" } else { "?" },
        size_text(&d.size_bytes),
        if model.is_empty() { String::new() } else { format!("  {model}") },
        if d.removable.value() == Some(&true) { "  removable" } else { "" },
        d.usb_ids.as_ref().map_or(String::new(), |u| format!("  usb {u}")),
        fs_text(map, &d.filesystem),
    );
    for p in &d.partitions {
        partition_line(map, p, out, guard);
    }
    stacked(map, &d.name, 1, out, guard);
}

pub(super) fn render_tree(map: &StorageMap) -> String {
    let mut out = String::new();
    let mut guard: Vec<String> = Vec::new();
    for d in map.roots() {
        device_line(map, d, &mut out, &mut guard);
    }
    // Anything stacked whose slaves are unknown to the map (e.g. hidden loop) still appears.
    for d in map.devices.iter().filter(|d| !d.slaves.is_empty()) {
        if !guard.contains(&d.name) {
            device_line(map, d, &mut out, &mut guard);
        }
    }
    for w in &map.warnings {
        let _ = writeln!(out, "warning: {w}");
    }
    out
}

/// One-line description of a filesystem (id, type, members, mount points).
#[must_use]
pub fn describe_filesystem(fs: &Filesystem) -> String {
    let mounts: Vec<&str> = fs.mounts.iter().map(|m| m.mount_point.as_str()).collect();
    format!("{} on {} mounted at {}", fs.fs_type, fs.devices.join("+"), mounts.join(", "))
}
