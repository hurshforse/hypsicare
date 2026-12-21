//! Device verification. A validated [`DeviceName`] only becomes a usable `/dev/<name>` path after the kernel's
//! own view agrees: the name exists in `/sys/block` (or `/sys/class/nvme`), `/dev/<name>` is opened with
//! `O_PATH | O_NOFOLLOW` (so a symlink is never followed) and `fstat`ed, it is the right type of device node,
//! and its device number equals the one sysfs reports for that name.
//!
//! TOCTOU: the child tool receives the path `/dev/<name>`, not an inherited descriptor, because smartctl and
//! nvme-cli choose the device type from the path itself (for example the `/dev/nvme*` prefix) and would
//! misdetect `/proc/self/fd/N`. Instead the whole verification is repeated immediately before the spawn
//! ([`crate::plan::ValidatedRequest::reverify`]) and the request is aborted if anything changed. `/dev` is
//! root-owned, so only root could swap a node in the remaining window.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use rustix::fs::{FileType, Mode, OFlags};

use crate::error::ProbeError;
use crate::names::{DeviceClass, DeviceName};

/// Major/minor device number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevNum {
    /// Major number.
    pub major: u32,
    /// Minor number.
    pub minor: u32,
}

/// Which sysfs tree to consult.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysScope {
    /// `/sys/block/<name>`
    Block,
    /// `/sys/class/nvme/<name>`
    NvmeController,
}

/// What kind of node `/dev/<name>` is (determined without following symlinks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// Block device.
    Block,
    /// Character device.
    Char,
    /// Symbolic link.
    Symlink,
    /// Anything else (regular file, directory, socket, ...).
    Other,
}

/// Result of `fstat` on a `/dev` node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeStat {
    /// Node type.
    pub kind: NodeKind,
    /// `st_rdev`.
    pub rdev: DevNum,
}

/// Filesystem access for device verification; injectable so tests need neither root nor real devices.
pub trait DeviceProbe {
    /// Device number sysfs reports for `name` in `scope`; `Ok(None)` if there is no such entry.
    ///
    /// # Errors
    /// [`ProbeError::SysfsDevUnreadable`] if the entry exists but has no valid `dev` file.
    fn sysfs_devnum(&self, scope: SysScope, name: &str) -> Result<Option<DevNum>, ProbeError>;

    /// `lstat`-like check of `/dev/<name>` via an opened descriptor (never following a final symlink).
    ///
    /// # Errors
    /// [`ProbeError::NodeMissing`] or [`ProbeError::Io`].
    fn stat_node(&self, name: &str) -> Result<NodeStat, ProbeError>;
}

/// The real system, with injectable roots for fixture trees.
#[derive(Debug, Clone)]
pub struct HostProbe {
    sys_root: PathBuf,
    dev_root: PathBuf,
}

impl HostProbe {
    /// `/sys` and `/dev`.
    #[must_use]
    pub fn system() -> Self {
        Self { sys_root: PathBuf::from("/sys"), dev_root: PathBuf::from("/dev") }
    }

    /// Custom roots (fixture trees in tests).
    #[must_use]
    pub fn with_roots(sys_root: impl Into<PathBuf>, dev_root: impl Into<PathBuf>) -> Self {
        Self { sys_root: sys_root.into(), dev_root: dev_root.into() }
    }

    fn sys_dir(&self, scope: SysScope, name: &str) -> PathBuf {
        match scope {
            SysScope::Block => self.sys_root.join("block").join(name),
            SysScope::NvmeController => self.sys_root.join("class").join("nvme").join(name),
        }
    }
}

/// Parses sysfs `dev` file text (`"259:0\n"`).
#[must_use]
pub fn parse_devnum(text: &str) -> Option<DevNum> {
    let (a, b) = text.strip_suffix('\n').unwrap_or(text).split_once(':')?;
    let num = |s: &str| {
        (!s.is_empty() && s.len() <= 10 && s.bytes().all(|c| c.is_ascii_digit())).then(|| s.parse().ok()).flatten()
    };
    Some(DevNum { major: num(a)?, minor: num(b)? })
}

fn io_err(e: &std::io::Error) -> ProbeError {
    ProbeError::Io(e.kind().to_string())
}

impl DeviceProbe for HostProbe {
    fn sysfs_devnum(&self, scope: SysScope, name: &str) -> Result<Option<DevNum>, ProbeError> {
        let dir = self.sys_dir(scope, name);
        match fs::metadata(&dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err(&e)),
        }
        let mut buf = String::new();
        let read = fs::File::open(dir.join("dev")).and_then(|f| f.take(32).read_to_string(&mut buf));
        read.map_err(|_| ProbeError::SysfsDevUnreadable)?;
        parse_devnum(&buf).map(Some).ok_or(ProbeError::SysfsDevUnreadable)
    }

    fn stat_node(&self, name: &str) -> Result<NodeStat, ProbeError> {
        let path: &Path = &self.dev_root.join(name);
        let fd = rustix::fs::open(path, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(|e| if e == rustix::io::Errno::NOENT { ProbeError::NodeMissing } else { io_err(&e.into()) })?;
        let st = rustix::fs::fstat(&fd).map_err(|e| io_err(&e.into()))?;
        let kind = match FileType::from_raw_mode(st.st_mode) {
            FileType::BlockDevice => NodeKind::Block,
            FileType::CharacterDevice => NodeKind::Char,
            FileType::Symlink => NodeKind::Symlink,
            _ => NodeKind::Other,
        };
        Ok(NodeStat {
            kind,
            rdev: DevNum { major: rustix::fs::major(st.st_rdev), minor: rustix::fs::minor(st.st_rdev) },
        })
    }
}

/// What the device will be used for; decides which names are acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// `smartctl`: whole-disk block devices only.
    Smart,
    /// `nvme smart-log`: NVMe controllers and namespaces only.
    NvmeLog,
}

/// A device that passed every check; `path` is what the tool receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDevice {
    /// The validated kernel name.
    pub name: DeviceName,
    /// `/dev/<name>`.
    pub path: String,
    /// `Block`, or `Char` for an NVMe controller.
    pub kind: NodeKind,
    /// The device number that sysfs and the node agreed on. Part of the identity compared by
    /// [`crate::plan::ValidatedRequest::reverify`], so a device swapped for another one is detected even when
    /// sysfs and `/dev` change consistently.
    pub devnum: DevNum,
}

/// Verifies `name` for `purpose` against `probe`.
///
/// # Errors
/// A [`ProbeError`] naming the first failed check.
pub fn verify_device(
    probe: &dyn DeviceProbe,
    name: &DeviceName,
    purpose: Purpose,
) -> Result<VerifiedDevice, ProbeError> {
    let class = name.class();
    let (scope, want) = match (purpose, class) {
        (Purpose::Smart, DeviceClass::NvmeController) => return Err(ProbeError::ControllerNotAllowed),
        (Purpose::NvmeLog, DeviceClass::Block) => return Err(ProbeError::NotNvme),
        (_, DeviceClass::NvmeController) => (SysScope::NvmeController, NodeKind::Char),
        (_, DeviceClass::NvmeNamespace | DeviceClass::Block) => (SysScope::Block, NodeKind::Block),
    };
    let expected = probe.sysfs_devnum(scope, name.as_str())?.ok_or(ProbeError::NotInSysfs)?;
    let node = probe.stat_node(name.as_str())?;
    if node.kind == NodeKind::Symlink {
        return Err(ProbeError::NodeIsSymlink);
    }
    if node.kind != want {
        return Err(ProbeError::WrongNodeType);
    }
    if node.rdev != expected {
        return Err(ProbeError::DevNumMismatch);
    }
    Ok(VerifiedDevice { name: name.clone(), path: name.dev_path(), kind: want, devnum: expected })
}
