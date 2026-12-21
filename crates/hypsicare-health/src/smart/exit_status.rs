//! Decoding of the `smartctl` exit status bit mask (see the RETURN VALUES section of `smartctl(8)`).

use serde::{Deserialize, Serialize};

/// One bit of the smartctl exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SmartctlExitFlag {
    /// Bit 0 (1): command line did not parse.
    CommandLine,
    /// Bit 1 (2): device open failed, device did not return IDENTIFY, or the drive is in standby (`-n`).
    /// The messages in the output tell these cases apart.
    DeviceOpenFailed,
    /// Bit 2 (4): a SMART or ATA command failed, or a checksum in the SMART data was wrong.
    CommandFailedOrChecksum,
    /// Bit 3 (8): the drive reports that its SMART status is FAILING.
    DiskFailing,
    /// Bit 4 (16): prefail attributes are at or below threshold now.
    PrefailAttributeNow,
    /// Bit 5 (32): SMART status is OK but attributes were at or below threshold in the past.
    AttributeFailedInPast,
    /// Bit 6 (64): the device error log contains errors.
    ErrorLogHasErrors,
    /// Bit 7 (128): the self-test log contains errors.
    SelfTestLogHasErrors,
}

impl SmartctlExitFlag {
    /// All flags in bit order.
    pub const ALL: [SmartctlExitFlag; 8] = [
        Self::CommandLine,
        Self::DeviceOpenFailed,
        Self::CommandFailedOrChecksum,
        Self::DiskFailing,
        Self::PrefailAttributeNow,
        Self::AttributeFailedInPast,
        Self::ErrorLogHasErrors,
        Self::SelfTestLogHasErrors,
    ];

    /// The mask value of this bit.
    #[must_use]
    pub fn mask(self) -> u8 {
        1 << (self as u8)
    }

    /// `true` for bits 0-2: the tool could not do its job (as opposed to bits 3-7, which report drive state).
    #[must_use]
    pub fn is_tool_problem(self) -> bool {
        matches!(self, Self::CommandLine | Self::DeviceOpenFailed | Self::CommandFailedOrChecksum)
    }

    /// Plain-language description, worded as what the tool reported.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::CommandLine => "smartctl could not parse its command line",
            Self::DeviceOpenFailed => {
                "smartctl could not open the device, or the drive did not answer (or is in standby)"
            }
            Self::CommandFailedOrChecksum => "a SMART/ATA command failed or returned data with a bad checksum",
            Self::DiskFailing => "the drive reports its SMART status as failing",
            Self::PrefailAttributeNow => "the drive reports a pre-failure attribute at or below its threshold now",
            Self::AttributeFailedInPast => "an attribute was at or below its threshold in the past (status now OK)",
            Self::ErrorLogHasErrors => "the drive's error log contains entries",
            Self::SelfTestLogHasErrors => "the drive's self-test log contains failed tests",
        }
    }
}

/// A decoded exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SmartctlExitStatus {
    /// The raw status byte.
    pub raw: u8,
}

impl SmartctlExitStatus {
    /// Builds from the raw byte (the process exit code or the JSON `smartctl.exit_status`).
    #[must_use]
    pub fn from_raw(raw: u8) -> Self {
        Self { raw }
    }

    /// Builds from a wider integer; values outside `0..=255` (a signal death, a bogus JSON field) are rejected.
    #[must_use]
    pub fn from_code(code: i64) -> Option<Self> {
        u8::try_from(code).ok().map(Self::from_raw)
    }

    /// Whether `flag` is set.
    #[must_use]
    pub fn has(self, flag: SmartctlExitFlag) -> bool {
        self.raw & flag.mask() != 0
    }

    /// Every set flag, in bit order.
    #[must_use]
    pub fn flags(self) -> Vec<SmartctlExitFlag> {
        SmartctlExitFlag::ALL.iter().copied().filter(|f| self.has(*f)).collect()
    }

    /// Set flags that are about the tool failing (bits 0-2).
    #[must_use]
    pub fn tool_problems(self) -> Vec<SmartctlExitFlag> {
        self.flags().into_iter().filter(|f| f.is_tool_problem()).collect()
    }

    /// Set flags that report drive state (bits 3-7).
    #[must_use]
    pub fn drive_reports(self) -> Vec<SmartctlExitFlag> {
        self.flags().into_iter().filter(|f| !f.is_tool_problem()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_match_the_man_page() {
        let masks: Vec<u8> = SmartctlExitFlag::ALL.iter().map(|f| f.mask()).collect();
        assert_eq!(masks, vec![1, 2, 4, 8, 16, 32, 64, 128]);
    }

    #[test]
    fn decode_combinations() {
        let s = SmartctlExitStatus::from_raw(0);
        assert!(s.flags().is_empty());
        let s = SmartctlExitStatus::from_raw(2);
        assert_eq!(s.flags(), vec![SmartctlExitFlag::DeviceOpenFailed]);
        assert_eq!(s.tool_problems().len(), 1);
        assert!(s.drive_reports().is_empty());
        let s = SmartctlExitStatus::from_raw(64 | 128 | 8);
        assert_eq!(
            s.flags(),
            vec![
                SmartctlExitFlag::DiskFailing,
                SmartctlExitFlag::ErrorLogHasErrors,
                SmartctlExitFlag::SelfTestLogHasErrors
            ]
        );
        assert!(s.tool_problems().is_empty());
        assert_eq!(SmartctlExitStatus::from_raw(255).flags().len(), 8);
    }

    #[test]
    fn from_code_rejects_out_of_range() {
        assert!(SmartctlExitStatus::from_code(256).is_none());
        assert!(SmartctlExitStatus::from_code(-1).is_none());
        assert_eq!(SmartctlExitStatus::from_code(4).map(|s| s.raw), Some(4));
    }
}
