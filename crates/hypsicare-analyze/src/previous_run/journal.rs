//! The injected source of operating-system logs for the previous-run analysis.
//!
//! The analysis never touches the real journal itself: a caller passes a [`JournalSource`]. The GUI wires
//! one that reads journald through `hypsicare-sysmgmt`; tests pass a [`StaticJournal`]; and
//! [`StoreJournal`] answers from the events the recorder already stored (so the analysis also works for
//! history the journal has rotated away, and for the MCP server, which must not read logs itself).
//!
//! The trait is named `JournalSource` (not `EventSource`) because `hypsicare_core::EventSource` is the enum
//! that says where an *event* came from.

use crate::query::Query;
use hypsicare_core::{BootId, CancelToken, Event, EventFilter, Missing, Reading, TimeRange, Unavailable};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One boot the journal knows about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalBoot {
    /// The boot.
    pub boot_id: BootId,
    /// Time of its first entry (unix ms).
    pub first_ms: i64,
    /// Time of its last entry (unix ms).
    pub last_ms: i64,
}

/// Events of one boot.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct JournalBatch {
    /// Events in chronological order.
    pub events: Vec<Event>,
    /// More events existed than were returned.
    pub truncated: bool,
    /// Entries that could not be parsed and were skipped.
    pub malformed: u64,
    /// Remarks about completeness.
    pub notes: Vec<String>,
}

/// A source of operating-system logs, queried by boot id.
///
/// `Reading::Unavailable` carries the reason: [`Unavailable::ServiceAbsent`] when there is no journal
/// (not installed, not running, or none configured), [`Unavailable::PermissionDenied`] when the user may not
/// read it, [`Unavailable::NotPresent`] when the boot is not retained (rotated or vacuumed away), and
/// [`Unavailable::Error`] otherwise.
pub trait JournalSource: Send + Sync {
    /// The boots the journal retains.
    fn boots(&self, cancel: &CancelToken) -> Reading<Vec<JournalBoot>>;

    /// `true` when this source reads the operating system's own journal. A source that merely replays what
    /// the recorder already stored (see [`StoreJournal`]) holds nothing after the last saved record and so
    /// cannot rule out a late orderly shutdown or a kernel error; the analysis does not count it as journal
    /// availability.
    fn is_system_journal(&self) -> bool {
        true
    }

    /// Events of `boot` inside `range` (everything of the boot for `None`), at most `limit`.
    fn read_boot(
        &self,
        boot: &BootId,
        range: Option<TimeRange>,
        limit: usize,
        cancel: &CancelToken,
    ) -> Reading<JournalBatch>;
}

/// An in-memory [`JournalSource`] for tests and for hosts that already hold the data.
#[derive(Debug, Clone, Default)]
pub struct StaticJournal {
    boots: Option<Reading<Vec<JournalBoot>>>,
    batches: BTreeMap<BootId, Reading<JournalBatch>>,
}

impl StaticJournal {
    /// A journal that is absent (`boots()` and every read say `ServiceAbsent`).
    #[must_use]
    pub fn absent() -> Self {
        Self::default()
    }

    /// Sets the answer of `boots()`.
    #[must_use]
    pub fn with_boots(mut self, boots: Reading<Vec<JournalBoot>>) -> Self {
        self.boots = Some(boots);
        self
    }

    /// Adds a retained boot with its events (also adds it to the boot list).
    #[must_use]
    pub fn with_boot(mut self, boot: BootId, events: Vec<Event>) -> Self {
        let first_ms = events.iter().map(|e| e.ts.wall_ms).min().unwrap_or(0);
        let last_ms = events.iter().map(|e| e.ts.wall_ms).max().unwrap_or(first_ms);
        let entry = JournalBoot { boot_id: boot.clone(), first_ms, last_ms };
        match &mut self.boots {
            Some(Reading::Value(v)) => v.push(entry),
            _ => self.boots = Some(Reading::Value(vec![entry])),
        }
        self.batches.insert(boot, Reading::Value(JournalBatch { events, ..JournalBatch::default() }));
        self
    }

    /// Makes reading `boot` fail with the given answer.
    #[must_use]
    pub fn with_read_result(mut self, boot: BootId, r: Reading<JournalBatch>) -> Self {
        self.batches.insert(boot, r);
        self
    }
}

impl JournalSource for StaticJournal {
    fn boots(&self, _cancel: &CancelToken) -> Reading<Vec<JournalBoot>> {
        self.boots
            .clone()
            .unwrap_or_else(|| Reading::Unavailable(Missing::service_absent("no journal source is configured")))
    }

    fn read_boot(
        &self,
        boot: &BootId,
        range: Option<TimeRange>,
        limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<JournalBatch> {
        if self.boots.is_none() && self.batches.is_empty() {
            return Reading::Unavailable(Missing::service_absent("no journal source is configured"));
        }
        match self.batches.get(boot) {
            Some(Reading::Value(b)) => {
                let mut b = b.clone();
                if let Some(r) = range {
                    b.events.retain(|e| r.contains(e.ts.wall_ms));
                }
                if b.events.len() > limit {
                    let drop = b.events.len() - limit;
                    b.events.drain(..drop);
                    b.truncated = true;
                }
                Reading::Value(b)
            }
            Some(other) => other.clone(),
            None => Reading::Unavailable(Missing::not_present("this boot is not retained by the journal")),
        }
    }
}

/// A [`JournalSource`] backed by the events the recorder stored, read through a scope-bound [`Query`].
/// It sees only what the recorder followed and what the scope allows; it says so in its notes. It is not the
/// system journal ([`JournalSource::is_system_journal`] is `false`): it holds nothing after the last saved
/// record, so the classification does not count it as journal availability.
#[derive(Debug, Clone)]
pub struct StoreJournal {
    query: Query,
}

impl StoreJournal {
    /// Wraps a query layer.
    #[must_use]
    pub fn new(query: Query) -> Self {
        Self { query }
    }
}

const STORE_NOTE: &str = "events come from the Hypsicare recording, not from the system journal";

impl JournalSource for StoreJournal {
    fn is_system_journal(&self) -> bool {
        false
    }

    fn boots(&self, _cancel: &CancelToken) -> Reading<Vec<JournalBoot>> {
        match self.query.list_boots() {
            Ok(boots) => Reading::Value(
                boots
                    .into_iter()
                    .filter_map(|b| {
                        Some(JournalBoot { boot_id: b.boot_id, first_ms: b.first_ms?, last_ms: b.last_ms? })
                    })
                    .collect(),
            ),
            Err(e) => Reading::Unavailable(Missing::error(e.to_string())),
        }
    }

    fn read_boot(
        &self,
        boot: &BootId,
        range: Option<TimeRange>,
        limit: usize,
        _cancel: &CancelToken,
    ) -> Reading<JournalBatch> {
        let sessions = match self.query.list_sessions() {
            Ok(s) => s,
            Err(e) => return Reading::Unavailable(Missing::error(e.to_string())),
        };
        let mut events: Vec<Event> = Vec::new();
        let mut found = false;
        let mut truncated = false;
        for s in sessions.iter().filter(|s| s.boot_ids.contains(boot)) {
            found = true;
            let Ok(sq) = self.query.session(&s.id) else { continue };
            let filter = EventFilter { boot: Some(boot.clone()), range, ..EventFilter::any() };
            match sq.collect_events(&filter, limit.saturating_sub(events.len())) {
                Ok((hits, t)) => {
                    truncated |= t;
                    events.extend(hits.into_iter().map(|h| h.event));
                }
                Err(e) => return Reading::Unavailable(Missing::error(e.to_string())),
            }
        }
        if !found {
            return Reading::Unavailable(Missing::with_detail(
                Unavailable::NotPresent,
                "no recorded session holds this boot",
            ));
        }
        events.sort_by_key(|e| e.ts);
        Reading::Value(JournalBatch { events, truncated, malformed: 0, notes: vec![STORE_NOTE.to_string()] })
    }
}
