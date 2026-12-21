//! Request validation against the filesystem and construction of the exact command to run.
//!
//! The only attacker-derived text that can appear in a [`CommandPlan`] is a validated [`DeviceName`]
//! (as `/dev/<name>`) Everything else is a constant in this file.
//! No shell is involved: the plan is an absolute program path plus an argv vector.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::args::{Request, SelfTestKind};
use crate::error::HelperError;
use crate::probe::{DeviceProbe, Purpose, VerifiedDevice, verify_device};

/// The only directories tools are looked up in. `PATH` is never consulted.
pub const TOOL_DIRS: [&str; 4] = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"];

/// The complete environment of every child process.
pub const FIXED_ENV: [(&str, &str); 2] = [("LC_ALL", "C"), ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")];

/// The external tools the helper may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    /// `smartctl`
    Smartctl,
    /// `nvme` (nvme-cli)
    Nvme,
    /// `dmidecode`
    Dmidecode,
}

impl Tool {
    /// Every tool.
    pub const ALL: [Tool; 3] = [Tool::Smartctl, Tool::Nvme, Tool::Dmidecode];

    /// File name looked up in [`TOOL_DIRS`].
    #[must_use]
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::Smartctl => "smartctl",
            Self::Nvme => "nvme",
            Self::Dmidecode => "dmidecode",
        }
    }
}

/// Finds a tool's absolute path.
pub trait ToolLocator {
    /// Absolute path of a trusted executable, or `None`.
    fn locate(&self, tool: Tool) -> Option<PathBuf>;
}

/// Looks tools up in a fixed list of directories. A candidate must be a regular file (after following
/// symlinks, as distributions do), executable, not group/world-writable and (when `require_root_owner`) owned by uid 0.
#[derive(Debug, Clone)]
pub struct SystemTools {
    dirs: Vec<PathBuf>,
    require_root_owner: bool,
}

impl SystemTools {
    /// The production configuration: [`TOOL_DIRS`], root-owned executables only.
    #[must_use]
    pub fn system() -> Self {
        Self { dirs: TOOL_DIRS.iter().map(PathBuf::from).collect(), require_root_owner: true }
    }

    /// Custom directories without the ownership requirement (fixture trees in tests).
    #[must_use]
    pub fn in_dirs(dirs: Vec<PathBuf>) -> Self {
        Self { dirs, require_root_owner: false }
    }

    fn trusted(&self, path: &Path) -> bool {
        let Ok(m) = std::fs::metadata(path) else { return false };
        m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o022 == 0 && (!self.require_root_owner || m.uid() == 0)
    }
}

impl ToolLocator for SystemTools {
    fn locate(&self, tool: Tool) -> Option<PathBuf> {
        self.dirs.iter().map(|d| d.join(tool.binary_name())).find(|p| self.trusted(p))
    }
}

/// A request whose device (if any) has been verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedRequest {
    request: Request,
    device: Option<VerifiedDevice>,
}

impl ValidatedRequest {
    /// The original typed request.
    #[must_use]
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Verifies the device again, immediately before the tool is spawned, and fails if anything changed:
    /// name, path, node kind or device number (so a consistent swap of sysfs and `/dev` to another device is caught too).
    ///
    /// # Errors
    /// [`HelperError::Device`] if the device no longer verifies, or verifies as something different
    /// ([`crate::error::ProbeError::DeviceChanged`]).
    pub fn reverify(&self, probe: &dyn DeviceProbe) -> Result<(), HelperError> {
        let again = validate_request(self.request.clone(), probe)?;
        if again == *self { Ok(()) } else { Err(HelperError::Device(crate::error::ProbeError::DeviceChanged)) }
    }

    /// The verified device, for verbs that take one.
    #[must_use]
    pub fn device(&self) -> Option<&VerifiedDevice> {
        self.device.as_ref()
    }
}

/// Checks the request's device (if any) against `probe`.
///
/// # Errors
/// [`HelperError::Device`] if verification fails.
pub fn validate_request(request: Request, probe: &dyn DeviceProbe) -> Result<ValidatedRequest, HelperError> {
    let purpose = match request {
        Request::SmartRead { .. } | Request::SmartSelftest { .. } => Some(Purpose::Smart),
        Request::NvmeLog { .. } => Some(Purpose::NvmeLog),
        Request::DmiRead => None,
    };
    let device = match (purpose, request.device()) {
        (Some(p), Some(name)) => Some(verify_device(probe, name, p)?),
        _ => None,
    };
    Ok(ValidatedRequest { request, device })
}

/// Everything needed to run one child: no shell, absolute program, explicit argv (without argv[0]), exact environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPlan {
    /// Which tool.
    pub tool: Tool,
    /// Absolute path to execute.
    pub program: PathBuf,
    /// Arguments after the program name.
    pub argv: Vec<String>,
    /// The complete child environment (the parent's is cleared).
    pub env: Vec<(String, String)>,
    /// Kill the child after this long.
    pub timeout: Duration,
    /// Kill the child if stdout or stderr exceeds this many bytes.
    pub max_output: usize,
    /// What the tool's stdout is: JSON to embed, or text.
    pub output: OutputKind,
}

/// How a tool's stdout is represented in the envelope's `data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    /// The tool prints one JSON document; `data` is that document.
    Json,
    /// `data` is the stdout text as a string.
    Text,
}

const MIB: usize = 1024 * 1024;

/// Builds the command for a validated request.
///
/// # Errors
/// [`HelperError::ToolMissing`] if the tool is not in the allow-listed directories;
/// [`HelperError::Internal`] if a verb that needs a device has none (cannot happen via [`validate_request`]).
pub fn plan_command(v: &ValidatedRequest, tools: &dyn ToolLocator) -> Result<CommandPlan, HelperError> {
    let env: Vec<(String, String)> = FIXED_ENV.iter().map(|(k, val)| ((*k).to_string(), (*val).to_string())).collect();
    let dev_path = || -> Result<String, HelperError> {
        v.device.as_ref().map(|d| d.path.clone()).ok_or_else(|| HelperError::Internal("device missing".to_string()))
    };
    let (tool, argv, timeout, max_output, output): (Tool, Vec<String>, u64, usize, OutputKind) = match &v.request {
        Request::SmartRead { .. } => (
            Tool::Smartctl,
            ["--json", "-a", "-n", "standby"].iter().map(|s| (*s).to_string()).chain([dev_path()?]).collect(),
            60,
            4 * MIB,
            OutputKind::Json,
        ),
        Request::SmartSelftest { kind, .. } => {
            let mut a = vec!["--json".to_string()];
            match kind {
                SelfTestKind::Short => a.extend(["-t".to_string(), "short".to_string()]),
                SelfTestKind::Extended => a.extend(["-t".to_string(), "long".to_string()]),
                SelfTestKind::Abort => a.push("-X".to_string()),
            }
            a.push(dev_path()?);
            (Tool::Smartctl, a, 30, MIB, OutputKind::Json)
        }
        Request::NvmeLog { .. } => (
            Tool::Nvme,
            vec!["smart-log".to_string(), dev_path()?, "-o".to_string(), "json".to_string()],
            30,
            MIB,
            OutputKind::Json,
        ),
        Request::DmiRead => {
            (Tool::Dmidecode, vec!["-t".to_string(), "memory".to_string()], 20, 4 * MIB, OutputKind::Text)
        }
    };
    let program = tools.locate(tool).ok_or(HelperError::ToolMissing(tool.binary_name()))?;
    Ok(CommandPlan { tool, program, argv, env, timeout: Duration::from_secs(timeout), max_output, output })
}
