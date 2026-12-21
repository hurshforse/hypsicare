//! USB device inventory from `/sys/bus/usb/devices`.

use crate::ids::UsbIds;
use crate::util::{read_hex, read_text};
use hypsicare_core::{CancelToken, Cancelled, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// One USB device (interfaces are not listed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsbDevice {
    /// Topology address (`3-4.1`, `usb3` for a root hub). Stable across re-plugs into the same port.
    pub bus_id: String,
    /// Vendor id (four lowercase hex digits).
    pub vendor_id: Reading<String>,
    /// Product id.
    pub product_id: Reading<String>,
    /// Manufacturer string (device descriptor, else `usb.ids`).
    pub manufacturer: Reading<String>,
    /// Product string (device descriptor, else `usb.ids`).
    pub product: Reading<String>,
    /// Serial number string.
    pub serial: Reading<String>,
    /// USB specification version (`2.00`).
    pub usb_version: Reading<String>,
    /// Negotiated speed in Mbit/s as the kernel prints it (`480`, `5000`, `1.5`).
    pub speed_mbps: Reading<String>,
    /// Device class code as two hex digits.
    pub device_class: Reading<String>,
    /// Maximum power draw (`500mA`).
    pub max_power: Reading<String>,
}

/// `true` for `usbN` root hubs and `bus-port[.port]*` device names (not `bus-port:config.iface`).
#[must_use]
pub fn is_usb_device_name(n: &str) -> bool {
    if let Some(r) = n.strip_prefix("usb") {
        return !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit());
    }
    let Some((bus, ports)) = n.split_once('-') else { return false };
    !bus.is_empty()
        && bus.bytes().all(|b| b.is_ascii_digit())
        && !ports.is_empty()
        && ports.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Collects USB devices, sorted by bus id.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(root: &SysRoot, cancel: &CancelToken) -> Result<Reading<Vec<UsbDevice>>, Cancelled> {
    let names = match root.list_dir("/sys/bus/usb/devices") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let ids = UsbIds::load(root);
    let mut out = Vec::new();
    for id in names.into_iter().filter(|n| is_usb_device_name(n)) {
        cancel.check()?;
        let base = format!("/sys/bus/usb/devices/{id}");
        let vendor = read_hex(root, &format!("{base}/idVendor"));
        let product = read_hex(root, &format!("{base}/idProduct"));
        let (v16, p16) =
            (vendor.value().and_then(|v| u16::try_from(*v).ok()), product.value().and_then(|v| u16::try_from(*v).ok()));
        let from_ids = |what: &str, f: &dyn Fn(&UsbIds) -> Option<String>| match &ids {
            Reading::Value(i) => match f(i) {
                Some(s) => Reading::Value(s),
                None => Reading::missing_with(Unavailable::NotPresent, format!("{what} not in descriptor or usb.ids")),
            },
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
        };
        let manufacturer = match read_text(root, &format!("{base}/manufacturer")) {
            Reading::Value(s) => Reading::Value(s),
            Reading::Unavailable(_) => from_ids("manufacturer", &|i| i.vendor(v16?).map(str::to_string)),
        };
        let product_name = match read_text(root, &format!("{base}/product")) {
            Reading::Value(s) => Reading::Value(s),
            Reading::Unavailable(_) => from_ids("product", &|i| i.product(v16?, p16?).map(str::to_string)),
        };
        out.push(UsbDevice {
            vendor_id: vendor.map(|v| format!("{v:04x}")),
            product_id: product.map(|v| format!("{v:04x}")),
            manufacturer,
            product: product_name,
            serial: read_text(root, &format!("{base}/serial")),
            usb_version: read_text(root, &format!("{base}/version")),
            speed_mbps: read_text(root, &format!("{base}/speed")),
            device_class: read_text(root, &format!("{base}/bDeviceClass")),
            max_power: read_text(root, &format!("{base}/bMaxPower")),
            bus_id: id,
        });
    }
    out.sort_by(|a, b| a.bus_id.cmp(&b.bus_id));
    Ok(if out.is_empty() {
        Reading::missing_with(Unavailable::NotPresent, "no USB devices")
    } else {
        Reading::Value(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in ["usb1", "1-0", "3-4", "3-4.1.2"] {
            assert!(is_usb_device_name(ok), "{ok}");
        }
        for bad in ["3-4:1.0", "usb", "-1", "1-", "1-.2", "../x", "3-4.1:1.1", "usbx"] {
            assert!(!is_usb_device_name(bad), "{bad}");
        }
    }
}
