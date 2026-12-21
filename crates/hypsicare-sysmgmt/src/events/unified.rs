//! [`UnifiedEvents`]: several readers behind one query, with per-source availability.

use super::{EventQuery, EventSourceReader};
use hypsicare_core::{CancelToken, Event, Missing, Reading};
use serde::{Deserialize, Serialize};

/// What happened to one source in a unified read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceStatus {
    /// Reader name.
    pub source: String,
    /// Events contributed (after de-duplication is *not* applied; see [`UnifiedEvents`]).
    pub events: usize,
    /// Why the source could not be read, when it could not.
    pub unavailable: Option<Missing>,
    /// Records the source could not parse.
    pub malformed: u64,
    /// The source had more data than was returned.
    pub truncated: bool,
    /// Source remarks.
    pub notes: Vec<String>,
    /// The reader was skipped because it is only a fallback and an earlier source succeeded.
    pub skipped_as_fallback: bool,
}

/// Merged result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedResult {
    /// All events, ordered by wall time then boot time.
    pub events: Vec<Event>,
    /// One entry per registered source.
    pub sources: Vec<SourceStatus>,
}

struct Entry {
    reader: Box<dyn EventSourceReader>,
    fallback: bool,
}

/// A set of event sources queried together.
///
/// A reader registered with [`UnifiedEvents::add_fallback`] is consulted only when no earlier,
/// non-fallback reader delivered data. That is how `/dev/kmsg` is combined with the journal: journald
/// already contains the kernel ring, so reading both would duplicate every kernel line.
#[derive(Default)]
pub struct UnifiedEvents {
    entries: Vec<Entry>,
}

impl std::fmt::Debug for UnifiedEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnifiedEvents")
            .field("sources", &self.entries.iter().map(|e| e.reader.name().to_string()).collect::<Vec<_>>())
            .finish()
    }
}

impl UnifiedEvents {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a primary source.
    #[must_use]
    pub fn with_source(mut self, r: Box<dyn EventSourceReader>) -> Self {
        self.entries.push(Entry { reader: r, fallback: false });
        self
    }

    /// Registers a fallback source.
    #[must_use]
    pub fn add_fallback(mut self, r: Box<dyn EventSourceReader>) -> Self {
        self.entries.push(Entry { reader: r, fallback: true });
        self
    }

    /// Reads every source and merges the events (stable order by `(wall_ms, boot_ns)`).
    #[must_use]
    pub fn read(&self, query: &EventQuery, cancel: &CancelToken) -> UnifiedResult {
        let mut events = Vec::new();
        let mut sources = Vec::new();
        let mut primary_delivered = false;
        for ent in &self.entries {
            let name = ent.reader.name().to_string();
            if ent.fallback && primary_delivered {
                sources.push(SourceStatus {
                    source: name,
                    events: 0,
                    unavailable: None,
                    malformed: 0,
                    truncated: false,
                    notes: vec!["skipped: an earlier source already delivered events".into()],
                    skipped_as_fallback: true,
                });
                continue;
            }
            match ent.reader.read(query, cancel) {
                Reading::Value(b) => {
                    if !ent.fallback && !b.events.is_empty() {
                        primary_delivered = true;
                    }
                    sources.push(SourceStatus {
                        source: name,
                        events: b.events.len(),
                        unavailable: None,
                        malformed: b.malformed,
                        truncated: b.truncated,
                        notes: b.notes,
                        skipped_as_fallback: false,
                    });
                    events.extend(b.events);
                }
                Reading::Unavailable(m) => sources.push(SourceStatus {
                    source: name,
                    events: 0,
                    unavailable: Some(m),
                    malformed: 0,
                    truncated: false,
                    notes: Vec::new(),
                    skipped_as_fallback: false,
                }),
            }
        }
        events.sort_by_key(|e| (e.ts.wall_ms, e.ts.boot_ns));
        UnifiedResult { events, sources }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventBatch;
    use hypsicare_core::{EventOrigin, EventSource, Severity, Timestamp, Unavailable};

    struct Fake(&'static str, Result<Vec<i64>, Unavailable>);
    impl EventSourceReader for Fake {
        fn name(&self) -> &str {
            self.0
        }
        fn read(&self, _q: &EventQuery, _c: &CancelToken) -> Reading<EventBatch> {
            match &self.1 {
                Ok(ts) => Reading::Value(EventBatch {
                    events: ts
                        .iter()
                        .map(|t| {
                            Event::new(
                                Timestamp::new(*t, 0),
                                Severity::Info,
                                EventSource::File,
                                "m",
                                EventOrigin::new(self.0, t.to_string()),
                            )
                        })
                        .collect(),
                    ..EventBatch::default()
                }),
                Err(k) => Reading::missing_with(*k, "nope"),
            }
        }
    }

    #[test]
    fn merges_orders_reports_unavailable_and_skips_fallbacks() {
        let u = UnifiedEvents::new()
            .with_source(Box::new(Fake("a", Ok(vec![5, 1]))))
            .with_source(Box::new(Fake("b", Err(Unavailable::PermissionDenied))))
            .add_fallback(Box::new(Fake("c", Ok(vec![3]))))
            .with_source(Box::new(Fake("d", Ok(vec![2]))));
        let r = u.read(&EventQuery::default(), &CancelToken::new());
        assert_eq!(r.events.iter().map(|e| e.ts.wall_ms).collect::<Vec<_>>(), [1, 2, 5]);
        assert_eq!(r.sources.len(), 4);
        assert_eq!(r.sources[1].unavailable.as_ref().map(|m| m.kind), Some(Unavailable::PermissionDenied));
        assert!(r.sources[2].skipped_as_fallback);
        assert!(!format!("{u:?}").is_empty());

        let only_fallback = UnifiedEvents::new()
            .with_source(Box::new(Fake("j", Err(Unavailable::ServiceAbsent))))
            .add_fallback(Box::new(Fake("k", Ok(vec![9]))));
        let r = only_fallback.read(&EventQuery::default(), &CancelToken::new());
        assert_eq!(r.events.len(), 1);
        assert!(!r.sources[1].skipped_as_fallback);
    }
}
