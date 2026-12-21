//! Block-device inventory: model, serial, firmware revision, size, rotational flag, transport, block sizes.

use crate::util::{read_num, read_text};
use hypsicare_core::{CancelToken, Cancelled, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// How a drive is attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transport {
    /// SATA (libata).
    Sata,
    /// NVMe.
    Nvme,
    /// USB mass storage / UAS.
    Usb,
    /// eMMC / SD card.
    Mmc,
    /// virtio block device.
    Virtio,
    /// SCSI/SAS or another SCSI transport.
    Scsi,
    /// Recognised bus this version has no variant for.
    Other(String),
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// One whole-disk block device (partitions are not listed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Drive {
    /// Kernel name (`sda`, `nvme0n1`). Not stable across boots; diffs key on model + serial.
    pub name: String,
    /// Model string.
    pub model: Reading<String>,
    /// Vendor string (SCSI/ATA devices).
    pub vendor: Reading<String>,
    /// Serial number.
    pub serial: Reading<String>,
    /// Firmware revision.
    pub firmware_rev: Reading<String>,
    /// World-wide identifier.
    pub wwid: Reading<String>,
    /// Size in bytes.
    pub size_bytes: Reading<u64>,
    /// `true` for spinning media.
    pub rotational: Reading<bool>,
    /// Attachment bus.
    pub transport: Reading<Transport>,
    /// Logical block size in bytes.
    pub logical_block_size: Reading<u32>,
    /// Physical block size in bytes.
    pub physical_block_size: Reading<u32>,
    /// Removable media flag.
    pub removable: Reading<bool>,
}

fn skip_device(name: &str) -> bool {
    ["loop", "ram", "zram", "dm-", "md", "nbd", "fd", "sr"].iter().any(|p| {
        name.starts_with(p) && {
            // "md" must not swallow real names such as "mdX"? keep strict: only md<digit>.
            match *p {
                "md" | "fd" | "sr" | "ram" | "loop" | "nbd" => {
                    name[p.len()..].bytes().all(|b| b.is_ascii_digit()) && name.len() > p.len()
                }
                _ => true,
            }
        }
    })
}

/// Derives the transport from the resolved sysfs device path and the kernel name.
#[must_use]
pub fn transport_from_path(name: &str, resolved: Option<&str>) -> Option<Transport> {
    let segments: Vec<&str> = resolved.map(|p| p.split('/').collect()).unwrap_or_default();
    let has = |f: &dyn Fn(&str) -> bool| segments.iter().any(|s| f(s));
    let numbered = |s: &str, prefix: &str| {
        s.strip_prefix(prefix).is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
    };
    if has(&|s| numbered(s, "usb")) {
        Some(Transport::Usb)
    } else if name.starts_with("nvme") || has(&|s| s.starts_with("nvme")) {
        Some(Transport::Nvme)
    } else if name.starts_with("mmcblk") || has(&|s| s.starts_with("mmc")) {
        Some(Transport::Mmc)
    } else if name.starts_with("vd") && resolved.is_none() || has(&|s| numbered(s, "virtio")) {
        Some(Transport::Virtio)
    } else if has(&|s| numbered(s, "ata")) {
        Some(Transport::Sata)
    } else if has(&|s| numbered(s, "host")) {
        Some(Transport::Scsi)
    } else {
        None
    }
}

/// Extracts the serial from a binary SCSI VPD page 0x80 (`[type, 0x80, len_hi, len_lo, serial...]`).
///
/// Returns `None` for a short/mis-tagged page, a length beyond the data, or non-printable content.
#[must_use]
pub fn parse_vpd_pg80(b: &[u8]) -> Option<String> {
    if b.len() < 4 || b[1] != 0x80 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([b[2], b[3]]));
    let body = b.get(4..4usize.checked_add(len)?)?;
    let pad = |c: &u8| *c == b' ' || *c == 0;
    let start = body.iter().position(|c| !pad(c))?;
    let end = body.iter().rposition(|c| !pad(c))? + 1;
    let trimmed = &body[start..end];
    if trimmed.is_empty() || !trimmed.iter().all(|c| (0x20..0x7f).contains(c)) {
        return None;
    }
    Some(String::from_utf8_lossy(trimmed).into_owned())
}

fn boolean(root: &SysRoot, path: &str) -> Reading<bool> {
    read_text(root, path).and_then(|t| match t.as_str() {
        "0" => Reading::Value(false),
        "1" => Reading::Value(true),
        other => Reading::missing_with(Unavailable::Error, format!("{path}: expected 0 or 1, got {other:?}")),
    })
}

fn block_size(root: &SysRoot, path: &str) -> Reading<u32> {
    read_num(root, path).and_then(|v| match u32::try_from(v) {
        Ok(v) if v > 0 => Reading::Value(v),
        _ => Reading::missing_with(Unavailable::Error, format!("{path}: implausible block size {v}")),
    })
}

fn first_of(root: &SysRoot, bases: &[String], attr: &str) -> Reading<String> {
    let mut last = Reading::missing_with(Unavailable::NotPresent, format!("no {attr} attribute"));
    for b in bases {
        match read_text(root, &format!("{b}/{attr}")) {
            Reading::Value(v) => return Reading::Value(v),
            Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {}
            other => last = other,
        }
    }
    last
}

/// Collects whole-disk block devices, sorted by name.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(root: &SysRoot, cancel: &CancelToken) -> Result<Reading<Vec<Drive>>, Cancelled> {
    let names = match root.list_dir("/sys/block") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    let mut out = Vec::new();
    for name in
        names.into_iter().filter(|n| !n.is_empty() && !n.contains('/') && !n.starts_with('.') && !skip_device(n))
    {
        cancel.check()?;
        let base = format!("/sys/block/{name}");
        let dev = format!("{base}/device");
        // NVMe multipath puts model/serial/firmware on the subsystem or the controller; ATA/SCSI on `device`.
        let bases = vec![dev.clone(), format!("{dev}/.."), base.clone()];
        let resolved = match root.resolve_link(&base) {
            Reading::Value(p) => Some(p.to_string_lossy().into_owned()),
            Reading::Unavailable(_) => None,
        };
        let transport = match transport_from_path(&name, resolved.as_deref()) {
            Some(t) => Reading::Value(t),
            None => {
                Reading::missing_with(Unavailable::Unsupported, "cannot determine the bus from the sysfs device path")
            }
        };
        let firmware_rev = match first_of(root, &bases, "firmware_rev") {
            Reading::Value(v) => Reading::Value(v),
            Reading::Unavailable(_) => first_of(root, &bases, "rev"),
        };
        let serial = match first_of(root, &bases, "serial") {
            Reading::Value(v) => Reading::Value(v),
            Reading::Unavailable(m) => match root.read_bytes(format!("{base}/device/vpd_pg80")) {
                Reading::Value(b) => match parse_vpd_pg80(&b) {
                    Some(v) => Reading::Value(v),
                    None => Reading::Unavailable(m),
                },
                Reading::Unavailable(_) => Reading::Unavailable(m),
            },
        };
        out.push(Drive {
            model: first_of(root, &bases, "model"),
            vendor: first_of(root, &bases, "vendor"),
            serial,
            firmware_rev,
            wwid: match read_text(root, &format!("{base}/wwid")) {
                Reading::Value(v) => Reading::Value(v),
                Reading::Unavailable(_) => first_of(root, &bases, "wwid"),
            },
            size_bytes: read_num(root, &format!("{base}/size")).and_then(|s| match s.checked_mul(512) {
                Some(b) => Reading::Value(b),
                None => Reading::missing_with(Unavailable::Error, "size overflows"),
            }),
            rotational: boolean(root, &format!("{base}/queue/rotational")),
            transport,
            logical_block_size: block_size(root, &format!("{base}/queue/logical_block_size")),
            physical_block_size: block_size(root, &format!("{base}/queue/physical_block_size")),
            removable: boolean(root, &format!("{base}/removable")),
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(if out.is_empty() {
        Reading::missing_with(Unavailable::NotPresent, "no physical block devices in /sys/block")
    } else {
        Reading::Value(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpd_pg80_header_is_stripped() {
        // Regression: the raw 4-byte header ended up in the serial.
        let page = b"\x00\x80\x00\x0c1948E22A6FEC";
        assert_eq!(parse_vpd_pg80(page).as_deref(), Some("1948E22A6FEC"));
        assert_eq!(parse_vpd_pg80(b"\x00\x80\x00\x08  AB12  ").as_deref(), Some("AB12"));
        assert_eq!(parse_vpd_pg80(b"\x00\x83\x00\x02AB"), None);
        assert_eq!(parse_vpd_pg80(b"\x00\x80\x00\xffAB"), None);
        assert_eq!(parse_vpd_pg80(b"\x00\x80\x00\x02\x01\x02"), None);
        assert_eq!(parse_vpd_pg80(b"\x00"), None);
    }

    #[test]
    fn skipping() {
        for s in ["loop0", "zram0", "dm-0", "ram1", "md127", "nbd0", "sr0", "fd0"] {
            assert!(skip_device(s), "{s}");
        }
        for s in ["sda", "nvme0n1", "mmcblk0", "vda", "mdadm_disk", "loopback_ssd", "sdz"] {
            assert!(!skip_device(s), "{s}");
        }
    }

    #[test]
    fn transports() {
        assert_eq!(
            transport_from_path(
                "sda",
                Some("/sys/devices/pci0000:00/0000:00:01.3/0000:01:00.1/ata1/host0/target0:0:0/0:0:0:0")
            ),
            Some(Transport::Sata)
        );
        assert_eq!(
            transport_from_path(
                "sdb",
                Some("/sys/devices/pci0000:00/0000:00:14.0/usb3/3-4/3-4:1.0/host6/target6:0:0/6:0:0:0")
            ),
            Some(Transport::Usb)
        );
        assert_eq!(
            transport_from_path("nvme0n1", Some("/sys/devices/virtual/nvme-subsystem/nvme-subsys0/nvme0n1")),
            Some(Transport::Nvme)
        );
        assert_eq!(
            transport_from_path("vda", Some("/sys/devices/pci0000:00/0000:00:05.0/virtio2/block/vda")),
            Some(Transport::Virtio)
        );
        assert_eq!(transport_from_path("mmcblk0", None), Some(Transport::Mmc));
        assert_eq!(
            transport_from_path("sdc", Some("/sys/devices/pci0000:00/0000:00:07.0/host0/target0:0:0/0:0:0:0")),
            Some(Transport::Scsi)
        );
        assert_eq!(transport_from_path("sdd", None), None);
    }
}
