//! The writer thread: the only owner of the [`SessionWriter`].
//!
//! Everything reaches it through one back-pressured queue of [`WriterMsg`]. It turns sampler batches into
//! compact `Metrics` records (emitting each `MetricTable` entry before its first use), drives the
//! checkpoint cadence itself (so the period can change at runtime), enforces a session byte cap that was
//! lowered at runtime, and publishes the recorder's own `recorder.*` metrics.

use crate::clock::Clock;
use crate::live::SessionLive;
use crate::selfmeter::{ProcessMeter, RateMeter};
use hypsicare_collect::Batch;
use hypsicare_core::{
    Confidence, EndReason, Event, EventOrigin, EventSource, LagReceiver, MetricDesc, MetricId, Reading, Record,
    Severity, Timestamp, Unit,
};
use hypsicare_store::{AppendOutcome, FinishReport, SessionWriter, StoreError, WriterMode};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What producers send to the writer thread.
// The queue holds at most `WRITER_QUEUE` of these; a record is the common case, so boxing would add an
// allocation per message to save memory that is not scarce.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum WriterMsg {
    /// A sampler batch.
    Batch(Batch),
    /// Any record.
    Record(Record),
    /// Change the checkpoint period.
    SetCheckpoint(Duration),
    /// Switch metric recording on or off.
    SetRecordMetrics(bool),
    /// Lower or lift the recorder-enforced session byte cap.
    SetSessionCap(Option<u64>),
    /// End the session with this reason once everything queued before has been written.
    Finish(EndReason),
}

/// Maps metric ids to the indexes used in `Metrics` records.
#[derive(Debug, Default)]
pub(crate) struct MetricRegistry {
    ids: HashMap<MetricId, u32>,
    next: u32,
}

impl MetricRegistry {
    /// Registers `desc` if its id is new and returns the index to announce; `None` if already known (the
    /// first description is kept: re-describing a metric under a changed label would be a store conflict).
    pub(crate) fn register(&mut self, desc: &MetricDesc) -> Option<u32> {
        if self.ids.contains_key(&desc.id) {
            return None;
        }
        let i = self.next;
        self.next += 1;
        self.ids.insert(desc.id.clone(), i);
        Some(i)
    }

    pub(crate) fn lookup(&self, id: &MetricId) -> Option<u32> {
        self.ids.get(id).copied()
    }
}

/// Description for a metric a collector sampled without describing it.
fn undescribed(id: &MetricId, source: &str) -> MetricDesc {
    MetricDesc {
        id: id.clone(),
        unit: Unit::None,
        label: id.0.clone(),
        source: source.to_string(),
        mapping_confidence: Confidence::Uncertain,
    }
}

/// Appends the table entries a batch introduces, then its `Metrics` record.
pub(crate) fn append_batch(
    w: &mut SessionWriter,
    reg: &mut MetricRegistry,
    b: &Batch,
) -> Result<Option<AppendOutcome>, StoreError> {
    for d in &b.new_metrics {
        if let Some(index) = reg.register(d) {
            w.append(&Record::MetricTable { index, desc: d.clone() })?;
        }
    }
    let mut values = Vec::with_capacity(b.samples.len());
    for s in &b.samples {
        let index = match reg.lookup(&s.metric) {
            Some(i) => i,
            None => {
                let d = undescribed(&s.metric, b.collector);
                let Some(index) = reg.register(&d) else { continue };
                w.append(&Record::MetricTable { index, desc: d })?;
                index
            }
        };
        values.push((index, s.value.clone()));
    }
    if values.is_empty() {
        return Ok(None);
    }
    w.append(&Record::Metrics { ts: b.ts, values }).map(Some)
}

/// Fraction of a byte cap (session or whole store) at which user annotations stop being admitted. The rest is
/// kept for metrics: an annotation flood must not be able to stop the sampling by filling the cap.
pub(crate) const ANNOTATION_BUDGET_FILL: f64 = 0.75;

/// A `Gap` record for a collector whose consecutive samples are further apart than its cadence explains
/// (more than four intervals and at least two seconds): the sampling was delayed, whatever the cause, and the
/// timeline must say so instead of showing a silent hole. `None` when the spacing is normal.
pub(crate) fn delayed_sampling_gap(
    collector: &str,
    prev: Timestamp,
    now: Timestamp,
    interval_ms: u64,
) -> Option<Record> {
    let limit_ms = interval_ms.saturating_mul(4).max(2000);
    // The monotonic clock when both stamps carry it, else the wall clock.
    let silent_ms = match now.boot_delta_ns(&prev) {
        Some(ns) if prev.boot_ns > 0 => ns / 1_000_000,
        _ => u64::try_from(now.wall_ms.saturating_sub(prev.wall_ms)).unwrap_or(0),
    };
    (silent_ms > limit_ms).then(|| Record::Gap {
        from: prev,
        to: now,
        reason: format!(
            "sampling delayed: collector `{collector}` delivered no sample for {silent_ms} ms (interval {interval_ms} ms)"
        ),
    })
}

/// How often the writer publishes numbers for `Status` and re-evaluates the byte cap.
const PUBLISH_EVERY: Duration = Duration::from_millis(250);

/// Result of the writer thread.
#[derive(Debug)]
pub(crate) struct WriterOutcome {
    pub report: Option<FinishReport>,
    pub error: Option<String>,
}

pub(crate) struct WriterLoop {
    pub writer: SessionWriter,
    pub rx: LagReceiver<WriterMsg>,
    pub live: Arc<SessionLive>,
    pub clock: Arc<dyn Clock>,
    pub checkpoint_every: Duration,
    pub record_metrics: bool,
    pub session_cap: Option<u64>,
    pub interval_ms: Arc<AtomicU64>,
}

struct SelfMetrics {
    meter: ProcessMeter,
    bytes: RateMeter,
    records: RateMeter,
    due: Instant,
}

impl WriterLoop {
    pub(crate) fn run(mut self) -> WriterOutcome {
        let mut reg = MetricRegistry::default();
        let mut by_kind: std::collections::BTreeMap<&'static str, u64> = std::collections::BTreeMap::new();
        let mut last_checkpoint_at = Instant::now();
        let mut last_publish = Instant::now();
        let mut checkpoints_seen = 0_u64;
        let mut live_last_sample = Reading::not_sampled();
        let mut live_last_ckpt = Reading::not_sampled();
        let mut append_errors = 0_u64;
        let mut last_err: Option<String> = None;
        let mut cap_degraded: Option<Timestamp> = None;
        let mut capped_drops = 0_u64;
        let mut sm = SelfMetrics {
            meter: ProcessMeter::new(),
            bytes: RateMeter::default(),
            records: RateMeter::default(),
            due: Instant::now() + Duration::from_secs(1),
        };
        let mut finish: Option<EndReason> = None;
        let mut disconnected = false;
        let mut cached_stats = self.writer.stats();
        // When each collector's previous batch was sampled: a longer silence than the cadence explains is a Gap.
        let mut last_batch: HashMap<&'static str, Timestamp> = HashMap::new();

        loop {
            let now = Instant::now();
            let until_ckpt = self.checkpoint_every.saturating_sub(now.duration_since(last_checkpoint_at));
            let until_pub = PUBLISH_EVERY.saturating_sub(now.duration_since(last_publish));
            let until_self = sm.due.saturating_duration_since(now);
            let wait =
                until_ckpt.min(until_pub).min(until_self).clamp(Duration::from_millis(1), Duration::from_millis(100));
            match self.rx.recv_timeout(wait) {
                Ok(Some(msg)) => {
                    let mut handle = |rec: &Record, w: &mut SessionWriter| -> Option<AppendOutcome> {
                        match w.append(rec) {
                            Ok(o) => Some(o),
                            Err(e) => {
                                append_errors += 1;
                                last_err = Some(e.to_string());
                                tracing::warn!(error = %e, kind = rec.kind_name(), "record not written");
                                None
                            }
                        }
                    };
                    match msg {
                        WriterMsg::Batch(b) => {
                            if !self.record_metrics || cap_degraded.is_some() {
                                capped_drops += u64::from(cap_degraded.is_some());
                            } else {
                                if let Some(prev) = last_batch.insert(b.collector, b.ts)
                                    && let Some(gap) = delayed_sampling_gap(
                                        b.collector,
                                        prev,
                                        b.ts,
                                        self.interval_ms.load(Ordering::Relaxed),
                                    )
                                {
                                    self.live.gaps.fetch_add(1, Ordering::Relaxed);
                                    handle(&gap, &mut self.writer);
                                }
                                match append_batch(&mut self.writer, &mut reg, &b) {
                                    Ok(Some(AppendOutcome::Written)) => {
                                        *by_kind.entry("metrics").or_default() += 1;
                                        live_last_sample = Reading::Value(b.ts);
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        append_errors += 1;
                                        last_err = Some(e.to_string());
                                        tracing::warn!(error = %e, "metrics batch not written");
                                    }
                                }
                            }
                        }
                        WriterMsg::Record(rec) => {
                            let droppable =
                                matches!(rec, Record::Metrics { .. } | Record::TestProgress(_) | Record::Inventory(_));
                            if cap_degraded.is_some() && droppable {
                                capped_drops += 1;
                            } else if let Some(AppendOutcome::Written) = handle(&rec, &mut self.writer) {
                                *by_kind.entry(rec.kind_name()).or_default() += 1;
                                if matches!(&rec, Record::Event(e) if e.is_annotation()) {
                                    self.update_annotation_budget();
                                }
                            }
                        }
                        WriterMsg::SetCheckpoint(d) => self.checkpoint_every = d,
                        WriterMsg::SetRecordMetrics(on) => self.record_metrics = on,
                        WriterMsg::SetSessionCap(c) => self.session_cap = c,
                        WriterMsg::Finish(reason) => {
                            finish = Some(reason);
                        }
                    }
                }
                Ok(None) => {}
                Err(_) => disconnected = true,
            }
            if finish.is_some() || disconnected {
                break;
            }
            let now = Instant::now();
            if now.duration_since(last_checkpoint_at) >= self.checkpoint_every {
                last_checkpoint_at = now;
                if let Err(e) = self.writer.checkpoint() {
                    append_errors += 1;
                    last_err = Some(e.to_string());
                }
            }
            if now >= sm.due {
                let period = Duration::from_millis(self.interval_ms.load(Ordering::Relaxed))
                    .clamp(Duration::from_secs(1), Duration::from_secs(10));
                sm.due = now + period;
                self.publish_self_metrics(
                    &mut sm,
                    &mut reg,
                    &cached_stats,
                    cap_degraded.is_some().then_some(&mut capped_drops),
                );
            }
            if now.duration_since(last_publish) >= PUBLISH_EVERY {
                last_publish = now;
                cached_stats = self.writer.stats();
                self.update_annotation_budget();
                // A cap lowered at runtime: the store only knows the cap the session started with.
                let bytes = cached_stats.session_bytes;
                match (self.session_cap, cap_degraded) {
                    (Some(cap), None) if bytes >= cap => {
                        let ts = self.clock.read().ts;
                        cap_degraded = Some(ts);
                        let e = recorder_event(
                            ts,
                            Severity::Warning,
                            format!(
                                "session byte cap of {cap} bytes reached (set at runtime): metrics, test progress and inventory are no longer recorded, events still are"
                            ),
                            "cap",
                        );
                        let _ = self.writer.append(&Record::Event(e));
                    }
                    (cap, Some(since)) if cap.is_none_or(|c| bytes < c) => {
                        let to = self.clock.read().ts;
                        self.live.gaps.fetch_add(1, Ordering::Relaxed);
                        let _ = self.writer.append(&Record::Gap {
                            from: since,
                            to,
                            reason: format!(
                                "session byte cap reached: {} not recorded",
                                crate::counted(
                                    capped_drops,
                                    "record of metrics, progress or inventory was",
                                    "records of metrics, progress or inventory were"
                                )
                            ),
                        });
                        cap_degraded = None;
                        capped_drops = 0;
                    }
                    _ => {}
                }
                if cached_stats.checkpoints != checkpoints_seen {
                    checkpoints_seen = cached_stats.checkpoints;
                    live_last_ckpt = Reading::Value(self.clock.read().ts);
                }
                self.publish(
                    &cached_stats,
                    &by_kind,
                    live_last_sample.clone(),
                    live_last_ckpt.clone(),
                    append_errors,
                    last_err.clone(),
                    cap_degraded.is_some(),
                    self.session_cap,
                );
            }
        }

        // Drain what is still queued so that nothing a producer managed to hand over is lost.
        for msg in self.rx.drain() {
            match msg {
                WriterMsg::Batch(b) if self.record_metrics => {
                    let _ = append_batch(&mut self.writer, &mut reg, &b);
                }
                WriterMsg::Record(r) => {
                    let _ = self.writer.append(&r);
                }
                WriterMsg::Finish(reason) if finish.is_none() => finish = Some(reason),
                _ => {}
            }
        }
        if let Some(since) = cap_degraded {
            let to = self.clock.read().ts;
            let _ = self.writer.append(&Record::Gap {
                from: since,
                to,
                reason: format!(
                    "session byte cap reached: {} not recorded",
                    crate::counted(
                        capped_drops,
                        "record of metrics, progress or inventory was",
                        "records of metrics, progress or inventory were"
                    )
                ),
            });
        }
        let reason = finish.unwrap_or(EndReason::CleanStop);
        let stats = self.writer.stats();
        self.publish(
            &stats,
            &by_kind,
            live_last_sample,
            live_last_ckpt,
            append_errors,
            last_err,
            false,
            self.session_cap,
        );
        match self.writer.finish(reason) {
            Ok(report) => WriterOutcome { report: Some(report), error: None },
            Err(e) => WriterOutcome { report: None, error: Some(e.to_string()) },
        }
    }

    /// Opens or closes admission of user annotations: closed once the tightest byte cap (the store's caps, or
    /// the runtime session cap against the session's bytes) is filled past [`ANNOTATION_BUDGET_FILL`].
    fn update_annotation_budget(&self) {
        let session_bytes = self.writer.session_bytes();
        let runtime = self.session_cap.map(|cap| session_bytes as f64 / cap.max(1) as f64);
        let fill = match (self.writer.cap_fill(), runtime) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let open = fill.is_none_or(|f| f < ANNOTATION_BUDGET_FILL);
        self.live.annotations_open.store(open, Ordering::Relaxed);
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(
        &self,
        stats: &hypsicare_store::WriterStats,
        by_kind: &std::collections::BTreeMap<&'static str, u64>,
        last_sample: Reading<Timestamp>,
        last_ckpt: Reading<Timestamp>,
        append_errors: u64,
        last_err: Option<String>,
        cap_degraded: bool,
        cap: Option<u64>,
    ) {
        let mut degradations = Vec::new();
        match stats.mode {
            WriterMode::Normal => {}
            WriterMode::EventsOnly(r) => {
                degradations.push(format!("events only: {r:?} (metrics, progress and inventory are not recorded)"))
            }
            WriterMode::Stopped(r) => {
                degradations.push(format!("recording stopped: {r:?} (only gaps and the session end are written)"))
            }
        }
        if stats.records_buffered > 0 {
            degradations.push(format!(
                "{} held in memory because the disk is not accepting writes",
                crate::counted(stats.records_buffered, "record", "records")
            ));
        }
        if !self.live.annotations_open.load(Ordering::Relaxed) {
            degradations.push(format!(
                "annotations are no longer admitted: a byte cap is more than {:.0}% used and the rest is kept for metrics ({} refused)",
                ANNOTATION_BUDGET_FILL * 100.0,
                self.live.annotations_refused.load(Ordering::Relaxed)
            ));
        }
        if let (true, Some(cap)) = (cap_degraded, cap) {
            degradations.push(format!("session byte cap of {cap} bytes reached: metrics are not recorded"));
        }
        let mut w = self.live.writer.lock();
        w.mode = stats.mode;
        w.last_sample = last_sample;
        w.last_checkpoint = last_ckpt;
        w.by_kind.clone_from(by_kind);
        w.degradations = degradations;
        w.append_errors = append_errors;
        w.last_append_error = last_err;
        w.overhead.write_latency_p99_ms =
            stats.write_latency_p99.map_or_else(Reading::not_sampled, |d| Reading::Value(d.as_secs_f64() * 1000.0));
        w.overhead.last_fsync_ms =
            stats.fsync_last.map_or_else(Reading::not_sampled, |d| Reading::Value(d.as_secs_f64() * 1000.0));
        w.stats = Some(stats.clone());
    }

    fn publish_self_metrics(
        &mut self,
        sm: &mut SelfMetrics,
        reg: &mut MetricRegistry,
        stats: &hypsicare_store::WriterStats,
        capped_drops: Option<&mut u64>,
    ) {
        let proc_sample = sm.meter.sample();
        let bps = sm.bytes.observe(stats.bytes_written);
        let rps = sm.records.observe(stats.records_written);
        {
            let mut w = self.live.writer.lock();
            w.overhead.cpu_percent = proc_sample.cpu_percent.clone();
            w.overhead.cpu_seconds_total = proc_sample.cpu_seconds_total.clone();
            w.overhead.rss_bytes = proc_sample.rss_bytes.clone();
            w.overhead.bytes_per_sec = bps.clone();
            w.overhead.records_per_sec = rps.clone();
        }
        if !self.record_metrics {
            return;
        }
        // The runtime session cap is in force: the recorder's own metrics are metrics like any other.
        if let Some(drops) = capped_drops {
            *drops += 1;
            return;
        }
        let q = self.live_queue();
        let ts = self.clock.read().ts;
        let ms =
            |d: Option<Duration>| d.map_or_else(Reading::not_sampled, |d| Reading::Value(d.as_secs_f64() * 1000.0));
        let mut vals: Vec<(MetricDesc, Reading<f64>)> = vec![
            (
                rdesc(
                    "recorder.cpu.percent",
                    Unit::Percent,
                    "recorder CPU use (percent of one core)",
                    "process CPU time",
                ),
                proc_sample.cpu_percent,
            ),
            (
                rdesc("recorder.rss.bytes", Unit::Bytes, "recorder resident memory", "/proc/self/statm"),
                proc_sample.rss_bytes.map(|v| v as f64),
            ),
            (
                rdesc(
                    "recorder.write.bytes_per_sec",
                    Unit::BytesPerSec,
                    "bytes appended to the store per second",
                    "store writer",
                ),
                bps,
            ),
            (
                rdesc(
                    "recorder.write.records_per_sec",
                    Unit::CountPerSec,
                    "records appended per second",
                    "store writer",
                ),
                rps,
            ),
            (
                rdesc("recorder.write.latency_p99_ms", Unit::Millis, "append latency, 99th percentile", "store writer"),
                ms(stats.write_latency_p99),
            ),
            (
                rdesc("recorder.fsync.last_ms", Unit::Millis, "duration of the last fdatasync", "store writer"),
                ms(stats.fsync_last),
            ),
            (
                rdesc("recorder.session.bytes", Unit::Bytes, "size of the open session on disk", "store writer"),
                Reading::Value(stats.session_bytes as f64),
            ),
            (
                rdesc(
                    "recorder.records.dropped",
                    Unit::Count,
                    "records the store dropped (degraded mode or I/O failure)",
                    "store writer",
                ),
                Reading::Value(stats.records_dropped as f64),
            ),
            (
                rdesc("recorder.queue.depth", Unit::Count, "items waiting for the writer", "recorder queue"),
                Reading::Value(q.0 as f64),
            ),
            (
                rdesc(
                    "recorder.queue.lagged_sends",
                    Unit::Count,
                    "sends that had to wait for the writer (cumulative)",
                    "recorder queue",
                ),
                Reading::Value(q.1 as f64),
            ),
            (
                rdesc(
                    "recorder.events.suppressed",
                    Unit::Count,
                    "events summarised instead of written (cumulative)",
                    "event rate limiter",
                ),
                Reading::Value(self.live.suppressed.load(Ordering::Relaxed) as f64),
            ),
            (
                rdesc(
                    "recorder.queue.lost",
                    Unit::Count,
                    "records lost at shutdown or after a writer failure (cumulative)",
                    "recorder queue",
                ),
                Reading::Value(self.live.lost.load(Ordering::Relaxed) as f64),
            ),
        ];
        for c in self.live.collectors.lock().iter() {
            vals.push((
                rdesc(
                    &format!("recorder.collector.{}.duration_ms", c.name),
                    Unit::Millis,
                    &format!("{} collector: duration of the last cycle", c.name),
                    "sampler",
                ),
                Reading::Value(c.last_ms),
            ));
        }
        let mut values = Vec::with_capacity(vals.len());
        for (d, v) in vals {
            let index = match reg.lookup(&d.id) {
                Some(i) => i,
                None => {
                    let Some(i) = reg.register(&d) else { continue };
                    if self.writer.append(&Record::MetricTable { index: i, desc: d }).is_err() {
                        continue;
                    }
                    i
                }
            };
            values.push((index, v));
        }
        let _ = self.writer.append(&Record::Metrics { ts, values });
    }

    fn live_queue(&self) -> (u64, u64) {
        self.live.tx_stats.lock().as_ref().map_or((0, 0), |tx| {
            let s = tx.stats();
            (s.len as u64, s.lagged_sends)
        })
    }
}

fn rdesc(id: &str, unit: Unit, label: &str, source: &str) -> MetricDesc {
    MetricDesc {
        id: MetricId::new(id),
        unit,
        label: label.to_string(),
        source: source.to_string(),
        mapping_confidence: Confidence::Verified,
    }
}

/// An event written by the recorder itself.
pub(crate) fn recorder_event(ts: Timestamp, severity: Severity, message: String, locator: &str) -> Event {
    let mut e =
        Event::new(ts, severity, EventSource::Recorder, message, EventOrigin::new("recorder", locator.to_string()));
    e.component = Some("hypsicared".into());
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(wall_ms: i64, boot_ms: u64) -> Timestamp {
        Timestamp::new(wall_ms, boot_ms * 1_000_000)
    }

    #[test]
    fn normal_spacing_is_no_gap_and_a_long_silence_is() {
        assert!(delayed_sampling_gap("cpu", ts(1_000, 1_000), ts(1_250, 1_250), 250).is_none());
        // a few late ticks (up to four intervals, at least two seconds) are not reported
        assert!(delayed_sampling_gap("cpu", ts(1_000, 1_000), ts(3_000, 3_000), 250).is_none());
        let Some(Record::Gap { from, to, reason }) =
            delayed_sampling_gap("cpu", ts(1_000, 1_000), ts(9_500, 9_500), 250)
        else {
            panic!("an 8.5 s silence must be a gap");
        };
        assert_eq!((from.wall_ms, to.wall_ms), (1_000, 9_500));
        assert!(
            reason.contains("sampling delayed") && reason.contains("8500 ms") && reason.contains("cpu"),
            "{reason}"
        );
        // the cadence of a slow collector is respected
        assert!(delayed_sampling_gap("disk", ts(0, 0), ts(30_000, 30_000), 10_000).is_none());
        assert!(delayed_sampling_gap("disk", ts(0, 0), ts(41_000, 41_000), 10_000).is_some());
    }

    #[test]
    fn the_monotonic_clock_decides_when_present_and_a_wall_clock_jump_is_no_gap() {
        // wall clock jumped an hour forward, the machine ran for 250 ms
        assert!(delayed_sampling_gap("cpu", ts(1_000, 5_000), ts(3_601_000, 5_250), 250).is_none());
        // without a boot clock the wall clock is used
        assert!(delayed_sampling_gap("cpu", Timestamp::new(0, 0), Timestamp::new(10_000, 0), 250).is_some());
        // a clock that went backwards is no gap, never a panic
        assert!(delayed_sampling_gap("cpu", ts(9_000, 9_000), ts(1_000, 1_000), 250).is_none());
    }
}
