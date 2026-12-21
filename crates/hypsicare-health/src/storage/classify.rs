//! Device class detection from the resolved sysfs path, the kernel name and the rotational flag.

use super::model::{DeviceClass, MediaKind, VirtualKind};
use hypsicare_core::{Confidence, Reading};

/// Outcome of [`classify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    /// The class.
    pub class: DeviceClass,
    /// Confidence in the class.
    pub confidence: Confidence,
    /// One short string per signal that was used.
    pub reasons: Vec<String>,
    /// Kind of virtual device.
    pub virtual_kind: Option<VirtualKind>,
}

fn has_component(path: &str, pred: impl Fn(&str) -> bool) -> bool {
    path.split('/').any(pred)
}

fn is_prefixed_number(c: &str, prefix: &str) -> bool {
    c.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn name_has_number_suffix(name: &str, prefix: &str) -> bool {
    is_prefixed_number(name, prefix)
}

/// Classifies a whole block device.
///
/// * `name` - kernel name (`sda`, `nvme0n1`, `dm-0`).
/// * `path` - resolved logical sysfs path of the device, when readable.
/// * `media` - the `queue/rotational` flag as a reading.
/// * `device_type` - `device/type` (SCSI type number, `5` = CD-ROM) when readable.
#[must_use]
pub fn classify(
    name: &str,
    path: Option<&str>,
    media: &Reading<MediaKind>,
    device_type: Option<u64>,
) -> Classification {
    let mut reasons = Vec::new();
    let path_s = path.unwrap_or("");
    let virt = |kind: VirtualKind, why: &str| Classification {
        class: DeviceClass::Virtual,
        confidence: Confidence::Verified,
        reasons: vec![why.to_string()],
        virtual_kind: Some(kind),
    };

    // Name-based virtual devices first: they are unambiguous.
    if name_has_number_suffix(name, "loop") {
        return virt(VirtualKind::Loop, "kernel name loopN");
    }
    if name_has_number_suffix(name, "zram") {
        return virt(VirtualKind::Zram, "kernel name zramN");
    }
    if name_has_number_suffix(name, "ram") {
        return virt(VirtualKind::Ram, "kernel name ramN");
    }
    if name_has_number_suffix(name, "nbd") {
        return virt(VirtualKind::Nbd, "kernel name nbdN");
    }
    if name_has_number_suffix(name, "dm-") {
        return virt(VirtualKind::DeviceMapper, "kernel name dm-N");
    }
    if name_has_number_suffix(name, "md") || name.starts_with("md_") {
        return virt(VirtualKind::Md, "kernel name mdN");
    }
    if name_has_number_suffix(name, "sr") || device_type == Some(5) {
        return Classification {
            class: DeviceClass::Optical,
            confidence: Confidence::Verified,
            reasons: vec!["optical drive (srN or SCSI type 5)".into()],
            virtual_kind: None,
        };
    }
    if name.starts_with("nvme") {
        return Classification {
            class: DeviceClass::Nvme,
            confidence: Confidence::Verified,
            reasons: vec!["kernel name nvme* (also under native multipath: /devices/virtual/nvme-subsystem)".into()],
            virtual_kind: None,
        };
    }
    if has_component(path_s, |c| c == "virtual") {
        return virt(VirtualKind::Other, "sysfs path under /devices/virtual");
    }
    if name.starts_with("mmcblk") || has_component(path_s, |c| c == "mmc_host" || c.starts_with("mmc")) {
        return Classification {
            class: DeviceClass::MmcSd,
            confidence: Confidence::Verified,
            reasons: vec!["MMC subsystem (mmcblk / mmc_host)".into()],
            virtual_kind: None,
        };
    }
    // USB must be tested before ATA: a USB-SATA bridge shows only `usbN`, but be explicit about precedence.
    if has_component(path_s, |c| is_prefixed_number(c, "usb")) {
        reasons.push("sysfs path passes through a USB host controller".into());
        reasons.push("rotational flag behind a USB bridge is only a hint (bridges often report it wrongly)".into());
        return Classification {
            class: DeviceClass::Usb,
            confidence: Confidence::Verified,
            reasons,
            virtual_kind: None,
        };
    }
    if has_component(path_s, |c| c.starts_with("virtio")) {
        return Classification {
            class: DeviceClass::Virtio,
            confidence: Confidence::Verified,
            reasons: vec!["sysfs path passes through a virtio bus".into()],
            virtual_kind: None,
        };
    }
    if name.starts_with("xvd") {
        return Classification {
            class: DeviceClass::Virtio,
            confidence: Confidence::Suspected,
            reasons: vec!["Xen paravirtual disk name (xvd*)".into()],
            virtual_kind: None,
        };
    }
    let is_ata = has_component(path_s, |c| is_prefixed_number(c, "ata"));
    match (is_ata, media) {
        (true, Reading::Value(MediaKind::Rotational)) => Classification {
            class: DeviceClass::Hdd,
            confidence: Confidence::Verified,
            reasons: vec!["ATA port, rotational=1".into()],
            virtual_kind: None,
        },
        (true, Reading::Value(MediaKind::SolidState)) => Classification {
            class: DeviceClass::SataSsd,
            confidence: Confidence::Verified,
            reasons: vec!["ATA port, rotational=0".into()],
            virtual_kind: None,
        },
        (true, Reading::Unavailable(_)) => Classification {
            class: DeviceClass::Unknown,
            confidence: Confidence::Uncertain,
            reasons: vec!["ATA port but the rotational flag is unreadable".into()],
            virtual_kind: None,
        },
        (false, Reading::Value(MediaKind::Rotational)) => Classification {
            class: DeviceClass::Hdd,
            confidence: Confidence::Suspected,
            reasons: vec!["rotational=1 on a non-ATA SCSI-style device (virtual controllers often claim this)".into()],
            virtual_kind: None,
        },
        (false, Reading::Value(MediaKind::SolidState)) => Classification {
            class: DeviceClass::Unknown,
            confidence: Confidence::Uncertain,
            reasons: vec!["non-rotational device on an unrecognised transport (SAS/iSCSI/other)".into()],
            virtual_kind: None,
        },
        (false, Reading::Unavailable(_)) => Classification {
            class: DeviceClass::Unknown,
            confidence: Confidence::Uncertain,
            reasons: vec!["no transport signal and rotational flag unreadable".into()],
            virtual_kind: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssd() -> Reading<MediaKind> {
        Reading::Value(MediaKind::SolidState)
    }
    fn hdd() -> Reading<MediaKind> {
        Reading::Value(MediaKind::Rotational)
    }

    #[test]
    fn classes() {
        let c = classify(
            "sda",
            Some("/sys/devices/pci0000:00/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0/block/sda"),
            &ssd(),
            None,
        );
        assert_eq!(c.class, DeviceClass::SataSsd);
        let c = classify(
            "sdb",
            Some("/sys/devices/pci0000:00/0000:00:1f.2/ata2/host1/target1:0:0/1:0:0:0/block/sdb"),
            &hdd(),
            None,
        );
        assert_eq!(c.class, DeviceClass::Hdd);
        let c = classify(
            "sdc",
            Some("/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdc"),
            &hdd(),
            None,
        );
        assert_eq!(c.class, DeviceClass::Usb);
        assert!(c.reasons.iter().any(|r| r.contains("bridge")));
        let c = classify(
            "nvme0n1",
            Some("/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0/nvme0n1"),
            &ssd(),
            None,
        );
        assert_eq!(c.class, DeviceClass::Nvme);
        let c = classify(
            "mmcblk0",
            Some("/sys/devices/pci0000:00/0000:00:1a.0/mmc_host/mmc0/mmc0:aaaa/block/mmcblk0"),
            &ssd(),
            None,
        );
        assert_eq!(c.class, DeviceClass::MmcSd);
        let c = classify("vda", Some("/sys/devices/pci0000:00/0000:00:05.0/virtio2/block/vda"), &hdd(), None);
        assert_eq!(c.class, DeviceClass::Virtio);
        let c = classify("zram0", Some("/sys/devices/virtual/block/zram0"), &ssd(), None);
        assert_eq!((c.class, c.virtual_kind), (DeviceClass::Virtual, Some(VirtualKind::Zram)));
        let c = classify("loop3", None, &ssd(), None);
        assert_eq!(c.virtual_kind, Some(VirtualKind::Loop));
        let c = classify("dm-0", None, &ssd(), None);
        assert_eq!(c.virtual_kind, Some(VirtualKind::DeviceMapper));
        let c = classify("md127", None, &ssd(), None);
        assert_eq!(c.virtual_kind, Some(VirtualKind::Md));
        let c = classify("sr0", None, &ssd(), Some(5));
        assert_eq!(c.class, DeviceClass::Optical);
    }

    #[test]
    fn usb_beats_ata_and_unknown_is_not_guessed() {
        // A path containing both `usb` and `ata` words must still be USB (bridge precedence).
        let c =
            classify("sdd", Some("/sys/devices/pci0000:00/usb1/1-2/host7/target7:0:0/7:0:0:0/block/sdd"), &ssd(), None);
        assert_eq!(c.class, DeviceClass::Usb);
        let c = classify("sde", None, &Reading::missing(hypsicare_core::Unavailable::PermissionDenied), None);
        assert_eq!((c.class, c.confidence), (DeviceClass::Unknown, Confidence::Uncertain));
        // "ramdisk"-looking names that are not ramN do not become RAM disks.
        assert_ne!(classify("ramsey", None, &ssd(), None).virtual_kind, Some(VirtualKind::Ram));
    }
}
