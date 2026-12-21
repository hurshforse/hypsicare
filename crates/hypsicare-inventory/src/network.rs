//! Network adapter inventory: driver, MAC, link speed and capabilities, firmware via `ethtool`.

use crate::util::{read_text, run_tool};
use hypsicare_core::{CancelToken, Cancelled, CommandRunner, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// Kind of adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetKind {
    /// Wired Ethernet.
    Ethernet,
    /// IEEE 802.11 wireless.
    Wireless,
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// One hardware-backed network adapter (virtual devices such as bridges, veth and tunnels are skipped).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetAdapter {
    /// Interface name (`enp4s0`). Diffs key on this.
    pub name: String,
    /// Ethernet vs wireless.
    pub kind: Reading<NetKind>,
    /// Hardware address.
    pub mac: Reading<String>,
    /// Kernel driver.
    pub driver: Reading<String>,
    /// Bus the adapter sits on (`pci`, `usb`, `sdio`, ...).
    pub bus: Reading<String>,
    /// Bus address (`0000:04:00.0` for PCI, the USB interface path otherwise).
    pub bus_address: Reading<String>,
    /// Negotiated speed now in Mbit/s (changes with link state: ignored by diffs).
    pub current_speed_mbps: Reading<u32>,
    /// Link speeds the adapter supports, Mbit/s, ascending (from `ethtool`).
    pub supported_speeds_mbps: Reading<Vec<u32>>,
    /// Driver version reported by `ethtool -i`.
    pub driver_version: Reading<String>,
    /// Firmware version reported by `ethtool -i`.
    pub firmware_version: Reading<String>,
}

/// Fields of `ethtool -i <if>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EthtoolInfo {
    /// `driver`.
    pub driver: Option<String>,
    /// `version`.
    pub version: Option<String>,
    /// `firmware-version`.
    pub firmware_version: Option<String>,
    /// `bus-info`.
    pub bus_info: Option<String>,
}

/// Parses `ethtool -i` output.
#[must_use]
pub fn parse_ethtool_info(text: &str) -> EthtoolInfo {
    let mut i = EthtoolInfo::default();
    for line in text.lines() {
        let Some((k, v)) = crate::util::split_kv(line, ':') else { continue };
        if v.is_empty() {
            continue;
        }
        let v = crate::util::clip(v, 128);
        match k {
            "driver" => i.driver = Some(v),
            "version" => i.version = Some(v),
            "firmware-version" => i.firmware_version = Some(v),
            "bus-info" => i.bus_info = Some(v),
            _ => {}
        }
    }
    i
}

/// Parses the `Supported link modes` block of plain `ethtool <if>` output into sorted unique Mbit/s
/// speeds. Returns `None` when the block is missing or lists nothing recognisable.
#[must_use]
pub fn parse_ethtool_supported_speeds(text: &str) -> Option<Vec<u32>> {
    let mut in_block = false;
    let mut speeds: Vec<u32> = Vec::new();
    for line in text.lines() {
        let body = if let Some(rest) = line.trim_start().strip_prefix("Supported link modes:") {
            in_block = true;
            rest
        } else if in_block && !line.trim().is_empty() && !line.contains(':') {
            // Continuation lines of the mode list carry no `key:`; the next field ends the block.
            line
        } else {
            in_block = false;
            continue;
        };
        for tok in body.split_whitespace() {
            if let Some((digits, _)) = tok.split_once("base")
                && let Ok(n) = digits.parse::<u32>()
            {
                speeds.push(n);
            }
        }
    }
    speeds.sort_unstable();
    speeds.dedup();
    if speeds.is_empty() { None } else { Some(speeds) }
}

/// Valid interface names: kernel limit is 15 bytes, no `/` or whitespace.
fn valid_ifname(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 15
        && !n.starts_with('-')
        && n != "."
        && n != ".."
        && !n.bytes().any(|b| b == b'/' || b.is_ascii_whitespace() || b == 0)
}

/// Collects hardware network adapters, sorted by name.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
) -> Result<Reading<Vec<NetAdapter>>, Cancelled> {
    let names = match root.list_dir("/sys/class/net") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let mut out = Vec::new();
    for name in names.into_iter().filter(|n| valid_ifname(n) && n != "lo") {
        cancel.check()?;
        let base = format!("/sys/class/net/{name}");
        // Only hardware-backed interfaces have a `device` link.
        let Reading::Value(device_target) = root.resolve_link(format!("{base}/device")) else { continue };
        let kind = if root.exists(format!("{base}/wireless")) || root.exists(format!("{base}/phy80211")) {
            NetKind::Wireless
        } else {
            NetKind::Ethernet
        };
        let bus = match root.read_link(format!("{base}/device/subsystem")) {
            Reading::Value(p) => p.file_name().and_then(|n| n.to_str()).map(str::to_string),
            Reading::Unavailable(_) => None,
        };
        let driver = match root.read_link(format!("{base}/device/driver")) {
            Reading::Value(p) => match p.file_name().and_then(|n| n.to_str()) {
                Some(d) => Reading::Value(d.to_string()),
                None => Reading::missing_with(Unavailable::Error, "driver link has no name"),
            },
            Reading::Unavailable(m) => Reading::Unavailable(m),
        };
        let speed = root.read_i64(format!("{base}/speed")).and_then(|v| match u32::try_from(v) {
            Ok(s) if s > 0 => Reading::Value(s),
            _ => Reading::missing_with(Unavailable::Unsupported, "link down or speed not reported"),
        });
        let info = run_tool(runner, cancel, "ethtool", &["-i", &name]);
        let modes = run_tool(runner, cancel, "ethtool", &[&name]);
        let (driver_version, firmware_version) = match &info {
            Ok(o) if o.success() => {
                let p = parse_ethtool_info(&o.stdout_lossy());
                (
                    crate::util::some_or_absent(p.version, "ethtool -i prints no version"),
                    crate::util::some_or_absent(p.firmware_version, "ethtool -i prints no firmware-version"),
                )
            }
            Ok(o) => {
                let m = crate::util::classify_failure("ethtool", o);
                (Reading::Unavailable(m.clone()), Reading::Unavailable(m))
            }
            Err(m) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
        };
        let supported = match &modes {
            Ok(o) if o.success() => match parse_ethtool_supported_speeds(&o.stdout_lossy()) {
                Some(s) => Reading::Value(s),
                None => Reading::missing_with(
                    Unavailable::Unsupported,
                    "ethtool lists no supported link modes for this adapter",
                ),
            },
            Ok(o) => Reading::Unavailable(crate::util::classify_failure("ethtool", o)),
            Err(m) => Reading::Unavailable(m.clone()),
        };
        out.push(NetAdapter {
            kind: Reading::Value(kind),
            mac: read_text(root, &format!("{base}/address")),
            driver,
            bus: crate::util::some_or_absent(bus, "no device/subsystem link"),
            bus_address: crate::util::some_or_absent(
                device_target.file_name().and_then(|n| n.to_str()).map(str::to_string),
                "device link has no name",
            ),
            current_speed_mbps: speed,
            supported_speeds_mbps: supported,
            driver_version,
            firmware_version,
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(if out.is_empty() {
        Reading::missing_with(Unavailable::NotPresent, "no hardware network adapters")
    } else {
        Reading::Value(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ethtool_i() {
        let i = parse_ethtool_info(
            "driver: igc\nversion: 7.3.8-201\nfirmware-version: 1073:8770\nexpansion-rom-version: \nbus-info: 0000:04:00.0\nsupports-statistics: yes\n",
        );
        assert_eq!(i.driver.as_deref(), Some("igc"));
        assert_eq!(i.firmware_version.as_deref(), Some("1073:8770"));
        assert_eq!(i.bus_info.as_deref(), Some("0000:04:00.0"));
        assert_eq!(parse_ethtool_info("garbage"), EthtoolInfo::default());
    }

    #[test]
    fn ethtool_modes() {
        let t = "Settings for enp4s0:\n\tSupported ports: [ TP ]\n\tSupported link modes:   10baseT/Half 10baseT/Full\n\t                        100baseT/Half 100baseT/Full\n\t                        1000baseT/Full\n\t                        2500baseT/Full\n\tSupported pause frame use: Symmetric\n\tAdvertised link modes:  10baseT/Half 99999baseT/Full\n";
        assert_eq!(parse_ethtool_supported_speeds(t), Some(vec![10, 100, 1000, 2500]));
        assert_eq!(parse_ethtool_supported_speeds("nothing\n"), None);
        assert_eq!(parse_ethtool_supported_speeds("Supported link modes: Not reported\n"), None);
    }

    #[test]
    fn ifnames() {
        assert!(valid_ifname("enp4s0"));
        assert!(!valid_ifname("../x"));
        assert!(!valid_ifname("a b"));
        assert!(!valid_ifname(&"x".repeat(16)));
    }
}
