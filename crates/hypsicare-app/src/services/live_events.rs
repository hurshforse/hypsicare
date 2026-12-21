//! Events of the live system for the Overview and the Processes side panel, and the journal reader the
//! Events view shares.
//!
//! [`LiveEvents`] is the [`EventSource`] of a real run. What it reads depends on whether a recording exists:
//!
//! * a recording is **active** (a writer holds its lock): the newest warnings and worse of that recording,
//!   through `hypsicare-analyze` (the same query layer as the Events view and the Timeline);
//! * otherwise: the warnings and worse of the **current boot's journal**, through `hypsicare-sysmgmt`'s
//!   readers, bounded to [`NOTABLE_READ_CAP`] events and cached for [`JOURNAL_TTL`] because reading the
//!   journal runs `journalctl`.
//!
//! When neither can be read the answer is `Unavailable` with the reason, never an empty list.

use super::source::{EventSource, RecentOrigin};
use hypsicare_analyze::query::EventRequest;
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{
    CancelToken, Event, EventFilter, Missing, Paths, Reading, RealCommandRunner, SessionId, Severity, SysRoot,
    TimeRange,
};
use hypsicare_store::{Order, SessionState, Store};
use hypsicare_sysmgmt::events::{BootSelector, EventQuery, JournalReader, KmsgReader, UnifiedEvents};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Events read from the journal of a live boot at most when browsing (the newest ones are kept).
pub(crate) const LIVE_EVENT_CAP: usize = 20_000;
/// Events read from the journal for the Overview list: warnings and worse, newest, this many at most.
pub(crate) const NOTABLE_READ_CAP: usize = 600;
/// How long an answer read from the journal is reused (the Overview asks every few seconds).
pub(crate) const JOURNAL_TTL: Duration = Duration::from_secs(45);
/// How long an answer read from the active recording is reused.
pub(crate) const RECORDING_TTL: Duration = Duration::from_secs(4);

/// The recording a writer holds right now (the newest one when several do).
pub(crate) fn active_session(paths: &Paths, cancel: &CancelToken) -> Option<SessionId> {
    let list = Store::new(paths).list_sessions_with(cancel).ok()?;
    list.into_iter().filter(|s| s.state() == SessionState::Active).map(|s| s.id).max()
}

/// What a live read returned.
#[derive(Debug, Clone, Default)]
pub(crate) struct LiveRead {
    /// Events in chronological order.
    pub events: Vec<Event>,
    /// More existed than the cap allowed.
    pub truncated: bool,
    /// Sources that could not be read, with the reason.
    pub gaps: Vec<String>,
}

/// What a live read is keyed by: the parts of a filter the journal reader applies itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveKey {
    /// Boot to read.
    pub boot: BootSelector,
    /// Time window.
    pub range: Option<TimeRange>,
    /// Minimum severity.
    pub min_severity: Option<Severity>,
    /// Unit.
    pub unit: Option<String>,
}

/// Reads the journal (kernel ring buffer as fallback) for `key`, newest `limit` events kept.
///
/// # Errors
/// Nothing could be read and the sources say why.
pub(crate) fn read_live_limited(key: &LiveKey, limit: usize, cancel: &CancelToken) -> Result<LiveRead, Missing> {
    let root = SysRoot::real();
    let runner = Arc::new(RealCommandRunner);
    let query = EventQuery {
        boot: key.boot.clone(),
        range: key.range,
        min_severity: key.min_severity,
        units: key.unit.iter().cloned().collect(),
        limit,
        ..EventQuery::default()
    };
    let unified = UnifiedEvents::new()
        .with_source(Box::new(JournalReader::new(runner)))
        .add_fallback(Box::new(KmsgReader::new(&root)));
    let res = unified.read(&query, cancel);
    let gaps: Vec<String> =
        res.sources.iter().filter_map(|s| s.unavailable.as_ref().map(|m| format!("{}: {m}", s.source))).collect();
    let truncated = res.sources.iter().any(|s| s.truncated);
    if res.events.is_empty() && !gaps.is_empty() {
        return Err(Missing::error(gaps.join("; ")));
    }
    Ok(LiveRead { events: res.events, truncated, gaps })
}

/// The browsing read of the Events view ([`LIVE_EVENT_CAP`] events).
///
/// # Errors
/// As [`read_live_limited`].
pub(crate) fn read_live(key: &LiveKey, cancel: &CancelToken) -> Result<LiveRead, Missing> {
    read_live_limited(key, LIVE_EVENT_CAP, cancel)
}

type Loader = dyn Fn(&LiveKey, usize, &CancelToken) -> Result<LiveRead, Missing> + Send + Sync;

struct Cached {
    at: Instant,
    ttl: Duration,
    n: usize,
    origin: RecentOrigin,
    answer: Reading<Vec<Event>>,
}

/// The event source of a real run (see the module documentation).
pub struct LiveEvents {
    paths: Paths,
    loader: Arc<Loader>,
    cache: Mutex<Option<Cached>>,
    origin: Mutex<RecentOrigin>,
}

impl std::fmt::Debug for LiveEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveEvents").finish_non_exhaustive()
    }
}

impl LiveEvents {
    /// Reads the recordings under `paths` and the journal of this machine.
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self::with_loader(paths, Arc::new(read_live_limited))
    }

    /// A source whose journal reader is `loader` (tests: no real `journalctl`).
    pub(crate) fn with_loader(paths: Paths, loader: Arc<Loader>) -> Self {
        Self { paths, loader, cache: Mutex::new(None), origin: Mutex::new(RecentOrigin::Unknown) }
    }

    fn active_session(&self, cancel: &CancelToken) -> Option<SessionId> {
        active_session(&self.paths, cancel)
    }

    fn read_recording(&self, id: &SessionId, n: usize, cancel: &CancelToken) -> Result<Vec<Event>, Missing> {
        let store = Store::new(&self.paths);
        let q = Query::new(&store, Scope::All).with_cancel(cancel.clone());
        let sq = q.session(id).map_err(|e| Missing::error(e.to_string()))?;
        let res = sq
            .events(&EventRequest {
                filter: EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::any() },
                limit: n,
                want_total: false,
                order: Order::Newest,
                ..EventRequest::default()
            })
            .map_err(|e| Missing::error(e.to_string()))?;
        Ok(res.events.into_iter().map(|h| h.event).collect())
    }

    fn read_journal(&self, n: usize, cancel: &CancelToken) -> Reading<Vec<Event>> {
        let key =
            LiveKey { boot: BootSelector::Current, range: None, min_severity: Some(Severity::Warning), unit: None };
        match (self.loader)(&key, NOTABLE_READ_CAP.max(n), cancel) {
            Err(m) => Reading::Unavailable(m),
            Ok(read) => {
                let mut v = read.events;
                v.reverse();
                v.truncate(n);
                Reading::Value(v)
            }
        }
    }
}

impl EventSource for LiveEvents {
    fn recent(&self, n: usize, cancel: &CancelToken) -> Reading<Vec<Event>> {
        if let Some(c) = self.cache.lock().as_ref()
            && c.n >= n
            && c.at.elapsed() < c.ttl
        {
            *self.origin.lock() = c.origin.clone();
            return c.answer.clone().map(|mut v| {
                v.truncate(n);
                v
            });
        }
        let (origin, ttl, answer) = match self.active_session(cancel) {
            Some(id) => match self.read_recording(&id, n, cancel) {
                Ok(v) => (RecentOrigin::Recording(id), RECORDING_TTL, Reading::Value(v)),
                // a recording that cannot be read is said so; the journal is not silently put in its place
                Err(m) => (RecentOrigin::Recording(id), RECORDING_TTL, Reading::Unavailable(m)),
            },
            None => (RecentOrigin::Journal, JOURNAL_TTL, self.read_journal(n, cancel)),
        };
        if !cancel.is_cancelled() {
            *self.cache.lock() =
                Some(Cached { at: Instant::now(), ttl, n, origin: origin.clone(), answer: answer.clone() });
        }
        *self.origin.lock() = origin;
        answer
    }

    fn origin(&self) -> RecentOrigin {
        self.origin.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{
        BootId, EndReason, EventOrigin, EventSource as Src, HostIdent, Record, RecorderConfig, Timestamp,
    };
    use hypsicare_store::{NewSession, SessionWriter, WriterConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn event(i: i64, sev: Severity, m: &str) -> Event {
        Event::new(
            Timestamp::new(1_800_000_000_000 + i, 0),
            sev,
            Src::Journal,
            m,
            EventOrigin::new("t", format!("e{i}")),
        )
    }

    fn loader(events: Vec<Event>, calls: Arc<AtomicUsize>) -> Arc<Loader> {
        Arc::new(move |key, limit, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(key.min_severity, Some(Severity::Warning), "only warnings and worse are asked for");
            assert_eq!(key.boot, BootSelector::Current);
            assert!(limit >= 5);
            Ok(LiveRead { events: events.clone(), ..LiveRead::default() })
        })
    }

    fn writer(paths: &Paths, msgs: &[&str]) -> SessionWriter {
        let store = Store::new(paths);
        let base = 1_800_000_000_000_i64;
        let mut w = SessionWriter::create(
            &store,
            NewSession {
                session: Some(SessionId::new(base, 3)),
                boot_id: BootId("c".repeat(32)),
                ts: Timestamp::new(base, 0),
                app_version: "test".into(),
                host: HostIdent {
                    hostname: Reading::Value("h".into()),
                    kernel_release: Reading::Value("6".into()),
                    os_pretty_name: Reading::Value("L".into()),
                    arch: "x86_64".into(),
                },
                recorder_config: RecorderConfig::default(),
            },
            WriterConfig::default(),
        )
        .expect("session");
        for (i, m) in msgs.iter().enumerate() {
            w.append(&Record::Event(event(1_000 * (i as i64 + 1), Severity::Warning, m))).expect("append");
        }
        w.append(&Record::Event(event(9_000, Severity::Info, "chatter"))).expect("append");
        w
    }

    #[test]
    fn without_a_recording_the_journal_of_this_boot_is_read_once_and_cached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let calls = Arc::new(AtomicUsize::new(0));
        let evs = (1..=8).map(|i| event(i, Severity::Warning, &format!("w{i}"))).collect();
        let src = LiveEvents::with_loader(Paths::under(dir.path()), loader(evs, calls.clone()));
        let c = CancelToken::new();
        let a = src.recent(5, &c);
        let Reading::Value(v) = a else { panic!("{a:?}") };
        assert_eq!(v.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["w8", "w7", "w6", "w5", "w4"]);
        assert_eq!(src.origin(), RecentOrigin::Journal);
        let _ = src.recent(3, &c);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the second ask is served from the cache");
    }

    #[test]
    fn a_journal_that_cannot_be_read_is_unavailable_not_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let l: Arc<Loader> = Arc::new(|_, _, _| Err(Missing::error("journalctl: not found")));
        let src = LiveEvents::with_loader(Paths::under(dir.path()), l);
        let r = src.recent(5, &CancelToken::new());
        let m = r.missing_reason().expect("unavailable");
        assert!(m.detail.contains("journalctl"), "{m:?}");
    }

    #[test]
    fn an_active_recording_is_read_through_the_query_layer_and_not_the_journal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let w = writer(&paths, &["disk slow", "link down"]);
        let calls = Arc::new(AtomicUsize::new(0));
        let src = LiveEvents::with_loader(paths, loader(Vec::new(), calls.clone()));
        let r = src.recent(5, &CancelToken::new());
        let Reading::Value(v) = r else { panic!("{r:?}") };
        assert_eq!(v.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["link down", "disk slow"]);
        assert!(matches!(src.origin(), RecentOrigin::Recording(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "the journal is not touched while a recording answers");
        drop(w);
    }

    #[test]
    fn an_ended_recording_does_not_count_as_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let mut w = writer(&paths, &["old"]);
        w.append(&Record::SessionEnd { ts: Timestamp::new(1_800_000_100_000, 0), reason: EndReason::CleanStop })
            .expect("end");
        drop(w);
        let calls = Arc::new(AtomicUsize::new(0));
        let src = LiveEvents::with_loader(paths, loader(vec![event(1, Severity::Error, "j")], calls.clone()));
        let _ = src.recent(5, &CancelToken::new());
        assert_eq!(src.origin(), RecentOrigin::Journal);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
