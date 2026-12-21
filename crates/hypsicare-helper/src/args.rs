//! Command-line parsing: untrusted `argv` in, a typed [`Invocation`] out. Pure; touches nothing.

use std::ffi::OsStr;

use crate::error::ArgsError;
use crate::names::DeviceName;

/// Maximum number of arguments after the program name (`smart-selftest <dev> <kind>` has 3 including the verb;
/// one spare is rejected as too many).
pub const MAX_ARGS: usize = 3;
/// Maximum length in bytes of any single argument.
pub const MAX_ARG_LEN: usize = 256;

/// Usage text (also embedded in JSON usage errors).
pub const USAGE: &str = "usage: hypsicare-helper --version | capabilities | smart-read <dev> | \
smart-selftest <dev> short|extended|abort | nvme-log <dev> | dmi-read";

/// The fixed verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    /// `smart-read <dev>`
    SmartRead,
    /// `smart-selftest <dev> short|extended|abort`
    SmartSelftest,
    /// `nvme-log <dev>`
    NvmeLog,
    /// `dmi-read`
    DmiRead,
}

impl Verb {
    /// Every privileged verb.
    pub const ALL: [Verb; 4] = [Verb::SmartRead, Verb::SmartSelftest, Verb::NvmeLog, Verb::DmiRead];

    /// The verb as typed on the command line and as reported in JSON.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SmartRead => "smart-read",
            Self::SmartSelftest => "smart-selftest",
            Self::NvmeLog => "nvme-log",
            Self::DmiRead => "dmi-read",
        }
    }

    /// The polkit class this verb belongs to.
    #[must_use]
    pub fn class(self) -> Class {
        match self {
            Self::SmartRead | Self::NvmeLog => Class::DriveRead,
            Self::SmartSelftest => Class::DriveSelftest,
            Self::DmiRead => Class::Dmi,
        }
    }
}

/// Verb class, matching the polkit actions in `data/org.hypsicare.helper.policy`.
/// The class an installation is restricted to comes from the executable's own file name (see [`Class::from_exe_name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Class {
    /// `smart-read`, `nvme-log` (read-only drive health).
    DriveRead,
    /// `smart-selftest` (starts or aborts a drive self-test).
    DriveSelftest,
    /// `dmi-read` (SMBIOS tables).
    Dmi,
}

/// What this executable is allowed to do, derived from its installed name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allowed {
    /// Installed as plain `hypsicare-helper`: all verbs.
    All,
    /// Installed under a per-class name: only that class.
    Only(Class),
    /// Unrecognised name: fail closed, no privileged verb.
    Nothing,
}

impl Allowed {
    /// True if `class` may run.
    #[must_use]
    pub fn permits(self, class: Class) -> bool {
        match self {
            Self::All => true,
            Self::Only(c) => c == class,
            Self::Nothing => false,
        }
    }
}

impl Class {
    /// Per-class executable names packaging may install (hard links or copies of the same binary), so each
    /// polkit action can be bound to its own `exec.path` and the binary enforces the same split.
    pub const EXE_NAMES: [(&'static str, Class); 3] = [
        ("hypsicare-helper-drive-read", Class::DriveRead),
        ("hypsicare-helper-drive-selftest", Class::DriveSelftest),
        ("hypsicare-helper-dmi-read", Class::Dmi),
    ];

    /// Directory packaging installs the helper and its per-class links into.
    pub const LIBEXEC_DIR: &'static str = "/usr/libexec/hypsicare";

    /// The installed executable name of this class (the file name the polkit action for it is bound to).
    #[must_use]
    pub fn exe_name(self) -> &'static str {
        Self::EXE_NAMES.iter().find(|(_, c)| *c == self).map_or("hypsicare-helper", |(n, _)| n)
    }

    /// Maps the final component of `/proc/self/exe` to what is permitted.
    #[must_use]
    pub fn from_exe_name(name: &str) -> Allowed {
        if name == "hypsicare-helper" {
            return Allowed::All;
        }
        Self::EXE_NAMES.iter().find(|(n, _)| *n == name).map_or(Allowed::Nothing, |(_, c)| Allowed::Only(*c))
    }
}

/// A `smart-selftest` kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfTestKind {
    /// `smartctl -t short`
    Short,
    /// `smartctl -t long`
    Extended,
    /// `smartctl -X`
    Abort,
}

impl SelfTestKind {
    /// Name as typed on the command line.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Extended => "extended",
            Self::Abort => "abort",
        }
    }
}

/// A syntactically valid privileged request. Devices are not yet checked against the filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `smart-read <dev>`
    SmartRead {
        /// Disk; an NVMe controller name is rejected later by device verification.
        dev: DeviceName,
    },
    /// `smart-selftest <dev> <kind>`
    SmartSelftest {
        /// Disk; an NVMe controller name is rejected later by device verification.
        dev: DeviceName,
        /// Which self-test action.
        kind: SelfTestKind,
    },
    /// `nvme-log <dev>`
    NvmeLog {
        /// NVMe controller or namespace.
        dev: DeviceName,
    },
    /// `dmi-read`
    DmiRead,
}

impl Request {
    /// The verb.
    #[must_use]
    pub fn verb(&self) -> Verb {
        match self {
            Self::SmartRead { .. } => Verb::SmartRead,
            Self::SmartSelftest { .. } => Verb::SmartSelftest,
            Self::NvmeLog { .. } => Verb::NvmeLog,
            Self::DmiRead => Verb::DmiRead,
        }
    }

    /// The device argument, if the verb has one.
    #[must_use]
    pub fn device(&self) -> Option<&DeviceName> {
        match self {
            Self::SmartRead { dev } | Self::SmartSelftest { dev, .. } | Self::NvmeLog { dev } => Some(dev),
            Self::DmiRead => None,
        }
    }
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// `--version`
    Version,
    /// `capabilities`
    Capabilities,
    /// A privileged verb.
    Run(Request),
}

fn token(arg: &OsStr) -> Result<&str, ArgsError> {
    let bytes = arg.as_encoded_bytes();
    if bytes.len() > MAX_ARG_LEN {
        return Err(ArgsError::ArgTooLong);
    }
    if bytes.contains(&0) {
        return Err(ArgsError::ContainsNul);
    }
    arg.to_str().ok_or(ArgsError::NotUtf8)
}

fn dev_arg(s: &str) -> Result<DeviceName, ArgsError> {
    DeviceName::parse(s).map_err(ArgsError::Device)
}

fn expect(verb: &'static str, expected: usize, got: usize) -> Result<(), ArgsError> {
    if expected == got { Ok(()) } else { Err(ArgsError::WrongArgCount { verb, expected, got }) }
}

/// Parses the arguments *after* the program name.
///
/// Everything is checked: total count, per-argument length, NUL bytes, UTF-8, the exact verb spelling, the
/// exact argument count for the verb, and the strict name grammars. Nothing is trimmed or normalised.
///
/// # Errors
/// An [`ArgsError`] naming the first violated rule.
pub fn parse_args<I, S>(args: I) -> Result<Invocation, ArgsError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();
    let Some((verb, rest)) = args.split_first() else {
        return Err(ArgsError::NoVerb);
    };
    if rest.len() > MAX_ARGS {
        return Err(ArgsError::TooManyArgs);
    }
    let verb = token(verb.as_ref())?;
    let rest: Vec<&str> = rest.iter().map(|a| token(a.as_ref())).collect::<Result<_, _>>()?;
    match verb {
        "--version" => expect("--version", 0, rest.len()).map(|()| Invocation::Version),
        "capabilities" => expect("capabilities", 0, rest.len()).map(|()| Invocation::Capabilities),
        "dmi-read" => expect("dmi-read", 0, rest.len()).map(|()| Invocation::Run(Request::DmiRead)),
        "smart-read" => {
            expect("smart-read", 1, rest.len())?;
            let dev = dev_arg(rest[0])?;
            Ok(Invocation::Run(Request::SmartRead { dev }))
        }
        "smart-selftest" => {
            expect("smart-selftest", 2, rest.len())?;
            let dev = dev_arg(rest[0])?;
            let kind = match rest[1] {
                "short" => SelfTestKind::Short,
                "extended" => SelfTestKind::Extended,
                "abort" => SelfTestKind::Abort,
                _ => return Err(ArgsError::BadSelfTestKind),
            };
            Ok(Invocation::Run(Request::SmartSelftest { dev, kind }))
        }
        "nvme-log" => {
            expect("nvme-log", 1, rest.len())?;
            let dev = dev_arg(rest[0])?;
            Ok(Invocation::Run(Request::NvmeLog { dev }))
        }
        _ => Err(ArgsError::UnknownVerb),
    }
}
