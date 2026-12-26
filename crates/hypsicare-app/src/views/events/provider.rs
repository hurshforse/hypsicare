//! Where the Events view gets its events from: the [`EventsProvider`] trait, the real implementation (stored
//! sessions through `hypsicare-analyze`, the live and the previous boot through the `hypsicare-sysmgmt`
//! readers) and the density histogram both share.

pub(crate) use crate::services::live_events::LIVE_EVENT_CAP;
use crate::services::live_events::read_live;
pub(crate) use crate::services::live_events::{LiveKey, LiveRead};
use crate::units::format_utc_datetime;
use hypsicare_analyze::query::{EventCursor, EventRequest};
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{
    CancelToken, Event, EventFilter, EventOrigin, Missing, Paths, Reading, SessionId, Severity, TimeRange,
};
use hypsicare_store::{Order, Store};
use hypsicare_sysmgmt::events::BootSelector;
use parking_lot::Mutex;
use std::sync::Arc;

/// Stored events scanned for the density strip at most.
pub(crate) const DENSITY_SCAN_CAP: usize = 20_000;
/// Number of buckets of the density strip.
pub(crate) const DENSITY_BUCKETS: usize = 96;

/// What a choice of the boot selector reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChoiceKind {
    /// The journal of the current boot.
    CurrentBoot,
    /// The journal of the boot before.
    PreviousBoot,
    /// One recorded session in the store.
    Session(SessionId),
    /// Everything retained in the demo.
    DemoAll,
    /// A demo source that cannot be read.
    DemoUnreadable,
}

/// One entry of the boot selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootChoice {
    /// Stable id.
    pub id: String,
    /// What the selector shows.
    pub label: String,
    /// What it reads.
    pub kind: ChoiceKind,
}

/// One request for a page of events.
#[derive(Debug, Clone)]
pub(crate) struct PageRequest {
    /// Where to read.
    pub choice: BootChoice,
    /// Which events.
    pub filter: EventFilter,
    /// Newest or oldest first.
    pub order: Order,
    /// Continue after this cursor (from the previous page).
    pub cursor: Option<String>,
    /// Page size.
    pub limit: usize,
    /// Read the source again instead of answering from what was read before.
    pub fresh: bool,
}

/// A page of events in display order.
#[derive(Debug, Clone, Default)]
pub(crate) struct Page {
    /// The events.
    pub events: Vec<Event>,
    /// Cursor of the next page, `None` at the end.
    pub next: Option<String>,
    /// Number of matches, when counted.
    pub total: Option<u64>,
    /// `total` is a lower bound (the count or the read was capped).
    pub total_is_lower_bound: bool,
    /// Remarks about completeness: something could not be read.
    pub notes: Vec<String>,
    /// How far a capped read reaches. Not a failure: the source holds more than is read at once.
    pub limit: Option<String>,
}

/// Event counts over time, by severity class.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Density {
    /// Start of the first bucket (unix ms).
    pub start_ms: i64,
    /// End of the last bucket (unix ms).
    pub end_ms: i64,
    /// Per bucket `[error or worse, warning, notice or info, debug]`.
    pub buckets: Vec<[u32; 4]>,
    /// The strip was computed from this many events only (a cap was hit).
    pub sampled: Option<usize>,
}

impl Density {
    /// Buckets `events` (any order) over their own time span.
    pub(crate) fn of<'a>(events: impl Iterator<Item = &'a Event>, sampled: Option<usize>) -> Self {
        let evs: Vec<(i64, Severity)> = events.map(|e| (e.ts.wall_ms, e.severity)).collect();
        let (Some(lo), Some(hi)) = (evs.iter().map(|e| e.0).min(), evs.iter().map(|e| e.0).max()) else {
            return Self::default();
        };
        let end = hi + 1;
        let span = (end - lo).max(1);
        let mut buckets = vec![[0_u32; 4]; DENSITY_BUCKETS];
        for (ts, sev) in evs {
            let i = usize::try_from(
                ((ts - lo) as i128 * DENSITY_BUCKETS as i128 / span as i128).clamp(0, DENSITY_BUCKETS as i128 - 1),
            )
            .unwrap_or(0);
            let class = match sev {
                Severity::Emergency | Severity::Alert | Severity::Critical | Severity::Error => 0,
                Severity::Warning => 1,
                Severity::Notice | Severity::Info => 2,
                Severity::Debug => 3,
            };
            buckets[i][class] = buckets[i][class].saturating_add(1);
        }
        Self { start_ms: lo, end_ms: end, buckets, sampled }
    }

    /// The time range of bucket `i`.
    pub(crate) fn bucket_range(&self, i: usize) -> TimeRange {
        let span = (self.end_ms - self.start_ms).max(1);
        let n = self.buckets.len().max(1) as i64;
        let a = self.start_ms + span * i as i64 / n;
        let b = self.start_ms + span * (i as i64 + 1) / n;
        TimeRange::new(a, b.max(a + 1))
    }

    /// The largest bucket total.
    pub(crate) fn max_total(&self) -> u32 {
        self.buckets.iter().map(|b| b.iter().sum::<u32>()).max().unwrap_or(0)
    }
}

/// What the Events view needs from the system.
pub(crate) trait EventsProvider: Send + Sync {
    /// The entries of the boot selector, and remarks (for example "stored sessions could not be listed").
    fn choices(&self, cancel: &CancelToken) -> (Vec<BootChoice>, Vec<String>);
    /// A page of events. `Err` says why the source cannot be read.
    fn page(&self, req: &PageRequest, cancel: &CancelToken) -> Result<Page, Missing>;
    /// The density strip of the events a request matches.
    fn density(&self, req: &PageRequest, cancel: &CancelToken) -> Result<Density, Missing>;
    /// Finds one event by its origin locator.
    fn locate(&self, origin: &EventOrigin, cancel: &CancelToken) -> Reading<Event>;
}

// ---- the real provider --------------------------------------------------------------------------------------

type LiveLoader = dyn Fn(&LiveKey, &CancelToken) -> Result<LiveRead, Missing> + Send + Sync;

/// The real machine.
pub(crate) struct RealEvents {
    paths: Paths,
    loader: Arc<LiveLoader>,
    cache: Mutex<Option<(LiveKey, Arc<LiveRead>)>>,
}

impl RealEvents {
    /// Reads the journal and `/dev/kmsg` of this machine and the store under `paths`.
    pub(crate) fn new(paths: Paths) -> Self {
        Self::with_loader(paths, Arc::new(read_live))
    }

    /// A provider with its own live reader (tests).
    pub(crate) fn with_loader(paths: Paths, loader: Arc<LiveLoader>) -> Self {
        Self { paths, loader, cache: Mutex::new(None) }
    }

    fn live(&self, key: &LiveKey, fresh: bool, cancel: &CancelToken) -> Result<Arc<LiveRead>, Missing> {
        {
            let mut cache = self.cache.lock();
            if fresh {
                // also when the read below fails: the old events must not come back as an answer to "Try again"
                *cache = None;
            } else if let Some((k, v)) = cache.as_ref()
                && k == key
            {
                return Ok(Arc::clone(v));
            }
        }
        let read = Arc::new((self.loader)(key, cancel)?);
        // a cancelled read may end after the one that replaced it
        if !cancel.is_cancelled() {
            *self.cache.lock() = Some((key.clone(), Arc::clone(&read)));
        }
        Ok(read)
    }

    fn live_key(choice: &BootChoice, f: &EventFilter) -> Option<LiveKey> {
        let boot = match choice.kind {
            ChoiceKind::CurrentBoot => BootSelector::Current,
            ChoiceKind::PreviousBoot => BootSelector::Previous(1),
            _ => return None,
        };
        Some(LiveKey { boot, range: f.range, min_severity: f.min_severity, unit: f.unit.clone() })
    }

    fn live_matches<'a>(read: &'a LiveRead, f: &EventFilter) -> Vec<&'a Event> {
        read.events.iter().filter(|e| f.matches(e)).collect()
    }
}

/// Whether a boot may hold more than was read. A reader that was asked for [`LIVE_EVENT_CAP`] events and returned
/// that many does not always say that it stopped there.
fn capped(read: &LiveRead) -> bool {
    read.truncated || read.events.len() >= LIVE_EVENT_CAP
}

/// What to say when a boot holds more than was read: how much was read, and from when on.
fn truncated_note(read: &[Event]) -> String {
    let since =
        read.first().map_or_else(String::new, |e| format!(", from {} UTC on", format_utc_datetime(e.ts.wall_ms)));
    format!(
        "At most the newest {} events of this boot are read; this time {} were{since}. Narrow the time range to reach older ones.",
        super::group(LIVE_EVENT_CAP as u64),
        super::group(read.len() as u64)
    )
}

fn offset(cursor: &Option<String>) -> usize {
    cursor.as_deref().and_then(|c| c.parse().ok()).unwrap_or(0)
}

impl EventsProvider for RealEvents {
    fn choices(&self, cancel: &CancelToken) -> (Vec<BootChoice>, Vec<String>) {
        let mut v = vec![
            BootChoice {
                id: "live-current".into(),
                label: "Current boot (live)".into(),
                kind: ChoiceKind::CurrentBoot,
            },
            BootChoice {
                id: "live-previous".into(),
                label: "Previous boot (live)".into(),
                kind: ChoiceKind::PreviousBoot,
            },
        ];
        let mut notes = Vec::new();
        let store = Store::new(&self.paths);
        match Query::new(&store, Scope::All).with_cancel(cancel.clone()).list_sessions() {
            Ok(mut sessions) => {
                sessions.sort_by_key(|s| std::cmp::Reverse(s.start_ms));
                for s in sessions.into_iter().take(20) {
                    let when = s.start_ms.map(crate::units::format_utc_datetime).unwrap_or_default();
                    v.push(BootChoice {
                        id: format!("session-{}", s.id.0),
                        label: format!("Recorded session {when}"),
                        kind: ChoiceKind::Session(s.id),
                    });
                }
            }
            Err(e) => notes.push(format!("recorded sessions could not be listed: {e}")),
        }
        (v, notes)
    }

    fn page(&self, req: &PageRequest, cancel: &CancelToken) -> Result<Page, Missing> {
        match &req.choice.kind {
            ChoiceKind::Session(id) => {
                let store = Store::new(&self.paths);
                let q = Query::new(&store, Scope::All).with_cancel(cancel.clone());
                let sq = q.session(id).map_err(|e| Missing::error(e.to_string()))?;
                let res = sq
                    .events(&EventRequest {
                        filter: req.filter.clone(),
                        limit: req.limit,
                        cursor: req.cursor.clone().map(EventCursor),
                        order: req.order,
                        want_total: req.cursor.is_none(),
                    })
                    .map_err(|e| Missing::error(e.to_string()))?;
                let mut notes = Vec::new();
                if res.skipped_frames > 0 {
                    let damaged = crate::widgets::chips::count(
                        res.skipped_frames,
                        "damaged record frame of the recording was",
                        "damaged record frames of the recording were",
                    );
                    notes.push(format!("{damaged} skipped"));
                }
                Ok(Page {
                    events: res.events.into_iter().map(|h| h.event).collect(),
                    next: res.next.map(|c| c.0),
                    total: res.total,
                    total_is_lower_bound: res.total_is_lower_bound,
                    notes,
                    limit: None,
                })
            }
            ChoiceKind::CurrentBoot | ChoiceKind::PreviousBoot => {
                let key =
                    Self::live_key(&req.choice, &req.filter).ok_or_else(|| Missing::unsupported("no such source"))?;
                let read = self.live(&key, req.fresh, cancel)?;
                let matched = Self::live_matches(&read, &req.filter);
                let total = matched.len();
                let start = offset(&req.cursor).min(total);
                let end = (start + req.limit).min(total);
                let slice: Vec<Event> = match req.order {
                    Order::Newest => matched.iter().rev().skip(start).take(end - start).map(|e| (*e).clone()).collect(),
                    _ => matched.iter().skip(start).take(end - start).map(|e| (*e).clone()).collect(),
                };
                Ok(Page {
                    events: slice,
                    next: (end < total).then(|| end.to_string()),
                    total: Some(total as u64),
                    total_is_lower_bound: capped(&read),
                    notes: read.gaps.clone(),
                    limit: capped(&read).then(|| truncated_note(&read.events)),
                })
            }
            _ => Err(Missing::unsupported("this source belongs to the demo")),
        }
    }

    fn density(&self, req: &PageRequest, cancel: &CancelToken) -> Result<Density, Missing> {
        match &req.choice.kind {
            ChoiceKind::CurrentBoot | ChoiceKind::PreviousBoot => {
                let key =
                    Self::live_key(&req.choice, &req.filter).ok_or_else(|| Missing::unsupported("no such source"))?;
                let read = self.live(&key, req.fresh, cancel)?;
                let matched = Self::live_matches(&read, &req.filter);
                Ok(Density::of(matched.into_iter(), capped(&read).then_some(read.events.len())))
            }
            ChoiceKind::Session(_) => {
                let mut collected: Vec<Event> = Vec::new();
                let mut cursor = None;
                let mut capped = false;
                loop {
                    let page = self.page(
                        &PageRequest { cursor: cursor.clone(), limit: 1000, order: Order::Newest, ..req.clone() },
                        cancel,
                    )?;
                    collected.extend(page.events);
                    cursor = page.next;
                    if cursor.is_none() {
                        break;
                    }
                    if collected.len() >= DENSITY_SCAN_CAP {
                        capped = true;
                        break;
                    }
                }
                Ok(Density::of(collected.iter(), capped.then_some(collected.len())))
            }
            _ => Err(Missing::unsupported("this source belongs to the demo")),
        }
    }

    fn locate(&self, origin: &EventOrigin, cancel: &CancelToken) -> Reading<Event> {
        let find = |r: &LiveRead| r.events.iter().find(|e| &e.origin == origin).cloned();
        let cached = self.cache.lock().clone();
        let found = cached.and_then(|(key, read)| {
            // An event logged after that read is in the log only. The second read is not kept: the cursor of the
            // pages on screen counts in the first one.
            find(&read).or_else(|| (self.loader)(&key, cancel).ok().as_ref().and_then(find))
        });
        match found {
            Some(e) => Reading::Value(e),
            None => Reading::Unavailable(Missing::unsupported(
                "an event can only be found again while its source is loaded; pick the boot or session it came from",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, EventSource, Severity, Timestamp};

    #[test]
    fn the_truncation_note_names_what_was_read() {
        let e = Event::new(
            Timestamp::new(0, 0),
            Severity::Warning,
            EventSource::Journal,
            "x".to_string(),
            EventOrigin::new("journal", "s=a".to_string()),
        );
        let full = LiveRead { events: vec![e.clone(); LIVE_EVENT_CAP], truncated: false, gaps: Vec::new() };
        assert!(capped(&full), "a read that filled the cap may have left events behind");
        assert!(!capped(&LiveRead { events: vec![e.clone()], truncated: false, gaps: Vec::new() }));
        let note = truncated_note(&[e.clone(), e]);
        assert!(note.contains("this time 2 were, from 1970-01-01"), "{note}");
    }
}
