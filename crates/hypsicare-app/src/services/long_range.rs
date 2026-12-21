//! Graph data for time ranges the in-memory histories cannot serve (the Overview's 6 h and 24 h ranges
//! shortly after Hypsicare started, or a long brushed window).
//!
//! The histories only hold what was sampled since this process started. A recording holds more, so a long
//! range reads the **active recording** through `hypsicare-analyze` (bucketed, with the holes and the
//! reasons for them kept: a bucket without a value is a gap, never a zero). Without a recording nothing
//! more can be known, and [`LongRead::NoRecording`] says so; the view then offers to start one.

use super::jobs::{Async, Jobs};
use super::live_events::active_session;
use super::source::DataSource;
use crate::widgets::graph::GraphPoint;
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{CancelToken, Missing, Paths, Stats, TimeRange, Unavailable};
use hypsicare_core::{MetricId, SessionId};
use hypsicare_store::Store;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Buckets one long read is reduced to (the graph is a few hundred pixels wide).
pub const LONG_BUCKETS: usize = 240;
/// A finished read is asked for again after this long (a live range moves on, a recording grows).
pub const REFRESH: Duration = Duration::from_secs(15);
/// An entry nobody asked about for this long is dropped.
const KEEP: Duration = Duration::from_secs(120);

/// One metric over a long window, read from a recording.
#[derive(Debug, Clone, PartialEq)]
pub struct LongWindow {
    /// The recording it was read from.
    pub session: SessionId,
    /// Bucket mid-points; a bucket without a value is a missing point carrying the reason.
    pub points: Vec<GraphPoint>,
    /// Width of one bucket.
    pub bucket_ms: i64,
    /// Statistics over the values of the whole window (`None`: the recording has no value in it).
    pub stats: Option<Stats>,
    /// How many buckets hold no value.
    pub missing_buckets: u64,
}

impl LongWindow {
    /// The distance between two valid points that still counts as continuous (1.5 buckets).
    #[must_use]
    pub fn gap_ms(&self) -> f64 {
        self.bucket_ms as f64 * 1.5
    }
}

/// What a long read found.
#[derive(Debug, Clone, PartialEq)]
pub enum LongRead {
    /// No recording is running, so nothing older than this process is known.
    NoRecording,
    /// The active recording's data.
    Data(LongWindow),
}

/// Reads `metric` over `[from_ms, to_ms]` from the recording that is active under `paths`.
///
/// # Errors
/// The store or the query failed, or the recording never recorded the metric.
pub fn read_long(
    paths: &Paths,
    metric: &str,
    from_ms: i64,
    to_ms: i64,
    buckets: usize,
    cancel: &CancelToken,
) -> Result<LongRead, Missing> {
    let Some(id) = active_session(paths, cancel) else { return Ok(LongRead::NoRecording) };
    if to_ms <= from_ms {
        return Err(Missing::error("the time range is empty"));
    }
    let store = Store::new(paths);
    let q = Query::new(&store, Scope::All).with_cancel(cancel.clone());
    let sq = q.session(&id).map_err(|e| Missing::error(e.to_string()))?;
    let res = sq
        .series(&MetricId::new(metric), Some(TimeRange::new(from_ms, to_ms)), buckets.max(1))
        .map_err(|e| Missing::error(e.to_string()))?;
    let mut points = Vec::with_capacity(res.series.buckets.len());
    let mut bucket_ms = 0;
    for b in &res.series.buckets {
        bucket_ms = bucket_ms.max(b.end_ms - b.start_ms);
        let t = ((b.start_ms + b.end_ms) / 2) as f64;
        match &b.stats {
            Some(s) if s.avg.is_finite() => points.push(GraphPoint::value(t, s.avg)),
            _ => points.push(GraphPoint::missing(t, b.unavailable.unwrap_or(Unavailable::NotSampled))),
        }
    }
    Ok(LongRead::Data(LongWindow {
        session: id,
        points,
        bucket_ms: bucket_ms.max(1),
        stats: res.stats,
        missing_buckets: res.missing_buckets,
    }))
}

/// What [`LongRanges::get`] knows about one metric right now.
#[derive(Debug, Clone, Copy)]
pub enum LongState<'a> {
    /// The read runs and nothing arrived yet.
    Loading,
    /// No recording is running.
    NoRecording,
    /// The read failed (or the recording does not hold the metric).
    Failed(&'a Missing),
    /// The data (possibly of the previous window while a refresh runs).
    Ready(&'a LongWindow),
}

/// How the long reads of the last frame went, for the one line above the graphs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LongSummary {
    /// Some read is still running.
    pub loading: bool,
    /// Some read found no recording.
    pub no_recording: bool,
    /// The first failure.
    pub failed: Option<Missing>,
    /// Some read delivered data.
    pub ready: bool,
    /// Some graph or card used the recording's numbers for the time before the histories begin.
    pub used: bool,
}

struct Entry {
    key: (i64, i64),
    asked: Instant,
    used: Instant,
    job: Async<LongRead>,
}

/// The long reads of the views, one per metric, refreshed in the background.
#[derive(Default)]
pub struct LongRanges {
    entries: HashMap<String, Entry>,
    current: LongSummary,
    shown: LongSummary,
}

impl std::fmt::Debug for LongRanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LongRanges").field("entries", &self.entries.len()).finish_non_exhaustive()
    }
}

impl LongRanges {
    /// Starts a frame: what the previous frame's reads said becomes [`LongRanges::summary`].
    pub fn begin_frame(&mut self) {
        self.shown = std::mem::take(&mut self.current);
        let now = Instant::now();
        self.entries.retain(|_, e| now.duration_since(e.used) < KEEP);
    }

    /// Records that a graph or card drew the recording's numbers this frame.
    pub fn note_used(&mut self) {
        self.current.used = true;
    }

    /// The outcome of the previous frame's reads.
    #[must_use]
    pub fn summary(&self) -> &LongSummary {
        &self.shown
    }

    /// The state of `metric` over `[from, to]`, starting or refreshing the read when needed. The window is
    /// rounded to whole buckets so a sliding live window asks again only when it moved by a bucket (or
    /// after [`REFRESH`]).
    pub fn get(
        &mut self,
        source: &Arc<dyn DataSource>,
        jobs: &Jobs,
        metric: &str,
        from: i64,
        to: i64,
    ) -> LongState<'_> {
        let now = Instant::now();
        let q = ((to - from) / LONG_BUCKETS as i64).max(1000);
        let key = (from.div_euclid(q) * q, to.div_euclid(q) * q + q);
        let e = self.entries.entry(metric.to_string()).or_insert_with(|| Entry {
            key: (0, 0),
            asked: now.checked_sub(REFRESH * 2).unwrap_or(now),
            used: now,
            job: Async::default(),
        });
        e.used = now;
        e.job.poll();
        if !e.job.is_loading() && (e.key != key || now.duration_since(e.asked) >= REFRESH) {
            e.key = key;
            e.asked = now;
            let src = Arc::clone(source);
            let m = metric.to_string();
            let (a, b) = key;
            e.job.start(jobs, "long-series", move |cancel| src.long_window(&m, a, b, LONG_BUCKETS, cancel));
        }
        let state = match (e.job.value(), e.job.error()) {
            (Some(LongRead::Data(w)), _) => LongState::Ready(w),
            (Some(LongRead::NoRecording), _) => LongState::NoRecording,
            (None, Some(m)) => LongState::Failed(m),
            (None, None) => LongState::Loading,
        };
        match state {
            LongState::Loading => self.current.loading = true,
            LongState::NoRecording => self.current.no_recording = true,
            LongState::Failed(m) => {
                self.current.failed.get_or_insert_with(|| m.clone());
            }
            LongState::Ready(_) => self.current.ready = true,
        }
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{
        BootId, Confidence, EndReason, HostIdent, MetricDesc, Reading, Record, RecorderConfig, Timestamp, Unit,
    };
    use hypsicare_store::{NewSession, SessionWriter, WriterConfig};

    const T0: i64 = 1_800_000_000_000;

    /// A recording that started at `T0`, holds `cpu.total.util` = 40 every 10 s for ten minutes except
    /// for a hole between minutes 4 and 6, and is still running (the writer is returned).
    fn recording(paths: &Paths) -> SessionWriter {
        let store = Store::new(paths);
        let mut w = SessionWriter::create(
            &store,
            NewSession {
                session: Some(SessionId::new(T0, 5)),
                boot_id: BootId("e".repeat(32)),
                ts: Timestamp::new(T0, 0),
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
        w.append(&Record::MetricTable {
            index: 0,
            desc: MetricDesc {
                id: MetricId::new("cpu.total.util"),
                unit: Unit::Percent,
                label: "CPU".into(),
                source: "test".into(),
                mapping_confidence: Confidence::Verified,
            },
        })
        .expect("table");
        for i in 0..60 {
            let t = T0 + i * 10_000;
            if (240_000..360_000).contains(&(t - T0)) {
                continue;
            }
            w.append(&Record::Metrics { ts: Timestamp::new(t, 0), values: vec![(0, Reading::Value(40.0))] })
                .expect("sample");
        }
        w
    }

    #[test]
    fn without_a_recording_the_answer_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = read_long(&Paths::under(dir.path()), "cpu.total.util", T0, T0 + 3_600_000, 60, &CancelToken::new());
        assert_eq!(r.expect("a lookup that finds nothing is not an error"), LongRead::NoRecording);
    }

    #[test]
    fn a_long_window_reads_the_active_recording_in_buckets_and_keeps_every_hole_a_hole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let _w = recording(&paths);
        // an hour before the recording ended up to ten minutes into it: most of it was never recorded
        let r = read_long(&paths, "cpu.total.util", T0 - 3_000_000, T0 + 600_000, 60, &CancelToken::new());
        let LongRead::Data(win) = r.expect("read") else { panic!("expected data") };
        assert_eq!(win.session, SessionId::new(T0, 5));
        assert_eq!(win.points.len(), 60);
        let values: Vec<f64> = win.points.iter().filter_map(|p| p.v).collect();
        assert!(!values.is_empty() && values.iter().all(|v| (*v - 40.0).abs() < 1e-9), "{values:?}");
        let missing = win.points.iter().filter(|p| p.v.is_none()).count();
        assert!(missing > 40, "the time before the recording and the hole are missing, not zero: {missing}");
        assert_eq!(win.missing_buckets as usize, missing);
        assert!(win.points.iter().all(|p| p.v.is_none_or(|v| v > 0.0)), "no zero was made up");
        assert!(win.stats.as_ref().is_some_and(|s| (s.avg - 40.0).abs() < 1e-9));
        assert!(win.gap_ms() > win.bucket_ms as f64);
    }

    #[test]
    fn a_metric_the_recording_never_held_and_an_empty_range_are_failures_not_empty_graphs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let _w = recording(&paths);
        let c = CancelToken::new();
        assert!(read_long(&paths, "no.such.metric", T0, T0 + 600_000, 60, &c).is_err());
        assert!(read_long(&paths, "cpu.total.util", T0 + 5, T0 + 5, 60, &c).is_err());
    }

    #[test]
    fn an_ended_recording_is_not_a_source_for_a_live_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        let mut w = recording(&paths);
        w.append(&Record::SessionEnd { ts: Timestamp::new(T0 + 700_000, 0), reason: EndReason::CleanStop })
            .expect("end");
        drop(w);
        let r = read_long(&paths, "cpu.total.util", T0, T0 + 600_000, 60, &CancelToken::new());
        assert_eq!(r.expect("read"), LongRead::NoRecording);
    }
}
