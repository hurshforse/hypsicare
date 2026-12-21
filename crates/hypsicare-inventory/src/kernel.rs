//! Kernel identity: release, command line, decoded taint flags and lockdown mode.

use crate::util::read_text;
use hypsicare_core::{Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// One set bit of `/proc/sys/kernel/tainted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintFlag {
    /// Bit number.
    pub bit: u8,
    /// Letter used in oops reports and `/sys/module/*/taint`.
    pub letter: String,
    /// What the flag means.
    pub description: String,
}

/// Kernel inventory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kernel {
    /// Release (`uname -r`).
    pub release: Reading<String>,
    /// Build string (`uname -v`).
    pub version: Reading<String>,
    /// Raw command line (may contain UUIDs: redact before sharing).
    pub cmdline: Reading<String>,
    /// Raw taint bit mask.
    pub taint_mask: Reading<u64>,
    /// Set taint bits, decoded.
    pub taint_flags: Reading<Vec<TaintFlag>>,
    /// Lockdown mode (`none`, `integrity`, `confidentiality`).
    pub lockdown: Reading<String>,
}

const TAINT_TABLE: [(&str, &str); 19] = [
    ("P", "proprietary module was loaded"),
    ("F", "module was force loaded"),
    ("S", "kernel running on an out of specification system"),
    ("R", "module was force unloaded"),
    ("M", "processor reported a Machine Check Exception"),
    ("B", "bad page referenced or some unexpected page flags"),
    ("U", "taint requested by userspace application"),
    ("D", "kernel died recently (OOPS or BUG)"),
    ("A", "ACPI table overridden by user"),
    ("W", "kernel issued a warning"),
    ("C", "staging driver has been loaded"),
    ("I", "workaround for bug in platform firmware applied"),
    ("O", "externally-built (out-of-tree) module was loaded"),
    ("E", "unsigned module was loaded"),
    ("L", "soft lockup occurred"),
    ("K", "kernel has been live patched"),
    ("X", "auxiliary taint, defined for and used by the distribution"),
    ("T", "kernel was built with the struct randomization plugin"),
    ("N", "an in-kernel test has been run"),
];

/// Decodes a taint mask into its set flags (ascending bit order). Bits this table does not know are
/// reported as `?` rather than dropped.
#[must_use]
pub fn decode_taint(mask: u64) -> Vec<TaintFlag> {
    (0..64_u8)
        .filter(|b| mask & (1_u64 << b) != 0)
        .map(|bit| match TAINT_TABLE.get(usize::from(bit)) {
            Some((l, d)) => TaintFlag { bit, letter: (*l).to_string(), description: (*d).to_string() },
            None => TaintFlag { bit, letter: "?".into(), description: "taint bit not known to this version".into() },
        })
        .collect()
}

/// Parses the lockdown file (`none [integrity] confidentiality`) into the active mode.
#[must_use]
pub fn parse_lockdown(text: &str) -> Option<String> {
    let start = text.find('[')?;
    let end = text[start..].find(']')? + start;
    let mode = text[start + 1..end].trim();
    if mode.is_empty() { None } else { Some(mode.to_string()) }
}

/// Collects the kernel inventory.
#[must_use]
pub fn collect(root: &SysRoot) -> Kernel {
    let taint_mask = root.read_u64("/proc/sys/kernel/tainted");
    let taint_flags = taint_mask.clone().map(decode_taint);
    let lockdown = match root.read_trimmed("/sys/kernel/security/lockdown") {
        Reading::Value(t) => match parse_lockdown(&t) {
            Some(m) => Reading::Value(m),
            None => Reading::missing_with(Unavailable::Error, "unrecognised lockdown file format"),
        },
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
            Reading::missing_with(Unavailable::Unsupported, "kernel built without the lockdown LSM")
        }
        Reading::Unavailable(m) => Reading::Unavailable(m),
    };
    Kernel {
        release: read_text(root, "/proc/sys/kernel/osrelease"),
        version: read_text(root, "/proc/sys/kernel/version"),
        cmdline: read_text(root, "/proc/cmdline"),
        taint_mask,
        taint_flags,
        lockdown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taint_decoding() {
        assert!(decode_taint(0).is_empty());
        let f = decode_taint(12288);
        assert_eq!(f.iter().map(|t| t.letter.as_str()).collect::<Vec<_>>(), vec!["O", "E"]);
        let f = decode_taint(1 | (1 << 40));
        assert_eq!(f[0].letter, "P");
        assert_eq!(f[1].letter, "?");
        assert_eq!(decode_taint(u64::MAX).len(), 64);
    }

    #[test]
    fn lockdown() {
        assert_eq!(parse_lockdown("none [integrity] confidentiality\n").as_deref(), Some("integrity"));
        assert_eq!(parse_lockdown("[none] integrity confidentiality").as_deref(), Some("none"));
        assert_eq!(parse_lockdown("none integrity"), None);
        assert_eq!(parse_lockdown("]["), None);
    }
}
