//! Events: [`Severity`], [`EventSource`], [`Event`], [`EventTag`] and [`EventFilter`].

use crate::time::{BootId, TimeRange, Timestamp};
use serde::{Deserialize, Serialize};

/// Syslog severity. Declaration order is syslog order (0 = most severe).
///
/// `Severity` deliberately does not implement `Ord`, because "greater" is ambiguous here.
/// Use [`Severity::is_at_least`] or compare [`Severity::as_syslog`] numbers explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Severity {
    /// 0: system is unusable.
    Emergency,
    /// 1: act immediately.
    Alert,
    /// 2: critical conditions.
    Critical,
    /// 3: error conditions.
    Error,
    /// 4: warning conditions.
    Warning,
    /// 5: normal but significant.
    Notice,
    /// 6: informational.
    Info,
    /// 7: debug-level.
    Debug,
}

impl Severity {
    /// Syslog numeric level 0..=7 (0 is most severe).
    #[must_use]
    pub fn as_syslog(self) -> u8 {
        match self {
            Self::Emergency => 0,
            Self::Alert => 1,
            Self::Critical => 2,
            Self::Error => 3,
            Self::Warning => 4,
            Self::Notice => 5,
            Self::Info => 6,
            Self::Debug => 7,
        }
    }

    /// From a syslog/journald `PRIORITY` number.
    #[must_use]
    pub fn from_syslog(n: u8) -> Option<Self> {
        Some(match n {
            0 => Self::Emergency,
            1 => Self::Alert,
            2 => Self::Critical,
            3 => Self::Error,
            4 => Self::Warning,
            5 => Self::Notice,
            6 => Self::Info,
            7 => Self::Debug,
            _ => return None,
        })
    }

    /// `true` if `self` is at least as severe as `threshold` (for example `Error.is_at_least(Warning)`).
    #[must_use]
    pub fn is_at_least(self, threshold: Severity) -> bool {
        self.as_syslog() <= threshold.as_syslog()
    }

    /// Lowercase name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Emergency => "emergency",
            Self::Alert => "alert",
            Self::Critical => "critical",
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Notice => "notice",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

/// Where an event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum EventSource {
    /// Kernel ring buffer (`/dev/kmsg`, dmesg).
    Kernel,
    /// systemd journal (non-kernel).
    Journal,
    /// Service manager state changes.
    Service,
    /// A plain log file.
    File,
    /// The recorder itself (annotations, gaps, config changes).
    Recorder,
    /// A diagnostic test run.
    Test,
    /// Network subsystem.
    Network,
    /// Hardware error reporting (MCE, EDAC, AER, SMART).
    Hardware,
    /// A source written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(EventSource);

/// Classifier output attached to events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum EventTag {
    /// Out-of-memory kill.
    Oom,
    /// GPU reset / hang recovery.
    GpuReset,
    /// Storage command timeout / reset.
    StorageTimeout,
    /// Thermal throttling or trip.
    Thermal,
    /// Machine check exception.
    Mce,
    /// PCIe Advanced Error Reporting.
    PcieAer,
    /// EDAC memory error report.
    Edac,
    /// Soft/hard lockup, RCU stall, hung task.
    Lockup,
    /// Kernel WARN/BUG splat.
    KernelWarn,
    /// Process crash (segfault, core dump).
    Crash,
    /// A systemd unit entered the failed state.
    UnitFailed,
    /// Network link went down.
    NetLinkDown,
    /// A driver reset itself.
    DriverReset,
    /// Kernel panic or oops.
    Panic,
    /// Filesystem error or remount read-only.
    FilesystemError,
    /// Hardware or software watchdog.
    Watchdog,
    /// A tag written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(EventTag);

/// `EventOrigin::kind` of a user annotation (a note added to the timeline through the recorder).
pub const ANNOTATION_ORIGIN_KIND: &str = "annotation";
/// `Event::component` of a user annotation.
pub const ANNOTATION_COMPONENT: &str = "annotation";

/// Pointer back to the exact source of an event so findings are traceable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventOrigin {
    /// `"journal"`, `"kmsg"`, `"file"`, `"recorder"`, ...
    pub kind: String,
    /// Journal cursor, `path:byte_offset`, record id, ...
    pub locator: String,
}

impl EventOrigin {
    /// Builds an origin.
    #[must_use]
    pub fn new(kind: impl Into<String>, locator: impl Into<String>) -> Self {
        Self { kind: kind.into(), locator: locator.into() }
    }
}

/// One log/diagnostic event. `message` is **untrusted** text: never put it in a shell command,
/// a path, a format string, or unescaped Markdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// When it happened.
    pub ts: Timestamp,
    /// Boot it belongs to, if known.
    pub boot_id: Option<BootId>,
    /// Severity.
    pub severity: Severity,
    /// Source class.
    pub source: EventSource,
    /// Component / facility / syslog identifier.
    pub component: Option<String>,
    /// systemd unit.
    pub unit: Option<String>,
    /// Process id.
    pub pid: Option<u32>,
    /// Process name.
    pub process: Option<String>,
    /// The message. UNTRUSTED.
    pub message: String,
    /// Where it came from.
    pub origin: EventOrigin,
    /// Classifier output.
    pub tags: Vec<EventTag>,
}

impl Event {
    /// Whether this is a user annotation. The one representation the recorder writes and every analysis reads:
    /// `source == Recorder`, origin kind [`ANNOTATION_ORIGIN_KIND`], component [`ANNOTATION_COMPONENT`].
    /// Sessions recorded before that used origin kind `recorder` for annotations (with the same component); they
    /// are recognised too.
    #[must_use]
    pub fn is_annotation(&self) -> bool {
        self.source == EventSource::Recorder
            && (self.origin.kind == ANNOTATION_ORIGIN_KIND
                || (self.origin.kind == "recorder" && self.component.as_deref() == Some(ANNOTATION_COMPONENT)))
    }

    /// Minimal event constructor; optional fields start as `None`/empty.
    #[must_use]
    pub fn new(
        ts: Timestamp,
        severity: Severity,
        source: EventSource,
        message: impl Into<String>,
        origin: EventOrigin,
    ) -> Self {
        Self {
            ts,
            boot_id: None,
            severity,
            source,
            component: None,
            unit: None,
            pid: None,
            process: None,
            message: message.into(),
            origin,
            tags: Vec::new(),
        }
    }
}

/// Query filter over events. Every populated field must match (logical AND); an empty/`None`
/// field matches everything.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EventFilter {
    /// Only events from this boot (events with unknown boot do not match).
    pub boot: Option<BootId>,
    /// Only events whose wall time is in `[start, end)`.
    pub range: Option<TimeRange>,
    /// Only events at least this severe.
    pub min_severity: Option<Severity>,
    /// Only events from one of these sources (empty = any).
    pub sources: Vec<EventSource>,
    /// Exact component match.
    pub component: Option<String>,
    /// Exact process-name match.
    pub process: Option<String>,
    /// Exact unit match.
    pub unit: Option<String>,
    /// Case-insensitive substring of the message.
    pub text: Option<String>,
    /// Event must carry at least one of these tags (empty = any).
    pub tags: Vec<EventTag>,
}

impl EventFilter {
    /// A filter that matches every event.
    #[must_use]
    pub fn any() -> Self {
        Self::default()
    }

    /// `true` if `e` passes every populated criterion.
    #[must_use]
    pub fn matches(&self, e: &Event) -> bool {
        let opt_eq = |want: &Option<String>, have: &Option<String>| want.is_none() || want == have;
        self.boot.as_ref().is_none_or(|b| e.boot_id.as_ref() == Some(b))
            && self.range.as_ref().is_none_or(|r| r.contains(e.ts.wall_ms))
            && self.min_severity.is_none_or(|min| e.severity.is_at_least(min))
            && (self.sources.is_empty() || self.sources.contains(&e.source))
            && opt_eq(&self.component, &e.component)
            && opt_eq(&self.process, &e.process)
            && opt_eq(&self.unit, &e.unit)
            && self.text.as_ref().is_none_or(|t| contains_ignore_case(&e.message, t))
            && (self.tags.is_empty() || e.tags.iter().any(|t| self.tags.contains(t)))
    }
}

/// Case-insensitive substring test. ASCII needles use an allocation-free scan; other needles
/// fall back to Unicode lowercasing.
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() {
        let n = needle.as_bytes();
        return haystack.as_bytes().windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ms: i64, sev: Severity, msg: &str) -> Event {
        Event::new(Timestamp::new(ms, 0), sev, EventSource::Kernel, msg, EventOrigin::new("kmsg", "1"))
    }

    #[test]
    fn severity_ordering_semantics() {
        assert!(Severity::Error.is_at_least(Severity::Warning));
        assert!(Severity::Error.is_at_least(Severity::Error));
        assert!(!Severity::Info.is_at_least(Severity::Warning));
        assert!(Severity::Emergency.is_at_least(Severity::Debug));
        for n in 0..=7 {
            assert_eq!(Severity::from_syslog(n).unwrap().as_syslog(), n);
        }
        assert_eq!(Severity::from_syslog(8), None);
    }

    #[test]
    fn empty_filter_matches_all() {
        assert!(EventFilter::any().matches(&ev(1, Severity::Debug, "x")));
    }

    #[test]
    fn filter_fields() {
        let mut e = ev(100, Severity::Error, "NVMe controller reset: Timeout");
        e.boot_id = Some(BootId("a".repeat(32)));
        e.component = Some("nvme".into());
        e.process = Some("kernel".into());
        e.unit = Some("foo.service".into());
        e.tags = vec![EventTag::StorageTimeout];

        let mut f = EventFilter::any();
        f.boot = Some(BootId("a".repeat(32)));
        f.range = Some(TimeRange::new(100, 101));
        f.min_severity = Some(Severity::Warning);
        f.sources = vec![EventSource::Kernel, EventSource::Journal];
        f.component = Some("nvme".into());
        f.process = Some("kernel".into());
        f.unit = Some("foo.service".into());
        f.text = Some("controller RESET".into());
        f.tags = vec![EventTag::Oom, EventTag::StorageTimeout];
        assert!(f.matches(&e));

        let mut g = f.clone();
        g.boot = Some(BootId("b".repeat(32)));
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.range = Some(TimeRange::new(101, 200));
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.min_severity = Some(Severity::Critical);
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.sources = vec![EventSource::File];
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.component = Some("other".into());
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.process = Some("x".into());
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.unit = Some("x".into());
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.text = Some("nothing like this".into());
        assert!(!g.matches(&e));
        let mut g = f.clone();
        g.tags = vec![EventTag::Oom];
        assert!(!g.matches(&e));
    }

    #[test]
    fn unknown_boot_does_not_match_boot_filter() {
        let e = ev(1, Severity::Info, "x");
        let f = EventFilter { boot: Some(BootId("a".repeat(32))), ..EventFilter::any() };
        assert!(!f.matches(&e));
    }

    #[test]
    fn text_match_is_case_insensitive_unicode_too() {
        let e = ev(1, Severity::Info, "Gr\u{fc}\u{df}e from \u{c4}rger");
        for needle in ["gr\u{dc}\u{df}e", "\u{e4}RGER", "FROM"] {
            let f = EventFilter { text: Some(needle.into()), ..EventFilter::any() };
            assert!(f.matches(&e), "{needle}");
        }
        let f = EventFilter { text: Some(String::new()), ..EventFilter::any() };
        assert!(f.matches(&e));
    }

    #[test]
    fn serde_round_trip_with_unknown_tag() {
        let mut e = ev(5, Severity::Warning, "m");
        e.tags = vec![EventTag::Mce, EventTag::PcieAer];
        let j = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&j).unwrap(), e);
        let t: EventTag = serde_json::from_str("\"FutureTag\"").unwrap();
        assert_eq!(t, EventTag::Unknown);
    }

    #[test]
    fn annotations_are_recognised_in_the_current_and_the_legacy_representation() {
        let mut e = ev(1, Severity::Notice, "note");
        assert!(!e.is_annotation(), "an ordinary event is not an annotation");
        e.source = EventSource::Recorder;
        e.origin = EventOrigin::new("recorder", "x");
        assert!(!e.is_annotation(), "a recorder status event is not an annotation");
        e.component = Some(ANNOTATION_COMPONENT.into());
        assert!(e.is_annotation(), "legacy: origin kind recorder with the annotation component");
        e.origin = EventOrigin::new(ANNOTATION_ORIGIN_KIND, "annotation:1");
        assert!(e.is_annotation());
        e.source = EventSource::Journal;
        assert!(!e.is_annotation(), "a journal line cannot pose as an annotation");
    }
}
