//! [`Record`]: everything the store persists, plus its small supporting types.
//!
//! A session without [`Record::SessionEnd`] is "unterminated". That alone does **not**
//! establish that Linux crashed (the recorder may have been killed, the disk may have filled, ...).

use crate::availability::Reading;
use crate::event::Event;
use crate::metrics::MetricDesc;
use crate::sysroot::SysRoot;
use crate::testing::{TestMismatch, TestProgress, TestResult, TestRunId, TestSpec};
use crate::time::{BootId, SessionId, Timestamp};
use serde::{Deserialize, Serialize};

/// An inventory snapshot as the core sees it: opaque. `hypsicare-inventory` defines the schema
/// and fills `json`; everyone else just stores and forwards it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opaque {
    /// Schema identifier and version, for example `"hypsicare.inventory/1"`.
    pub schema: String,
    /// The payload.
    pub json: serde_json::Value,
}

impl Opaque {
    /// Builds an opaque payload.
    #[must_use]
    pub fn new(schema: impl Into<String>, json: serde_json::Value) -> Self {
        Self { schema: schema.into(), json }
    }
}

/// Basic identity of the machine a session was recorded on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostIdent {
    /// Hostname (sensitive: always passes through the redactor before leaving the machine).
    pub hostname: Reading<String>,
    /// Kernel release (`uname -r`).
    pub kernel_release: Reading<String>,
    /// `PRETTY_NAME` from os-release.
    pub os_pretty_name: Reading<String>,
    /// CPU architecture (`std::env::consts::ARCH`).
    pub arch: String,
}

impl HostIdent {
    /// Reads host identity through `root`.
    #[must_use]
    pub fn detect(root: &SysRoot) -> Self {
        let os_pretty_name = match root.read_to_string("/etc/os-release") {
            Reading::Value(text) => parse_os_release_pretty_name(&text).map_or_else(
                || Reading::missing_with(crate::availability::Unavailable::NotPresent, "PRETTY_NAME"),
                Reading::Value,
            ),
            Reading::Unavailable(m) => Reading::Unavailable(m),
        };
        Self {
            hostname: root.read_trimmed("/proc/sys/kernel/hostname"),
            kernel_release: root.read_trimmed("/proc/sys/kernel/osrelease"),
            os_pretty_name,
            arch: std::env::consts::ARCH.to_string(),
        }
    }
}

/// Extracts `PRETTY_NAME` from os-release text (handles single/double quotes).
#[must_use]
pub fn parse_os_release_pretty_name(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix("PRETTY_NAME=")?;
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
            .unwrap_or(v);
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// What the recorder was configured to do for a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecorderConfig {
    /// Metric sampling interval in milliseconds.
    pub metrics_interval_ms: u64,
    /// Checkpoint (flush + fdatasync) interval in seconds.
    pub checkpoint_interval_secs: u64,
    /// Record log/journal events.
    pub record_events: bool,
    /// Record metric samples.
    pub record_metrics: bool,
    /// Per-session size cap in bytes.
    pub max_session_bytes: Option<u64>,
    /// Total store size cap in bytes.
    pub max_total_bytes: Option<u64>,
    /// Retention in days for finished sessions.
    pub retention_days: Option<u32>,
    /// Free disk space to always leave, in bytes; below it the recorder drops to events only.
    pub min_free_bytes: u64,
}

impl Default for RecorderConfig {
    /// Conservative defaults: 1 s metrics, 5 s checkpoints, events + metrics on,
    /// 512 MiB per session, 4 GiB total, 30 days, keep 1 GiB free. (A configuration, not a measurement.)
    fn default() -> Self {
        Self {
            metrics_interval_ms: 1000,
            checkpoint_interval_secs: 5,
            record_events: true,
            record_metrics: true,
            max_session_bytes: Some(512 * 1024 * 1024),
            max_total_bytes: Some(4 * 1024 * 1024 * 1024),
            retention_days: Some(30),
            min_free_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum EndReason {
    /// The user or the GUI stopped recording.
    CleanStop,
    /// The recorder got a termination signal.
    Signal,
    /// The system was shutting down or rebooting.
    Shutdown,
    /// A reason written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(EndReason);

/// One persisted record. Encoding is chosen by the store, but it **must be self-describing** (JSON,
/// CBOR, MessagePack with names, ...): forward compatibility decodes through a generic value.
///
/// A record whose variant this build does not know decodes as [`Record::Unknown`] (and serializes
/// back to the identical value) instead of failing, so a reader can tell "a record I cannot interpret"
/// from "a record that was never written". A *known* variant with a malformed body is still an error
/// (that is corruption, not a newer version) and the store should skip the frame and count it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Record {
    /// First record of a session.
    SessionStart {
        /// Session id.
        session: SessionId,
        /// Boot the session started in.
        boot_id: BootId,
        /// Start time.
        ts: Timestamp,
        /// Version of the recording application.
        app_version: String,
        /// Machine identity.
        host: HostIdent,
        /// Recorder configuration.
        recorder_config: RecorderConfig,
    },
    /// Compact batch of metric values; `u32` indexes a prior [`Record::MetricTable`] entry.
    Metrics {
        /// Sample time.
        ts: Timestamp,
        /// `(metric index, value)` pairs.
        values: Vec<(u32, Reading<f64>)>,
    },
    /// Maps a metric index to its description. Emitted before first use and re-emitted at each segment start.
    MetricTable {
        /// Index used in `Metrics`.
        index: u32,
        /// Description.
        desc: MetricDesc,
    },
    /// A log or diagnostic event.
    Event(Event),
    /// A hardware/OS inventory snapshot (opaque to the core).
    Inventory(Opaque),
    /// A test run began (forwarded before load starts).
    TestStarted {
        /// Run id.
        run: TestRunId,
        /// What is being run.
        spec: TestSpec,
        /// When.
        ts: Timestamp,
    },
    /// Test progress.
    TestProgress(TestProgress),
    /// A verified test mismatch.
    TestMismatch {
        /// Run id.
        run: TestRunId,
        /// The mismatch.
        m: TestMismatch,
    },
    /// A test run finished.
    TestFinished(TestResult),
    /// A service changed state.
    ServiceChange {
        /// When.
        ts: Timestamp,
        /// Unit name.
        unit: String,
        /// Previous state (`active/running`, ...).
        from: String,
        /// New state.
        to: String,
    },
    /// Durability marker: everything before it was flushed and `fdatasync`ed.
    Checkpoint {
        /// When.
        ts: Timestamp,
        /// Monotonic checkpoint counter within the session.
        seq: u64,
    },
    /// Data was not recorded between `from` and `to`.
    Gap {
        /// Start of the gap.
        from: Timestamp,
        /// End of the gap.
        to: Timestamp,
        /// Why (torn tail recovery, low disk, back-pressure, ...).
        reason: String,
    },
    /// Last record of a cleanly ended session.
    SessionEnd {
        /// When.
        ts: Timestamp,
        /// Why.
        reason: EndReason,
    },
    /// A record written by a newer version of Hypsicare; kept verbatim, never interpreted.
    #[serde(skip)]
    Unknown {
        /// The variant name it was stored under (`"?"` when the value had no recognisable tag).
        kind: String,
        /// The value exactly as it was stored.
        raw: serde_json::Value,
    },
}

impl Serialize for Record {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown { raw, .. } => raw.serialize(serializer),
            _ => Self::serialize(self, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let raw = serde_json::Value::deserialize(deserializer)?;
        if crate::compat::has_known_tag(&raw, &RECORD_TAGS) {
            Self::deserialize(raw).map_err(D::Error::custom)
        } else {
            let kind = crate::compat::tag_of(&raw).unwrap_or("?").to_string();
            Ok(Self::Unknown { kind, raw })
        }
    }
}

/// Variant names of [`Record`] this build can decode.
const RECORD_TAGS: [&str; 13] = [
    "SessionStart",
    "Metrics",
    "MetricTable",
    "Event",
    "Inventory",
    "TestStarted",
    "TestProgress",
    "TestMismatch",
    "TestFinished",
    "ServiceChange",
    "Checkpoint",
    "Gap",
    "SessionEnd",
];

impl Record {
    /// The record's timestamp when it carries one (`MetricTable` has none).
    #[must_use]
    pub fn timestamp(&self) -> Option<Timestamp> {
        match self {
            Self::SessionStart { ts, .. }
            | Self::Metrics { ts, .. }
            | Self::TestStarted { ts, .. }
            | Self::ServiceChange { ts, .. }
            | Self::Checkpoint { ts, .. }
            | Self::SessionEnd { ts, .. } => Some(*ts),
            Self::Event(e) => Some(e.ts),
            Self::TestProgress(p) => Some(p.ts),
            Self::TestMismatch { m, .. } => Some(m.ts),
            Self::TestFinished(r) => Some(r.ended),
            Self::Gap { from, .. } => Some(*from),
            Self::MetricTable { .. } | Self::Inventory(_) | Self::Unknown { .. } => None,
        }
    }

    /// Stable variant name for logs, statistics and tests.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::SessionStart { .. } => "session_start",
            Self::Metrics { .. } => "metrics",
            Self::MetricTable { .. } => "metric_table",
            Self::Event(_) => "event",
            Self::Inventory(_) => "inventory",
            Self::TestStarted { .. } => "test_started",
            Self::TestProgress(_) => "test_progress",
            Self::TestMismatch { .. } => "test_mismatch",
            Self::TestFinished(_) => "test_finished",
            Self::ServiceChange { .. } => "service_change",
            Self::Checkpoint { .. } => "checkpoint",
            Self::Gap { .. } => "gap",
            Self::SessionEnd { .. } => "session_end",
            Self::Unknown { .. } => "unknown",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::availability::Unavailable;
    use crate::event::{EventOrigin, EventSource, EventTag, Severity};
    use crate::finding::Confidence;
    use crate::testing::{TestKind, Verdict};
    use serde_json::json;

    fn ts(n: u64) -> Timestamp {
        Timestamp::new(1_700_000_000_000 + n as i64, n)
    }

    fn all_records() -> Vec<Record> {
        let run = TestRunId("run-1".into());
        let spec = TestSpec::new(TestKind::CpuStress, "short");
        let mut event = Event::new(
            ts(3),
            Severity::Critical,
            EventSource::Hardware,
            "Machine check: \"quoted\" \u{1f980} \n newline",
            EventOrigin::new("journal", "s=abc;i=1"),
        );
        event.tags = vec![EventTag::Mce];
        event.boot_id = Some(BootId("0".repeat(32)));
        let result = TestResult::with_verdict(
            run.clone(),
            spec.clone(),
            ts(5),
            ts(9),
            Verdict::Interrupted { reason: "r".into() },
        );
        vec![
            Record::SessionStart {
                session: SessionId::new(1_700_000_000_000, 1),
                boot_id: BootId("f".repeat(32)),
                ts: ts(0),
                app_version: "0.1.0".into(),
                host: HostIdent {
                    hostname: Reading::Value("h".into()),
                    kernel_release: Reading::missing(Unavailable::PermissionDenied),
                    os_pretty_name: Reading::Value("Linux".into()),
                    arch: "x86_64".into(),
                },
                recorder_config: RecorderConfig::default(),
            },
            Record::MetricTable {
                index: 7,
                desc: MetricDesc {
                    id: "cpu.total.util".into(),
                    unit: crate::metrics::Unit::Percent,
                    label: "CPU".into(),
                    source: "/proc/stat".into(),
                    mapping_confidence: Confidence::Verified,
                },
            },
            Record::Metrics {
                ts: ts(1),
                values: vec![(7, Reading::Value(12.5)), (8, Reading::missing_with(Unavailable::NotPresent, "x"))],
            },
            Record::Event(event),
            Record::Inventory(Opaque::new("hypsicare.inventory/1", json!({"cpu": {"cores": 8}, "n": null}))),
            Record::TestStarted { run: run.clone(), spec, ts: ts(4) },
            Record::TestProgress(TestProgress {
                run: run.clone(),
                ts: ts(6),
                fraction: Some(0.25),
                phase: "pass 1".into(),
                errors: 0,
                metrics: vec![("gflops".into(), 1.5)],
            }),
            Record::TestMismatch {
                run,
                m: TestMismatch {
                    ts: ts(7),
                    worker: 1,
                    location: "0xdead".into(),
                    expected: "0".into(),
                    actual: "1".into(),
                    detail: String::new(),
                },
            },
            Record::TestFinished(result),
            Record::ServiceChange {
                ts: ts(8),
                unit: "a.service".into(),
                from: "active/running".into(),
                to: "failed/failed".into(),
            },
            Record::Checkpoint { ts: ts(9), seq: 3 },
            Record::Gap { from: ts(10), to: ts(11), reason: "torn tail".into() },
            Record::SessionEnd { ts: ts(12), reason: EndReason::CleanStop },
        ]
    }

    #[test]
    fn every_variant_round_trips_through_json() {
        let recs = all_records();
        let mut names: Vec<_> = recs.iter().map(Record::kind_name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 13, "test must cover every Record variant");
        for r in recs {
            let j = serde_json::to_vec(&r).unwrap();
            let back: Record = serde_json::from_slice(&j).unwrap();
            assert_eq!(back, r, "{}", r.kind_name());
        }
    }

    #[test]
    fn variant_tag_list_matches_the_enum() {
        for r in all_records() {
            let v = serde_json::to_value(&r).unwrap();
            let tag = crate::compat::tag_of(&v).unwrap().to_string();
            assert!(RECORD_TAGS.contains(&tag.as_str()), "{tag} missing from RECORD_TAGS");
        }
        assert_eq!(RECORD_TAGS.len(), all_records().len());
    }

    #[test]
    fn unknown_record_variant_is_kept_not_fatal() {
        let future = r#"{"TestFinishedV2":{"run":"r","extra":[1,2,3]}}"#;
        let r: Record = serde_json::from_str(future).unwrap();
        assert!(matches!(&r, Record::Unknown { kind, .. } if kind == "TestFinishedV2"));
        assert_eq!(r.kind_name(), "unknown");
        // Round trips byte-for-byte semantically.
        assert_eq!(serde_json::to_value(&r).unwrap(), serde_json::from_str::<serde_json::Value>(future).unwrap());
        // Neighbours in a stream are unaffected.
        let stream = format!("[{future},{{\"Checkpoint\":{{\"ts\":{{\"wall_ms\":1,\"boot_ns\":2}},\"seq\":3}}}}]");
        let v: Vec<Record> = serde_json::from_str(&stream).unwrap();
        assert!(matches!(v[1], Record::Checkpoint { seq: 3, .. }));
        // A bare string or odd shape is also "unknown", not an error.
        assert!(matches!(serde_json::from_str::<Record>("\"Mystery\"").unwrap(), Record::Unknown { .. }));
        assert!(matches!(serde_json::from_str::<Record>("42").unwrap(), Record::Unknown { .. }));
    }

    #[test]
    fn known_record_with_malformed_body_is_still_an_error() {
        assert!(serde_json::from_str::<Record>(r#"{"Checkpoint":{"seq":"x"}}"#).is_err());
    }

    #[test]
    fn newer_verdict_does_not_look_like_an_unfinished_test() {
        let mut v = serde_json::to_value(Record::TestFinished(match &all_records()[8] {
            Record::TestFinished(r) => r.clone(),
            _ => unreachable!(),
        }))
        .unwrap();
        v["TestFinished"]["verdict"] = json!({"Inconclusive": {"reason": "x"}});
        let r: Record = serde_json::from_value(v.clone()).unwrap();
        let Record::TestFinished(res) = &r else { panic!("must stay a TestFinished frame, got {r:?}") };
        assert!(matches!(&res.verdict, Verdict::Unknown { raw } if raw == &json!({"Inconclusive": {"reason": "x"}})));
        assert!(!res.verdict.is_conclusive() && !res.verdict.no_errors_detected());
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
    }

    #[test]
    fn non_finite_floats_never_make_a_record_undecodable() {
        let mut p = TestProgress {
            run: TestRunId("r".into()),
            ts: ts(1),
            fraction: Some(f32::NAN),
            phase: String::new(),
            errors: 0,
            metrics: vec![("a".into(), f64::NAN), ("b".into(), f64::INFINITY), ("c".into(), 2.0)],
        };
        let recs = vec![
            Record::Metrics { ts: ts(1), values: vec![(0, Reading::Value(f64::NAN)), (1, Reading::Value(3.0))] },
            Record::TestProgress(p.clone()),
        ];
        for r in recs {
            let j = serde_json::to_string(&r).unwrap();
            let back: Record = serde_json::from_str(&j).unwrap_or_else(|e| panic!("{e}: {j}"));
            if let Record::Metrics { values, .. } = &back {
                assert!(values[0].1.is_unavailable());
                assert_eq!(values[1].1, Reading::Value(3.0));
            }
            if let (Record::TestProgress(q), Record::TestProgress(orig)) = (&back, &r) {
                assert!(q.fraction.is_some_and(f32::is_nan));
                assert_eq!(q.metrics[1].1, f64::INFINITY);
                assert_eq!(q.metrics[2], orig.metrics[2]);
            }
        }
        p.fraction = None;
        let j = serde_json::to_string(&p).unwrap();
        assert!(j.contains("\"fraction\":null"));
        assert_eq!(serde_json::from_str::<TestProgress>(&j).unwrap().fraction, None);
        // Frames written before the fix stored NaN as null; they must still decode.
        let legacy = r#"{"run":"r","ts":{"wall_ms":1,"boot_ns":2},"fraction":null,"phase":"","errors":0,"metrics":[["a",null]]}"#;
        let old: TestProgress = serde_json::from_str(legacy).unwrap();
        assert!(old.metrics[0].1.is_nan());
    }

    #[test]
    fn timestamps_exposed() {
        let recs = all_records();
        for r in &recs {
            match r {
                Record::MetricTable { .. } | Record::Inventory(_) | Record::Unknown { .. } => {
                    assert!(r.timestamp().is_none())
                }
                _ => assert!(r.timestamp().is_some(), "{}", r.kind_name()),
            }
        }
    }

    #[test]
    fn end_reason_forward_compat() {
        let r: EndReason = serde_json::from_str("\"PowerCut\"").unwrap();
        assert_eq!(r, EndReason::Unknown);
    }

    #[test]
    fn pretty_name_parsing() {
        assert_eq!(
            parse_os_release_pretty_name("NAME=x\nPRETTY_NAME=\"Fedora Linux 44\"\n"),
            Some("Fedora Linux 44".into())
        );
        assert_eq!(parse_os_release_pretty_name("PRETTY_NAME='Arch'"), Some("Arch".into()));
        assert_eq!(parse_os_release_pretty_name("PRETTY_NAME=Plain"), Some("Plain".into()));
        assert_eq!(parse_os_release_pretty_name("NAME=x"), None);
        assert_eq!(parse_os_release_pretty_name("PRETTY_NAME=\"\""), None);
    }

    #[test]
    fn host_detect_from_fixture() {
        let d = tempfile::tempdir().unwrap();
        let root = SysRoot::new(d.path());
        std::fs::create_dir_all(root.path("/proc/sys/kernel")).unwrap();
        std::fs::create_dir_all(root.path("/etc")).unwrap();
        std::fs::write(root.path("/proc/sys/kernel/hostname"), "box\n").unwrap();
        std::fs::write(root.path("/etc/os-release"), "PRETTY_NAME=\"Test OS\"\n").unwrap();
        let h = HostIdent::detect(&root);
        assert_eq!(h.hostname, Reading::Value("box".into()));
        assert_eq!(h.os_pretty_name, Reading::Value("Test OS".into()));
        assert_eq!(h.kernel_release.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn default_config_is_sane() {
        let c = RecorderConfig::default();
        assert!(c.metrics_interval_ms >= 100 && c.checkpoint_interval_secs >= 1);
    }
}
