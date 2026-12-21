//! Parsers for the `pci.ids` and `usb.ids` databases (as shipped by hwdata / pciutils / usbutils).
//!
//! No database is embedded: [`PciIds::load`] looks for the file on the system and, when it is absent,
//! callers keep the numeric ids and report the names as unavailable.

use hypsicare_core::{Reading, SysRoot, Unavailable};
use std::collections::BTreeMap;

/// Locations searched for `pci.ids`, in order.
pub const PCI_IDS_PATHS: [&str; 3] = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids", "/usr/share/pci.ids"];
/// Locations searched for `usb.ids`, in order.
pub const USB_IDS_PATHS: [&str; 3] = ["/usr/share/hwdata/usb.ids", "/usr/share/misc/usb.ids", "/usr/share/usb.ids"];

/// Parsed `pci.ids`: vendor, device, subsystem and class names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PciIds {
    vendors: BTreeMap<u16, String>,
    devices: BTreeMap<(u16, u16), String>,
    subsystems: BTreeMap<(u16, u16, u16, u16), String>,
    classes: BTreeMap<u8, String>,
    subclasses: BTreeMap<(u8, u8), String>,
}

/// Parsed `usb.ids`: vendor and product names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbIds {
    vendors: BTreeMap<u16, String>,
    products: BTreeMap<(u16, u16), String>,
}

fn hex4(s: &str) -> Option<u16> {
    if s.len() == 4 { u16::from_str_radix(s, 16).ok() } else { None }
}

fn hex2(s: &str) -> Option<u8> {
    if s.len() == 2 { u8::from_str_radix(s, 16).ok() } else { None }
}

impl PciIds {
    /// Parses `pci.ids` text. Malformed lines are skipped; parsing never fails.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut ids = Self::default();
        let mut vendor: Option<u16> = None;
        let mut device: Option<u16> = None;
        let mut class: Option<u8> = None;
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let tabs = line.bytes().take_while(|b| *b == b'\t').count();
            let body = &line[tabs..];
            if tabs == 0 {
                if let Some(rest) = body.strip_prefix("C ") {
                    vendor = None;
                    device = None;
                    class = rest.get(..2).and_then(hex2);
                    if let (Some(c), Some(name)) = (class, rest.get(2..)) {
                        ids.classes.insert(c, name.trim().to_string());
                    }
                } else {
                    class = None;
                    device = None;
                    vendor = body.get(..4).and_then(hex4);
                    if let (Some(v), Some(name)) = (vendor, body.get(4..)) {
                        ids.vendors.insert(v, name.trim().to_string());
                    }
                }
            } else if tabs == 1 {
                if let Some(c) = class {
                    if let (Some(s), Some(name)) = (body.get(..2).and_then(hex2), body.get(2..)) {
                        ids.subclasses.insert((c, s), name.trim().to_string());
                    }
                } else if let Some(v) = vendor {
                    device = body.get(..4).and_then(hex4);
                    if let (Some(d), Some(name)) = (device, body.get(4..)) {
                        ids.devices.insert((v, d), name.trim().to_string());
                    }
                }
            } else if tabs == 2
                && class.is_none()
                && let (Some(v), Some(d)) = (vendor, device)
            {
                let sv = body.get(..4).and_then(hex4);
                let sd = body.get(5..9).and_then(hex4);
                if let (Some(sv), Some(sd), Some(name)) = (sv, sd, body.get(9..)) {
                    ids.subsystems.insert((v, d, sv, sd), name.trim().to_string());
                }
            }
        }
        ids
    }

    /// Loads the database from the first existing location under `root`.
    pub fn load(root: &SysRoot) -> Reading<Self> {
        for p in PCI_IDS_PATHS {
            match root.read_to_string(p) {
                Reading::Value(t) => return Reading::Value(Self::parse(&t)),
                Reading::Unavailable(m) if m.kind != Unavailable::NotPresent => return Reading::Unavailable(m),
                Reading::Unavailable(_) => {}
            }
        }
        Reading::missing_with(
            Unavailable::NotPresent,
            "pci.ids not installed (hwdata or pciutils); showing numeric ids",
        )
    }

    /// Vendor name.
    #[must_use]
    pub fn vendor(&self, vendor: u16) -> Option<&str> {
        self.vendors.get(&vendor).map(String::as_str)
    }

    /// Device name.
    #[must_use]
    pub fn device(&self, vendor: u16, device: u16) -> Option<&str> {
        self.devices.get(&(vendor, device)).map(String::as_str)
    }

    /// Subsystem name.
    #[must_use]
    pub fn subsystem(&self, vendor: u16, device: u16, sub_vendor: u16, sub_device: u16) -> Option<&str> {
        self.subsystems.get(&(vendor, device, sub_vendor, sub_device)).map(String::as_str)
    }

    /// Class name for a 24-bit class code (`0x030000`): the subclass name if known, else the base class.
    #[must_use]
    pub fn class(&self, class_code: u32) -> Option<&str> {
        let base = u8::try_from((class_code >> 16) & 0xff).ok()?;
        let sub = u8::try_from((class_code >> 8) & 0xff).ok()?;
        self.subclasses.get(&(base, sub)).or_else(|| self.classes.get(&base)).map(String::as_str)
    }

    /// Number of known devices (for diagnostics and tests).
    #[must_use]
    pub fn device_count(&self) -> usize {
        self.devices.len()
    }
}

impl UsbIds {
    /// Parses `usb.ids` text. Malformed lines are skipped.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut ids = Self::default();
        let mut vendor: Option<u16> = None;
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let tabs = line.bytes().take_while(|b| *b == b'\t').count();
            let body = &line[tabs..];
            match tabs {
                0 => {
                    // Class sections start with a letter prefix ("C ", "AT ", ...): they end vendor parsing.
                    vendor = body.get(..4).and_then(hex4);
                    if let (Some(v), Some(name)) = (vendor, body.get(4..)) {
                        ids.vendors.insert(v, name.trim().to_string());
                    }
                }
                1 => {
                    if let (Some(v), Some(p), Some(name)) = (vendor, body.get(..4).and_then(hex4), body.get(4..)) {
                        ids.products.insert((v, p), name.trim().to_string());
                    }
                }
                _ => {}
            }
        }
        ids
    }

    /// Loads the database from the first existing location under `root`.
    pub fn load(root: &SysRoot) -> Reading<Self> {
        for p in USB_IDS_PATHS {
            match root.read_to_string(p) {
                Reading::Value(t) => return Reading::Value(Self::parse(&t)),
                Reading::Unavailable(m) if m.kind != Unavailable::NotPresent => return Reading::Unavailable(m),
                Reading::Unavailable(_) => {}
            }
        }
        Reading::missing_with(Unavailable::NotPresent, "usb.ids not installed (hwdata or usbutils)")
    }

    /// Vendor name.
    #[must_use]
    pub fn vendor(&self, vendor: u16) -> Option<&str> {
        self.vendors.get(&vendor).map(String::as_str)
    }

    /// Product name.
    #[must_use]
    pub fn product(&self, vendor: u16, product: u16) -> Option<&str> {
        self.products.get(&(vendor, product)).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# comment\n\
10de  NVIDIA Corporation\n\
\t2208  GA102 [GeForce RTX 3080 Ti]\n\
\t\t19da 2612  GeForce RTX 3080 Ti Gaming\n\
\t\tzzzz 2612  broken\n\
1022  Advanced Micro Devices, Inc. [AMD]\n\
\t1480  Starship/Matisse Root Complex\n\
C 03  Display controller\n\
\t00  VGA compatible controller\n\
\t\t00  VGA controller\n\
C 06  Bridge\n";

    #[test]
    fn pci_ids_parse() {
        let ids = PciIds::parse(SAMPLE);
        assert_eq!(ids.vendor(0x10de), Some("NVIDIA Corporation"));
        assert_eq!(ids.device(0x10de, 0x2208), Some("GA102 [GeForce RTX 3080 Ti]"));
        assert_eq!(ids.subsystem(0x10de, 0x2208, 0x19da, 0x2612), Some("GeForce RTX 3080 Ti Gaming"));
        assert_eq!(ids.class(0x030000), Some("VGA compatible controller"));
        assert_eq!(ids.class(0x060400), Some("Bridge"));
        assert_eq!(ids.device(0x1022, 0x1480), Some("Starship/Matisse Root Complex"));
        assert_eq!(ids.device(0x1022, 0xffff), None);
    }

    #[test]
    fn garbage_is_tolerated() {
        let ids = PciIds::parse("\u{0}\t\t\t\t\nzz\n\t12\n\t\t1 2\nC\nC zz\n\u{1f980}\n");
        assert_eq!(ids.device_count(), 0);
        let u = UsbIds::parse("\t\t\nxx\n1d6b  Linux Foundation\n\t0002  2.0 root hub\n\tzzzz bad\n");
        assert_eq!(u.vendor(0x1d6b), Some("Linux Foundation"));
        assert_eq!(u.product(0x1d6b, 2), Some("2.0 root hub"));
    }
}
