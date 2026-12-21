//! PCIe Advanced Error Reporting counters from `/sys/bus/pci/devices/*/aer_dev_*`.

use super::LastSeen;
use crate::util::{clean_text, parse_u64_text};
use hypsicare_core::{Missing, Reading, SysRoot};
use serde::{Deserialize, Serialize};

/// Parsed contents of one `aer_dev_*` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AerCounters {
    /// Every `Name count` line except the totals line, in file order (`RxErr`, `BadTLP`, `DLP`, ...).
    pub entries: Vec<(String, u64)>,
    /// The `TOTAL_ERR_*` line.
    pub total: Reading<u64>,
}

impl AerCounters {
    /// The total, or the sum of entries when the totals line is missing.
    #[must_use]
    pub fn effective_total(&self) -> u64 {
        self.total.value().copied().unwrap_or_else(|| self.entries.iter().fold(0u64, |a, (_, c)| a.saturating_add(*c)))
    }

    /// Names with a non-zero count.
    #[must_use]
    pub fn non_zero(&self) -> Vec<(&str, u64)> {
        self.entries.iter().filter(|(_, c)| *c > 0).map(|(n, c)| (n.as_str(), *c)).collect()
    }
}

/// Parses an `aer_dev_*` file. Lines that do not look like `<name> <integer>` are skipped; a file with no
/// parsable line at all is an error (not zero).
#[must_use]
pub fn parse_aer_counters(text: &str) -> Reading<AerCounters> {
    let mut entries = Vec::new();
    let mut total = Reading::Unavailable(Missing::unsupported("no TOTAL_ERR line"));
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(name), Some(count), None) = (it.next(), it.next(), it.next()) else { continue };
        let Some(n) = parse_u64_text(count) else { continue };
        let name = clean_text(name);
        if name.starts_with("TOTAL_ERR") {
            total = Reading::Value(n);
        } else {
            entries.push((name, n));
        }
    }
    if entries.is_empty() && total.is_unavailable() {
        return Reading::Unavailable(Missing::error("aer counter file has no parsable lines"));
    }
    Reading::Value(AerCounters { entries, total })
}

/// A PCI function that exposes AER counters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AerDevice {
    /// PCI address (`0000:01:00.0`).
    pub address: String,
    /// Vendor id (`0x144d`).
    pub vendor_id: Reading<String>,
    /// Device id.
    pub device_id: Reading<String>,
    /// 24-bit class code (`0x010802` for NVMe).
    pub class_code: Reading<u32>,
    /// Class name for common classes (`NVMe controller`, `PCI bridge`, ...).
    pub class_name: Option<String>,
    /// Bound kernel driver.
    pub driver: Reading<String>,
    /// Correctable error counters.
    pub correctable: Reading<AerCounters>,
    /// Non-fatal uncorrectable error counters.
    pub nonfatal: Reading<AerCounters>,
    /// Fatal uncorrectable error counters.
    pub fatal: Reading<AerCounters>,
    /// Root-port totals `(correctable, nonfatal, fatal)` received from downstream, root ports only.
    pub rootport_totals: Option<(Reading<u64>, Reading<u64>, Reading<u64>)>,
    /// Latest correlated kernel event reporting any AER error for this function, if events were supplied.
    pub last_seen: Option<LastSeen>,
    /// Latest event reporting a corrected error.
    #[serde(default)]
    pub last_correctable_seen: Option<LastSeen>,
    /// Latest event reporting an uncorrected non-fatal error.
    #[serde(default)]
    pub last_nonfatal_seen: Option<LastSeen>,
    /// Latest event reporting an uncorrected fatal error.
    #[serde(default)]
    pub last_fatal_seen: Option<LastSeen>,
}

/// Every AER-capable function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AerSnapshot {
    /// Devices sorted by address.
    pub devices: Vec<AerDevice>,
    /// PCI functions without AER attributes (not an error: most legacy functions have none).
    pub devices_without_aer: usize,
}

/// Human name for a 24-bit PCI class code.
#[must_use]
pub fn pci_class_name(code: u32) -> Option<&'static str> {
    Some(match code >> 8 {
        0x0108 => "NVMe controller",
        0x0106 => "SATA controller",
        0x0107 => "SAS controller",
        0x0200 => "Ethernet controller",
        0x0280 => "Network controller",
        0x0300 => "VGA controller",
        0x0302 => "3D controller",
        0x0403 => "Audio device",
        0x0600 => "Host bridge",
        0x0601 => "ISA bridge",
        0x0604 => "PCI bridge",
        0x0c03 => "USB controller",
        _ => return None,
    })
}

fn hex_id(root: &SysRoot, p: &str) -> Reading<String> {
    root.read_trimmed(p).and_then(|s| {
        let c = clean_text(&s);
        if c.starts_with("0x") {
            Reading::Value(c)
        } else {
            Reading::Unavailable(Missing::error(format!("{p}: not a hex id")))
        }
    })
}

/// Reads AER counters of every PCI function that has them.
///
/// # Errors
/// `NotPresent` when there is no PCI bus in sysfs or no function exposes AER attributes.
#[must_use]
pub fn read_aer(root: &SysRoot) -> Reading<AerSnapshot> {
    let names = match root.list_dir("/sys/bus/pci/devices") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let mut devices = Vec::new();
    let mut without = 0usize;
    for addr in names {
        let base = format!("/sys/bus/pci/devices/{addr}");
        let files = ["aer_dev_correctable", "aer_dev_nonfatal", "aer_dev_fatal"];
        if !files.iter().any(|f| root.exists(format!("{base}/{f}"))) {
            without += 1;
            continue;
        }
        let rd = |f: &str| root.read_to_string(format!("{base}/{f}")).and_then(|t| parse_aer_counters(&t));
        let class_code = root.read_trimmed(format!("{base}/class")).and_then(|s| {
            u32::from_str_radix(s.trim_start_matches("0x"), 16)
                .map_or_else(|_| Reading::Unavailable(Missing::error(format!("{base}/class: not hex"))), Reading::Value)
        });
        let rootport = root.exists(format!("{base}/aer_rootport_total_err_cor")).then(|| {
            (
                root.read_u64(format!("{base}/aer_rootport_total_err_cor")),
                root.read_u64(format!("{base}/aer_rootport_total_err_nonfatal")),
                root.read_u64(format!("{base}/aer_rootport_total_err_fatal")),
            )
        });
        devices.push(AerDevice {
            vendor_id: hex_id(root, &format!("{base}/vendor")),
            device_id: hex_id(root, &format!("{base}/device")),
            class_name: class_code.value().and_then(|c| pci_class_name(*c)).map(str::to_string),
            class_code,
            driver: root.resolve_link(format!("{base}/driver")).and_then(|p| {
                p.file_name().map_or_else(
                    || Reading::Unavailable(Missing::not_present("no driver")),
                    |n| Reading::Value(n.to_string_lossy().into_owned()),
                )
            }),
            correctable: rd("aer_dev_correctable"),
            nonfatal: rd("aer_dev_nonfatal"),
            fatal: rd("aer_dev_fatal"),
            rootport_totals: rootport,
            last_seen: None,
            last_correctable_seen: None,
            last_nonfatal_seen: None,
            last_fatal_seen: None,
            address: addr,
        });
    }
    if devices.is_empty() {
        return Reading::Unavailable(Missing::not_present(
            "no PCI function exposes AER counters (AER disabled in the kernel/firmware, or no PCIe devices)",
        ));
    }
    Reading::Value(AerSnapshot { devices, devices_without_aer: without })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "RxErr 0\nBadTLP 3\nBadDLLP 0\nRollover 0\nTimeout 1\nNonFatalErr 0\nCorrIntErr 0\nHeaderOF 0\nTOTAL_ERR_COR 4\n";

    #[test]
    fn parses_every_line() {
        let c = parse_aer_counters(SAMPLE).into_value().expect("parses");
        assert_eq!(c.entries.len(), 8);
        assert_eq!(c.total, Reading::Value(4));
        assert_eq!(c.non_zero(), vec![("BadTLP", 3), ("Timeout", 1)]);
        assert_eq!(c.effective_total(), 4);
    }

    #[test]
    fn garbage_is_error_not_zero() {
        assert!(parse_aer_counters("").is_unavailable());
        assert!(parse_aer_counters("hello world\nfoo bar baz\n\u{0}\n").is_unavailable());
        let c = parse_aer_counters("BadTLP 2\nweird line here\nTOTAL_ERR_FATAL notanumber\n")
            .into_value()
            .expect("partial");
        assert_eq!(c.entries, vec![("BadTLP".to_string(), 2)]);
        assert!(c.total.is_unavailable());
        assert_eq!(c.effective_total(), 2);
    }

    #[test]
    fn class_names() {
        assert_eq!(pci_class_name(0x010802), Some("NVMe controller"));
        assert_eq!(pci_class_name(0x060400), Some("PCI bridge"));
        assert_eq!(pci_class_name(0xffffff), None);
    }
}
