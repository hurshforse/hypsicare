//! Event recognisers for the incident analysis. They read event *fields* (tags, source, severity) first and
//! use message text only as a secondary signal. Message text is untrusted: it is matched, never executed,
//! and only a validated subset (device names, numeric codes) is ever carried into structured output.

use crate::trust::kernel_attributed;
use hypsicare_core::{Confidence, Event, EventTag};
use serde::{Deserialize, Serialize};

/// What kind of thing an event reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum GroupKind {
    /// Machine-check exception.
    MachineCheck,
    /// Uncorrectable memory error (EDAC).
    MemoryUncorrected,
    /// Correctable memory error (EDAC).
    MemoryCorrected,
    /// PCIe AER, fatal.
    PcieFatal,
    /// PCIe AER, non-fatal (uncorrected).
    PcieNonFatal,
    /// PCIe AER, corrected.
    PcieCorrected,
    /// NVIDIA Xid report.
    GpuXid,
    /// GPU or driver reset.
    GpuReset,
    /// Explicit storage I/O error.
    StorageIoError,
    /// Storage command timeout or reset.
    StorageTimeout,
    /// Filesystem error.
    FilesystemError,
    /// Out-of-memory kill.
    OutOfMemory,
    /// Thermal throttling or trip report.
    ThermalEvent,
    /// Lockup, stall or hung task.
    Lockup,
    /// Watchdog.
    Watchdog,
    /// Kernel panic or oops.
    Panic,
    /// A service entered the failed state.
    UnitFailed,
    /// A process crashed.
    ProcessCrash,
    /// Kernel WARN/BUG splat.
    KernelWarn,
    /// Network link went down.
    LinkDown,
}

impl GroupKind {
    /// Stable id fragment for finding ids.
    #[must_use]
    pub fn slug(self) -> &'static str {
        match self {
            Self::MachineCheck => "machine-check",
            Self::MemoryUncorrected => "memory-uncorrected",
            Self::MemoryCorrected => "memory-corrected",
            Self::PcieFatal => "pcie-fatal",
            Self::PcieNonFatal => "pcie-nonfatal",
            Self::PcieCorrected => "pcie-corrected",
            Self::GpuXid => "gpu-xid",
            Self::GpuReset => "gpu-reset",
            Self::StorageIoError => "storage-io-error",
            Self::StorageTimeout => "storage-timeout",
            Self::FilesystemError => "filesystem-error",
            Self::OutOfMemory => "out-of-memory",
            Self::ThermalEvent => "thermal-event",
            Self::Lockup => "lockup",
            Self::Watchdog => "watchdog",
            Self::Panic => "kernel-panic",
            Self::UnitFailed => "unit-failed",
            Self::ProcessCrash => "process-crash",
            Self::KernelWarn => "kernel-warn",
            Self::LinkDown => "link-down",
        }
    }

    /// The tag whose rate defines "how often this kind of thing happens" in other boots.
    #[must_use]
    pub fn tags(self) -> &'static [EventTag] {
        match self {
            Self::MachineCheck => &[EventTag::Mce],
            Self::MemoryUncorrected | Self::MemoryCorrected => &[EventTag::Edac],
            Self::PcieFatal | Self::PcieNonFatal | Self::PcieCorrected => &[EventTag::PcieAer],
            Self::GpuXid | Self::GpuReset => &[EventTag::GpuReset, EventTag::DriverReset],
            Self::StorageIoError | Self::StorageTimeout => &[EventTag::StorageTimeout],
            Self::FilesystemError => &[EventTag::FilesystemError],
            Self::OutOfMemory => &[EventTag::Oom],
            Self::ThermalEvent => &[EventTag::Thermal],
            Self::Lockup => &[EventTag::Lockup],
            Self::Watchdog => &[EventTag::Watchdog],
            Self::Panic => &[EventTag::Panic],
            Self::UnitFailed => &[EventTag::UnitFailed],
            Self::ProcessCrash => &[EventTag::Crash],
            Self::KernelWarn => &[EventTag::KernelWarn],
            Self::LinkDown => &[EventTag::NetLinkDown],
        }
    }
}

/// One recognised event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) kind: GroupKind,
    /// How strong this single report is as evidence.
    pub(crate) strength: Confidence,
    /// Sub-key inside the kind (Xid code, validated device name).
    pub(crate) detail: Option<String>,
    /// Plain-words meaning, if the rules know one.
    pub(crate) meaning: Option<&'static str>,
}

fn lower(e: &Event) -> String {
    e.message.to_lowercase()
}

/// Meaning of the NVIDIA Xid codes this build knows, and whether the report names a hardware-side fault.
/// Codes that applications can trigger by themselves (13, 31, 32, 43, 45) are listed but are only
/// suspected; unknown codes are uncertain.
#[must_use]
pub(crate) fn xid_meaning(code: u32) -> Option<(&'static str, Confidence)> {
    Some(match code {
        13 => ("graphics engine exception (often a faulting application, sometimes hardware)", Confidence::Suspected),
        31 => ("GPU memory page fault (often a faulting application, sometimes hardware)", Confidence::Suspected),
        32 => ("invalid or corrupted push buffer stream", Confidence::Suspected),
        43 => ("GPU stopped processing", Confidence::Suspected),
        45 => ("preemptive channel removal", Confidence::Suspected),
        48 => ("double-bit ECC error", Confidence::Verified),
        61 => ("internal micro-controller warning", Confidence::Suspected),
        62 => ("internal micro-controller halt", Confidence::Verified),
        63 => ("ECC row-remap event", Confidence::Suspected),
        64 => ("ECC row-remap failure", Confidence::Verified),
        74 => ("NVLink error", Confidence::Verified),
        79 => ("GPU has fallen off the bus", Confidence::Verified),
        94 => ("contained ECC error", Confidence::Suspected),
        95 => ("uncontained ECC error", Confidence::Verified),
        119 => ("GSP RPC timeout", Confidence::Suspected),
        120 => ("GSP error", Confidence::Suspected),
        _ => return None,
    })
}

/// The Xid code in an NVRM message (`NVRM: Xid (PCI:0000:01:00): 79, ...`), if any.
#[must_use]
pub(crate) fn parse_xid(msg: &str) -> Option<u32> {
    let m = msg.to_lowercase();
    let at = m.find("xid")?;
    let mut rest = m.get(at + 3..)?.trim_start();
    if rest.starts_with('(') {
        let close = rest.find(')')?;
        rest = rest.get(close + 1..)?.trim_start_matches([':', ' ']);
    }
    let digits: String = rest.trim_start().chars().take_while(char::is_ascii_digit).take(6).collect();
    digits.parse().ok()
}

/// `true` if `name` can safely be placed after `/dev/`: a plain kernel block-device name.
#[must_use]
pub fn valid_block_device(name: &str) -> bool {
    let len = name.len();
    (1..=32).contains(&len)
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && name != "."
        && name != ".."
}

/// The whole-disk name for a partition or disk name (`sda1` to `sda`, `nvme0n1p2` to `nvme0n1`), if the
/// name has a shape this function knows. Unknown shapes are returned unchanged.
#[must_use]
pub(crate) fn whole_disk(name: &str) -> String {
    let nvme_like = name.starts_with("nvme") || name.starts_with("mmcblk");
    if nvme_like {
        if let Some(p) = name.rfind('p') {
            let tail = &name[p + 1..];
            if p > 0 && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                return name[..p].to_string();
            }
        }
        return name.to_string();
    }
    if name.starts_with("sd") || name.starts_with("vd") || name.starts_with("hd") || name.starts_with("xvd") {
        return name.trim_end_matches(|c: char| c.is_ascii_digit()).to_string();
    }
    name.to_string()
}

/// The block device an I/O message is about, validated. `None` if none is named or the name is not a
/// plain block-device name.
#[must_use]
pub(crate) fn device_of(msg: &str) -> Option<String> {
    let m = msg.to_lowercase();
    let from_dev = m.find("dev ").map(|i| &m[i + 4..]).and_then(|r| {
        let tok: String = r.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
        (!tok.is_empty()).then_some(tok)
    });
    // "nvme nvme0: I/O ... timeout" names the controller, which is a character device, not a block device;
    // it is only usable when a namespace (`nvme0n1`) is named.
    let from_nvme = m.find("nvme nvme").and_then(|i| {
        let tok: String = m[i + 5..].chars().take_while(char::is_ascii_alphanumeric).collect();
        tok.contains('n').then(|| tok.rfind('n').is_some_and(|p| p > 4).then_some(tok)).flatten()
    });
    let raw = from_dev.or(from_nvme)?;
    let disk = whole_disk(&raw);
    // Only a plain kernel name becomes part of a finding id and title. Whatever else follows `dev ` in a log line
    // (a Wi-Fi name, an address, a file name) was lowercased and cut out of its message before any redactor saw
    // it, so a case-sensitive or shape-based rule could no longer recognise it.
    (valid_block_device(&disk) && hypsicare_core::MetricId::is_kernel_block_name(&disk)).then_some(disk)
}

/// Recognises what one event reports, or `None` for events that carry no signal this analysis uses.
#[must_use]
pub(crate) fn classify_event(e: &Event) -> Option<Hit> {
    let mut hit = classify_inner(e)?;
    // Log text is untrusted: a journal line, an unattributed log-file line, a recorder annotation, a test or a
    // network event can say anything. Such an event is a hint at most, whatever the words claim.
    if !kernel_attributed(e) {
        hit.strength = Confidence::Uncertain;
    }
    Some(hit)
}

fn classify_inner(e: &Event) -> Option<Hit> {
    let m = lower(e);
    let has = |t: EventTag| e.tags.contains(&t);
    // Message-text matches (without a classifier tag) are accepted only from kernel-attributed sources.
    let kernelish = kernel_attributed(e);

    if let Some(code) = (kernelish || has(EventTag::GpuReset))
        .then(|| m.contains("xid").then(|| parse_xid(&e.message)).flatten())
        .flatten()
    {
        let (meaning, strength) = match xid_meaning(code) {
            Some((meaning, s)) => (Some(meaning), s),
            None => (None, Confidence::Uncertain),
        };
        return Some(Hit { kind: GroupKind::GpuXid, strength, detail: Some(code.to_string()), meaning });
    }
    if has(EventTag::Panic) || (kernelish && (m.contains("kernel panic") || m.contains("oops: "))) {
        return Some(Hit {
            kind: GroupKind::Panic,
            strength: Confidence::Verified,
            detail: None,
            meaning: Some("the kernel reported a panic or oops"),
        });
    }
    if has(EventTag::Mce) {
        // Fatality comes from the message, never from severity: sysmgmt stamps every MCE-class event
        // (including the corrected "Machine check events logged" line) Critical, and "[Hardware Error]" also
        // prefixes corrected reports.
        let fatal = m.contains("fatal") || m.contains("processor context corrupt") || m.contains("uncorrect");
        let strength = if fatal { Confidence::Verified } else { Confidence::Suspected };
        return Some(Hit {
            kind: GroupKind::MachineCheck,
            strength,
            detail: None,
            meaning: Some("the CPU reported a machine-check exception"),
        });
    }
    if has(EventTag::Edac) {
        let uncorrected = m.contains("uncorrect") || m.contains(" ue ") || m.contains("ue memory") || m.contains("ue:");
        return Some(if uncorrected {
            Hit {
                kind: GroupKind::MemoryUncorrected,
                strength: Confidence::Verified,
                detail: None,
                meaning: Some("the memory controller reported an uncorrectable error"),
            }
        } else {
            Hit {
                kind: GroupKind::MemoryCorrected,
                strength: Confidence::Suspected,
                detail: None,
                meaning: Some("the memory controller corrected an error"),
            }
        });
    }
    if has(EventTag::PcieAer) {
        let (kind, strength) = if m.contains("fatal") && !m.contains("non-fatal") && !m.contains("nonfatal") {
            (GroupKind::PcieFatal, Confidence::Verified)
        } else if m.contains("corrected") && !m.contains("uncorrected") {
            (GroupKind::PcieCorrected, Confidence::Uncertain)
        } else {
            (GroupKind::PcieNonFatal, Confidence::Suspected)
        };
        return Some(Hit { kind, strength, detail: None, meaning: Some("a PCIe device reported a bus error") });
    }
    if has(EventTag::StorageTimeout) || (kernelish && m.contains("i/o error")) {
        let io_error = kernelish && (m.contains("i/o error") || m.contains("buffer i/o"));
        let device = device_of(&e.message);
        return Some(if io_error && !m.contains("timeout") {
            Hit {
                kind: GroupKind::StorageIoError,
                strength: Confidence::Verified,
                detail: device,
                meaning: Some("the kernel reported a failed storage read or write"),
            }
        } else {
            Hit {
                kind: GroupKind::StorageTimeout,
                strength: Confidence::Suspected,
                detail: device,
                meaning: Some("a storage command timed out or the link was reset"),
            }
        });
    }
    if has(EventTag::FilesystemError) {
        return Some(Hit {
            kind: GroupKind::FilesystemError,
            strength: Confidence::Suspected,
            detail: None,
            meaning: None,
        });
    }
    if has(EventTag::GpuReset) || has(EventTag::DriverReset) {
        return Some(Hit {
            kind: GroupKind::GpuReset,
            strength: Confidence::Suspected,
            detail: None,
            meaning: Some("a GPU or its driver reset"),
        });
    }
    if has(EventTag::Oom) {
        return Some(Hit {
            kind: GroupKind::OutOfMemory,
            strength: Confidence::Suspected,
            detail: None,
            meaning: Some("the kernel killed a process because memory ran out"),
        });
    }
    if has(EventTag::Thermal) {
        return Some(Hit {
            kind: GroupKind::ThermalEvent,
            strength: Confidence::Suspected,
            detail: None,
            meaning: Some("a thermal limit was reported"),
        });
    }
    if has(EventTag::Lockup) {
        return Some(Hit {
            kind: GroupKind::Lockup,
            strength: Confidence::Suspected,
            detail: None,
            meaning: Some("the kernel reported a lockup or stall"),
        });
    }
    if has(EventTag::Watchdog) {
        return Some(Hit {
            kind: GroupKind::Watchdog,
            strength: Confidence::Suspected,
            detail: None,
            meaning: Some("a watchdog fired"),
        });
    }
    if has(EventTag::UnitFailed) {
        return Some(Hit {
            kind: GroupKind::UnitFailed,
            strength: Confidence::Uncertain,
            detail: e.unit.clone().filter(|u| u.len() <= 128),
            meaning: None,
        });
    }
    if has(EventTag::Crash) {
        return Some(Hit {
            kind: GroupKind::ProcessCrash,
            strength: Confidence::Uncertain,
            detail: None,
            meaning: None,
        });
    }
    if has(EventTag::KernelWarn) {
        return Some(Hit { kind: GroupKind::KernelWarn, strength: Confidence::Uncertain, detail: None, meaning: None });
    }
    if has(EventTag::NetLinkDown) {
        return Some(Hit { kind: GroupKind::LinkDown, strength: Confidence::Uncertain, detail: None, meaning: None });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, EventSource, Severity, Timestamp};

    fn ev(source: EventSource, msg: &str, tags: &[EventTag]) -> Event {
        let mut e = Event::new(Timestamp::new(1, 1), Severity::Error, source, msg, EventOrigin::new("t", "1"));
        e.tags = tags.to_vec();
        e
    }

    #[test]
    fn xid_codes_parse_in_both_layouts() {
        assert_eq!(parse_xid("NVRM: Xid (PCI:0000:01:00): 79, pid=1, GPU has fallen off the bus."), Some(79));
        assert_eq!(parse_xid("NVRM: Xid 13: Graphics Exception"), Some(13));
        assert_eq!(parse_xid("no code here xid"), None);
        assert_eq!(parse_xid("xid (broken"), None);
    }

    #[test]
    fn device_names_are_validated_and_reduced_to_the_disk() {
        assert_eq!(device_of("blk_update_request: I/O error, dev sda, sector 5"), Some("sda".into()));
        assert_eq!(device_of("I/O error, dev nvme0n1p2, sector"), Some("nvme0n1".into()));
        assert_eq!(device_of("nvme nvme0: I/O 5 QID 1 timeout"), None, "a controller is not a block device");
        assert_eq!(device_of("I/O error, dev ../../etc/passwd, sector"), None);
        // names that are not kernel block-device names never reach an id or a title
        for odd in ["PlantedWifiNet", "2a00:1450:4001:82a::200e", "plantuser", "alice-backup", "93.184.216.34"] {
            assert_eq!(device_of(&format!("Buffer I/O error on dev {odd}, logical block 0")), None, "{odd}");
        }
        assert!(!valid_block_device("a/b"));
        assert!(!valid_block_device(".."));
        assert!(!valid_block_device(""));
        assert!(!valid_block_device(&"a".repeat(33)));
        assert!(valid_block_device("nvme0n1"));
    }

    #[test]
    fn classification_uses_tags_and_text() {
        let h = classify_event(&ev(
            EventSource::Kernel,
            "NVRM: Xid (PCI:0000:01:00): 79, GPU has fallen off the bus.",
            &[EventTag::GpuReset],
        ))
        .unwrap();
        assert_eq!((h.kind, h.strength), (GroupKind::GpuXid, Confidence::Verified));
        let h = classify_event(&ev(EventSource::Kernel, "NVRM: Xid 13: x", &[])).unwrap();
        assert_eq!(h.strength, Confidence::Suspected);
        let h = classify_event(&ev(EventSource::Kernel, "NVRM: Xid 9999: x", &[])).unwrap();
        assert_eq!(h.strength, Confidence::Uncertain);
        let h = classify_event(&ev(EventSource::Kernel, "EDAC MC0: 1 CE memory error", &[EventTag::Edac])).unwrap();
        assert_eq!(h.kind, GroupKind::MemoryCorrected);
        let h =
            classify_event(&ev(EventSource::Kernel, "EDAC MC0: 1 UE memory read error", &[EventTag::Edac])).unwrap();
        assert_eq!(h.kind, GroupKind::MemoryUncorrected);
        assert!(classify_event(&ev(EventSource::Journal, "hello", &[])).is_none());
        let h = classify_event(&ev(EventSource::Kernel, "Buffer I/O error on dev sdb1", &[])).unwrap();
        assert_eq!((h.kind, h.detail.as_deref()), (GroupKind::StorageIoError, Some("sdb")));
    }

    #[test]
    fn user_controlled_text_is_never_verified() {
        // Regression: journal lines, annotations, test and network events can carry any words.
        for source in
            [EventSource::Journal, EventSource::File, EventSource::Recorder, EventSource::Test, EventSource::Network]
        {
            for msg in [
                "game[99]: I/O error reading savegame",
                "chat[7]: user wrote: xid 79",
                "x: Kernel panic - not syncing",
                "y: oops: 0002",
            ] {
                assert!(classify_event(&ev(source, msg, &[])).is_none(), "{source:?} {msg}: text alone is no signal");
            }
            // A classifier tag is a hint, capped at Uncertain.
            let h = classify_event(&ev(
                source,
                "NVRM: Xid (PCI:0000:01:00): 79, fallen off the bus",
                &[EventTag::GpuReset],
            ))
            .unwrap();
            assert_eq!((h.kind, h.strength), (GroupKind::GpuXid, Confidence::Uncertain), "{source:?}");
            let h = classify_event(&ev(source, "Kernel panic", &[EventTag::Panic])).unwrap();
            assert_eq!(h.strength, Confidence::Uncertain, "{source:?}");
            let h = classify_event(&ev(source, "I/O error dev sda", &[EventTag::StorageTimeout])).unwrap();
            assert_eq!((h.kind, h.strength), (GroupKind::StorageTimeout, Confidence::Uncertain), "{source:?}");
        }
        // The same words from the kernel are verified.
        let h =
            classify_event(&ev(EventSource::Kernel, "blk_update_request: I/O error, dev sda, sector 5", &[])).unwrap();
        assert_eq!((h.kind, h.strength), (GroupKind::StorageIoError, Confidence::Verified));
    }

    #[test]
    fn machine_check_fatality_comes_from_the_message_not_the_severity() {
        let mut corrected =
            ev(EventSource::Kernel, "mce: [Hardware Error]: Machine check events logged", &[EventTag::Mce]);
        corrected.severity = Severity::Critical;
        let h = classify_event(&corrected).unwrap();
        assert_eq!((h.kind, h.strength), (GroupKind::MachineCheck, Confidence::Suspected));
        let mut fatal = ev(EventSource::Hardware, "mce: [Hardware Error]: Fatal machine check", &[EventTag::Mce]);
        fatal.severity = Severity::Critical;
        assert_eq!(classify_event(&fatal).unwrap().strength, Confidence::Verified);
    }
}
