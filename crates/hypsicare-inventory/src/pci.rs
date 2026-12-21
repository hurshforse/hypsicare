//! PCI inventory: every device with class, driver, and link speed/width against both ends' capability.

use crate::ids::PciIds;
use crate::util::{read_hex, read_num, read_text};
use hypsicare_core::{CancelToken, Cancelled, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// PCIe link state of a device, compared with what the device and its upstream port can do.
///
/// Speeds are in mega-transfers per second (`8000` = 8.0 GT/s = PCIe 3.0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PciLink {
    /// Negotiated speed now (MT/s). Power management may lower it at idle.
    pub current_speed_mts: Reading<u32>,
    /// Maximum speed the device itself supports (MT/s).
    pub max_speed_mts: Reading<u32>,
    /// Negotiated width now (lanes).
    pub current_width: Reading<u32>,
    /// Maximum width the device supports.
    pub max_width: Reading<u32>,
    /// Address of the upstream bridge/root port, if the sysfs layout reveals it.
    pub upstream_port: Reading<String>,
    /// Maximum speed of the upstream port (MT/s).
    pub upstream_max_speed_mts: Reading<u32>,
    /// Maximum width of the upstream port.
    pub upstream_max_width: Reading<u32>,
    /// `true` when the current speed or width is below what **both** ends can do
    /// (`min(device max, upstream max)`), or when a switch upstream port above this device is itself
    /// degraded (see `note`). `Unavailable` when a needed value is missing.
    pub degraded: Reading<bool>,
    /// The speed is below the shared maximum.
    pub degraded_speed: Reading<bool>,
    /// The width is below the shared maximum.
    pub degraded_width: Reading<bool>,
    /// Context for the flag, for example that idle GPUs routinely downshift the link.
    pub note: Reading<String>,
}

/// One PCI function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PciDevice {
    /// Bus address (`0000:08:00.0`). This is the stable identity used by snapshot diffs.
    pub address: String,
    /// Vendor id as four lowercase hex digits.
    pub vendor_id: Reading<String>,
    /// Device id as four lowercase hex digits.
    pub device_id: Reading<String>,
    /// Subsystem vendor id.
    pub subsystem_vendor_id: Reading<String>,
    /// Subsystem device id.
    pub subsystem_device_id: Reading<String>,
    /// Revision (two hex digits).
    pub revision: Reading<String>,
    /// 24-bit class code (`0x030000`).
    pub class_code: Reading<u32>,
    /// Class name from `pci.ids`.
    pub class_name: Reading<String>,
    /// Vendor name from `pci.ids`.
    pub vendor_name: Reading<String>,
    /// Device name from `pci.ids`.
    pub device_name: Reading<String>,
    /// Subsystem name from `pci.ids`.
    pub subsystem_name: Reading<String>,
    /// Bound kernel driver; `NotPresent` when no driver is bound.
    pub driver: Reading<String>,
    /// Link information; `NotPresent` for devices without PCIe link attributes.
    pub link: Reading<PciLink>,
}

/// Returns `true` for a canonical PCI address (`dddd:bb:ss.f`). Directory names are untrusted input.
#[must_use]
pub fn is_pci_address(s: &str) -> bool {
    let b = s.as_bytes();
    if !(12..=16).contains(&b.len()) {
        return false;
    }
    let (dom, rest) = match s.split_once(':') {
        Some(x) => x,
        None => return false,
    };
    let Some((bus, devfn)) = rest.split_once(':') else { return false };
    let Some((dev, func)) = devfn.split_once('.') else { return false };
    let hex = |t: &str, n: std::ops::RangeInclusive<usize>| {
        n.contains(&t.len()) && t.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    };
    hex(dom, 4..=8)
        && hex(bus, 2..=2)
        && hex(dev, 2..=2)
        && func.len() == 1
        && matches!(func.as_bytes()[0], b'0'..=b'7')
}

/// Parses a sysfs link speed (`8.0 GT/s PCIe`, `2.5 GT/s`) into MT/s. `Unknown speed` is `None`.
#[must_use]
pub fn parse_link_speed(text: &str) -> Option<u32> {
    let first = text.split_whitespace().next()?;
    let gts: f64 = first.parse().ok()?;
    if !(0.1..=1000.0).contains(&gts) {
        return None;
    }
    // Validated range: the product fits u32 comfortably.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((gts * 1000.0).round() as u32)
}

fn read_speed(root: &SysRoot, path: &str) -> Reading<u32> {
    read_text(root, path).and_then(|t| match parse_link_speed(&t) {
        Some(v) => Reading::Value(v),
        None => Reading::missing_with(Unavailable::Unsupported, format!("{path}: link reports {t:?}")),
    })
}

fn read_width(root: &SysRoot, path: &str) -> Reading<u32> {
    read_num(root, path).and_then(|v| match u32::try_from(v) {
        // sysfs reports 0 for a link that is down and 255 for "unknown".
        Ok(0) | Ok(255) => {
            Reading::missing_with(Unavailable::Unsupported, format!("{path}: link width not valid ({v})"))
        }
        Ok(w) => Reading::Value(w),
        Err(_) => Reading::missing_with(Unavailable::Error, format!("{path}: value out of range")),
    })
}

fn four_hex(root: &SysRoot, path: &str) -> Reading<String> {
    read_hex(root, path).map(|v| format!("{v:04x}"))
}

/// Finds the upstream PCI port address of `addr` from the sysfs symlink layout.
fn upstream_of(root: &SysRoot, addr: &str) -> Reading<String> {
    root.resolve_link(format!("/sys/bus/pci/devices/{addr}")).and_then(|p| {
        let parent = p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()).map(str::to_string);
        match parent {
            Some(n) if is_pci_address(&n) => Reading::Value(n),
            _ => Reading::missing_with(Unavailable::NotPresent, "attached to the root complex (no upstream PCI port)"),
        }
    })
}

/// PCI addresses on the path from the root complex down to (excluding) `addr`, from the sysfs symlink
/// layout. Empty when the device hangs off the root complex or the link cannot be resolved.
fn ancestors_of(root: &SysRoot, addr: &str) -> Vec<String> {
    match root.resolve_link(format!("/sys/bus/pci/devices/{addr}")) {
        Reading::Value(p) => {
            let mut v: Vec<String> = p
                .components()
                .filter_map(|c| c.as_os_str().to_str())
                .filter(|n| is_pci_address(n))
                .map(str::to_string)
                .collect();
            if v.last().map(String::as_str) == Some(addr) {
                v.pop();
            }
            v
        }
        Reading::Unavailable(_) => Vec::new(),
    }
}

/// Combines current/max values into the degradation flags. Pure so it can be tested exhaustively.
#[must_use]
pub fn evaluate_degradation(current: Option<u32>, dev_max: Option<u32>, upstream_max: Option<u32>) -> Option<bool> {
    let cur = current?;
    let max = match (dev_max, upstream_max) {
        (Some(d), Some(u)) => d.min(u),
        (Some(d), None) => d,
        (None, Some(u)) => u,
        (None, None) => return None,
    };
    Some(cur < max)
}

/// Link of `addr`, including the effect of a degraded switch upstream port somewhere above it.
///
/// Facing alternates along the path from the root complex: a root port (depth 0) reports the link
/// below it, a switch upstream port (depth 1) the link above it, a downstream port (depth 2) the link
/// below it, and an endpoint always the link above it. Only down-facing bridges are judged on the
/// device behind them; an up-facing bridge's link is the physical slot/uplink and is judged here.
fn link_for(root: &SysRoot, addr: &str, class: Option<u32>) -> Reading<PciLink> {
    let ancestors = ancestors_of(root, addr);
    let mut own = link_core(root, addr, class, ancestors.len());
    let is_bridge = class.is_some_and(|c| c >> 8 == 0x0604);
    if is_bridge && ancestors.len().is_multiple_of(2) {
        return own;
    }
    let mut bad: Vec<String> = Vec::new();
    for (i, up) in ancestors.iter().enumerate().filter(|(i, _)| i % 2 == 1) {
        let up_class = read_hex(root, &format!("/sys/bus/pci/devices/{up}/class")).value().copied();
        if let Reading::Value(l) = link_core(root, up, up_class, i)
            && l.degraded == Reading::Value(true)
        {
            bad.push(up.clone());
        }
    }
    if bad.is_empty() {
        return own;
    }
    if let Reading::Value(l) = &mut own {
        l.degraded = Reading::Value(true);
        let msg = format!(
            "the uplink of the switch above this device ({}) is degraded; this device only sees the virtual link \
             below the switch",
            bad.join(", ")
        );
        l.note = match std::mem::replace(&mut l.note, Reading::Value(String::new())) {
            Reading::Value(prev) => Reading::Value(format!("{prev}; {msg}")),
            Reading::Unavailable(_) => Reading::Value(msg),
        };
    }
    own
}

fn link_core(root: &SysRoot, addr: &str, class: Option<u32>, depth: usize) -> Reading<PciLink> {
    let base = format!("/sys/bus/pci/devices/{addr}");
    let cur_speed = read_speed(root, &format!("{base}/current_link_speed"));
    if let Reading::Unavailable(m) = &cur_speed
        && m.kind == Unavailable::NotPresent
    {
        return Reading::missing_with(Unavailable::NotPresent, "device exposes no PCIe link attributes");
    }
    let max_speed = read_speed(root, &format!("{base}/max_link_speed"));
    let cur_width = read_width(root, &format!("{base}/current_link_width"));
    let max_width = read_width(root, &format!("{base}/max_link_width"));
    let upstream = upstream_of(root, addr);
    let (up_speed, up_width) = match &upstream {
        Reading::Value(u) => (
            read_speed(root, &format!("/sys/bus/pci/devices/{u}/max_link_speed")),
            read_width(root, &format!("/sys/bus/pci/devices/{u}/max_link_width")),
        ),
        Reading::Unavailable(m) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
    };
    // A missing upstream value with a known device maximum is still comparable against the device
    // maximum alone; a missing current value is never comparable.
    let eval = |cur: &Reading<u32>, dev: &Reading<u32>, up: &Reading<u32>, what: &str| -> Reading<bool> {
        match evaluate_degradation(cur.value().copied(), dev.value().copied(), up.value().copied()) {
            Some(b) => Reading::Value(b),
            None => {
                Reading::missing_with(Unavailable::Unsupported, format!("{what}: current or maximum not available"))
            }
        }
    };
    // A PCI-to-PCI bridge's link is judged on the device behind it (both ends report the same link), and
    // a link that is down (width 0 / unknown) has nothing to compare.
    let is_bridge = class.is_some_and(|c| c >> 8 == 0x0604);
    let skip = if is_bridge && depth.is_multiple_of(2) {
        Some("downstream port: its link is judged on the device behind it")
    } else if cur_width.is_unavailable() {
        Some("link is down or its width is not readable")
    } else {
        None
    };
    let (degraded_speed, degraded_width) = match skip {
        Some(why) => {
            (Reading::missing_with(Unavailable::Unsupported, why), Reading::missing_with(Unavailable::Unsupported, why))
        }
        None => (eval(&cur_speed, &max_speed, &up_speed, "speed"), eval(&cur_width, &max_width, &up_width, "width")),
    };
    let degraded = match (&degraded_speed, &degraded_width) {
        (Reading::Value(a), Reading::Value(b)) => Reading::Value(*a || *b),
        (Reading::Value(true), _) | (_, Reading::Value(true)) => Reading::Value(true),
        (Reading::Unavailable(m), _) | (_, Reading::Unavailable(m)) => Reading::Unavailable(m.clone()),
    };
    let power_managed = matches!(class.map(|c| c >> 16), Some(0x03 | 0x02 | 0x01 | 0x0c));
    let note = match (&degraded_speed, &degraded_width) {
        (Reading::Value(true), Reading::Value(false) | Reading::Unavailable(_)) if power_managed => Reading::Value(
            "speed is below the maximum; GPUs, NICs and storage controllers routinely downshift the link at idle \
             (ASPM / dynamic link speed): verify under load before treating it as a fault"
                .to_string(),
        ),
        (_, Reading::Value(true)) => Reading::Value(
            "width is below the maximum: lanes are not trained (slot sharing, bad seating, bifurcation or a damaged contact)"
                .to_string(),
        ),
        _ => Reading::missing_with(Unavailable::NotPresent, "no remark"),
    };
    Reading::Value(PciLink {
        current_speed_mts: cur_speed,
        max_speed_mts: max_speed,
        current_width: cur_width,
        max_width,
        upstream_port: upstream,
        upstream_max_speed_mts: up_speed,
        upstream_max_width: up_width,
        degraded,
        degraded_speed,
        degraded_width,
        note,
    })
}

fn name_lookup(ids: &Reading<PciIds>, f: impl FnOnce(&PciIds) -> Option<String>) -> Reading<String> {
    match ids {
        Reading::Value(i) => match f(i) {
            Some(n) => Reading::Value(n),
            None => Reading::missing_with(Unavailable::NotPresent, "id not listed in pci.ids"),
        },
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    }
}

/// Collects every PCI device, sorted by address.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(root: &SysRoot, cancel: &CancelToken) -> Result<Reading<Vec<PciDevice>>, Cancelled> {
    let names = match root.list_dir("/sys/bus/pci/devices") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let ids = PciIds::load(root);
    let mut out = Vec::new();
    for addr in names.into_iter().filter(|n| is_pci_address(n)) {
        cancel.check()?;
        let base = format!("/sys/bus/pci/devices/{addr}");
        let vendor = read_hex(root, &format!("{base}/vendor"));
        let device = read_hex(root, &format!("{base}/device"));
        let sub_vendor = read_hex(root, &format!("{base}/subsystem_vendor"));
        let sub_device = read_hex(root, &format!("{base}/subsystem_device"));
        let class = read_hex(root, &format!("{base}/class"));
        let narrow = |r: &Reading<u32>| r.value().and_then(|v| u16::try_from(*v).ok());
        let (v, d, sv, sd) = (narrow(&vendor), narrow(&device), narrow(&sub_vendor), narrow(&sub_device));
        let driver = match root.read_link(format!("{base}/driver")) {
            Reading::Value(p) => match p.file_name().and_then(|n| n.to_str()) {
                Some(n) => Reading::Value(n.to_string()),
                None => Reading::missing_with(Unavailable::Error, "driver link has no name"),
            },
            Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
                Reading::missing_with(Unavailable::NotPresent, "no driver bound")
            }
            Reading::Unavailable(m) => Reading::Unavailable(m),
        };
        out.push(PciDevice {
            vendor_name: name_lookup(&ids, |i| v.and_then(|v| i.vendor(v)).map(str::to_string)),
            device_name: name_lookup(&ids, |i| i.device(v?, d?).map(str::to_string)),
            subsystem_name: if sv.is_some() && sd.is_some() {
                name_lookup(&ids, |i| i.subsystem(v?, d?, sv?, sd?).map(str::to_string))
            } else {
                Reading::missing_with(Unavailable::NotPresent, "no subsystem ids")
            },
            class_name: name_lookup(&ids, |i| i.class(*class.value()?).map(str::to_string)),
            revision: read_hex(root, &format!("{base}/revision")).map(|v| format!("{v:02x}")),
            link: link_for(root, &addr, class.value().copied()),
            vendor_id: vendor.map(|v| format!("{v:04x}")),
            device_id: device.map(|v| format!("{v:04x}")),
            subsystem_vendor_id: four_hex(root, &format!("{base}/subsystem_vendor")),
            subsystem_device_id: four_hex(root, &format!("{base}/subsystem_device")),
            class_code: class,
            driver,
            address: addr,
        });
    }
    out.sort_by(|a, b| a.address.cmp(&b.address));
    Ok(if out.is_empty() {
        Reading::missing_with(Unavailable::NotPresent, "no PCI devices in /sys/bus/pci/devices")
    } else {
        Reading::Value(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert!(is_pci_address("0000:08:00.0"));
        assert!(is_pci_address("10000:e0:1f.7"));
        for bad in [
            "",
            "0000:08:00.8",
            "0000:08:00",
            "0000:8:00.0",
            "../../etc",
            "0000:08:00.0/../x",
            "0000:0G:00.0",
            "0000:08:00.0\n",
            "0000:AA:00.0",
        ] {
            assert!(!is_pci_address(bad), "{bad:?}");
        }
    }

    #[test]
    fn speeds() {
        assert_eq!(parse_link_speed("8.0 GT/s PCIe"), Some(8000));
        assert_eq!(parse_link_speed("2.5 GT/s PCIe"), Some(2500));
        assert_eq!(parse_link_speed("16.0 GT/s PCIe"), Some(16_000));
        assert_eq!(parse_link_speed("Unknown speed"), None);
        assert_eq!(parse_link_speed("-1 GT/s"), None);
        assert_eq!(parse_link_speed("99999999 GT/s"), None);
        assert_eq!(parse_link_speed("nan GT/s"), None);
    }

    #[test]
    fn degradation_logic() {
        // GPU in a x16 gen4 slot capable of gen4 but running gen3: degraded.
        assert_eq!(evaluate_degradation(Some(8000), Some(16_000), Some(16_000)), Some(true));
        // Same card behind a gen3-only port: running at the shared maximum is not degraded.
        assert_eq!(evaluate_degradation(Some(8000), Some(16_000), Some(8000)), Some(false));
        assert_eq!(evaluate_degradation(Some(16), Some(16), None), Some(false));
        assert_eq!(evaluate_degradation(Some(4), Some(16), Some(16)), Some(true));
        assert_eq!(evaluate_degradation(None, Some(16), Some(16)), None);
        assert_eq!(evaluate_degradation(Some(1), None, None), None);
    }
}
