//! Strict validated name types. These are the only way attacker-controlled text reaches a [`crate::plan::CommandPlan`].

use crate::error::DeviceNameError;

/// Longest accepted kernel device name (the kernel limit is 31 characters).
pub const MAX_DEVICE_NAME_LEN: usize = 31;

/// Device families that are never physical drives. Matched as prefixes of the validated name.
const VIRTUAL_PREFIXES: [&str; 6] = ["loop", "ram", "zram", "nbd", "md", "dm"];

/// Which sort of kernel name a [`DeviceName`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    /// `nvme<N>`: an NVMe controller (character device).
    NvmeController,
    /// `nvme<N>n<M>`: an NVMe namespace (block device).
    NvmeNamespace,
    /// Any other whole-disk block device (`sda`, `vda`, `mmcblk0`, ...).
    Block,
}

/// A kernel disk name that has passed the strict syntactic check: `[a-z][a-z0-9]*`, at most 31 bytes,
/// not a virtual family, and a well-formed `nvme` name when it starts with `nvme`. It is not yet known to exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceName(String);

impl DeviceName {
    /// Parses and validates `s`.
    ///
    /// # Errors
    /// A [`DeviceNameError`] naming the first violated rule.
    pub fn parse(s: &str) -> Result<Self, DeviceNameError> {
        if s.is_empty() {
            return Err(DeviceNameError::Empty);
        }
        if s.len() > MAX_DEVICE_NAME_LEN {
            return Err(DeviceNameError::TooLong);
        }
        let bytes = s.as_bytes();
        if !bytes[0].is_ascii_lowercase() {
            return Err(DeviceNameError::BadFirstChar);
        }
        if let Some(at) = bytes.iter().position(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit())) {
            return Err(DeviceNameError::BadChar { at });
        }
        if VIRTUAL_PREFIXES.iter().any(|p| s.starts_with(p)) {
            return Err(DeviceNameError::VirtualDevice);
        }
        if s.starts_with("nvme") && nvme_shape(s).is_none() {
            return Err(DeviceNameError::MalformedNvmeName);
        }
        Ok(Self(s.to_string()))
    }

    /// The validated name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Controller, namespace or generic block device.
    #[must_use]
    pub fn class(&self) -> DeviceClass {
        match nvme_shape(&self.0) {
            Some(false) => DeviceClass::NvmeController,
            Some(true) => DeviceClass::NvmeNamespace,
            None => DeviceClass::Block,
        }
    }

    /// `/dev/<name>`; safe to pass as an argument because it starts with `/` and the name is validated.
    #[must_use]
    pub fn dev_path(&self) -> String {
        format!("/dev/{}", self.0)
    }
}

/// `Some(false)` for `nvme<digits>`, `Some(true)` for `nvme<digits>n<digits>`, else `None`.
fn nvme_shape(s: &str) -> Option<bool> {
    let rest = s.strip_prefix("nvme")?;
    let digits = |t: &str| !t.is_empty() && t.len() <= 4 && t.bytes().all(|b| b.is_ascii_digit());
    match rest.split_once('n') {
        None => digits(rest).then_some(false),
        Some((c, n)) => (digits(c) && digits(n)).then_some(true),
    }
}
