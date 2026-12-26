//! [`Scope`]: what a query layer may show. Sharing grants (MCP), exports (report) and the GUI's
//! "current view" are all expressed with it, and every query in this crate refuses data outside it.
//!
//! Design rules:
//!
//! * **Fail closed.** Every type here uses `deny_unknown_fields` and no catch-all variant, so a grant
//!   written by a newer version that this build cannot fully read is rejected instead of being read as
//!   something wider.
//! * **Clip, then check again.** A request is intersected with the scope (session, time range, metric
//!   allow-list, event filter) *and* every returned item is checked against the scope once more.
//! * **Only the session in scope exists.** Under [`Scope::Session`] and [`Scope::CurrentView`] other
//!   sessions are not listed, not compared and not used as a baseline; analyses say so in their
//!   `missing` lists instead of silently reading them.

use crate::error::{AnalyzeError, Result};
use hypsicare_core::{BootId, Event, EventFilter, EventSource, EventTag, MetricId, SessionId, Severity, TimeRange};
use serde::{Deserialize, Serialize};

/// The event-filter part of a [`ViewScope`]. Same fields as [`EventFilter`] minus the range (the view has
/// its own range), but strict when decoding: an unknown field is an error, never ignored.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ViewFilter {
    /// Only this boot.
    pub boot: Option<BootId>,
    /// At least this severe.
    pub min_severity: Option<Severity>,
    /// Any of these sources (empty = any).
    pub sources: Vec<EventSource>,
    /// Exactly this component.
    pub component: Option<String>,
    /// Exactly this process.
    pub process: Option<String>,
    /// Exactly this unit.
    pub unit: Option<String>,
    /// Case-insensitive substring of the message.
    pub text: Option<String>,
    /// Any of these tags (empty = any).
    pub tags: Vec<EventTag>,
}

impl ViewFilter {
    /// The equivalent [`EventFilter`] with the given range.
    #[must_use]
    pub fn to_event_filter(&self, range: Option<TimeRange>) -> EventFilter {
        EventFilter {
            boot: self.boot.clone(),
            range,
            min_severity: self.min_severity,
            sources: self.sources.clone(),
            component: self.component.clone(),
            process: self.process.clone(),
            unit: self.unit.clone(),
            text: self.text.clone(),
            tags: self.tags.clone(),
        }
    }

    /// `true` if `e` passes this filter (time is not looked at).
    #[must_use]
    pub fn matches(&self, e: &Event) -> bool {
        self.to_event_filter(None).matches(e)
    }
}

impl From<&EventFilter> for ViewFilter {
    /// Drops `range`: pass it separately to [`ViewScope::new`].
    fn from(f: &EventFilter) -> Self {
        Self {
            boot: f.boot.clone(),
            min_severity: f.min_severity,
            sources: f.sources.clone(),
            component: f.component.clone(),
            process: f.process.clone(),
            unit: f.unit.clone(),
            text: f.text.clone(),
            tags: f.tags.clone(),
        }
    }
}

/// What the user was looking at: one session, a time range, an event filter and the metrics on screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewScope {
    /// The session in view.
    pub session: SessionId,
    /// The visible time range (wall clock).
    pub range: TimeRange,
    /// Events must match this filter.
    pub filter: ViewFilter,
    /// The metrics shown. An empty list grants **no** metric.
    pub metrics: Vec<MetricId>,
}

impl ViewScope {
    /// Builds a view scope. A range inside `filter.range` is intersected with `range`; disjoint ranges give
    /// an empty scope that denies all time-based data.
    #[must_use]
    pub fn new(session: SessionId, range: TimeRange, filter: &EventFilter, metrics: Vec<MetricId>) -> Self {
        let range = match filter.range {
            Some(fr) => range.intersect(&fr).unwrap_or(TimeRange::new(range.start_ms, range.start_ms)),
            None => range,
        };
        Self { session, range, filter: ViewFilter::from(filter), metrics }
    }
}

/// What a query layer may show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::large_enum_variant)] // one short-lived value per request; boxing would complicate every match
pub enum Scope {
    /// One session, one time range, one event filter, an allow-list of metrics.
    CurrentView(ViewScope),
    /// Every record of one session.
    Session {
        /// The session.
        id: SessionId,
    },
    /// Everything retained.
    All,
}

/// A request range after clipping to the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClippedRange {
    /// The range to read; `None` means unrestricted (whole session).
    pub effective: Option<TimeRange>,
    /// The scope shortened the request.
    pub clamped: bool,
}

impl Scope {
    /// A view scope; see [`ViewScope::new`].
    #[must_use]
    pub fn view(session: SessionId, range: TimeRange, filter: &EventFilter, metrics: Vec<MetricId>) -> Self {
        Self::CurrentView(ViewScope::new(session, range, filter, metrics))
    }

    /// One whole session.
    #[must_use]
    pub fn session(id: SessionId) -> Self {
        Self::Session { id }
    }

    /// `true` if data of this session may be shown at all.
    #[must_use]
    pub fn allows_session(&self, id: &SessionId) -> bool {
        match self {
            Self::All => true,
            Self::Session { id: s } => s == id,
            Self::CurrentView(v) => &v.session == id,
        }
    }

    /// `true` if the scope covers every session (so cross-session analyses are possible).
    #[must_use]
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// The single session this scope is restricted to, if any.
    #[must_use]
    pub fn only_session(&self) -> Option<&SessionId> {
        match self {
            Self::All => None,
            Self::Session { id } => Some(id),
            Self::CurrentView(v) => Some(&v.session),
        }
    }

    /// One-line description for logs, audit trails and report headers.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::All => "everything retained".to_string(),
            Self::Session { id } => format!("session {id}"),
            Self::CurrentView(v) => format!(
                "view of session {} from {} to {} ({})",
                v.session,
                hypsicare_core::time::format_rfc3339_ms(v.range.start_ms),
                hypsicare_core::time::format_rfc3339_ms(v.range.end_ms),
                crate::counted(v.metrics.len(), "metric", "metrics")
            ),
        }
    }

    /// The time window the scope imposes on `session` (`None` = unrestricted).
    ///
    /// # Errors
    /// [`AnalyzeError::OutOfScope`] if the session is not in scope.
    pub fn window(&self, session: &SessionId) -> Result<Option<TimeRange>> {
        if !self.allows_session(session) {
            return Err(AnalyzeError::OutOfScope { what: format!("session {session}") });
        }
        Ok(match self {
            Self::CurrentView(v) => Some(v.range),
            _ => None,
        })
    }

    /// Clips a requested range to the scope.
    ///
    /// # Errors
    /// [`AnalyzeError::OutOfScope`] if the session is not in scope, or the requested range lies entirely
    /// outside the view's range.
    pub fn clip_range(&self, session: &SessionId, requested: Option<TimeRange>) -> Result<ClippedRange> {
        let Some(window) = self.window(session)? else {
            return Ok(ClippedRange { effective: requested, clamped: false });
        };
        match requested {
            None => Ok(ClippedRange { effective: Some(window), clamped: false }),
            Some(r) if r.is_empty() => Ok(ClippedRange { effective: Some(r), clamped: false }),
            Some(r) => match r.intersect(&window) {
                Some(eff) => Ok(ClippedRange { effective: Some(eff), clamped: eff != r }),
                None => Err(AnalyzeError::OutOfScope {
                    what: "the requested time range lies outside the shared view".into(),
                }),
            },
        }
    }

    /// `true` if the metric may be shown for this session.
    #[must_use]
    pub fn allows_metric(&self, session: &SessionId, metric: &MetricId) -> bool {
        match self {
            Self::All => true,
            Self::Session { id } => id == session,
            Self::CurrentView(v) => &v.session == session && v.metrics.contains(metric),
        }
    }

    /// `true` if the event may be shown (time window and filter of a view; always `true` otherwise, for a
    /// session in scope).
    #[must_use]
    pub fn allows_event(&self, session: &SessionId, e: &Event) -> bool {
        match self {
            Self::All => true,
            Self::Session { id } => id == session,
            Self::CurrentView(v) => &v.session == session && v.range.contains(e.ts.wall_ms) && v.filter.matches(e),
        }
    }

    /// `true` if a record stamped `wall_ms` may be shown.
    #[must_use]
    pub fn allows_time(&self, session: &SessionId, wall_ms: i64) -> bool {
        match self {
            Self::All => true,
            Self::Session { id } => id == session,
            Self::CurrentView(v) => &v.session == session && v.range.contains(wall_ms),
        }
    }

    /// A stable 64-bit digest of the scope (FNV-1a over its canonical JSON). Used to bind pagination
    /// cursors to the scope they were issued under. It is a consistency check, **not** an authorisation
    /// token: the scope is enforced on every call regardless of any cursor.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        fnv1a(serde_json::to_string(self).unwrap_or_default().as_bytes())
    }
}

/// FNV-1a, 64 bit.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, Timestamp};

    fn sid(n: u32) -> SessionId {
        SessionId::new(1_700_000_000_000 + i64::from(n) * 1000, n)
    }

    fn view() -> Scope {
        Scope::view(
            sid(1),
            TimeRange::new(1000, 2000),
            &EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::any() },
            vec![MetricId::new("a.b")],
        )
    }

    #[test]
    fn sessions_and_metrics_are_gated() {
        let v = view();
        assert!(v.allows_session(&sid(1)));
        assert!(!v.allows_session(&sid(2)));
        assert!(v.allows_metric(&sid(1), &MetricId::new("a.b")));
        assert!(!v.allows_metric(&sid(1), &MetricId::new("a.c")));
        assert!(!v.allows_metric(&sid(2), &MetricId::new("a.b")));
        assert!(Scope::All.allows_metric(&sid(9), &MetricId::new("x")));
        assert!(Scope::session(sid(3)).allows_session(&sid(3)));
        assert!(!Scope::session(sid(3)).allows_session(&sid(4)));
    }

    #[test]
    fn ranges_are_clipped_or_refused() {
        let v = view();
        let c = v.clip_range(&sid(1), Some(TimeRange::new(500, 1500))).unwrap();
        assert_eq!(c, ClippedRange { effective: Some(TimeRange::new(1000, 1500)), clamped: true });
        let c = v.clip_range(&sid(1), None).unwrap();
        assert_eq!(c.effective, Some(TimeRange::new(1000, 2000)));
        assert!(v.clip_range(&sid(1), Some(TimeRange::new(5000, 6000))).is_err());
        assert!(v.clip_range(&sid(2), None).is_err());
        let c = Scope::All.clip_range(&sid(1), None).unwrap();
        assert_eq!(c, ClippedRange { effective: None, clamped: false });
    }

    #[test]
    fn events_are_checked_against_range_and_filter() {
        let v = view();
        let mk = |ms: i64, sev: Severity| {
            Event::new(Timestamp::new(ms, 0), sev, EventSource::Kernel, "m", EventOrigin::new("k", "1"))
        };
        assert!(v.allows_event(&sid(1), &mk(1500, Severity::Error)));
        assert!(!v.allows_event(&sid(1), &mk(1500, Severity::Info)));
        assert!(!v.allows_event(&sid(1), &mk(2000, Severity::Error)));
        assert!(!v.allows_event(&sid(2), &mk(1500, Severity::Error)));
    }

    #[test]
    fn decoding_fails_closed() {
        let ok = serde_json::to_string(&view()).unwrap();
        assert_eq!(serde_json::from_str::<Scope>(&ok).unwrap(), view());
        // Unknown variant: no widening to All.
        assert!(serde_json::from_str::<Scope>("\"Everything\"").is_err());
        // Unknown field inside a variant.
        let s = format!("{{\"Session\":{{\"id\":\"{}\",\"extra\":1}}}}", sid(1));
        assert!(serde_json::from_str::<Scope>(&s).is_err());
        // Unknown filter field in a view: a newer, narrower filter must not be ignored.
        let bad = ok.replace("\"min_severity\"", "\"newer_narrowing_field\":1,\"min_severity\"");
        assert!(serde_json::from_str::<Scope>(&bad).is_err());
        // Malformed session id (path traversal) is rejected by the id type.
        assert!(serde_json::from_str::<Scope>("{\"Session\":{\"id\":\"../x\"}}").is_err());
    }

    #[test]
    fn fingerprint_differs_between_scopes() {
        assert_ne!(view().fingerprint(), Scope::All.fingerprint());
        assert_ne!(Scope::session(sid(1)).fingerprint(), Scope::session(sid(2)).fingerprint());
        assert_eq!(view().fingerprint(), view().fingerprint());
    }
}
