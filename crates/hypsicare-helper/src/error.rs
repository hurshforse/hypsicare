//! Error types. Every refusal has a specific variant so tests (and the GUI, through the JSON `error.code`)
//! can tell *why* something was rejected. Attacker-supplied text never appears in an error message
//! unescaped: messages are built from variants and numbers, or pass through [`escape_for_log`].

use std::fmt;

/// Why a `<dev>` argument was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceNameError {
    /// The argument was empty.
    Empty,
    /// Longer than [`crate::names::MAX_DEVICE_NAME_LEN`].
    TooLong,
    /// The first character is not a lowercase ASCII letter (this also catches a leading `-`).
    BadFirstChar,
    /// A character outside `[a-z0-9]` (this catches `/`, `.`, spaces, NUL, newlines, non-ASCII, uppercase ...).
    BadChar {
        /// Byte offset of the offending character.
        at: usize,
    },
    /// Starts with `nvme` but is neither `nvme<N>` nor `nvme<N>n<M>`.
    MalformedNvmeName,
    /// A virtual or stacked device family (`loop`, `ram`, `zram`, `nbd`, `md`, `dm`) that has no SMART data.
    VirtualDevice,
}

/// Why the command line was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgsError {
    /// No verb was given.
    NoVerb,
    /// The verb is not one of the fixed verbs (flags such as `--help` land here too).
    UnknownVerb,
    /// Wrong number of arguments for a verb.
    WrongArgCount {
        /// The verb.
        verb: &'static str,
        /// Expected number of arguments after the verb.
        expected: usize,
        /// Number given.
        got: usize,
    },
    /// More than [`crate::args::MAX_ARGS`] arguments in total.
    TooManyArgs,
    /// An argument longer than [`crate::args::MAX_ARG_LEN`] bytes.
    ArgTooLong,
    /// An argument is not valid UTF-8 (and therefore cannot be a valid token).
    NotUtf8,
    /// An argument contains a NUL byte.
    ContainsNul,
    /// `smart-selftest` kind other than `short`, `extended`, `abort`.
    BadSelfTestKind,
    /// `<dev>` rejected.
    Device(DeviceNameError),
}

/// Why a device failed verification against the (injectable) filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// No such entry under `/sys/block` (or `/sys/class/nvme` for controllers).
    NotInSysfs,
    /// The sysfs entry exists but has no readable `dev` number.
    SysfsDevUnreadable,
    /// `nvme-log` was asked for something that is not an NVMe device.
    NotNvme,
    /// An NVMe controller name was given to a verb that only accepts block devices.
    ControllerNotAllowed,
    /// `/dev/<name>` does not exist.
    NodeMissing,
    /// `/dev/<name>` is a symbolic link.
    NodeIsSymlink,
    /// `/dev/<name>` is not a block device (or not an NVMe character device for a controller).
    WrongNodeType,
    /// The node's device number differs from the one sysfs reports for that name.
    DevNumMismatch,
    /// The device verified once but verified as a different device (other device number) on the re-check
    /// right before the tool was started.
    DeviceChanged,
    /// Any other I/O error while checking.
    Io(String),
}

/// Everything that can stop a request. Maps one-to-one onto a JSON `error.code` and a process exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperError {
    /// Command line rejected.
    Args(ArgsError),
    /// Device verification failed.
    Device(ProbeError),
    /// Not running as root (euid != 0).
    NotPrivileged,
    /// The verb is not permitted for the class this executable was installed as.
    VerbNotAllowed,
    /// The required tool was not found in the fixed directories.
    ToolMissing(&'static str),
    /// The tool could not be spawned.
    Spawn(String),
    /// The tool ran past its time limit and was killed.
    Timeout,
    /// The tool produced more output than the cap and was killed.
    OutputTooLarge,
    /// The tool ran but failed.
    ToolFailed(String),
    /// The tool's output was not the JSON it should have been.
    BadToolOutput(String),
    /// Anything unexpected (I/O on the pipes, ...).
    Internal(String),
}

impl HelperError {
    /// Stable machine-readable code (JSON `error.code`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Args(ArgsError::Device(_)) => "invalid_device_name",
            Self::Args(_) => "usage",
            Self::Device(_) => "device_rejected",
            Self::NotPrivileged => "not_privileged",
            Self::VerbNotAllowed => "verb_not_allowed",
            Self::ToolMissing(_) => "tool_missing",
            Self::Spawn(_) => "spawn_failed",
            Self::Timeout => "timeout",
            Self::OutputTooLarge => "output_too_large",
            Self::ToolFailed(_) => "tool_failed",
            Self::BadToolOutput(_) => "bad_tool_output",
            Self::Internal(_) => "internal",
        }
    }

    /// Distinct process exit code per failure class (0 is success).
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::ToolFailed(_) => 1,
            Self::Args(ArgsError::Device(_)) => 3,
            Self::Args(_) => 2,
            Self::NotPrivileged => 4,
            Self::Device(_) => 5,
            Self::ToolMissing(_) => 6,
            Self::Timeout => 7,
            Self::OutputTooLarge => 8,
            Self::VerbNotAllowed => 9,
            Self::Spawn(_) => 10,
            Self::Internal(_) => 11,
            Self::BadToolOutput(_) => 12,
        }
    }
}

impl fmt::Display for DeviceNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("device name is empty"),
            Self::TooLong => f.write_str("device name is too long"),
            Self::BadFirstChar => f.write_str("device name must start with a lowercase letter"),
            Self::BadChar { at } => write!(f, "device name has a character outside [a-z0-9] at byte {at}"),
            Self::MalformedNvmeName => f.write_str("device name is not nvme<N> or nvme<N>n<M>"),
            Self::VirtualDevice => f.write_str("virtual devices have no SMART data"),
        }
    }
}

impl fmt::Display for ArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoVerb => f.write_str("no verb given"),
            Self::UnknownVerb => f.write_str("unknown verb or flag"),
            Self::WrongArgCount { verb, expected, got } => {
                write!(f, "'{verb}' takes {expected} argument(s), got {got}")
            }
            Self::TooManyArgs => f.write_str("too many arguments"),
            Self::ArgTooLong => f.write_str("argument too long"),
            Self::NotUtf8 => f.write_str("argument is not valid UTF-8"),
            Self::ContainsNul => f.write_str("argument contains a NUL byte"),
            Self::BadSelfTestKind => f.write_str("self-test kind must be short, extended or abort"),
            Self::Device(e) => e.fmt(f),
        }
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInSysfs => f.write_str("no such disk in /sys/block (or controller in /sys/class/nvme)"),
            Self::SysfsDevUnreadable => f.write_str("sysfs has no readable device number for this name"),
            Self::NotNvme => f.write_str("not an NVMe device"),
            Self::ControllerNotAllowed => f.write_str("an NVMe controller is not accepted by this verb"),
            Self::NodeMissing => f.write_str("device node does not exist"),
            Self::NodeIsSymlink => f.write_str("device node is a symbolic link"),
            Self::WrongNodeType => f.write_str("device node is not a block (or NVMe character) device"),
            Self::DevNumMismatch => f.write_str("device node number does not match sysfs"),
            Self::DeviceChanged => f.write_str("the device changed between the first check and starting the tool"),
            Self::Io(e) => write!(f, "I/O error while checking the device: {e}"),
        }
    }
}

impl fmt::Display for HelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Args(e) => e.fmt(f),
            Self::Device(e) => e.fmt(f),
            Self::NotPrivileged => f.write_str("must be run as root via pkexec"),
            Self::VerbNotAllowed => f.write_str("this verb is not permitted for this helper installation"),
            Self::ToolMissing(t) => {
                write!(f, "required tool '{t}' was not found in /usr/sbin, /usr/bin, /sbin or /bin")
            }
            Self::Spawn(e) => write!(f, "could not start the tool: {e}"),
            Self::Timeout => f.write_str("the tool timed out and was killed"),
            Self::OutputTooLarge => f.write_str("the tool produced too much output and was killed"),
            Self::ToolFailed(e) | Self::BadToolOutput(e) | Self::Internal(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for DeviceNameError {}
impl std::error::Error for ArgsError {}
impl std::error::Error for ProbeError {}
impl std::error::Error for HelperError {}

impl From<ArgsError> for HelperError {
    fn from(e: ArgsError) -> Self {
        Self::Args(e)
    }
}

impl From<ProbeError> for HelperError {
    fn from(e: ProbeError) -> Self {
        Self::Device(e)
    }
}

/// Renders untrusted text for a log line: ASCII-escaped, at most 64 characters. Used only for diagnostics
/// about *rejected* input; accepted input is already restricted to a safe charset.
#[must_use]
pub fn escape_for_log(s: &str) -> String {
    const MAX: usize = 64;
    let mut out = String::new();
    for (n, c) in s.chars().enumerate() {
        if n == MAX {
            out.push_str("...");
            break;
        }
        out.extend(c.escape_default());
    }
    out
}
