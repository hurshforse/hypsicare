//! Wi-Fi link details from `iw` (via [`CommandRunner`]) with a `/proc/net/wireless` fallback.
//!
//! `iw` is optional (rule 4): when it is absent the result says `ServiceAbsent` with the tool name in the detail,
//! and whatever `/proc/net/wireless` offers (link quality, signal level) is still reported.

use crate::util::is_mac;
use hypsicare_core::{CommandRunner, CommandSpec, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Which source produced the numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WifiSource {
    /// `iw dev <if> link` (and `iw dev`).
    Iw,
    /// `/proc/net/wireless` only.
    ProcNetWireless,
    /// Both agreed to contribute.
    Both,
}

/// State of one wireless interface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WifiInfo {
    /// Interface name.
    pub iface: String,
    /// Associated with an access point. `Unavailable` when nothing could tell.
    pub connected: Reading<bool>,
    /// Network name (untrusted; redact before sharing).
    pub ssid: Reading<String>,
    /// Access point MAC (redact before sharing).
    pub bssid: Reading<String>,
    /// Signal strength in dBm.
    pub signal_dbm: Reading<f64>,
    /// Link quality as a percentage of the driver's maximum (`/proc/net/wireless` `link` / `max`, assumed 70).
    pub link_quality_pct: Reading<f64>,
    /// Receive bitrate in Mbit/s.
    pub rx_bitrate_mbps: Reading<f64>,
    /// Transmit bitrate in Mbit/s.
    pub tx_bitrate_mbps: Reading<f64>,
    /// Centre frequency in MHz.
    pub frequency_mhz: Reading<u32>,
    /// Channel number derived from the frequency.
    pub channel: Reading<u32>,
    /// Which source(s) supplied data.
    pub source: WifiSource,
}

/// Channel number for a centre frequency in MHz (2.4, 5 and 6 GHz bands); `None` outside them.
#[must_use]
pub fn channel_from_freq(mhz: u32) -> Option<u32> {
    match mhz {
        2484 => Some(14),
        2412..=2472 => Some((mhz - 2407) / 5),
        5160..=5885 => Some((mhz - 5000) / 5),
        5955..=7115 => Some((mhz - 5950) / 5),
        _ => None,
    }
}

/// Names of wireless interfaces from `iw dev` output.
#[must_use]
pub fn parse_iw_dev_interfaces(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("Interface "))
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty() && n.len() < 64 && !n.contains(char::is_whitespace))
        .collect()
}

/// Intermediate parse of `iw dev <if> link`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IwLink {
    /// `Some(false)` for "Not connected.".
    pub connected: Option<bool>,
    /// BSSID.
    pub bssid: Option<String>,
    /// SSID.
    pub ssid: Option<String>,
    /// MHz.
    pub freq: Option<u32>,
    /// dBm.
    pub signal: Option<f64>,
    /// Mbit/s.
    pub rx_bitrate: Option<f64>,
    /// Mbit/s.
    pub tx_bitrate: Option<f64>,
}

fn leading_number(s: &str) -> Option<f64> {
    let tok = s.split_whitespace().next()?;
    tok.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Parses `iw dev <if> link`. Unknown lines are ignored; truncated or malformed output yields whatever parsed
/// cleanly (never a default number).
#[must_use]
pub fn parse_iw_link(text: &str) -> IwLink {
    let mut l = IwLink::default();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("Not connected") {
            l.connected = Some(false);
        } else if let Some(rest) = t.strip_prefix("Connected to ") {
            let mac = rest.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
            if is_mac(&mac) {
                l.connected = Some(true);
                l.bssid = Some(mac);
            }
        } else if let Some(v) = t.strip_prefix("SSID:") {
            let v = v.trim();
            if !v.is_empty() {
                l.ssid = Some(v.to_string());
            }
        } else if let Some(v) = t.strip_prefix("freq:") {
            l.freq = leading_number(v).filter(|f| *f > 0.0 && *f < 1e5).map(|f| f.round() as u32);
        } else if let Some(v) = t.strip_prefix("signal:") {
            // "signal: -52 dBm"; the `signal avg:` line has a different prefix and is ignored.
            l.signal = leading_number(v).filter(|s| (-150.0..=20.0).contains(s));
        } else if let Some(v) = t.strip_prefix("rx bitrate:") {
            l.rx_bitrate = leading_number(v).filter(|b| *b >= 0.0);
        } else if let Some(v) = t.strip_prefix("tx bitrate:") {
            l.tx_bitrate = leading_number(v).filter(|b| *b >= 0.0);
        }
    }
    l
}

/// One interface row of `/proc/net/wireless`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcWireless {
    /// Interface name.
    pub iface: String,
    /// Link quality (driver units, usually 0..=70).
    pub link: f64,
    /// Signal level: dBm when negative, driver units (0..=255) otherwise.
    pub level: f64,
    /// `true` when the level column carried the "dBm" trailing dot form or was negative.
    pub level_is_dbm: bool,
}

/// Parses `/proc/net/wireless`.
#[must_use]
pub fn parse_proc_net_wireless(text: &str) -> Vec<ProcWireless> {
    let mut out = Vec::new();
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 3 {
            continue;
        }
        let num = |s: &str| s.trim_end_matches('.').parse::<f64>().ok().filter(|v| v.is_finite());
        let (Some(link), Some(level)) = (num(f[1]), num(f[2])) else { continue };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        out.push(ProcWireless {
            iface: name.to_string(),
            link,
            level,
            level_is_dbm: level < 0.0 || f[2].ends_with('.') && level <= 0.0,
        });
    }
    out
}

fn run_iw(runner: &dyn CommandRunner, args: &[&str]) -> Result<String, Missing> {
    let spec = CommandSpec::new("iw", args.iter().copied()).timeout(Duration::from_secs(4)).output_cap(256 * 1024);
    let out = runner.run(&spec)?;
    if out.timed_out {
        return Err(Missing::error("iw timed out"));
    }
    if !out.exit.success() {
        return Err(Missing::error(format!(
            "iw exited with {:?}: {}",
            out.exit.code,
            out.stderr_lossy().trim().chars().take(4096).collect::<String>()
        )));
    }
    Ok(out.stdout_lossy())
}

/// Reads Wi-Fi details for every wireless interface found by `iw dev` or `/proc/net/wireless`.
///
/// Returns `Unavailable(NotPresent)` when no wireless interface exists at all.
#[must_use]
pub fn read_wifi(root: &SysRoot, runner: &dyn CommandRunner) -> Reading<Vec<WifiInfo>> {
    let proc_rows = root.read_to_string("/proc/net/wireless").map(|t| parse_proc_net_wireless(&t));
    let iw_dev = run_iw(runner, &["dev"]);
    let iw_missing: Option<Missing> = match &iw_dev {
        Err(m) => Some(m.clone()),
        Ok(_) => None,
    };
    let mut names: Vec<String> = iw_dev.as_deref().map(parse_iw_dev_interfaces).unwrap_or_default();
    if let Some(rows) = proc_rows.value() {
        for r in rows {
            if !names.contains(&r.iface) {
                names.push(r.iface.clone());
            }
        }
    }
    if names.is_empty() {
        return match iw_missing {
            Some(m) if m.kind == Unavailable::ServiceAbsent && proc_rows.is_unavailable() => {
                Reading::Unavailable(Missing::service_absent(
                    "iw not installed and /proc/net/wireless unreadable: cannot enumerate wireless interfaces",
                ))
            }
            _ => Reading::missing_with(Unavailable::NotPresent, "no wireless interface"),
        };
    }
    let mut out = Vec::new();
    for name in names {
        let iw_reason = |why: &str| -> Missing {
            match &iw_missing {
                Some(m) if m.kind == Unavailable::ServiceAbsent => {
                    Missing::service_absent(format!("iw not installed; {why} unavailable"))
                }
                Some(m) => Missing::with_detail(m.kind, format!("{why}: {}", m.detail)),
                None => Missing::with_detail(Unavailable::Error, format!("{why}: iw output lacked the field")),
            }
        };
        let link = match run_iw(runner, &["dev", &name, "link"]) {
            Ok(t) => Ok(parse_iw_link(&t)),
            Err(m) => Err(m),
        };
        let proc = proc_rows.value().and_then(|rows| rows.iter().find(|r| r.iface == name));
        let have_iw = link.as_ref().is_ok_and(|l| l.connected.is_some());
        let l = link.as_ref().ok();
        // a field that only a connection has: its absence without one is not a failed read
        let unread = |why: &str| -> Missing {
            if l.is_some_and(|l| l.connected == Some(false)) {
                Missing::with_detail(Unavailable::NotPresent, "not associated")
            } else {
                iw_reason(why)
            }
        };
        let pick = |v: Option<&Option<String>>, why: &str| -> Reading<String> {
            match v {
                Some(Some(s)) => Reading::Value(s.clone()),
                _ => Reading::Unavailable(unread(why)),
            }
        };
        let signal_dbm = match (l.and_then(|l| l.signal), proc) {
            (Some(s), _) => Reading::Value(s),
            (None, Some(p)) if p.level_is_dbm => Reading::Value(p.level),
            (None, _) if l.is_some_and(|l| l.connected == Some(false)) => {
                Reading::missing_with(Unavailable::NotPresent, "not associated")
            }
            (None, Some(_)) => {
                Reading::missing_with(Unavailable::Unsupported, "driver reports signal in unscaled units, not dBm")
            }
            (None, None) => Reading::Unavailable(iw_reason("signal")),
        };
        let link_quality_pct = match proc {
            Some(p) => Reading::Value((p.link / 70.0 * 100.0).clamp(0.0, 100.0)),
            None => Reading::missing_with(Unavailable::NotPresent, "interface not listed in /proc/net/wireless"),
        };
        let numeric = |v: Option<f64>, why: &str| -> Reading<f64> {
            v.map_or_else(|| Reading::Unavailable(unread(why)), Reading::Value)
        };
        let freq = l.and_then(|l| l.freq);
        let source = match (have_iw, proc.is_some()) {
            (true, true) => WifiSource::Both,
            (true, false) => WifiSource::Iw,
            _ => WifiSource::ProcNetWireless,
        };
        out.push(WifiInfo {
            connected: match l.and_then(|l| l.connected) {
                Some(c) => Reading::Value(c),
                None => Reading::Unavailable(iw_reason("association state")),
            },
            ssid: pick(l.map(|l| &l.ssid), "SSID"),
            bssid: pick(l.map(|l| &l.bssid), "BSSID"),
            signal_dbm,
            link_quality_pct,
            rx_bitrate_mbps: numeric(l.and_then(|l| l.rx_bitrate), "rx bitrate"),
            tx_bitrate_mbps: numeric(l.and_then(|l| l.tx_bitrate), "tx bitrate"),
            frequency_mhz: freq.map_or_else(|| Reading::Unavailable(unread("frequency")), Reading::Value),
            channel: freq
                .and_then(channel_from_freq)
                .map_or_else(|| Reading::Unavailable(unread("channel")), Reading::Value),
            source,
            iface: name,
        });
    }
    Reading::Value(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    const IW_DEV: &str =
        "phy#0\n\tInterface wlan0\n\t\tifindex 3\n\t\ttype managed\nphy#1\n\tInterface p2p-dev-wlan1\n";
    const IW_LINK: &str = "Connected to AA:BB:CC:DD:EE:01 (on wlan0)\n\tSSID: Home Net\n\tfreq: 5180\n\tRX: 1 bytes (2 packets)\n\tsignal: -52 dBm\n\tsignal avg: -50 dBm\n\trx bitrate: 866.7 MBit/s VHT-MCS 9\n\ttx bitrate: 650.0 MBit/s\n";
    const PROC: &str = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n wlan0: 0000   58.  -52.  -256        0      0      0      0      0        0\n";

    fn root_with_proc() -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("proc/net")).unwrap();
        std::fs::write(d.path().join("proc/net/wireless"), PROC).unwrap();
        let r = SysRoot::new(d.path());
        (d, r)
    }

    #[test]
    fn parses_iw_link() {
        let l = parse_iw_link(IW_LINK);
        assert_eq!(l.connected, Some(true));
        assert_eq!(l.bssid.as_deref(), Some("aa:bb:cc:dd:ee:01"));
        assert_eq!(l.ssid.as_deref(), Some("Home Net"));
        assert_eq!(l.freq, Some(5180));
        assert_eq!(l.signal, Some(-52.0));
        assert_eq!(l.rx_bitrate, Some(866.7));
        assert_eq!(parse_iw_link("Not connected.\n").connected, Some(false));
        assert_eq!(parse_iw_link("signal: banana dBm\nfreq: -\nConnected to nonsense\n"), IwLink::default());
        assert_eq!(channel_from_freq(5180), Some(36));
        assert_eq!(channel_from_freq(2412), Some(1));
        assert_eq!(channel_from_freq(2484), Some(14));
        assert_eq!(channel_from_freq(5955), Some(1));
        assert_eq!(channel_from_freq(900), None);
    }

    #[test]
    fn full_read_with_iw() {
        let (_d, root) = root_with_proc();
        let r = ScriptedCommandRunner::new();
        r.ok("iw", &["dev"], IW_DEV);
        r.ok("iw", &["dev", "wlan0", "link"], IW_LINK);
        r.ok("iw", &["dev", "p2p-dev-wlan1", "link"], "Not connected.\n");
        let v = read_wifi(&root, &r).into_value().unwrap();
        let w = v.iter().find(|w| w.iface == "wlan0").unwrap();
        assert_eq!(w.source, WifiSource::Both);
        assert_eq!(w.signal_dbm.value(), Some(&-52.0));
        assert_eq!(w.channel.value(), Some(&36));
        assert_eq!(w.ssid.value().map(String::as_str), Some("Home Net"));
        assert!((w.link_quality_pct.value().copied().unwrap() - 82.857).abs() < 0.01);
        let p = v.iter().find(|w| w.iface == "p2p-dev-wlan1").unwrap();
        assert_eq!(p.connected.value(), Some(&false));
        assert_eq!(p.ssid.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        for m in [p.frequency_mhz.missing_reason(), p.channel.missing_reason()] {
            assert_eq!(m.map(|m| (m.kind, m.detail.as_str())), Some((Unavailable::NotPresent, "not associated")));
        }
    }

    #[test]
    fn a_connected_link_without_a_frequency_is_a_read_error() {
        let (_d, root) = root_with_proc();
        let r = ScriptedCommandRunner::new();
        r.ok("iw", &["dev"], "Interface wlan0\n");
        r.ok("iw", &["dev", "wlan0", "link"], "Connected to AA:BB:CC:DD:EE:01 (on wlan0)\n\tSSID: Home Net\n");
        let w = read_wifi(&root, &r).into_value().unwrap().remove(0);
        assert_eq!(w.frequency_mhz.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        assert_eq!(w.channel.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    }

    #[test]
    fn iw_absent_falls_back_to_proc_and_says_so() {
        let (_d, root) = root_with_proc();
        let r = ScriptedCommandRunner::new();
        r.absent("iw");
        let v = read_wifi(&root, &r).into_value().unwrap();
        assert_eq!(v.len(), 1);
        let w = &v[0];
        assert_eq!(w.source, WifiSource::ProcNetWireless);
        assert_eq!(w.signal_dbm.value(), Some(&-52.0));
        let m = w.ssid.missing_reason().unwrap();
        assert_eq!(m.kind, Unavailable::ServiceAbsent);
        assert!(m.detail.contains("iw"));
        assert_eq!(w.connected.missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
    }

    #[test]
    fn nothing_at_all_is_not_present_or_service_absent() {
        let d = tempfile::tempdir().unwrap();
        let root = SysRoot::new(d.path());
        let r = ScriptedCommandRunner::new();
        r.absent("iw");
        assert_eq!(read_wifi(&root, &r).missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
        let (_d2, root2) = root_with_proc();
        std::fs::write(root2.path("/proc/net/wireless"), "h1\nh2\n").unwrap();
        r.ok("iw", &["dev"], "");
        assert_eq!(read_wifi(&root2, &r).missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn malformed_iw_output_never_invents_numbers() {
        let (_d, root) = root_with_proc();
        let r = ScriptedCommandRunner::new();
        r.ok("iw", &["dev"], "Interface wlan0\n");
        r.ok("iw", &["dev", "wlan0", "link"], "\u{0}\u{1}\u{2} total garbage\nsignal: NaN dBm\n");
        let w = read_wifi(&root, &r).into_value().unwrap().remove(0);
        // Proc supplies the dBm; iw gave nothing parseable.
        assert_eq!(w.signal_dbm.value(), Some(&-52.0));
        assert!(w.rx_bitrate_mbps.is_unavailable());
        assert!(w.connected.is_unavailable());
    }
}
