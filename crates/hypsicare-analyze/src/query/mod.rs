//! The one data-access layer behind the GUI, the MCP server and the Markdown export.
//!
//! [`Query`] is bound to a [`Scope`] at construction. Everything it returns is clipped to that scope and is
//! checked against it a second time item by item. Every returned item carries [`Provenance`]. Ordering is
//! deterministic (sessions by id, events by store position, tests by first appearance, metrics by id), and
//! no result contains a hash map, a non-finite float or the current time, so the same store and the same
//! request always serialise to the same bytes.
//!
//! One session is read through a [`SessionQuery`] (`Query::session`), which the timeline, previous-run,
//! incident and compare modules use too: they therefore cannot read outside the scope either.

mod cursor;
mod types;
pub(crate) mod window;

pub use types::{
    BootEnd, BootSummary, EventCursor, EventHit, EventSearch, GapItem, GapsResult, InventoryDiff, InventoryEntry,
    MetricEntry, Provenance, SeriesResult, ServiceChangeItem, SessionSummary, SnapshotPick, TestEntry, TestState,
    TestsResult, UNFINISHED_TEST_REASON,
};

use crate::error::{AnalyzeError, Result};
use crate::scope::Scope;
use hypsicare_core::{
    BootId, CancelToken, Event, EventFilter, MetricId, Record, SessionId, Stats, TimeRange, Timestamp, Verdict,
};
use hypsicare_store::{
    KindSet, Order, RecordKind, RecordPos, SessionInfo, SessionReader, SessionStartInfo, SessionState, Store,
    TestRunInfo,
};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use window::MetricWindow;

/// Largest event page a caller may ask for.
pub const MAX_EVENT_PAGE: usize = 1000;
/// Counting matches for [`EventSearch::total`] stops here (the total is then flagged as a lower bound).
pub const TOTAL_COUNT_CAP: u64 = 1_000_000;
/// Most buckets a series may have through this layer.
pub const MAX_SERIES_BUCKETS: usize = 2000;

/// A search over the events of one session.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EventRequest {
    /// Which events. Its `range` is clipped to the scope; the scope's own event filter is applied on top.
    pub filter: EventFilter,
    /// Page size, clamped to `1..=`[`MAX_EVENT_PAGE`].
    pub limit: usize,
    /// Continue after the page that returned this cursor.
    pub cursor: Option<EventCursor>,
    /// Oldest first (append order) or newest first.
    pub order: Order,
    /// Also count all matches (a scan of the matching time range).
    pub want_total: bool,
}

impl Default for EventRequest {
    fn default() -> Self {
        Self { filter: EventFilter::any(), limit: 100, cursor: None, order: Order::Oldest, want_total: true }
    }
}

/// Inventory snapshots of a session as the scope allows them.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InventoryList {
    /// The session.
    pub session: SessionId,
    /// Snapshots, oldest first.
    pub entries: Vec<InventoryEntry>,
    /// Snapshots withheld because a view scope cannot place them inside the visible range.
    pub withheld: u64,
    /// Frames that could not be read.
    pub skipped_frames: u64,
}

/// One boot as the session recorded it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BootSpan {
    /// The boot.
    pub boot_id: BootId,
    /// Time of its `SessionStart` record.
    pub start: Timestamp,
    /// End (unix ms, exclusive): the next boot's start in the same session, else the last record + 1.
    pub end_ms: i64,
    /// `true` for the newest boot of the session.
    pub is_last: bool,
    /// `false` when a view scope ends before this boot does: `end_ms` is then the view's end, not the
    /// boot's.
    pub end_visible: bool,
    /// The recorder's configured sampling interval for this boot.
    pub metrics_interval_ms: u64,
    /// The recorder's configured checkpoint (flush and `fdatasync`) interval for this boot, in seconds. After
    /// a power cut up to this much of the newest data may be missing.
    #[serde(default)]
    pub checkpoint_interval_secs: u64,
    /// Position of the `SessionStart` record (`segment:offset`).
    pub position: String,
}

impl BootSpan {
    /// `start .. end` as a range.
    #[must_use]
    pub fn range(&self) -> TimeRange {
        TimeRange::new(self.start.wall_ms, self.end_ms.max(self.start.wall_ms))
    }
}

/// The scope-bound query layer over a [`Store`].
#[derive(Debug, Clone)]
pub struct Query {
    store: Store,
    scope: Scope,
    cancel: CancelToken,
}

impl Query {
    /// A query layer over `store` that can only show what `scope` allows.
    #[must_use]
    pub fn new(store: &Store, scope: Scope) -> Self {
        Self { store: store.clone(), scope, cancel: CancelToken::new() }
    }

    /// Replaces the cancellation token (long scans poll it).
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// The scope every answer is clipped to.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// The cancellation token.
    #[must_use]
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    pub(crate) fn check(&self) -> Result<()> {
        check(&self.cancel)
    }

    /// Sessions in scope, oldest first (by id, which sorts by start time).
    ///
    /// # Errors
    /// [`AnalyzeError::Store`], [`AnalyzeError::Cancelled`].
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        let infos: Vec<SessionInfo> = match &self.scope {
            Scope::All => self.store.list_sessions_with(&self.cancel)?,
            other => match other.only_session() {
                Some(id) => match self.store.session_info_with(id, &self.cancel) {
                    Ok(i) => vec![i],
                    Err(hypsicare_store::StoreError::NotFound(_)) => Vec::new(),
                    Err(e) => return Err(e.into()),
                },
                None => Vec::new(),
            },
        };
        let mut out: Vec<SessionSummary> = infos.iter().map(|i| summarize(i, &self.scope)).collect();
        for s in &mut out {
            if s.restricted {
                // Only boots whose recorded span overlaps the view are disclosed. A boot known only from
                // event stamps has no span and cannot be shown to lie inside the view.
                let visible: Vec<BootId> = self.session(&s.id)?.boot_spans()?.into_iter().map(|b| b.boot_id).collect();
                s.boot_ids.retain(|b| visible.contains(b));
                s.provenance.boot = s.boot_ids.first().cloned();
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    /// Boots in scope with their recording state and time span, oldest first.
    ///
    /// # Errors
    /// As [`Self::list_sessions`].
    pub fn list_boots(&self) -> Result<Vec<BootSummary>> {
        let mut acc: BTreeMap<BootId, BootSummary> = BTreeMap::new();
        for s in self.list_sessions()? {
            self.check()?;
            let sq = self.session(&s.id)?;
            let spans = sq.boot_spans()?;
            let mut seen: Vec<BootId> = Vec::new();
            let restricted = s.restricted;
            for sp in &spans {
                seen.push(sp.boot_id.clone());
                let end = if !sp.end_visible {
                    BootEnd::NotVisible
                } else if sp.is_last {
                    match s.state {
                        Some(SessionState::Active) => BootEnd::StillRecording,
                        Some(SessionState::EndedCleanly(r)) => BootEnd::Recorded(r),
                        Some(SessionState::Unterminated) => BootEnd::NoEndRecord,
                        None => BootEnd::NotVisible,
                    }
                } else {
                    BootEnd::NoEndRecord
                };
                merge_boot(&mut acc, &sp.boot_id, Some(sp.start.wall_ms), Some(sp.end_ms), end, &s);
            }
            // Boots known only from event stamps have no SessionStart: no time span.
            for b in &s.boot_ids {
                if !restricted && !seen.contains(b) {
                    merge_boot(&mut acc, b, None, None, BootEnd::NoEndRecord, &s);
                }
            }
        }
        let mut out: Vec<BootSummary> = acc.into_values().collect();
        out.sort_by(|a, b| {
            (a.first_ms.is_none(), a.first_ms, &a.boot_id).cmp(&(b.first_ms.is_none(), b.first_ms, &b.boot_id))
        });
        Ok(out)
    }

    /// Opens one session for querying.
    ///
    /// # Errors
    /// [`AnalyzeError::OutOfScope`] if the session is not in scope; [`AnalyzeError::UnknownSession`] if it
    /// does not exist.
    pub fn session(&self, id: &SessionId) -> Result<SessionQuery> {
        if !self.scope.allows_session(id) {
            return Err(AnalyzeError::OutOfScope { what: format!("session {id}") });
        }
        let reader = self.store.open_session_with(id, &self.cancel).map_err(|e| match e {
            hypsicare_store::StoreError::NotFound(_) => AnalyzeError::UnknownSession(id.clone()),
            other => other.into(),
        })?;
        Ok(SessionQuery {
            id: id.clone(),
            reader,
            scope: self.scope.clone(),
            cancel: self.cancel.clone(),
            starts: OnceLock::new(),
        })
    }

    /// Sessions in scope that started before `id` (ascending). Under a single-session scope this is empty:
    /// earlier sessions are outside the scope.
    ///
    /// # Errors
    /// As [`Self::list_sessions`].
    pub fn earlier_sessions(&self, id: &SessionId) -> Result<Vec<SessionSummary>> {
        Ok(self.list_sessions()?.into_iter().filter(|s| &s.id < id).collect())
    }

    /// Sessions in scope that started after `id` (ascending).
    ///
    /// # Errors
    /// As [`Self::list_sessions`].
    pub fn later_sessions(&self, id: &SessionId) -> Result<Vec<SessionSummary>> {
        Ok(self.list_sessions()?.into_iter().filter(|s| &s.id > id).collect())
    }

    /// Diffs inventory snapshots of two sessions (`older` pick against `newer` pick). A session outside
    /// the scope, or without a (decodable) snapshot, is reported in `missing`, never read.
    ///
    /// # Errors
    /// Store failures and cancellation; not for missing data.
    pub fn inventory_diff(
        &self,
        older: (&SessionId, SnapshotPick),
        newer: (&SessionId, SnapshotPick),
    ) -> Result<InventoryDiff> {
        let mut missing = Vec::new();
        let mut side = |(id, pick): (&SessionId, SnapshotPick)| -> Result<Option<InventoryEntry>> {
            if !self.scope.allows_session(id) {
                missing.push(format!("session {id} is outside the sharing scope, so its inventory is not compared"));
                return Ok(None);
            }
            let list = match self.session(id) {
                Ok(s) => s.inventory()?,
                Err(AnalyzeError::UnknownSession(_)) => {
                    missing.push(format!("session {id} does not exist"));
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let mut ok: Vec<InventoryEntry> = list.entries.into_iter().filter(|e| e.snapshot.is_some()).collect();
            if ok.is_empty() {
                missing.push(format!("session {id} holds no readable inventory snapshot"));
                return Ok(None);
            }
            Ok(match pick {
                SnapshotPick::First => Some(ok.remove(0)),
                SnapshotPick::Last => ok.pop(),
                SnapshotPick::AtOrBefore { ms } => {
                    let when = |e: &InventoryEntry| e.taken_at.map(|t| t.wall_ms).or(e.approx_wall_ms);
                    match ok.iter().rposition(|e| when(e).is_some_and(|w| w <= ms)) {
                        Some(i) => Some(ok.swap_remove(i)),
                        None => {
                            missing.push(format!(
                                "no inventory snapshot of session {id} predates {}; the oldest one was used",
                                hypsicare_core::time::format_rfc3339_ms(ms)
                            ));
                            Some(ok.remove(0))
                        }
                    }
                }
            })
        };
        let a = side(older)?;
        let b = side(newer)?;
        let (changes, notable) = match (&a, &b) {
            (Some(x), Some(y)) => match (&x.snapshot, &y.snapshot) {
                (Some(sx), Some(sy)) => {
                    let ch = crate::inventory::diff(sx, sy);
                    let n = ch.iter().filter(|c| c.notable).count() as u64;
                    (ch, n)
                }
                _ => (Vec::new(), 0),
            },
            _ => (Vec::new(), 0),
        };
        Ok(InventoryDiff { from: a.map(|e| e.provenance), to: b.map(|e| e.provenance), changes, notable, missing })
    }
}

pub(crate) fn check(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() { Err(AnalyzeError::Cancelled) } else { Ok(()) }
}

fn merge_boot(
    acc: &mut BTreeMap<BootId, BootSummary>,
    boot: &BootId,
    first: Option<i64>,
    last: Option<i64>,
    end: BootEnd,
    s: &SessionSummary,
) {
    let e = acc.entry(boot.clone()).or_insert_with(|| BootSummary {
        boot_id: boot.clone(),
        first_ms: None,
        last_ms: None,
        span: None,
        end,
        sessions: Vec::new(),
        session_bytes: Some(0),
        provenance: Provenance::store(&s.id, &format!("boot:{boot}")),
    });
    let newer_than_before = match (last, e.last_ms) {
        (Some(l), Some(old)) => l >= old,
        (Some(_), None) => true,
        _ => false,
    };
    e.first_ms = match (e.first_ms, first) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    e.last_ms = match (e.last_ms, last) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if newer_than_before || e.sessions.is_empty() {
        e.end = end;
    }
    if !e.sessions.contains(&s.id) {
        e.sessions.push(s.id.clone());
        e.session_bytes = match (e.session_bytes, s.size_bytes) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            _ => None,
        };
    }
    e.span = match (e.first_ms, e.last_ms) {
        (Some(a), Some(b)) => Some(TimeRange::new(a, b.max(a))),
        _ => None,
    };
}

fn kind_label(k: RecordKind) -> String {
    format!("{k:?}")
        .chars()
        .enumerate()
        .flat_map(|(i, c)| {
            if c.is_ascii_uppercase() && i > 0 {
                vec!['_', c.to_ascii_lowercase()]
            } else {
                vec![c.to_ascii_lowercase()]
            }
        })
        .collect()
}

fn summarize(i: &SessionInfo, scope: &Scope) -> SessionSummary {
    let window = scope.window(&i.id).ok().flatten();
    let mut start_ms = i.start_ms;
    let mut last_record_ms = i.last_record.map(|t| t.wall_ms);
    let mut last_sample_ms = i.last_sample.map(|t| t.wall_ms);
    let restricted = window.is_some();
    // How (and whether) the recording ended is a fact about its last record: under a view it is disclosed
    // only when that record lies inside the view.
    let mut end_visible = true;
    let mut span_end_ms = last_record_ms.map(|t| t.saturating_add(1));
    if let Some(w) = window {
        end_visible = last_record_ms.is_none_or(|t| w.contains(t));
        start_ms = start_ms.map(|s| s.max(w.start_ms)).filter(|s| *s < w.end_ms);
        last_record_ms = last_record_ms.filter(|t| w.contains(*t));
        last_sample_ms = last_sample_ms.filter(|t| w.contains(*t));
        span_end_ms = span_end_ms.map(|e| e.min(w.end_ms));
    }
    let span = match (start_ms, span_end_ms) {
        (Some(a), Some(b)) if b > a || !restricted => Some(TimeRange::new(a, b.max(a))),
        _ => None,
    };
    let mut counts: Vec<(String, u64)> = i.record_counts.iter().map(|(k, n)| (kind_label(*k), *n)).collect();
    counts.sort();
    SessionSummary {
        id: i.id.clone(),
        boot_ids: i.boot_ids.clone(),
        state: end_visible.then(|| i.state()),
        start_ms,
        last_record_ms,
        last_sample_ms,
        span,
        size_bytes: (!restricted).then_some(i.size_bytes),
        segments: (!restricted).then_some(i.segments),
        pinned: i.pinned,
        record_counts: (!restricted).then_some(counts),
        recovery: end_visible.then(|| i.recovery.clone()),
        restricted,
        provenance: Provenance {
            session: i.id.clone(),
            boot: i.boot_ids.first().cloned(),
            at: i.last_record.filter(|_| end_visible),
            range: span,
            source: "store".into(),
            locator: format!("session:{}", i.id),
            store_pos: None,
        },
    }
}

/// One session opened through a [`Query`]: every method is clipped to the query's scope.
#[derive(Debug)]
pub struct SessionQuery {
    id: SessionId,
    reader: SessionReader,
    scope: Scope,
    cancel: CancelToken,
    starts: OnceLock<std::result::Result<Vec<SessionStartInfo>, String>>,
}

impl SessionQuery {
    /// The session.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// The scope.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// The cancellation token of the owning query.
    #[must_use]
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    pub(crate) fn reader(&self) -> &SessionReader {
        &self.reader
    }

    pub(crate) fn check(&self) -> Result<()> {
        check(&self.cancel)
    }

    /// Metadata of the session (clipped for a view scope).
    #[must_use]
    pub fn summary(&self) -> SessionSummary {
        summarize(&self.reader.info(), &self.scope)
    }

    /// The `SessionStart` records (one per boot the session was written in), cached.
    fn starts(&self) -> Result<&[SessionStartInfo]> {
        let r = self
            .starts
            .get_or_init(|| self.reader.session_starts_scan(&self.cancel).map(|s| s.items).map_err(|e| e.to_string()));
        match r {
            Ok(v) => Ok(v),
            Err(_) if self.cancel.is_cancelled() => Err(AnalyzeError::Cancelled),
            Err(e) => Err(AnalyzeError::InvalidRequest(format!("session starts unreadable: {e}"))),
        }
    }

    /// The boots this session recorded, oldest first, restricted to those that overlap a view's range.
    ///
    /// # Errors
    /// Store failures and cancellation.
    pub fn boot_spans(&self) -> Result<Vec<BootSpan>> {
        let starts = self.starts()?;
        let last_ms = self.reader.last_record_time().map(|t| t.wall_ms);
        let window = self.scope.window(&self.id)?;
        let mut out = Vec::new();
        for (i, s) in starts.iter().enumerate() {
            let is_last = i + 1 == starts.len();
            let end_ms = match starts.get(i + 1) {
                Some(n) => n.ts.wall_ms,
                None => last_ms.map_or(s.ts.wall_ms.saturating_add(1), |l| l.saturating_add(1)),
            }
            .max(s.ts.wall_ms);
            if window.is_some_and(|w| !w.overlaps(&TimeRange::new(s.ts.wall_ms, end_ms.max(s.ts.wall_ms + 1)))) {
                continue;
            }
            // A view never shows a time outside its range: the start and end are clipped to it.
            let (start, end_ms, end_visible) = match window {
                Some(w) => (
                    Timestamp::new(s.ts.wall_ms.max(w.start_ms), s.ts.boot_ns),
                    end_ms.min(w.end_ms).max(s.ts.wall_ms.max(w.start_ms)),
                    end_ms <= w.end_ms,
                ),
                None => (s.ts, end_ms, true),
            };
            out.push(BootSpan {
                boot_id: s.boot_id.clone(),
                start,
                end_ms,
                end_visible,
                is_last,
                metrics_interval_ms: s.recorder_config.metrics_interval_ms,
                checkpoint_interval_secs: s.recorder_config.checkpoint_interval_secs,
                position: s.pos.to_string(),
            });
        }
        Ok(out)
    }

    /// The session's own time span (clipped to a view's range): first record to last record + 1.
    #[must_use]
    pub fn span(&self) -> Option<TimeRange> {
        self.summary().span
    }

    /// The metric catalogue (one entry per id, sorted by id) as far as the scope allows.
    ///
    /// # Errors
    /// Store failures and cancellation.
    pub fn catalogue(&self) -> Result<Vec<MetricEntry>> {
        let table = self.reader.metric_table_with(&self.cancel)?;
        let mut by_id: BTreeMap<MetricId, MetricEntry> = BTreeMap::new();
        for (index, d) in table.iter() {
            if !self.scope.allows_metric(&self.id, &d.id) {
                continue;
            }
            by_id.entry(d.id.clone()).or_insert_with(|| MetricEntry::from_desc(&self.id, index, d));
        }
        Ok(by_id.into_values().collect())
    }

    /// One metric downsampled into at most `buckets` buckets over `range` (default: the whole session).
    ///
    /// # Errors
    /// [`AnalyzeError::OutOfScope`] for a metric or range outside the scope, [`AnalyzeError::UnknownMetric`]
    /// if the session never recorded it, store failures, cancellation.
    pub fn series(&self, metric: &MetricId, range: Option<TimeRange>, buckets: usize) -> Result<SeriesResult> {
        if !self.scope.allows_metric(&self.id, metric) {
            return Err(AnalyzeError::OutOfScope { what: format!("metric {metric}") });
        }
        let clip = self.scope.clip_range(&self.id, range)?;
        let range = match clip.effective.or_else(|| self.span()) {
            Some(r) => r,
            None => return Err(AnalyzeError::NotApplicable("the session has no recorded time span".into())),
        };
        let table = self.reader.metric_table_with(&self.cancel)?;
        let idx = table.indices_of(metric);
        let Some(first) = idx.first() else { return Err(AnalyzeError::UnknownMetric(metric.clone())) };
        let desc = table.get(*first).ok_or_else(|| AnalyzeError::UnknownMetric(metric.clone()))?;
        let entry = MetricEntry::from_desc(&self.id, *first, desc);
        let series = self.reader.metric_series(metric, range, buckets.clamp(1, MAX_SERIES_BUCKETS), &self.cancel)?;
        let stats = self.reader.metric_stats(metric, range, &self.cancel)?;
        let missing_buckets = series.buckets.iter().filter(|b| b.stats.is_none()).count() as u64;
        let mut provenance = entry.provenance;
        provenance.range = Some(range);
        Ok(SeriesResult {
            metric: metric.clone(),
            unit: series.unit,
            label: entry.label,
            source: entry.source,
            range,
            clamped: clip.clamped,
            series,
            missing_buckets,
            stats,
            provenance,
        })
    }

    /// Statistics of one metric over `range` (`None` when it has no value there: never zero).
    ///
    /// # Errors
    /// As [`Self::series`].
    pub fn stats(&self, metric: &MetricId, range: Option<TimeRange>) -> Result<Option<Stats>> {
        if !self.scope.allows_metric(&self.id, metric) {
            return Err(AnalyzeError::OutOfScope { what: format!("metric {metric}") });
        }
        let clip = self.scope.clip_range(&self.id, range)?;
        let Some(range) = clip.effective.or_else(|| self.span()) else { return Ok(None) };
        Ok(self.reader.metric_stats(metric, range, &self.cancel)?)
    }

    /// Accumulates the selected metrics over `range` in one pass (crate-internal workhorse).
    pub(crate) fn metric_window(
        &self,
        range: TimeRange,
        target_buckets: usize,
        select: &dyn Fn(&MetricEntry) -> bool,
    ) -> Result<MetricWindow> {
        let clip = self.scope.clip_range(&self.id, Some(range))?;
        let range = clip.effective.unwrap_or(range);
        let table = self.reader.metric_table_with(&self.cancel)?;
        let mut idx: BTreeMap<u32, MetricId> = BTreeMap::new();
        let mut entries: BTreeMap<MetricId, MetricEntry> = BTreeMap::new();
        for (index, d) in table.iter() {
            if !self.scope.allows_metric(&self.id, &d.id) {
                continue;
            }
            let e = MetricEntry::from_desc(&self.id, index, d);
            if !select(&e) {
                continue;
            }
            idx.insert(index, d.id.clone());
            entries.entry(d.id.clone()).or_insert(e);
        }
        let mut w = MetricWindow::new(range, target_buckets, entries.into_values().collect());
        if idx.is_empty() || range.is_empty() {
            return Ok(w);
        }
        let mut iter = self.reader.records(Some(range), KindSet::of(&[RecordKind::Metrics]));
        let mut n = 0_u32;
        for item in iter.by_ref() {
            n = n.wrapping_add(1);
            if n.is_multiple_of(256) {
                self.check()?;
            }
            let rec = item?;
            if let Record::Metrics { ts, values } = rec.record {
                for (i, v) in &values {
                    if let Some(id) = idx.get(i) {
                        w.push(id, ts.wall_ms, v);
                    }
                }
            }
        }
        w.skipped_frames = iter.skipped_frames();
        Ok(w)
    }

    /// Searches the events of the session.
    ///
    /// The scope's time window and event filter are applied to the request and again to every result, so a
    /// page never holds an event the scope does not allow.
    ///
    /// # Errors
    /// [`AnalyzeError::OutOfScope`], [`AnalyzeError::InvalidCursor`], store failures, cancellation.
    pub fn events(&self, req: &EventRequest) -> Result<EventSearch> {
        let clip = self.scope.clip_range(&self.id, req.filter.range)?;
        let mut filter = req.filter.clone();
        filter.range = clip.effective;
        let limit = req.limit.clamp(1, MAX_EVENT_PAGE);
        let digest = cursor::query_digest(&self.scope, &self.id, &filter, req.order);
        let mut store_cursor: Option<RecordPos> = match &req.cursor {
            Some(c) => Some(cursor::decode(c, &self.id, digest)?),
            None => None,
        };
        let mut hits: Vec<(RecordPos, Event)> = Vec::new();
        let mut more = false;
        let mut skipped = 0_u64;
        'pages: loop {
            self.check()?;
            let page = self.reader.events(
                &hypsicare_store::EventQuery {
                    filter: filter.clone(),
                    limit: (limit + 1).max(256),
                    cursor: store_cursor,
                    order: req.order,
                },
                &self.cancel,
            )?;
            skipped += page.skipped_frames;
            for se in page.events {
                if !self.scope.allows_event(&self.id, &se.event) {
                    continue;
                }
                if hits.len() == limit {
                    more = true;
                    break 'pages;
                }
                hits.push((se.pos, se.event));
            }
            match page.next {
                Some(c) => store_cursor = Some(c),
                None => break,
            }
        }
        let next = if more { hits.last().map(|(p, _)| cursor::encode(&self.id, *p, digest)) } else { None };
        let (total, lower) = if req.want_total { self.count_events(&filter)? } else { (None, false) };
        let events = hits
            .into_iter()
            .map(|(pos, event)| EventHit {
                provenance: Provenance {
                    session: self.id.clone(),
                    boot: event.boot_id.clone(),
                    at: Some(event.ts),
                    range: None,
                    source: event.origin.kind.clone(),
                    locator: event.origin.locator.clone(),
                    store_pos: Some(pos.to_string()),
                },
                event,
            })
            .collect();
        Ok(EventSearch {
            session: self.id.clone(),
            events,
            total,
            total_is_lower_bound: lower,
            has_more: more,
            next,
            effective_range: clip.effective,
            range_clamped: clip.clamped,
            skipped_frames: skipped,
        })
    }

    fn count_events(&self, filter: &EventFilter) -> Result<(Option<u64>, bool)> {
        let mut n = 0_u64;
        let mut seen = 0_u32;
        for item in self.reader.records(filter.range, KindSet::of(&[RecordKind::Event])) {
            seen = seen.wrapping_add(1);
            if seen.is_multiple_of(1024) {
                self.check()?;
            }
            if let Record::Event(e) = item?.record
                && filter.matches(&e)
                && self.scope.allows_event(&self.id, &e)
            {
                n += 1;
                if n >= TOTAL_COUNT_CAP {
                    return Ok((Some(n), true));
                }
            }
        }
        Ok((Some(n), false))
    }

    /// Every event of the session inside the scope that matches `filter`, up to `cap`, in append order.
    /// For analyses that need to look at many events; returns `(events, truncated)`.
    pub(crate) fn collect_events(&self, filter: &EventFilter, cap: usize) -> Result<(Vec<EventHit>, bool)> {
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let req = EventRequest {
                filter: filter.clone(),
                limit: MAX_EVENT_PAGE,
                cursor,
                order: Order::Oldest,
                want_total: false,
            };
            let page = self.events(&req)?;
            for h in page.events {
                if out.len() >= cap {
                    return Ok((out, true));
                }
                out.push(h);
            }
            match page.next {
                Some(c) => cursor = Some(c),
                None => return Ok((out, false)),
            }
        }
    }

    /// Test runs of the session, finished or not. A run without a result in a recording that is no longer
    /// written is reported as `Interrupted` with [`UNFINISHED_TEST_REASON`].
    ///
    /// # Errors
    /// Store failures and cancellation.
    pub fn tests(&self) -> Result<TestsResult> {
        let scan = self.reader.tests_scan(&self.cancel)?;
        let active = self.reader.info().writer_active;
        let window = self.scope.window(&self.id)?;
        let mut tests = Vec::new();
        let mut withheld = 0_u64;
        for info in scan.items {
            let e = test_entry(&self.id, info, active);
            if let Some(w) = window {
                // The verdict, scores, findings and error counts of a run come from every record of the run:
                // a run is shown under a view only if all of it lies inside the view. A run that overlaps the
                // view's edge is withheld, not clipped, so nothing outside the view is derivable from it.
                match e.span() {
                    Some(sp) if sp.overlaps(&w) => {}
                    _ => continue,
                }
                let inside = e.span().is_some_and(|sp| sp.start_ms >= w.start_ms && sp.end_ms <= w.end_ms);
                if !inside {
                    withheld += 1;
                    continue;
                }
            }
            tests.push(e);
        }
        Ok(TestsResult { session: self.id.clone(), tests, skipped_frames: scan.skipped_frames, withheld })
    }

    /// Recorded gaps overlapping `range` (default: all, clipped to the scope).
    ///
    /// # Errors
    /// As [`Self::series`].
    pub fn gaps(&self, range: Option<TimeRange>) -> Result<GapsResult> {
        let clip = self.scope.clip_range(&self.id, range)?;
        let scan = self.reader.gaps_scan(clip.effective, &self.cancel)?;
        let window = self.scope.window(&self.id)?;
        let gaps = scan
            .items
            .into_iter()
            .filter(|g| {
                window.is_none_or(|w| w.overlaps(&TimeRange::new(g.from.wall_ms, g.to.wall_ms.max(g.from.wall_ms + 1))))
            })
            .map(|g| {
                // A view never shows a time outside its range: a gap that crosses the edge is clipped.
                let (from_ms, to_ms) = match window {
                    Some(w) => (g.from.wall_ms.max(w.start_ms), g.to.wall_ms.min(w.end_ms)),
                    None => (g.from.wall_ms, g.to.wall_ms),
                };
                let at = Timestamp::new(from_ms, if from_ms == g.from.wall_ms { g.from.boot_ns } else { 0 });
                (g, from_ms, to_ms, at)
            })
            .map(|(g, from_ms, to_ms, at)| GapItem {
                from_ms,
                to_ms,
                duration_ms: to_ms.saturating_sub(from_ms).max(0),
                reason: g.reason,
                provenance: Provenance {
                    session: self.id.clone(),
                    boot: None,
                    at: Some(at),
                    range: Some(TimeRange::new(from_ms, to_ms.max(from_ms))),
                    source: "store".into(),
                    locator: "gap".into(),
                    store_pos: Some(g.pos.to_string()),
                },
            })
            .collect();
        Ok(GapsResult { session: self.id.clone(), gaps, skipped_frames: scan.skipped_frames })
    }

    /// Service state changes in `range`.
    ///
    /// # Errors
    /// As [`Self::series`].
    pub fn service_changes(&self, range: Option<TimeRange>) -> Result<Vec<ServiceChangeItem>> {
        let clip = self.scope.clip_range(&self.id, range)?;
        let mut out = Vec::new();
        let mut n = 0_u32;
        for item in self.reader.records(clip.effective, KindSet::of(&[RecordKind::ServiceChange])) {
            n = n.wrapping_add(1);
            if n.is_multiple_of(512) {
                self.check()?;
            }
            let rec = item?;
            if let Record::ServiceChange { ts, unit, from, to } = rec.record {
                if !self.scope.allows_time(&self.id, ts.wall_ms) {
                    continue;
                }
                out.push(ServiceChangeItem {
                    at: ts,
                    unit,
                    from,
                    to,
                    provenance: Provenance {
                        session: self.id.clone(),
                        boot: None,
                        at: Some(ts),
                        range: None,
                        source: "recorder".into(),
                        locator: "service_change".into(),
                        store_pos: Some(rec.pos.to_string()),
                    },
                });
            }
        }
        Ok(out)
    }

    /// Inventory snapshots of the session, oldest first. Under a view scope a snapshot is shown only when
    /// its time (its own `taken_at`, else the lower bound the store knows) lies in the visible range.
    ///
    /// # Errors
    /// Store failures and cancellation.
    pub fn inventory(&self) -> Result<InventoryList> {
        let scan = self.reader.inventories_scan(&self.cancel)?;
        let window = self.scope.window(&self.id)?;
        let mut entries = Vec::new();
        let mut withheld = 0_u64;
        for s in scan.items {
            let decoded = crate::inventory::check_snapshot(&s.snapshot.schema, &s.snapshot.json);
            let (snapshot, decode_error, taken_at) = match decoded {
                Ok(t) => (Some(s.snapshot.json.clone()), None, t),
                Err(e) => (None, Some(e.to_string()), None),
            };
            let when = taken_at.map(|t| t.wall_ms).or(s.approx_wall_ms);
            if let Some(w) = window {
                match when {
                    Some(ms) if w.contains(ms) => {}
                    _ => {
                        withheld += 1;
                        continue;
                    }
                }
            }
            entries.push(InventoryEntry {
                schema: s.snapshot.schema.clone(),
                taken_at,
                approx_wall_ms: s.approx_wall_ms,
                snapshot,
                decode_error,
                provenance: Provenance {
                    session: self.id.clone(),
                    boot: None,
                    at: taken_at,
                    range: None,
                    source: "inventory".into(),
                    locator: s.snapshot.schema.clone(),
                    store_pos: Some(s.pos.to_string()),
                },
            });
        }
        Ok(InventoryList { session: self.id.clone(), entries, withheld, skipped_frames: scan.skipped_frames })
    }

    /// The time of the last metric sample in append order, subject to the scope (a view reports it only if
    /// it lies in the visible range).
    #[must_use]
    pub fn last_sample(&self) -> Option<Timestamp> {
        self.reader.last_sample_time().filter(|t| self.scope.allows_time(&self.id, t.wall_ms))
    }

    /// The time of the last timestamped record, subject to the scope.
    #[must_use]
    pub fn last_record(&self) -> Option<Timestamp> {
        self.reader.last_record_time().filter(|t| self.scope.allows_time(&self.id, t.wall_ms))
    }

    /// `true` if a writer holds the session now.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.reader.info().writer_active
    }

    /// The state of the session (active, cleanly ended, unterminated). `None` when a view scope ends before
    /// the session's last record: how the recording ended is outside the scope.
    #[must_use]
    pub fn state(&self) -> Option<SessionState> {
        self.summary().state
    }
}

fn test_entry(session: &SessionId, info: TestRunInfo, writer_active: bool) -> TestEntry {
    let TestRunInfo { run, first_pos, spec, started, last_progress, mismatch_count, mismatches, result } = info;
    let mut last_seen: Option<Timestamp> = started;
    let mut bump = |t: Timestamp| {
        if last_seen.is_none_or(|x| t > x) {
            last_seen = Some(t);
        }
    };
    if let Some(p) = &last_progress {
        bump(p.ts);
    }
    for m in &mismatches {
        bump(m.ts);
    }
    if let Some(r) = &result {
        bump(r.ended);
    }
    let provenance = Provenance {
        session: session.clone(),
        boot: None,
        at: started.or(last_seen),
        range: None,
        source: "recorder".into(),
        locator: format!("test:{run}"),
        store_pos: Some(first_pos.to_string()),
    };
    match result {
        Some(r) => {
            let recorded_count = match &r.verdict {
                Verdict::VerifiedErrors { count } => *count,
                _ => 0,
            };
            let error_count = recorded_count.max(mismatch_count).max(r.mismatches.len() as u64);
            let kept = if mismatches.is_empty() { r.mismatches.clone() } else { mismatches };
            TestEntry {
                run,
                kind: Some(r.spec.kind),
                name: Some(r.spec.name.clone()),
                spec: Some(r.spec.clone()),
                started: started.or(Some(r.started)),
                ended: Some(r.ended),
                last_seen,
                state: TestState::Finished,
                headline: r.verdict.headline(),
                verdict: r.verdict,
                verdict_recorded: true,
                error_count,
                mismatches: kept,
                time_to_first_error_ms: r.time_to_first_error.and_then(|d| u64::try_from(d.as_millis()).ok()),
                scores: r.scores,
                coverage: r.coverage,
                notes: r.notes,
                findings: r.findings,
                last_progress,
                provenance,
            }
        }
        None => {
            let verdict = Verdict::Interrupted { reason: UNFINISHED_TEST_REASON.to_string() };
            TestEntry {
                run,
                kind: spec.as_ref().map(|s| s.kind),
                name: spec.as_ref().map(|s| s.name.clone()),
                spec,
                started,
                ended: None,
                last_seen,
                state: if writer_active { TestState::Running } else { TestState::Unfinished },
                headline: if writer_active { "Running".to_string() } else { verdict.headline() },
                verdict,
                verdict_recorded: false,
                // The engines itemise at most a capped number of mismatches, and the app's forwarder drops
                // records when its queue is full; the progress record carries the running total.
                error_count: mismatch_count.max(last_progress.as_ref().map_or(0, |p| p.errors)),
                mismatches,
                time_to_first_error_ms: None,
                scores: Vec::new(),
                coverage: None,
                notes: Vec::new(),
                findings: Vec::new(),
                last_progress,
                provenance,
            }
        }
    }
}
