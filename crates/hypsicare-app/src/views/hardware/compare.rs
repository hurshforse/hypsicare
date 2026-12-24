//! Compare mode of the Hardware view: only what changed between a saved snapshot and the current scan, grouped
//! by section, old value then new value, notable changes (BIOS, microcode, kernel, GPU driver, memory modules,
//! PCIe link, drive firmware) highlighted.

use crate::theme::Tokens;
use crate::widgets::{caption, chip, sanitize_inline};
use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Sense, Shape, Stroke, Ui, vec2};
use hypsicare_inventory::{Change, ChangeClass, ChangeKind};

/// The result of comparing one saved snapshot with the current scan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Compare {
    /// Id of the saved snapshot.
    pub(crate) with: String,
    /// When the saved snapshot was taken (unix ms).
    pub(crate) old_taken_ms: i64,
    /// Every change, `old` to `new`.
    pub(crate) changes: Vec<Change>,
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

/// Counts the changes.
pub(crate) fn summarize(changes: &[Change]) -> Summary {
    let mut s = Summary { total: changes.len(), ..Summary::default() };
    for c in changes {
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
    let mut parts = vec![format!("{} change{}", s.total, if s.total == 1 { "" } else { "s" })];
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

/// Splits `gpus[0000:08:00.0].driver.module_version` into the item (`0000:08:00.0`) and the field
/// (`driver module version`), dropping the section key.
pub(crate) fn split_path(path: &str) -> (Option<String>, String) {
    let key_len = path.find(['.', '[']).unwrap_or(path.len());
    let rest = &path[key_len..];
    let (subject, rest) = match (rest.find('['), rest.find(']')) {
        (Some(a), Some(b)) if a < b => (Some(rest[a + 1..b].to_string()), format!("{}{}", &rest[..a], &rest[b + 1..])),
        _ => (None, rest.to_string()),
    };
    let field = rest.trim_start_matches('.').replace('.', " \u{b7} ").replace('_', " ");
    (subject, field)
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

/// The changes grouped by section, in display order; `notable_only` drops the rest.
pub(crate) fn group(changes: &[Change], notable_only: bool) -> Vec<(&'static str, Vec<&Change>)> {
    let mut out: Vec<(&'static str, Vec<&Change>)> = Vec::new();
    for name in SECTION_ORDER {
        let rows: Vec<&Change> =
            changes.iter().filter(|c| section_of(&c.path) == name && (c.notable || !notable_only)).collect();
        if !rows.is_empty() {
            out.push((name, rows));
        }
    }
    out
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

/// How a value of a change is shown: the text and whether it is a real value (as opposed to a state).
fn value_text(v: Option<&str>, none: &str) -> (String, bool) {
    match v {
        None => (none.to_string(), false),
        Some(t) => match t.strip_prefix("<unavailable: ").and_then(|r| r.strip_suffix('>')) {
            Some(kind) => (format!("unavailable ({})", unavailable_words(kind)), false),
            None if t.is_empty() => ("(empty)".to_string(), false),
            None => (sanitize_inline(t, VALUE_MAX), true),
        },
    }
}

/// Longest value shown in a change row; the full text is the tooltip.
const VALUE_MAX: usize = 110;

fn paint_arrow(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(20.0, 12.0), Sense::hover());
    let y = rect.center().y;
    let (x0, x1) = (rect.left() + 2.0, rect.right() - 2.0);
    let stroke = Stroke::new(1.4, color);
    let p = ui.painter();
    p.line_segment([egui::pos2(x0, y), egui::pos2(x1, y)], stroke);
    p.add(Shape::line(vec![egui::pos2(x1 - 4.0, y - 3.5), egui::pos2(x1, y), egui::pos2(x1 - 4.0, y + 3.5)], stroke));
}

fn show_value(ui: &mut Ui, t: &Tokens, v: Option<&str>, none: &str, strong: bool) {
    let (text, real) = value_text(v, none);
    let color = if real { if strong { t.text } else { t.text_dim } } else { t.text_faint };
    let mut rt = RichText::new(&text).color(color);
    if real {
        rt = rt.monospace();
    } else {
        rt = rt.italics();
    }
    let r = ui.label(rt);
    if let Some(full) = v
        && full.chars().count() > VALUE_MAX
    {
        r.on_hover_text(sanitize_inline(full, 1000));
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

fn show_values(ui: &mut Ui, t: &Tokens, c: &Change) {
    match c.kind {
        ChangeKind::Added => show_value(ui, t, c.new.as_deref(), "(nothing)", true),
        ChangeKind::Removed => show_value(ui, t, c.old.as_deref(), "(nothing)", false),
        ChangeKind::Changed => {
            show_value(ui, t, c.old.as_deref(), "(none)", false);
            paint_arrow(ui, t.text_dim);
            show_value(ui, t, c.new.as_deref(), "(none)", true);
        }
    }
}

fn show_change(ui: &mut Ui, t: &Tokens, c: &Change) {
    let (subject, field) = split_path(&c.path);
    let tint = |a: u8| Color32::from_rgba_unmultiplied(t.warn.r(), t.warn.g(), t.warn.b(), a);
    let (fill, stroke) =
        if c.notable { (tint(22), Stroke::new(1.0, tint(110))) } else { (Color32::TRANSPARENT, Stroke::NONE) };
    // short values share the line with the name; long ones get their own line (so they never overlap it)
    let short =
        c.old.as_deref().map_or(0, |v| v.chars().count()) + c.new.as_deref().map_or(0, |v| v.chars().count()) <= 56;
    Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(kind_word(c.kind)).color(kind_color(c.kind, t)).size(11.0));
                if c.notable {
                    chip(ui, class_label(c.class), t.warn, false);
                }
                if let Some(s) = &subject {
                    ui.label(RichText::new(sanitize_inline(s, 60)).strong());
                }
                if !field.is_empty() {
                    ui.label(RichText::new(sanitize_inline(&field, 80)).color(t.text_dim));
                }
                if short {
                    ui.add_space(6.0);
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
    let sum = summarize(&cmp.changes);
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
    ui.add_space(4.0);
    let groups = group(&cmp.changes, *notable_only);
    if groups.is_empty() {
        ui.label(RichText::new("No notable changes. Untick \"Notable only\" to see the rest.").color(t.text_dim));
        return;
    }
    for (name, rows) in groups {
        ui.add_space(6.0);
        ui.label(RichText::new(name).text_style(crate::theme::section_style()));
        ui.add_space(2.0);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            for c in rows {
                show_change(ui, t, c);
                ui.add_space(2.0);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: ChangeKind, notable: bool) -> Change {
        Change {
            path: path.into(),
            kind,
            old: Some("a".into()),
            new: Some("b".into()),
            class: if notable { ChangeClass::Bios } else { ChangeClass::Other },
            notable,
        }
    }

    #[test]
    fn paths_split_into_item_and_field() {
        assert_eq!(
            split_path("gpus[0000:08:00.0].driver.module_version"),
            (Some("0000:08:00.0".into()), "driver \u{b7} module version".into())
        );
        assert_eq!(split_path("bios.version"), (None, "version".into()));
        assert_eq!(split_path("usb[3-5]"), (Some("3-5".into()), String::new()));
        assert_eq!(
            split_path("memory.modules[DIMM 1].size_bytes"),
            (Some("DIMM 1".into()), "modules \u{b7} size bytes".into())
        );
        assert_eq!(split_path(""), (None, String::new()));
        assert_eq!(split_path("x[unclosed"), (None, "[unclosed".into()));
    }

    #[test]
    fn sections_and_grouping_keep_a_fixed_order_and_honour_the_filter() {
        let all = vec![
            change("usb[1]", ChangeKind::Added, false),
            change("bios.version", ChangeKind::Changed, true),
            change("kernel.release", ChangeKind::Changed, true),
            change("mystery.thing", ChangeKind::Removed, false),
        ];
        let g: Vec<_> = group(&all, false).into_iter().map(|(n, r)| (n, r.len())).collect();
        assert_eq!(g, vec![("BIOS/UEFI", 1), ("USB devices", 1), ("Kernel, distribution & drivers", 1), ("Host", 1)]);
        let n: Vec<_> = group(&all, true).into_iter().map(|(n, _)| n).collect();
        assert_eq!(n, vec!["BIOS/UEFI", "Kernel, distribution & drivers"]);
    }

    #[test]
    fn the_summary_counts_and_words() {
        let all = vec![change("bios.version", ChangeKind::Changed, true), change("usb[1]", ChangeKind::Added, false)];
        assert_eq!(summary_text(&summarize(&all)), "2 changes \u{b7} 1 notable \u{b7} 1 changed \u{b7} 1 added");
        assert_eq!(summary_text(&summarize(&[])), "No changes");
        assert_eq!(summary_text(&summarize(&all[..1])), "1 change \u{b7} 1 notable \u{b7} 1 changed");
    }

    #[test]
    fn unavailable_values_are_words_never_numbers() {
        assert_eq!(value_text(Some("<unavailable: PermissionDenied>"), "x").0, "unavailable (needs permission)");
        assert_eq!(value_text(Some("<unavailable: permission denied>"), "x").0, "unavailable (needs permission)");
        assert_eq!(value_text(Some("<unavailable: Weird>"), "x").0, "unavailable (Weird)");
        assert_eq!(value_text(None, "(removed)").0, "(removed)");
        assert_eq!(value_text(Some(""), "x").0, "(empty)");
        assert_eq!(value_text(Some("F53d"), "x"), ("F53d".to_string(), true));
        assert!(value_text(Some(&"x".repeat(500)), "x").0.chars().count() <= VALUE_MAX + 1);
    }
}
