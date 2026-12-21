//! Typed drive health. Every figure is a [`Reading`]; a drive that does not report a field gives
//! `Unavailable(Unsupported)`, never 0.

use super::exit_status::SmartctlExitStatus;
use hypsicare_core::{Missing, Reading};
use serde::{Deserialize, Serialize};

/// Which interface the drive speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DriveProtocol {
    /// ATA/SATA.
    Ata,
    /// NVMe.
    Nvme,
    /// SCSI/SAS (also USB bridges that pass SCSI through).
    Scsi,
    /// Not determined.
    Unknown,
}

/// Where the numbers came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HealthSource {
    /// `smartctl --json`.
    Smartctl {
        /// `smartctl` version as printed (`7.4`), if present in the JSON.
        version: Reading<String>,
    },
    /// `nvme smart-log -o json` (and optionally `nvme id-ctrl -o json`).
    NvmeCli,
    /// Output relayed by `hypsicare-helper` (which wraps one of the above).
    Helper,
}

/// Identity fields (all untrusted text, serial numbers are sensitive).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriveIdentity {
    /// Interface.
    pub protocol: DriveProtocol,
    /// Model name.
    pub model: Reading<String>,
    /// Model family from the smartctl database.
    pub family: Reading<String>,
    /// Serial number (sensitive).
    pub serial: Reading<String>,
    /// Firmware revision.
    pub firmware: Reading<String>,
    /// User capacity in bytes.
    pub capacity_bytes: Reading<u64>,
    /// Rotation rate in RPM; `0` means non-rotating media.
    pub rotation_rpm: Reading<u64>,
    /// Device type string reported by smartctl (`sat`, `nvme`, `scsi`).
    pub device_type: Reading<String>,
}

/// The drive's own overall self-assessment, as reported (not our verdict).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SmartAssessment {
    /// The drive reports its SMART overall-health self-assessment as passed.
    ReportsPassed,
    /// The drive reports a failed (or failing) overall-health self-assessment.
    ReportsFailed,
}

/// Temperature thresholds the drive itself reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemperatureLimits {
    /// NVMe warning composite temperature threshold (`wctemp`), or ATA SCT `limit_max`.
    pub warning_c: Reading<f64>,
    /// NVMe critical composite temperature threshold (`cctemp`).
    pub critical_c: Reading<f64>,
    /// ATA SCT recommended operating maximum (`op_limit_max`).
    pub operating_max_c: Reading<f64>,
    /// ATA SCT recommended operating minimum.
    pub operating_min_c: Reading<f64>,
    /// Lowest temperature seen over the drive's life (ATA SCT / attribute 194).
    pub lifetime_min_c: Reading<f64>,
    /// Highest temperature seen over the drive's life.
    pub lifetime_max_c: Reading<f64>,
}

impl TemperatureLimits {
    /// All limits unavailable for the given reason.
    #[must_use]
    pub fn none(why: &str) -> Self {
        let m = || Reading::Unavailable(Missing::unsupported(why));
        Self {
            warning_c: m(),
            critical_c: m(),
            operating_max_c: m(),
            operating_min_c: m(),
            lifetime_min_c: m(),
            lifetime_max_c: m(),
        }
    }
}

/// Wear indicators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WearInfo {
    /// NVMe `percentage_used` (may exceed 100; the drive's own estimate of endurance consumed).
    pub percentage_used: Reading<f64>,
    /// NVMe `available_spare` percent.
    pub available_spare_pct: Reading<f64>,
    /// NVMe `available_spare_threshold` percent.
    pub spare_threshold_pct: Reading<f64>,
    /// ATA SSD life remaining percent from a wear attribute (e.g. 177 / 231 / 233 normalised value).
    pub ata_life_remaining_pct: Reading<f64>,
    /// Name of the ATA attribute `ata_life_remaining_pct` was taken from.
    pub ata_wear_attribute: Reading<String>,
    /// Total bytes written over the drive's life, where the drive reports it.
    pub bytes_written: Reading<u64>,
    /// Total bytes read over the drive's life, where the drive reports it.
    pub bytes_read: Reading<u64>,
}

/// NVMe `critical_warning` bits (NVMe base spec, SMART/Health log byte 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CriticalWarningBit {
    /// Bit 0: available spare below threshold.
    SpareBelowThreshold,
    /// Bit 1: temperature above an over- or under-temperature threshold.
    TemperatureThreshold,
    /// Bit 2: NVM subsystem reliability degraded (media/internal errors).
    ReliabilityDegraded,
    /// Bit 3: media placed in read-only mode.
    ReadOnlyMode,
    /// Bit 4: volatile memory backup device failed.
    VolatileBackupFailed,
    /// Bit 5: persistent memory region read-only or unreliable.
    PersistentMemoryRegion,
}

impl CriticalWarningBit {
    /// Decodes a `critical_warning` byte into the bits that are set (undefined bits 6-7 are ignored).
    #[must_use]
    pub fn decode(byte: u8) -> Vec<Self> {
        const ALL: [CriticalWarningBit; 6] = [
            CriticalWarningBit::SpareBelowThreshold,
            CriticalWarningBit::TemperatureThreshold,
            CriticalWarningBit::ReliabilityDegraded,
            CriticalWarningBit::ReadOnlyMode,
            CriticalWarningBit::VolatileBackupFailed,
            CriticalWarningBit::PersistentMemoryRegion,
        ];
        ALL.iter().enumerate().filter(|(i, _)| byte & (1 << i) != 0).map(|(_, b)| *b).collect()
    }

    /// Plain description of what the drive is signalling.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::SpareBelowThreshold => "available spare capacity is below the drive's threshold",
            Self::TemperatureThreshold => "temperature crossed a drive-defined over/under-temperature threshold",
            Self::ReliabilityDegraded => "the drive reports degraded reliability (media or internal errors)",
            Self::ReadOnlyMode => "the drive has switched its media to read-only mode",
            Self::VolatileBackupFailed => "the volatile memory backup device reports a failure",
            Self::PersistentMemoryRegion => "the persistent memory region is read-only or unreliable",
        }
    }
}

/// The NVMe SMART / Health Information log, every field the tools print.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NvmeSmartLog {
    /// Raw `critical_warning` byte.
    pub critical_warning: Reading<u8>,
    /// Composite temperature in degrees Celsius (converted from Kelvin when the tool prints Kelvin).
    pub temperature_c: Reading<f64>,
    /// Available spare, percent.
    pub available_spare: Reading<f64>,
    /// Available spare threshold, percent.
    pub available_spare_threshold: Reading<f64>,
    /// Percentage used (endurance estimate), may exceed 100.
    pub percentage_used: Reading<f64>,
    /// Endurance group critical warning summary.
    pub endurance_group_critical_warning: Reading<u64>,
    /// Data units read (1 unit = 1000 x 512 bytes).
    pub data_units_read: Reading<u64>,
    /// Data units written.
    pub data_units_written: Reading<u64>,
    /// Host read commands.
    pub host_reads: Reading<u64>,
    /// Host write commands.
    pub host_writes: Reading<u64>,
    /// Controller busy time, minutes.
    pub controller_busy_time_min: Reading<u64>,
    /// Power cycles.
    pub power_cycles: Reading<u64>,
    /// Power-on hours.
    pub power_on_hours: Reading<u64>,
    /// Unsafe shutdowns.
    pub unsafe_shutdowns: Reading<u64>,
    /// Media and data integrity errors.
    pub media_errors: Reading<u64>,
    /// Number of error information log entries.
    pub num_err_log_entries: Reading<u64>,
    /// Minutes spent above the warning composite temperature.
    pub warning_temp_time_min: Reading<u64>,
    /// Minutes spent above the critical composite temperature.
    pub critical_comp_time_min: Reading<u64>,
    /// Temperature sensors 1..8 in Celsius (only the ones the drive reports).
    pub temperature_sensors_c: Vec<(u8, Reading<f64>)>,
    /// Thermal management temperature 1 transition count.
    pub thm_temp1_trans_count: Reading<u64>,
    /// Thermal management temperature 2 transition count.
    pub thm_temp2_trans_count: Reading<u64>,
    /// Total time in thermal management temperature 1 state, seconds.
    pub thm_temp1_total_time_s: Reading<u64>,
    /// Total time in thermal management temperature 2 state, seconds.
    pub thm_temp2_total_time_s: Reading<u64>,
}

/// Selected `nvme id-ctrl` fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NvmeIdCtrl {
    /// Model number.
    pub model: Reading<String>,
    /// Serial number (sensitive).
    pub serial: Reading<String>,
    /// Firmware revision.
    pub firmware: Reading<String>,
    /// Warning composite temperature threshold in Celsius (`wctemp`, Kelvin on the wire).
    pub warning_temp_c: Reading<f64>,
    /// Critical composite temperature threshold in Celsius (`cctemp`).
    pub critical_temp_c: Reading<f64>,
    /// Total NVM capacity in bytes (`tnvmcap`).
    pub total_capacity_bytes: Reading<u64>,
    /// Number of namespaces (`nn`).
    pub namespaces: Reading<u64>,
    /// Optional admin command support word (`oacs`); bit 4 = device self-test.
    pub oacs: Reading<u64>,
}

/// One ATA SMART attribute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtaAttribute {
    /// Attribute id.
    pub id: u8,
    /// Name as printed by smartctl.
    pub name: String,
    /// Normalised current value.
    pub value: Reading<u64>,
    /// Normalised worst value.
    pub worst: Reading<u64>,
    /// Failure threshold.
    pub threshold: Reading<u64>,
    /// When the attribute failed: `Some("FAILING_NOW")`, `Some("In_the_past")`, or `None` if never.
    pub when_failed: Option<String>,
    /// Pre-failure (as opposed to old-age) attribute.
    pub prefailure: Reading<bool>,
    /// Raw value (48-bit).
    pub raw_value: Reading<u64>,
    /// Raw value as formatted by smartctl.
    pub raw_string: Reading<String>,
}

/// Result classification of one self-test log entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SelfTestResult {
    /// Completed without error.
    Passed,
    /// Aborted or interrupted (by the host, a reset, a sanitize); says nothing about the media.
    Aborted(String),
    /// Completed with a failure reported by the drive.
    Failed(String),
    /// Still running.
    InProgress,
    /// Status not recognised.
    Unknown(String),
}

/// What kind of test a log entry or progress report refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SelfTestKind {
    /// Short self-test (about two minutes on ATA).
    Short,
    /// Extended / long self-test (reads the whole surface; can take hours).
    Extended,
    /// Abort a running self-test.
    Abort,
    /// Conveyance or selective or vendor-specific test.
    Other,
}

/// One entry of the self-test log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfTestEntry {
    /// Test kind.
    pub kind: SelfTestKind,
    /// Kind as printed (`Short offline`, `Extended`, ...).
    pub kind_text: String,
    /// Outcome.
    pub result: SelfTestResult,
    /// Drive's power-on hours when the test ran, where reported.
    pub lifetime_hours: Reading<u64>,
    /// LBA of the first error, if the test failed and reported one.
    pub failing_lba: Reading<u64>,
}

/// State of a self-test that may be running right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelfTestState {
    /// No self-test running.
    Idle,
    /// A self-test is running.
    InProgress {
        /// Percent of the test still to do (0..=100).
        remaining_percent: u8,
        /// Which test, if the drive says.
        kind: Option<SelfTestKind>,
    },
}

/// Self-test information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfTestInfo {
    /// Whether a test is running now.
    pub state: Reading<SelfTestState>,
    /// Estimated minutes for a short test (ATA `polling_minutes`).
    pub short_minutes: Reading<u64>,
    /// Estimated minutes for an extended test.
    pub extended_minutes: Reading<u64>,
    /// Log history, newest first as printed by the tool.
    pub history: Reading<Vec<SelfTestEntry>>,
}

/// Everything known about one drive's health.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriveHealth {
    /// Kernel name this was read for (`sda`, `nvme0n1`), when known.
    pub device: Option<String>,
    /// Source of the data.
    pub source: HealthSource,
    /// Identity.
    pub identity: DriveIdentity,
    /// The drive's own overall health self-assessment.
    pub assessment: Reading<SmartAssessment>,
    /// Current temperature, Celsius.
    pub temperature_c: Reading<f64>,
    /// Drive-reported temperature limits.
    pub temperature_limits: TemperatureLimits,
    /// Power-on hours.
    pub power_on_hours: Reading<u64>,
    /// Power cycle count.
    pub power_cycles: Reading<u64>,
    /// Unsafe shutdown / unexpected power loss count.
    pub unsafe_shutdowns: Reading<u64>,
    /// Wear indicators.
    pub wear: WearInfo,
    /// NVMe media and data integrity errors.
    pub media_errors: Reading<u64>,
    /// ATA reallocated sector count (attribute 5).
    pub reallocated_sectors: Reading<u64>,
    /// ATA current pending sector count (attribute 197).
    pub pending_sectors: Reading<u64>,
    /// ATA offline uncorrectable sector count (attribute 198).
    pub offline_uncorrectable: Reading<u64>,
    /// ATA UDMA CRC error count (attribute 199): cable/connector/controller link errors.
    pub crc_errors: Reading<u64>,
    /// Error-log entry count (ATA summary error count, or NVMe `num_err_log_entries`).
    pub error_log_count: Reading<u64>,
    /// NVMe critical warning byte.
    pub critical_warning: Reading<u8>,
    /// Self-test state and history.
    pub self_tests: SelfTestInfo,
    /// Full ATA attribute table.
    pub ata_attributes: Reading<Vec<AtaAttribute>>,
    /// Full NVMe SMART log.
    pub nvme_log: Reading<NvmeSmartLog>,
    /// `nvme id-ctrl` fields when available.
    pub nvme_id_ctrl: Reading<NvmeIdCtrl>,
    /// Decoded smartctl exit status, if the tool printed one.
    pub tool_status: Option<SmartctlExitStatus>,
    /// Tool messages (untrusted text), e.g. smartctl `messages[].string`.
    pub messages: Vec<String>,
    /// Fields that were present but malformed (`attribute table entry 3: missing id`).
    pub parse_warnings: Vec<String>,
}

impl DriveHealth {
    /// The decoded NVMe critical-warning bits, when the byte is known.
    #[must_use]
    pub fn critical_warning_bits(&self) -> Reading<Vec<CriticalWarningBit>> {
        self.critical_warning.as_ref().map(|b| CriticalWarningBit::decode(*b))
    }

    /// Finds an ATA attribute by id.
    #[must_use]
    pub fn attribute(&self, id: u8) -> Option<&AtaAttribute> {
        self.ata_attributes.value()?.iter().find(|a| a.id == id)
    }
}

impl DriveHealth {
    /// A record in which every figure is `Unavailable(Unsupported)` ("the source did not report it").
    /// Parsers start from this and fill in what the tool printed.
    #[must_use]
    pub fn unreported(source: HealthSource, protocol: DriveProtocol) -> Self {
        let u = |what: &str| Missing::unsupported(format!("not reported: {what}"));
        Self {
            device: None,
            source,
            identity: DriveIdentity {
                protocol,
                model: Reading::Unavailable(u("model")),
                family: Reading::Unavailable(u("model family")),
                serial: Reading::Unavailable(u("serial number")),
                firmware: Reading::Unavailable(u("firmware")),
                capacity_bytes: Reading::Unavailable(u("capacity")),
                rotation_rpm: Reading::Unavailable(u("rotation rate")),
                device_type: Reading::Unavailable(u("device type")),
            },
            assessment: Reading::Unavailable(u("overall health self-assessment")),
            temperature_c: Reading::Unavailable(u("temperature")),
            temperature_limits: TemperatureLimits::none("temperature limits"),
            power_on_hours: Reading::Unavailable(u("power-on hours")),
            power_cycles: Reading::Unavailable(u("power cycles")),
            unsafe_shutdowns: Reading::Unavailable(u("unsafe shutdowns")),
            wear: WearInfo {
                percentage_used: Reading::Unavailable(u("percentage used")),
                available_spare_pct: Reading::Unavailable(u("available spare")),
                spare_threshold_pct: Reading::Unavailable(u("spare threshold")),
                ata_life_remaining_pct: Reading::Unavailable(u("SSD life remaining attribute")),
                ata_wear_attribute: Reading::Unavailable(u("SSD wear attribute")),
                bytes_written: Reading::Unavailable(u("bytes written")),
                bytes_read: Reading::Unavailable(u("bytes read")),
            },
            media_errors: Reading::Unavailable(u("media errors")),
            reallocated_sectors: Reading::Unavailable(u("reallocated sectors")),
            pending_sectors: Reading::Unavailable(u("pending sectors")),
            offline_uncorrectable: Reading::Unavailable(u("offline uncorrectable sectors")),
            crc_errors: Reading::Unavailable(u("interface CRC errors")),
            error_log_count: Reading::Unavailable(u("error log")),
            critical_warning: Reading::Unavailable(u("critical warning")),
            self_tests: SelfTestInfo {
                state: Reading::Unavailable(u("self-test status")),
                short_minutes: Reading::Unavailable(u("short self-test duration")),
                extended_minutes: Reading::Unavailable(u("extended self-test duration")),
                history: Reading::Unavailable(u("self-test log")),
            },
            ata_attributes: Reading::Unavailable(u("ATA attribute table")),
            nvme_log: Reading::Unavailable(u("NVMe SMART log")),
            nvme_id_ctrl: Reading::Unavailable(u("NVMe identify controller")),
            tool_status: None,
            messages: Vec::new(),
            parse_warnings: Vec::new(),
        }
    }
}

/// Metric ids and units published for a drive's health by [`health_samples`].
const HEALTH_METRICS: [(&str, hypsicare_core::Unit, &str); 11] = [
    ("temp", hypsicare_core::Unit::Celsius, "Drive temperature"),
    ("power_on_hours", hypsicare_core::Unit::Count, "Power-on hours"),
    ("power_cycles", hypsicare_core::Unit::Count, "Power cycles"),
    ("unsafe_shutdowns", hypsicare_core::Unit::Count, "Unsafe shutdowns"),
    ("pending_sectors", hypsicare_core::Unit::Count, "Pending sectors"),
    ("reallocated_sectors", hypsicare_core::Unit::Count, "Reallocated sectors"),
    ("offline_uncorrectable", hypsicare_core::Unit::Count, "Offline uncorrectable sectors"),
    ("crc_errors", hypsicare_core::Unit::Count, "Interface CRC errors"),
    ("media_errors", hypsicare_core::Unit::Count, "Media and data integrity errors"),
    ("percentage_used", hypsicare_core::Unit::Percent, "Endurance used"),
    ("available_spare", hypsicare_core::Unit::Percent, "Available spare"),
];

/// Metric descriptors for [`health_samples`] of drive `dev` (`disk.<dev>.smart.<name>`).
#[must_use]
pub fn health_metric_descs(dev: &str) -> Vec<hypsicare_core::MetricDesc> {
    let seg = hypsicare_core::MetricId::block_segment(dev);
    HEALTH_METRICS
        .iter()
        .map(|(name, unit, label)| hypsicare_core::MetricDesc {
            id: hypsicare_core::MetricId::from_parts(&["disk", &seg, "smart", name]),
            unit: *unit,
            label: format!("{dev} {label}"),
            source: "smartctl / nvme-cli".to_string(),
            mapping_confidence: hypsicare_core::Confidence::Verified,
        })
        .collect()
}

/// Turns a health record into recorder samples. Missing values stay missing (never 0).
#[must_use]
pub fn health_samples(dev: &str, h: &DriveHealth, ts: hypsicare_core::Timestamp) -> Vec<hypsicare_core::Sample> {
    let seg = hypsicare_core::MetricId::block_segment(dev);
    let n = |r: &Reading<u64>| r.clone().map(|v| v as f64);
    let values: [Reading<f64>; 11] = [
        h.temperature_c.clone(),
        n(&h.power_on_hours),
        n(&h.power_cycles),
        n(&h.unsafe_shutdowns),
        n(&h.pending_sectors),
        n(&h.reallocated_sectors),
        n(&h.offline_uncorrectable),
        n(&h.crc_errors),
        n(&h.media_errors),
        h.wear.percentage_used.clone(),
        h.wear.available_spare_pct.clone(),
    ];
    HEALTH_METRICS
        .iter()
        .zip(values)
        .map(|((name, _, _), v)| {
            hypsicare_core::Sample::new(
                ts,
                hypsicare_core::MetricId::from_parts(&["disk", &seg, "smart", name]),
                v.and_then(Reading::finite),
            )
        })
        .collect()
}
