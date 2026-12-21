//! Drive health: `smartctl --json` and `nvme-cli` parsing into [`DriveHealth`], the unprivileged-first
//! access model with the helper fallback, self-tests, and evidence-framed findings.

pub mod access;
pub mod exit_status;
pub mod health;
pub mod nvme;
pub mod rules;
pub mod selftest;
pub mod smartctl;

pub use access::{HealthReader, HealthReport, HelperInvocation, ToolAttempt, parse_helper_output};
pub use exit_status::{SmartctlExitFlag, SmartctlExitStatus};
pub use health::{
    AtaAttribute, CriticalWarningBit, DriveHealth, DriveIdentity, DriveProtocol, HealthSource, NvmeIdCtrl,
    NvmeSmartLog, SelfTestEntry, SelfTestInfo, SelfTestKind, SelfTestResult, SelfTestState, SmartAssessment,
    TemperatureLimits, WearInfo, health_metric_descs, health_samples,
};
pub use nvme::{
    NvmeHwmonTemps, nvme_controller_of, nvme_controllers_of, parse_nvme_id_ctrl, parse_nvme_smart_log, read_nvme_hwmon,
};
pub use rules::{FindingContext, assess_drive};
pub use selftest::{SelfTestRequest, SelfTestRequestError, parse_selftest_progress, poll_selftest};
pub use smartctl::parse_smartctl_json;
