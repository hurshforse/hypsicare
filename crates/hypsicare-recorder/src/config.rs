//! Recorder settings: what is recorded, how often, and how a running recorder is reconfigured.
//!
//! [`RecorderConfig`] (from `hypsicare-core`) is what the store persists in `SessionStart`. [`Settings`]
//! adds the daemon-only choices (which collectors run, whether the network monitor is on, event
//! rate limits, polling periods). [`ConfigPatch`] is the payload of the `SetConfig` request.

use crate::error::RecorderError;
use hypsicare_core::{RecorderConfig, Severity};
use serde::{Deserialize, Deserializer, Serialize};
use std::path::Path;
use std::time::Duration;

/// Shortest and longest sampling interval the sampler accepts, in milliseconds.
pub const MIN_INTERVAL_MS: u64 = 250;
/// See [`MIN_INTERVAL_MS`].
pub const MAX_INTERVAL_MS: u64 = 10_000;
/// Checkpoint periods outside this range (seconds) are refused.
pub const CHECKPOINT_RANGE_SECS: std::ops::RangeInclusive<u64> = 1..=3600;

/// A metric collector the recorder can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectorKind {
    /// CPU utilisation, frequency, temperature, throttling, power.
    Cpu,
    /// Memory, swap, zram, PSI.
    Memory,
    /// Board and drive temperatures, fans, voltages (hwmon).
    Hwmon,
    /// Per-device I/O rates and filesystem usage.
    Disk,
    /// Per-interface rates, carrier, speed.
    Net,
    /// GPU utilisation, memory, temperature, power, clocks.
    Gpu,
    /// Process counts (running, blocked, zombie, threads); the full tree is a live-view feature.
    Process,
}

impl CollectorKind {
    /// Every collector.
    pub const ALL: [CollectorKind; 7] = [
        CollectorKind::Cpu,
        CollectorKind::Memory,
        CollectorKind::Hwmon,
        CollectorKind::Disk,
        CollectorKind::Net,
        CollectorKind::Gpu,
        CollectorKind::Process,
    ];

    /// The default set: everything except the process scan (the most expensive collector).
    pub const DEFAULT: [CollectorKind; 6] = [
        CollectorKind::Cpu,
        CollectorKind::Memory,
        CollectorKind::Hwmon,
        CollectorKind::Disk,
        CollectorKind::Net,
        CollectorKind::Gpu,
    ];

    /// Stable lowercase name (the same as the serialized form and the collector's own name).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Hwmon => "hwmon",
            Self::Disk => "disk",
            Self::Net => "net",
            Self::Gpu => "gpu",
            Self::Process => "process",
        }
    }

    /// Parses [`CollectorKind::name`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name().eq_ignore_ascii_case(s.trim()))
    }
}

/// Rate limit for one event source (a token bucket).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EventRate {
    /// Sustained events per second passed through (for each of the two severity classes).
    pub per_sec: f64,
    /// Short bursts up to this many events are passed through unthrottled.
    pub burst: u32,
    /// While events are being suppressed, a summary event is written at most this often (milliseconds).
    pub summary_interval_ms: u64,
}

impl Default for EventRate {
    fn default() -> Self {
        Self { per_sec: 100.0, burst: 400, summary_interval_ms: 5_000 }
    }
}

/// Everything the daemon is configured with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// What the store records and keeps.
    pub recorder: RecorderConfig,
    /// Collectors that run while recording.
    pub collectors: Vec<CollectorKind>,
    /// Run the network monitor (opt-in: it can send one probe per sample to the gateway and resolver).
    pub net_monitor: bool,
    /// Probe the gateway and the first resolver from the network monitor (only with `net_monitor`).
    pub net_monitor_probes: bool,
    /// Event storm handling.
    pub event_rate: EventRate,
    /// Events less severe than this are not recorded unless the classifier tagged them (an `Info`
    /// "link is up" or "started" line is kept when it carries a diagnostic tag).
    #[serde(default = "default_event_min_severity")]
    pub event_min_severity: Severity,
    /// How often service states are polled, in seconds (`0` disables service tracking).
    pub service_poll_secs: u64,
    /// How often the inventory fingerprint is checked, in seconds (`0` disables re-snapshotting; the
    /// snapshot at session start is always taken).
    pub inventory_check_secs: u64,
}

fn default_event_min_severity() -> Severity {
    Severity::Notice
}

/// Parses a severity name (`error`, `warning`, ...) or a syslog number.
#[must_use]
pub fn parse_severity(s: &str) -> Option<Severity> {
    let t = s.trim().to_ascii_lowercase();
    if let Ok(n) = t.parse::<u8>() {
        return Severity::from_syslog(n);
    }
    (0..=7).filter_map(Severity::from_syslog).find(|v| {
        v.name() == t
            || (t == "warn" && *v == Severity::Warning)
            || (t == "crit" && *v == Severity::Critical)
            || (t == "err" && *v == Severity::Error)
    })
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            recorder: RecorderConfig::default(),
            collectors: CollectorKind::DEFAULT.to_vec(),
            net_monitor: false,
            net_monitor_probes: false,
            event_rate: EventRate::default(),
            event_min_severity: default_event_min_severity(),
            service_poll_secs: 15,
            inventory_check_secs: 60,
        }
    }
}

impl Settings {
    /// Checks every value.
    ///
    /// # Errors
    /// A description of the first invalid value.
    pub fn validate(&self) -> Result<(), String> {
        validate_recorder(&self.recorder)?;
        if self.recorder.record_metrics && self.collectors.is_empty() && !self.net_monitor {
            return Err("record_metrics is on but no collector is selected".into());
        }
        if !(self.event_rate.per_sec.is_finite() && self.event_rate.per_sec > 0.0) {
            return Err("event_rate.per_sec must be a positive number".into());
        }
        if self.event_rate.burst == 0 {
            return Err("event_rate.burst must be at least 1".into());
        }
        if self.event_rate.summary_interval_ms < 100 {
            return Err("event_rate.summary_interval_ms must be at least 100".into());
        }
        Ok(())
    }

    /// The sampling interval as a duration.
    #[must_use]
    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.recorder.metrics_interval_ms)
    }

    /// Reads settings from a TOML file; keys that are absent keep their defaults. The keys may be at the top
    /// level or in a `[recorder]` table (see [`Settings::from_toml`]).
    ///
    /// # Errors
    /// [`RecorderError::Config`] if the file cannot be read, parsed or validated.
    pub fn load(path: &Path) -> Result<Self, RecorderError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| RecorderError::Config(format!("cannot read {}: {e}", path.display())))?;
        Self::from_toml(&text).map_err(|e| RecorderError::Config(format!("{}: {e}", path.display())))
    }

    /// Reads the recorder's part of the shared `config.toml` (`<config dir>/config.toml`): only its
    /// `[recorder]` table. Everything else in that file belongs to the application and is ignored.
    ///
    /// # Errors
    /// [`RecorderError::Config`] if the file cannot be read, parsed or validated.
    pub fn load_shared(path: &Path) -> Result<Self, RecorderError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| RecorderError::Config(format!("cannot read {}: {e}", path.display())))?;
        Self::from_shared_toml(&text).map_err(|e| RecorderError::Config(format!("{}: {e}", path.display())))
    }

    /// Parses settings from TOML text: the keys of the `[recorder]` table if there is one, otherwise the
    /// top-level keys (a file given with `--config` may be either form). Unknown keys are errors.
    ///
    /// # Errors
    /// A description of the parse or validation failure.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let doc: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let file: ConfigFile = match doc.get("recorder") {
            Some(toml::Value::Table(t)) => t.clone().try_into().map_err(|e: toml::de::Error| e.to_string())?,
            Some(_) => return Err("`recorder` must be a table".into()),
            None => doc.try_into().map_err(|e: toml::de::Error| e.to_string())?,
        };
        let s = file.into_settings()?;
        s.validate()?;
        Ok(s)
    }

    /// Parses the shared `config.toml`: only its `[recorder]` table counts; without one the defaults apply.
    ///
    /// # Errors
    /// A description of the parse or validation failure.
    pub fn from_shared_toml(text: &str) -> Result<Self, String> {
        let doc: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let file: ConfigFile = match doc.get("recorder") {
            Some(toml::Value::Table(t)) => t.clone().try_into().map_err(|e: toml::de::Error| e.to_string())?,
            Some(_) => return Err("`recorder` must be a table".into()),
            None => ConfigFile::default(),
        };
        let s = file.into_settings()?;
        s.validate()?;
        Ok(s)
    }
}

fn validate_recorder(c: &RecorderConfig) -> Result<(), String> {
    if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&c.metrics_interval_ms) {
        return Err(format!(
            "metrics_interval_ms must be {MIN_INTERVAL_MS}..={MAX_INTERVAL_MS}, got {}",
            c.metrics_interval_ms
        ));
    }
    if !CHECKPOINT_RANGE_SECS.contains(&c.checkpoint_interval_secs) {
        return Err(format!(
            "checkpoint_interval_secs must be {}..={}, got {}",
            CHECKPOINT_RANGE_SECS.start(),
            CHECKPOINT_RANGE_SECS.end(),
            c.checkpoint_interval_secs
        ));
    }
    if c.max_session_bytes == Some(0) || c.max_total_bytes == Some(0) {
        return Err("byte caps must be at least 1 (use no cap by leaving them out)".into());
    }
    if let (Some(s), Some(t)) = (c.max_session_bytes, c.max_total_bytes)
        && s > t
    {
        return Err(format!("max_session_bytes ({s}) is larger than max_total_bytes ({t})"));
    }
    if c.retention_days == Some(0) {
        return Err("retention_days must be at least 1".into());
    }
    Ok(())
}

/// Validates a recorder configuration received from a client.
///
/// # Errors
/// A description of the first invalid value.
pub fn validate_recorder_config(c: &RecorderConfig) -> Result<(), String> {
    validate_recorder(c)
}

/// The `config.toml` layout: every key optional.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ConfigFile {
    interval_ms: Option<u64>,
    checkpoint_secs: Option<u64>,
    record_events: Option<bool>,
    record_metrics: Option<bool>,
    max_session_mib: Option<u64>,
    max_total_mib: Option<u64>,
    retention_days: Option<u32>,
    min_free_mib: Option<u64>,
    collectors: Option<Vec<CollectorKind>>,
    net_monitor: Option<bool>,
    net_monitor_probes: Option<bool>,
    event_min_severity: Option<String>,
    event_rate_per_sec: Option<f64>,
    event_burst: Option<u32>,
    event_summary_interval_ms: Option<u64>,
    service_poll_secs: Option<u64>,
    inventory_check_secs: Option<u64>,
}

const MIB: u64 = 1024 * 1024;

impl ConfigFile {
    fn into_settings(self) -> Result<Settings, String> {
        let mut s = Settings::default();
        if let Some(v) = &self.event_min_severity {
            s.event_min_severity = parse_severity(v).ok_or_else(|| format!("unknown severity {v:?}"))?;
        }
        let r = &mut s.recorder;
        if let Some(v) = self.interval_ms {
            r.metrics_interval_ms = v;
        }
        if let Some(v) = self.checkpoint_secs {
            r.checkpoint_interval_secs = v;
        }
        if let Some(v) = self.record_events {
            r.record_events = v;
        }
        if let Some(v) = self.record_metrics {
            r.record_metrics = v;
        }
        if let Some(v) = self.max_session_mib {
            r.max_session_bytes = Some(v.saturating_mul(MIB));
        }
        if let Some(v) = self.max_total_mib {
            r.max_total_bytes = Some(v.saturating_mul(MIB));
        }
        if let Some(v) = self.retention_days {
            r.retention_days = Some(v);
        }
        if let Some(v) = self.min_free_mib {
            r.min_free_bytes = v.saturating_mul(MIB);
        }
        if let Some(v) = self.collectors {
            s.collectors = v;
        }
        if let Some(v) = self.net_monitor {
            s.net_monitor = v;
        }
        if let Some(v) = self.net_monitor_probes {
            s.net_monitor_probes = v;
        }
        if let Some(v) = self.event_rate_per_sec {
            s.event_rate.per_sec = v;
        }
        if let Some(v) = self.event_burst {
            s.event_rate.burst = v;
        }
        if let Some(v) = self.event_summary_interval_ms {
            s.event_rate.summary_interval_ms = v;
        }
        if let Some(v) = self.service_poll_secs {
            s.service_poll_secs = v;
        }
        if let Some(v) = self.inventory_check_secs {
            s.inventory_check_secs = v;
        }
        Ok(s)
    }
}

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// A partial configuration change (`SetConfig`). Absent fields keep their value; for the byte caps and
/// the retention, `"field": null` removes the limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigPatch {
    /// New sampling interval in milliseconds.
    pub metrics_interval_ms: Option<u64>,
    /// New checkpoint period in seconds.
    pub checkpoint_interval_secs: Option<u64>,
    /// Switch event recording on or off.
    pub record_events: Option<bool>,
    /// Switch metric recording on or off.
    pub record_metrics: Option<bool>,
    /// Replace the collector set.
    pub collectors: Option<Vec<CollectorKind>>,
    /// Per-session cap (`Some(None)` removes it).
    #[serde(deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub max_session_bytes: Option<Option<u64>>,
    /// Store-wide cap (`Some(None)` removes it).
    #[serde(deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<Option<u64>>,
    /// Retention in days (`Some(None)` removes it).
    #[serde(deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<Option<u32>>,
    /// Free space to keep, in bytes.
    pub min_free_bytes: Option<u64>,
}

impl ConfigPatch {
    /// `true` if the patch changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Applies the patch to `settings` and validates the result; returns the names of the fields that
    /// actually changed.
    ///
    /// # Errors
    /// A description of the first invalid value; `settings` is left unchanged then.
    pub fn apply(&self, settings: &mut Settings) -> Result<Vec<&'static str>, String> {
        let mut next = settings.clone();
        let mut changed = Vec::new();
        let r = &mut next.recorder;
        macro_rules! set {
            ($field:ident, $name:literal) => {
                if let Some(v) = &self.$field
                    && r.$field != *v
                {
                    r.$field = v.clone();
                    changed.push($name);
                }
            };
        }
        set!(metrics_interval_ms, "metrics_interval_ms");
        set!(checkpoint_interval_secs, "checkpoint_interval_secs");
        set!(record_events, "record_events");
        set!(record_metrics, "record_metrics");
        set!(max_session_bytes, "max_session_bytes");
        set!(max_total_bytes, "max_total_bytes");
        set!(retention_days, "retention_days");
        set!(min_free_bytes, "min_free_bytes");
        if let Some(c) = &self.collectors {
            let mut c = c.clone();
            c.sort();
            c.dedup();
            let mut cur = next.collectors.clone();
            cur.sort();
            if c != cur {
                next.collectors = c;
                changed.push("collectors");
            }
        }
        next.validate()?;
        *settings = next;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_config_file_is_read_through_its_recorder_table_only() {
        let text = "theme = \"dark\"\n[window]\nwidth = 900\n[recorder]\ninterval_ms = 750\nmax_session_mib = 4\n";
        let s = Settings::from_shared_toml(text).unwrap();
        assert_eq!(s.recorder.metrics_interval_ms, 750);
        assert_eq!(s.recorder.max_session_bytes, Some(4 * MIB));
        // Application keys alone leave the defaults.
        let d = Settings::from_shared_toml("theme = \"dark\"\n").unwrap();
        assert_eq!(d, Settings::default());
        // A typo inside the recorder table is still an error.
        assert!(Settings::from_shared_toml("[recorder]\nintervall_ms = 1\n").is_err());
        assert!(Settings::from_shared_toml("recorder = 3\n").is_err());
        // The same table works in a file given with --config.
        assert_eq!(Settings::from_toml(text).unwrap().recorder.metrics_interval_ms, 750);
    }

    #[test]
    fn defaults_validate() {
        Settings::default().validate().unwrap();
    }

    #[test]
    fn toml_overrides_only_what_it_names() {
        let s = Settings::from_toml("interval_ms = 500\ncollectors = [\"cpu\", \"memory\"]\nmax_session_mib = 8\n")
            .unwrap();
        assert_eq!(s.recorder.metrics_interval_ms, 500);
        assert_eq!(s.recorder.max_session_bytes, Some(8 * MIB));
        assert_eq!(s.recorder.checkpoint_interval_secs, 5);
        assert_eq!(s.collectors, vec![CollectorKind::Cpu, CollectorKind::Memory]);
    }

    #[test]
    fn toml_rejects_unknown_keys_and_bad_values() {
        assert!(Settings::from_toml("intervall_ms = 5").is_err());
        assert!(Settings::from_toml("interval_ms = 5").is_err());
        assert!(Settings::from_toml("interval_ms = \"x\"").is_err());
        assert!(Settings::from_toml("collectors = [\"nope\"]").is_err());
        assert!(Settings::from_toml("max_session_mib = 10\nmax_total_mib = 5").is_err());
    }

    #[test]
    fn patch_reports_changes_and_is_atomic() {
        let mut s = Settings::default();
        let p = ConfigPatch { metrics_interval_ms: Some(500), max_session_bytes: Some(None), ..ConfigPatch::default() };
        assert_eq!(p.apply(&mut s).unwrap(), vec!["metrics_interval_ms", "max_session_bytes"]);
        assert_eq!(s.recorder.metrics_interval_ms, 500);
        assert_eq!(s.recorder.max_session_bytes, None);
        let before = s.clone();
        let bad = ConfigPatch { metrics_interval_ms: Some(1), record_events: Some(false), ..ConfigPatch::default() };
        assert!(bad.apply(&mut s).is_err());
        assert_eq!(s, before, "a rejected patch changes nothing");
        assert!(ConfigPatch::default().apply(&mut s).unwrap().is_empty());
    }

    #[test]
    fn patch_json_distinguishes_absent_from_null() {
        let p: ConfigPatch = serde_json::from_str(r#"{"max_total_bytes": null}"#).unwrap();
        assert_eq!(p.max_total_bytes, Some(None));
        let p: ConfigPatch = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(p.max_total_bytes, None);
        let p: ConfigPatch = serde_json::from_str(r#"{"max_total_bytes": 7}"#).unwrap();
        assert_eq!(p.max_total_bytes, Some(Some(7)));
        let back: ConfigPatch = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn severity_names_parse() {
        assert_eq!(parse_severity("warning"), Some(Severity::Warning));
        assert_eq!(parse_severity("ERR"), Some(Severity::Error));
        assert_eq!(parse_severity("5"), Some(Severity::Notice));
        assert_eq!(parse_severity("loud"), None);
        let s = Settings::from_toml("event_min_severity = \"error\"").unwrap();
        assert_eq!(s.event_min_severity, Severity::Error);
        assert!(Settings::from_toml("event_min_severity = \"loud\"").is_err());
    }

    #[test]
    fn collector_names_round_trip() {
        for k in CollectorKind::ALL {
            assert_eq!(CollectorKind::parse(k.name()), Some(k));
            assert_eq!(serde_json::to_string(&k).unwrap(), format!("\"{}\"", k.name()));
        }
    }
}
