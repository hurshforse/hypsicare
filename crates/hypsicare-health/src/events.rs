//! Selecting the kernel events that concern one drive: kernel name (`sda`, `sda1`), SCSI address
//! (`0:0:0:0`), ATA port (`ata1`, `ata1.00`), NVMe controller (`nvme0`), and the PCI function of the
//! controller. Matching is token-based so `ata1` never matches `ata10` and `sda` never matches `sdaa`
//! or `sdab1`. Event text is untrusted: it is only compared, never interpreted or executed.

use hypsicare_core::{Confidence, Event, EventSource, Reading, SysRoot};
use serde::{Deserialize, Serialize};

/// Identifiers a drive goes by in kernel messages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEventIdentity {
    /// Whole-disk kernel name.
    pub kernel_name: String,
    /// Partition names of the disk (`sda1`, `sda2`).
    pub partitions: Vec<String>,
    /// SCSI `host:channel:target:lun` as it appears in `sd 0:0:0:0:` messages.
    pub scsi_address: Option<String>,
    /// ATA port number (`1` for `ata1`).
    pub ata_port: Option<u32>,
    /// NVMe controller name (`nvme0`).
    pub nvme_controller: Option<String>,
    /// Every NVMe controller behind the namespace, resolved from sysfs (several under native multipath).
    #[serde(default)]
    pub nvme_controllers: Vec<String>,
    /// Stacked devices (`dm-0`, `md0`, transitively) that sit on the disk or its partitions. Filesystem and
    /// I/O errors are reported against these names, so they are linked with lower confidence.
    #[serde(default)]
    pub holders: Vec<String>,
    /// PCI address of the controller the drive hangs off (shared by every drive on that HBA).
    pub pci_address: Option<String>,
}

/// Why an event was judged relevant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchReason {
    /// The message names the device or one of its partitions.
    KernelName,
    /// The message carries the drive's SCSI address.
    ScsiAddress,
    /// The message names the drive's ATA port (derived from sysfs, so the mapping is inferred).
    AtaPort,
    /// The message names the NVMe controller or one of its namespaces.
    NvmeController,
    /// The message names the PCI function of the storage controller; it may concern any drive on it.
    PciController,
    /// The message names a stacked device (dm/LUKS/LVM/md) that sits on this drive; the error may or may not
    /// originate in the drive.
    Holder,
}

impl MatchReason {
    /// How sure the association is.
    #[must_use]
    pub fn confidence(self) -> Confidence {
        match self {
            Self::KernelName | Self::ScsiAddress | Self::NvmeController => Confidence::Verified,
            Self::AtaPort | Self::Holder => Confidence::Suspected,
            Self::PciController => Confidence::Uncertain,
        }
    }
}

/// An event judged relevant, referencing the input slice by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventMatch {
    /// Index into the slice passed to [`DeviceEventIdentity::select`].
    pub index: usize,
    /// Why it matched (the strongest reason).
    pub reason: MatchReason,
}

pub(crate) fn is_pci_address(s: &str) -> bool {
    // dddd:bb:dd.f
    let b = s.as_bytes();
    b.len() == 12
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && b.iter().enumerate().all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_hexdigit())
}

fn is_scsi_address(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
}

/// Splits a message into tokens: runs of characters that can be part of a device identifier.
fn tokens(msg: &str) -> impl Iterator<Item = &str> {
    msg.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '-' | '#')))
        .map(|t| t.trim_matches(|c| matches!(c, ':' | '.' | '-' | '_')))
        .filter(|t| !t.is_empty())
}

/// `true` for events that carry kernel or hardware-error text: source `Kernel` or `Hardware`, or a journal /
/// log-file line whose identifier is `kernel`.
#[must_use]
pub fn is_kernel_origin(e: &Event) -> bool {
    match e.source {
        EventSource::Kernel | EventSource::Hardware => true,
        EventSource::Journal | EventSource::File => {
            e.component.as_deref().is_some_and(|c| c.eq_ignore_ascii_case("kernel"))
        }
        _ => false,
    }
}

/// Names of stacked devices (dm/md, transitively) listed in the `holders` directories of a disk and its partitions.
fn stacked_holders(root: &SysRoot, disk: &str, partitions: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut frontier: Vec<String> = Vec::new();
    let holders_of = |base: String| root.list_dir(format!("{base}/holders")).into_value().unwrap_or_default();
    frontier.extend(holders_of(format!("/sys/block/{disk}")));
    for p in partitions {
        frontier.extend(holders_of(format!("/sys/block/{disk}/{p}")));
    }
    // Bounded depth: LVM on LUKS on md is already 3 levels.
    for _ in 0..6 {
        let mut next = Vec::new();
        for h in frontier.drain(..) {
            if crate::util::valid_device_name(&h) && !found.contains(&h) {
                next.extend(holders_of(format!("/sys/block/{h}")));
                found.push(h);
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    found.sort();
    found
}

impl DeviceEventIdentity {
    /// Derives the identity of whole disk `name` from sysfs.
    #[must_use]
    pub fn from_sysfs(root: &SysRoot, name: &str) -> Reading<Self> {
        if !crate::util::valid_device_name(name) {
            return Reading::Unavailable(hypsicare_core::Missing::error(format!(
                "{name:?} is not a valid device name"
            )));
        }
        let path = match root.resolve_link(format!("/sys/block/{name}")) {
            Reading::Value(p) => p.display().to_string(),
            Reading::Unavailable(m) => return Reading::Unavailable(m),
        };
        let comps: Vec<&str> = path.split('/').collect();
        let ata_port = comps
            .iter()
            .find_map(|c| c.strip_prefix("ata").filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit())))
            .and_then(|r| r.parse().ok());
        let scsi_address = comps.iter().find(|c| is_scsi_address(c)).map(|s| (*s).to_string());
        let partitions = root
            .list_dir(format!("/sys/block/{name}"))
            .into_value()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.starts_with(name) && root.exists(format!("/sys/block/{name}/{n}/partition")))
            .collect::<Vec<String>>();
        let nvme_controllers =
            if name.starts_with("nvme") { crate::smart::nvme::nvme_controllers_of(root, name) } else { Vec::new() };
        let nvme_controller = nvme_controllers.first().cloned();
        let holders = stacked_holders(root, name, &partitions);
        // The storage controller is the last PCI function before the device-specific part of the path.
        let pci_address = comps
            .iter()
            .take_while(|c| {
                !c.starts_with("ata") && !c.starts_with("nvme") && !c.starts_with("host") && !c.starts_with("usb")
            })
            .filter(|c| is_pci_address(c))
            .last()
            .map(|s| (*s).to_string());
        Reading::Value(Self {
            kernel_name: name.to_string(),
            partitions,
            scsi_address,
            ata_port,
            nvme_controller,
            nvme_controllers,
            holders,
            pci_address,
        })
    }

    fn token_is_device(&self, t: &str) -> bool {
        t == self.kernel_name || self.partitions.iter().any(|p| p == t)
    }

    /// The strongest reason `message` concerns this drive, if any.
    #[must_use]
    pub fn match_message(&self, message: &str) -> Option<MatchReason> {
        let mut best: Option<MatchReason> = None;
        let rank = |r: MatchReason| match r {
            MatchReason::KernelName | MatchReason::NvmeController => 0,
            MatchReason::ScsiAddress => 1,
            MatchReason::AtaPort => 2,
            MatchReason::Holder => 3,
            MatchReason::PciController => 4,
        };
        let mut consider = |r: MatchReason| {
            if best.is_none_or(|b| rank(r) < rank(b)) {
                best = Some(r);
            }
        };
        for t in tokens(message) {
            if self.token_is_device(t) {
                consider(MatchReason::KernelName);
            }
            if let Some(a) = &self.scsi_address
                && t == a
            {
                consider(MatchReason::ScsiAddress);
            }
            if let Some(port) = self.ata_port {
                // `ata1`, `ata1.00`, `ata1.00:`
                let head = t.split('.').next().unwrap_or(t);
                if head.strip_prefix("ata").and_then(|r| r.parse::<u32>().ok()) == Some(port)
                    && head == format!("ata{port}")
                {
                    consider(MatchReason::AtaPort);
                }
            }
            if self.holders.iter().any(|h| h == t) {
                consider(MatchReason::Holder);
            }
            for c in self.nvme_controllers.iter().chain(self.nvme_controller.iter()) {
                if t == c {
                    consider(MatchReason::NvmeController);
                } else if let Some(rest) = t.strip_prefix(c.as_str()) {
                    // namespaces and partitions: nvme0n1, nvme0n1p2 (but not nvme01)
                    if rest.starts_with('n') && rest[1..].starts_with(|ch: char| ch.is_ascii_digit()) {
                        consider(MatchReason::NvmeController);
                    }
                }
            }
            if let Some(p) = &self.pci_address
                && t.eq_ignore_ascii_case(p)
            {
                consider(MatchReason::PciController);
            }
        }
        best
    }

    /// Selects the relevant events from `events` (order preserved). Only events that come from the kernel
    /// or hardware error reporting count ([`is_kernel_origin`]): a userspace service that merely mentions
    /// `sda` is not evidence about the drive.
    #[must_use]
    pub fn select(&self, events: &[Event]) -> Vec<EventMatch> {
        events
            .iter()
            .enumerate()
            .filter(|(_, e)| is_kernel_origin(e))
            .filter_map(|(index, e)| self.match_message(&e.message).map(|reason| EventMatch { index, reason }))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sda() -> DeviceEventIdentity {
        DeviceEventIdentity {
            kernel_name: "sda".into(),
            partitions: vec!["sda1".into(), "sda2".into()],
            scsi_address: Some("0:0:0:0".into()),
            ata_port: Some(1),
            pci_address: Some("0000:00:1f.2".into()),
            ..Default::default()
        }
    }

    #[test]
    fn token_boundaries() {
        let i = sda();
        assert_eq!(
            i.match_message("blk_update_request: I/O error, dev sda, sector 1234 op 0x0:(READ)"),
            Some(MatchReason::KernelName)
        );
        assert_eq!(i.match_message("Buffer I/O error on dev sda2, logical block 5"), Some(MatchReason::KernelName));
        assert_eq!(i.match_message("EXT4-fs error (device sda1): ext4_find_entry"), Some(MatchReason::KernelName));
        assert_eq!(i.match_message("sd 0:0:0:0: [sda] tag#3 FAILED Result"), Some(MatchReason::KernelName));
        assert_eq!(i.match_message("sd 0:0:0:0: timing out command"), Some(MatchReason::ScsiAddress));
        assert_eq!(
            i.match_message("ata1.00: exception Emask 0x0 SAct 0x0 SErr 0x0 action 0x6 frozen"),
            Some(MatchReason::AtaPort)
        );
        assert_eq!(i.match_message("ata1: SATA link down (SStatus 0 SControl 300)"), Some(MatchReason::AtaPort));
        // Boundaries: other ports and disks must not match.
        assert_eq!(i.match_message("ata10: SATA link down"), None);
        assert_eq!(i.match_message("ata2.00: failed command: READ DMA"), None);
        assert_eq!(i.match_message("dev sdaa, sector 1"), None);
        assert_eq!(i.match_message("Buffer I/O error on dev sda12"), None);
        assert_eq!(i.match_message("sd 10:0:0:0: [sdk] Attached"), None);
        assert_eq!(i.match_message("sd 0:0:0:01: weird"), None);
        assert_eq!(
            i.match_message("pcieport 0000:00:1f.2: AER: Corrected error received"),
            Some(MatchReason::PciController)
        );
        assert_eq!(MatchReason::PciController.confidence(), Confidence::Uncertain);
    }

    #[test]
    fn nvme_names() {
        let i = DeviceEventIdentity {
            kernel_name: "nvme0n1".into(),
            partitions: vec!["nvme0n1p1".into()],
            scsi_address: None,
            ata_port: None,
            nvme_controller: Some("nvme0".into()),
            pci_address: Some("0000:01:00.0".into()),
            ..Default::default()
        };
        assert_eq!(i.match_message("nvme nvme0: I/O 12 QID 3 timeout, aborting"), Some(MatchReason::NvmeController));
        assert_eq!(i.match_message("nvme0n1: p1 p2 p3"), Some(MatchReason::KernelName));
        assert_eq!(i.match_message("nvme nvme1: controller is down"), None);
        assert_eq!(i.match_message("nvme nvme01: controller is down"), None);
        assert_eq!(i.match_message("nvme 0000:01:00.0: AER: can't recover"), Some(MatchReason::PciController));
    }

    #[test]
    fn hostile_messages_are_harmless() {
        let i = sda();
        for m in ["", "\0\0", &"a".repeat(100_000), "sda; rm -rf /", "%s%n%x", "${IFS}sda"] {
            let _ = i.match_message(m);
        }
        assert_eq!(i.match_message("sda; rm -rf /"), Some(MatchReason::KernelName));
    }
}
