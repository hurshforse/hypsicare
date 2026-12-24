//! The editable form of the recorder settings and its validation.
//!
//! The form keeps what the user typed as text, so a half-typed or wrong value stays visible with its error
//! next to it. [`RecorderForm::parse`] turns a valid form into the [`DaemonSettings`] the recorder uses; the
//! limits come from `hypsicare-recorder` itself, so what the form accepts the recorder accepts.

use crate::services::recorder::{CollectorKind, ConfigPatch, DaemonSettings};
use hypsicare_core::Severity;
use hypsicare_recorder::cli::parse_duration_ms;
use hypsicare_recorder::config::{CHECKPOINT_RANGE_SECS, MAX_INTERVAL_MS, MIN_INTERVAL_MS};
use std::collections::{BTreeMap, BTreeSet};

const MIB: u64 = 1024 * 1024;

/// The severities offered for the event filter (the recorder accepts all eight; the lower ones only add
/// noise).
pub(super) const EVENT_SEVERITIES: [Severity; 4] =
    [Severity::Error, Severity::Warning, Severity::Notice, Severity::Info];

/// A field that can carry an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Field {
    /// Sampling interval.
    Interval,
    /// Checkpoint period.
    Checkpoint,
    /// Per-session size cap.
    SessionCap,
    /// Total size cap.
    TotalCap,
    /// Retention.
    Retention,
    /// Free space to keep.
    MinFree,
    /// Collector selection.
    Collectors,
}

/// What is wrong with a form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FormErrors {
    /// Per field.
    pub fields: BTreeMap<Field, String>,
    /// Not tied to one field.
    pub general: Option<String>,
}

impl FormErrors {
    /// The message of `f`.
    pub(super) fn of(&self, f: Field) -> Option<&str> {
        self.fields.get(&f).map(String::as_str)
    }

    /// How many things are wrong.
    pub(super) fn count(&self) -> usize {
        self.fields.len() + usize::from(self.general.is_some())
    }
}

/// The recorder form: text for numbers, booleans and sets for the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecorderForm {
    pub interval: String,
    pub checkpoint_secs: String,
    pub session_cap_mib: String,
    pub total_cap_mib: String,
    pub retention_days: String,
    pub min_free_mib: String,
    pub record_events: bool,
    pub record_metrics: bool,
    pub collectors: BTreeSet<CollectorKind>,
    pub net_monitor: bool,
    pub net_probes: bool,
    pub event_min_severity: Severity,
}

fn mib(bytes: u64) -> String {
    bytes.div_ceil(MIB).to_string()
}

impl RecorderForm {
    /// The form showing `s`.
    pub(super) fn from_settings(s: &DaemonSettings) -> Self {
        let r = &s.recorder;
        Self {
            interval: r.metrics_interval_ms.to_string(),
            checkpoint_secs: r.checkpoint_interval_secs.to_string(),
            session_cap_mib: r.max_session_bytes.map_or_else(String::new, mib),
            total_cap_mib: r.max_total_bytes.map_or_else(String::new, mib),
            retention_days: r.retention_days.map_or_else(String::new, |d| d.to_string()),
            min_free_mib: mib(r.min_free_bytes),
            record_events: r.record_events,
            record_metrics: r.record_metrics,
            collectors: s.collectors.iter().copied().collect(),
            net_monitor: s.net_monitor,
            net_probes: s.net_monitor_probes,
            event_min_severity: s.event_min_severity,
        }
    }

    /// Does the form differ from `saved` in meaning? `2s` for a saved 2000 ms is not an edit, and neither is
    /// a probe box left ticked while the network monitor is off. A form that does not parse counts as edited.
    pub(super) fn is_edited(&self, saved: &DaemonSettings) -> bool {
        let shown = Self::from_settings(saved);
        // first: an untouched form is never edited, even where it cannot express `saved` exactly
        *self != shown && self.parse(saved).map_or(true, |s| Self::from_settings(&s) != shown)
    }

    /// Validates the form and builds the settings, keeping every value the form does not edit from `base`
    /// (event rate limits, poll periods).
    ///
    /// # Errors
    /// Every problem found, per field.
    pub(super) fn parse(&self, base: &DaemonSettings) -> Result<DaemonSettings, FormErrors> {
        let mut errs = FormErrors::default();
        let mut s = base.clone();

        let interval = match parse_duration_ms(&self.interval) {
            Ok(v) if (MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&v) => Some(v),
            Ok(_) => {
                errs.fields.insert(
                    Field::Interval,
                    format!("Use {MIN_INTERVAL_MS} ms to {MAX_INTERVAL_MS} ms (for example 1000, 500ms or 2s)."),
                );
                None
            }
            Err(_) => {
                errs.fields.insert(Field::Interval, "Enter a duration such as 1000, 500ms or 2s.".to_string());
                None
            }
        };
        let checkpoint = match self.checkpoint_secs.trim().parse::<u64>() {
            Ok(v) if CHECKPOINT_RANGE_SECS.contains(&v) => Some(v),
            _ => {
                errs.fields.insert(
                    Field::Checkpoint,
                    format!(
                        "Enter whole seconds from {} to {}.",
                        CHECKPOINT_RANGE_SECS.start(),
                        CHECKPOINT_RANGE_SECS.end()
                    ),
                );
                None
            }
        };
        let mut cap = |field: Field, text: &str, what: &str| -> Option<u64> {
            match text.trim().parse::<u64>().ok().filter(|v| *v >= 1) {
                Some(v) => match v.checked_mul(MIB) {
                    Some(b) => Some(b),
                    None => {
                        errs.fields.insert(field, "That size is too large.".to_string());
                        None
                    }
                },
                None => {
                    errs.fields.insert(field, format!("Enter the {what} in MiB, at least 1. It cannot be left empty."));
                    None
                }
            }
        };
        let session = cap(Field::SessionCap, &self.session_cap_mib, "size limit of one recording");
        let total = cap(Field::TotalCap, &self.total_cap_mib, "size limit of all recordings");
        if let (Some(a), Some(b)) = (session, total)
            && a > b
        {
            errs.fields.insert(
                Field::SessionCap,
                "One recording cannot be allowed more than all recordings together.".to_string(),
            );
        }
        let retention = match self.retention_days.trim().parse::<u32>() {
            Ok(v) if v >= 1 => Some(v),
            _ => {
                errs.fields.insert(Field::Retention, "Enter whole days, at least 1.".to_string());
                None
            }
        };
        let min_free = match self.min_free_mib.trim().parse::<u64>().ok().and_then(|v| v.checked_mul(MIB)) {
            Some(b) => Some(b),
            None => {
                errs.fields.insert(Field::MinFree, "Enter a size in MiB (0 keeps no reserve).".to_string());
                None
            }
        };
        if self.record_metrics && self.collectors.is_empty() && !self.net_monitor {
            errs.fields.insert(
                Field::Collectors,
                "Metrics are recorded but no collector is selected. Select one or switch metric recording off."
                    .to_string(),
            );
        }
        if !errs.fields.is_empty() {
            return Err(errs);
        }
        if let (Some(i), Some(c), Some(sc), Some(t), Some(r), Some(m)) =
            (interval, checkpoint, session, total, retention, min_free)
        {
            s.recorder.metrics_interval_ms = i;
            s.recorder.checkpoint_interval_secs = c;
            s.recorder.max_session_bytes = Some(sc);
            s.recorder.max_total_bytes = Some(t);
            s.recorder.retention_days = Some(r);
            s.recorder.min_free_bytes = m;
        }
        s.recorder.record_events = self.record_events;
        s.recorder.record_metrics = self.record_metrics;
        s.collectors = CollectorKind::ALL.into_iter().filter(|k| self.collectors.contains(k)).collect();
        s.net_monitor = self.net_monitor;
        s.net_monitor_probes = self.net_monitor && self.net_probes;
        s.event_min_severity = self.event_min_severity;
        match s.validate() {
            Ok(()) => Ok(s),
            Err(e) => {
                errs.general = Some(e);
                Err(errs)
            }
        }
    }
}

/// The live change that carries `new` to a running recorder, and the settings it cannot carry (they are
/// read when the recorder process starts).
pub(super) fn live_patch(running: &DaemonSettings, new: &DaemonSettings) -> (ConfigPatch, Vec<&'static str>) {
    let (a, b) = (&running.recorder, &new.recorder);
    let patch = ConfigPatch {
        metrics_interval_ms: (a.metrics_interval_ms != b.metrics_interval_ms).then_some(b.metrics_interval_ms),
        checkpoint_interval_secs: (a.checkpoint_interval_secs != b.checkpoint_interval_secs)
            .then_some(b.checkpoint_interval_secs),
        record_events: (a.record_events != b.record_events).then_some(b.record_events),
        record_metrics: (a.record_metrics != b.record_metrics).then_some(b.record_metrics),
        collectors: (running.collectors != new.collectors).then(|| new.collectors.clone()),
        max_session_bytes: (a.max_session_bytes != b.max_session_bytes).then_some(b.max_session_bytes),
        max_total_bytes: (a.max_total_bytes != b.max_total_bytes).then_some(b.max_total_bytes),
        retention_days: (a.retention_days != b.retention_days).then_some(b.retention_days),
        min_free_bytes: (a.min_free_bytes != b.min_free_bytes).then_some(b.min_free_bytes),
    };
    let mut restart = Vec::new();
    if running.net_monitor != new.net_monitor {
        restart.push("network monitor");
    }
    if running.net_monitor_probes != new.net_monitor_probes {
        restart.push("network probes");
    }
    if running.event_min_severity != new.event_min_severity {
        restart.push("event severity filter");
    }
    (patch, restart)
}

/// `"a, b ,, c"` becomes `["a", "b", "c"]` (empty items and repeats dropped, each item limited to 128
/// characters).
pub(super) fn split_names(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in text.split([',', '\n']) {
        let t: String = item.trim().chars().filter(|c| !c.is_control()).take(128).collect();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> RecorderForm {
        RecorderForm::from_settings(&DaemonSettings::default())
    }

    #[test]
    fn the_default_settings_round_trip_through_the_form() {
        let base = DaemonSettings::default();
        let parsed = form().parse(&base).expect("defaults are valid");
        assert_eq!(parsed, base);
    }

    #[test]
    fn every_bad_value_gets_its_own_message() {
        let mut f = form();
        f.interval = "fast".into();
        f.checkpoint_secs = "0".into();
        f.session_cap_mib = String::new();
        f.total_cap_mib = "-3".into();
        f.retention_days = "0".into();
        f.min_free_mib = "x".into();
        f.record_metrics = true;
        f.collectors.clear();
        let e = f.parse(&DaemonSettings::default()).expect_err("invalid");
        for field in [
            Field::Interval,
            Field::Checkpoint,
            Field::SessionCap,
            Field::TotalCap,
            Field::Retention,
            Field::MinFree,
            Field::Collectors,
        ] {
            assert!(e.of(field).is_some(), "{field:?} has no message");
        }
        assert_eq!(e.count(), 7);
    }

    #[test]
    fn the_limits_are_the_recorders_limits() {
        let mut f = form();
        f.interval = "100".into();
        assert!(f.parse(&DaemonSettings::default()).is_err());
        f.interval = "250ms".into();
        assert!(f.parse(&DaemonSettings::default()).is_ok());
        f.interval = "10s".into();
        assert!(f.parse(&DaemonSettings::default()).is_ok());
        f.interval = "10001".into();
        assert!(f.parse(&DaemonSettings::default()).is_err());
        let mut f = form();
        f.checkpoint_secs = "3601".into();
        assert!(f.parse(&DaemonSettings::default()).is_err());
        f.checkpoint_secs = "3600".into();
        assert!(f.parse(&DaemonSettings::default()).is_ok());
    }

    #[test]
    fn a_session_cap_above_the_total_cap_is_refused_and_overflow_does_not_panic() {
        let mut f = form();
        f.session_cap_mib = "9000".into();
        f.total_cap_mib = "100".into();
        let e = f.parse(&DaemonSettings::default()).expect_err("invalid");
        assert!(e.of(Field::SessionCap).is_some());
        let mut f = form();
        f.total_cap_mib = u64::MAX.to_string();
        assert!(f.parse(&DaemonSettings::default()).is_err());
        f.total_cap_mib = "\u{202e}9\u{0}".into();
        assert!(f.parse(&DaemonSettings::default()).is_err());
    }

    #[test]
    fn probes_need_the_network_monitor_and_keys_the_form_does_not_edit_are_kept() {
        let mut base = DaemonSettings::default();
        base.event_rate.burst = 77;
        let mut f = RecorderForm::from_settings(&base);
        f.net_monitor = false;
        f.net_probes = true;
        let s = f.parse(&base).expect("valid");
        assert!(!s.net_monitor_probes);
        assert_eq!(s.event_rate.burst, 77);
    }

    #[test]
    fn the_live_patch_carries_only_what_changed_and_names_what_needs_a_restart() {
        let running = DaemonSettings::default();
        let mut new = running.clone();
        new.recorder.metrics_interval_ms = 500;
        new.recorder.max_total_bytes = None;
        new.net_monitor = true;
        new.collectors = vec![CollectorKind::Cpu];
        let (p, restart) = live_patch(&running, &new);
        assert_eq!(p.metrics_interval_ms, Some(500));
        assert_eq!(p.max_total_bytes, Some(None));
        assert_eq!(p.collectors, Some(vec![CollectorKind::Cpu]));
        assert_eq!(p.checkpoint_interval_secs, None);
        assert_eq!(restart, ["network monitor"]);
        assert!(live_patch(&running, &running).0.is_empty());
    }

    #[test]
    fn edited_means_a_different_meaning_not_different_text() {
        let mut saved = DaemonSettings::default();
        saved.recorder.metrics_interval_ms = 2000;
        let mut f = RecorderForm::from_settings(&saved);
        assert!(!f.is_edited(&saved));
        f.interval = "2s".into();
        assert!(!f.is_edited(&saved), "another spelling of the same value");
        f.net_probes = true;
        assert!(!f.is_edited(&saved), "probes without the monitor mean nothing");
        f.interval = "500ms".into();
        assert!(f.is_edited(&saved));
        f.interval = "soon".into();
        assert!(f.is_edited(&saved), "an invalid value is an edit");
        // values the form cannot show exactly are not edits by themselves
        saved.recorder.max_total_bytes = None;
        assert!(!RecorderForm::from_settings(&saved).is_edited(&saved));
        saved = DaemonSettings::default();
        saved.recorder.min_free_bytes = MIB + 1;
        let mut f = RecorderForm::from_settings(&saved);
        assert!(!f.is_edited(&saved));
        f.interval = format!("{}ms", saved.recorder.metrics_interval_ms);
        assert!(!f.is_edited(&saved));
    }

    #[test]
    fn split_names_trims_dedups_and_limits() {
        assert_eq!(split_names(" a, b ,, a\nc "), ["a", "b", "c"]);
        assert!(split_names("  , \n ").is_empty());
        assert_eq!(split_names(&"x".repeat(500))[0].len(), 128);
    }
}
