//! Kernel taint flags (`/proc/sys/kernel/tainted`, `/sys/module/<m>/taint`).

use serde::{Deserialize, Serialize};

/// One taint flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintFlag {
    /// Bit number in `/proc/sys/kernel/tainted`.
    pub bit: u8,
    /// Letter used in oops headers and `/sys/module/*/taint` (`P`, `O`, `E`, ...).
    pub letter: char,
    /// What it means.
    pub meaning: &'static str,
    /// `true` when the flag points at a kernel problem rather than at how the system was configured.
    pub indicates_problem: bool,
}

/// The kernel's taint table (`Documentation/admin-guide/tainted-kernels.rst`).
pub const TAINT_FLAGS: [TaintFlag; 19] = [
    TaintFlag { bit: 0, letter: 'P', meaning: "a proprietary module was loaded", indicates_problem: false },
    TaintFlag { bit: 1, letter: 'F', meaning: "a module was force loaded", indicates_problem: false },
    TaintFlag {
        bit: 2,
        letter: 'S',
        meaning: "the kernel runs on an SMP-unsafe configuration",
        indicates_problem: true,
    },
    TaintFlag { bit: 3, letter: 'R', meaning: "a module was force unloaded", indicates_problem: false },
    TaintFlag { bit: 4, letter: 'M', meaning: "a machine check exception occurred", indicates_problem: true },
    TaintFlag {
        bit: 5,
        letter: 'B',
        meaning: "a bad page reference or unexpected page flags were seen",
        indicates_problem: true,
    },
    TaintFlag { bit: 6, letter: 'U', meaning: "taint requested by user space", indicates_problem: false },
    TaintFlag { bit: 7, letter: 'D', meaning: "the kernel died recently (oops or BUG)", indicates_problem: true },
    TaintFlag { bit: 8, letter: 'A', meaning: "an ACPI table was overridden", indicates_problem: false },
    TaintFlag { bit: 9, letter: 'W', meaning: "the kernel issued a warning", indicates_problem: true },
    TaintFlag { bit: 10, letter: 'C', meaning: "a staging driver was loaded", indicates_problem: false },
    TaintFlag {
        bit: 11,
        letter: 'I',
        meaning: "a workaround for a platform firmware bug is active",
        indicates_problem: false,
    },
    TaintFlag { bit: 12, letter: 'O', meaning: "an out-of-tree module was loaded", indicates_problem: false },
    TaintFlag { bit: 13, letter: 'E', meaning: "an unsigned module was loaded", indicates_problem: false },
    TaintFlag { bit: 14, letter: 'L', meaning: "a soft lockup occurred", indicates_problem: true },
    TaintFlag { bit: 15, letter: 'K', meaning: "the kernel was live patched", indicates_problem: false },
    TaintFlag {
        bit: 16,
        letter: 'X',
        meaning: "auxiliary taint, defined by the distribution",
        indicates_problem: false,
    },
    TaintFlag {
        bit: 17,
        letter: 'T',
        meaning: "the kernel was built with structure randomization",
        indicates_problem: false,
    },
    TaintFlag { bit: 18, letter: 'N', meaning: "an in-kernel test was run", indicates_problem: false },
];

/// Decoded kernel taint value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaintInfo {
    /// Raw value of `/proc/sys/kernel/tainted`.
    pub raw: u64,
    /// Known flags that are set.
    pub flags: Vec<TaintFlag>,
    /// Set bits this crate has no name for (newer kernel).
    pub unknown_bits: Vec<u8>,
}

impl TaintInfo {
    /// Decodes a raw taint value.
    #[must_use]
    pub fn decode(raw: u64) -> Self {
        let flags: Vec<TaintFlag> = TAINT_FLAGS.iter().copied().filter(|f| raw & (1_u64 << f.bit) != 0).collect();
        let known_mask: u64 = TAINT_FLAGS.iter().fold(0, |m, f| m | (1_u64 << f.bit));
        let unknown_bits = (0..64_u8).filter(|b| raw & !known_mask & (1_u64 << b) != 0).collect();
        Self { raw, flags, unknown_bits }
    }

    /// `true` when nothing is set.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.raw == 0
    }

    /// `true` when at least one set flag indicates a kernel problem (oops, warning, MCE, lockup, bad page).
    #[must_use]
    pub fn has_problem_flags(&self) -> bool {
        self.flags.iter().any(|f| f.indicates_problem)
    }

    /// Letters of the set flags, in bit order (`"POE"`).
    #[must_use]
    pub fn letters(&self) -> String {
        self.flags.iter().map(|f| f.letter).collect()
    }
}

/// Looks up the meaning of a `/sys/module/<m>/taint` letter.
#[must_use]
pub fn taint_letter_meaning(c: char) -> Option<&'static str> {
    TAINT_FLAGS.iter().find(|f| f.letter == c).map(|f| f.meaning)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_known_and_unknown_bits() {
        let t = TaintInfo::decode(0);
        assert!(t.is_clean() && t.flags.is_empty());
        let t = TaintInfo::decode((1 << 0) | (1 << 12) | (1 << 13));
        assert_eq!(t.letters(), "POE");
        assert!(!t.has_problem_flags());
        let t = TaintInfo::decode((1 << 7) | (1 << 9) | (1 << 40));
        assert_eq!(t.letters(), "DW");
        assert!(t.has_problem_flags());
        assert_eq!(t.unknown_bits, vec![40]);
        assert_eq!(taint_letter_meaning('O'), Some("an out-of-tree module was loaded"));
        assert_eq!(taint_letter_meaning('?'), None);
    }

    #[test]
    fn table_is_consistent() {
        for (i, f) in TAINT_FLAGS.iter().enumerate() {
            assert_eq!(usize::from(f.bit), i, "bits are contiguous");
        }
        let mut letters: Vec<char> = TAINT_FLAGS.iter().map(|f| f.letter).collect();
        letters.sort_unstable();
        letters.dedup();
        assert_eq!(letters.len(), TAINT_FLAGS.len());
    }
}
