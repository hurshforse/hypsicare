//! Event followers: journald, the kernel ring buffer and injected sources, with storm protection.
//!
//! Events are handed to the writer with back-pressure (a follower that is held up simply reads later: the
//! journal keeps its cursor). A storm is never dropped silently: events above the rate limit are *counted*,
//! and one summary event per interval says how many were left out, from when to when, and which severities
//! and units dominated.

use crate::clock::Clock;
use crate::config::EventRate;
use crate::live::Emitter;
use crate::status::EventSourceStatus;
use crate::writer::recorder_event;
use hypsicare_core::{CancelToken, Event, Reading, Severity, SysRoot, Timestamp, time::format_rfc3339_ms};
use hypsicare_sysmgmt::events::{EventBatch, EventQuery, EventSourceReader, FollowSummary, KmsgReader};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
    rate: f64,
    burst: f64,
}

impl Bucket {
    fn new(rate: f64, burst: u32, now: Instant) -> Self {
        Self { tokens: f64::from(burst), last: now, rate, burst: f64::from(burst) }
    }

    fn take(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Default)]
struct Suppressed {
    count: u64,
    by_severity: [u64; 8],
    units: HashMap<String, u64>,
    other_units: u64,
    first: Option<Timestamp>,
    last: Option<Timestamp>,
}

/// Rate limiter with a summary of what it suppressed. Errors and worse have their own bucket, so a flood of
/// debug noise cannot push out the one critical line.
#[derive(Debug)]
pub struct EventLimiter {
    source: String,
    cfg: EventRate,
    normal: Bucket,
    severe: Bucket,
    sup: Suppressed,
    last_summary: Instant,
    seq: u64,
    total_suppressed: u64,
}

const MAX_TRACKED_UNITS: usize = 64;

impl EventLimiter {
    /// A limiter for the named source.
    #[must_use]
    pub fn new(source: impl Into<String>, cfg: EventRate) -> Self {
        let now = Instant::now();
        Self {
            source: source.into(),
            cfg,
            normal: Bucket::new(cfg.per_sec, cfg.burst, now),
            severe: Bucket::new(cfg.per_sec, cfg.burst, now),
            sup: Suppressed::default(),
            last_summary: now,
            seq: 0,
            total_suppressed: 0,
        }
    }

    /// `true` if `e` may be recorded individually. Otherwise it is counted for the next summary.
    pub fn admit(&mut self, e: &Event, now: Instant) -> bool {
        let severe = e.severity.as_syslog() <= Severity::Error.as_syslog();
        let ok = if severe { self.severe.take(now) } else { self.normal.take(now) };
        if ok {
            return true;
        }
        if self.sup.count == 0 {
            self.last_summary = now;
        }
        self.sup.count += 1;
        self.total_suppressed += 1;
        self.sup.by_severity[usize::from(e.severity.as_syslog().min(7))] += 1;
        if let Some(u) = &e.unit {
            if self.sup.units.len() < MAX_TRACKED_UNITS || self.sup.units.contains_key(u) {
                *self.sup.units.entry(u.clone()).or_default() += 1;
            } else {
                self.sup.other_units += 1;
            }
        }
        self.sup.first.get_or_insert(e.ts);
        self.sup.last = Some(e.ts);
        false
    }

    /// Total events suppressed so far.
    #[must_use]
    pub fn total_suppressed(&self) -> u64 {
        self.total_suppressed
    }

    /// The summary event, if events were suppressed and the interval has passed (or `force`).
    pub fn summary(&mut self, now: Instant, ts: Timestamp, force: bool) -> Option<Event> {
        if self.sup.count == 0 {
            return None;
        }
        let interval = Duration::from_millis(self.cfg.summary_interval_ms);
        if !force && now.saturating_duration_since(self.last_summary) < interval {
            return None;
        }
        let sup = std::mem::take(&mut self.sup);
        self.last_summary = now;
        self.seq += 1;
        let sev: Vec<String> = (0..8_u8)
            .filter(|i| sup.by_severity[usize::from(*i)] > 0)
            .filter_map(Severity::from_syslog)
            .map(|s| format!("{} {}", s.name(), sup.by_severity[usize::from(s.as_syslog())]))
            .collect();
        let mut units: Vec<(&String, &u64)> = sup.units.iter().collect();
        units.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let top: Vec<String> = units.iter().take(5).map(|(u, n)| format!("{u} ({n})")).collect();
        let from = sup.first.map_or(ts.wall_ms, |t| t.wall_ms);
        let to = sup.last.map_or(ts.wall_ms, |t| t.wall_ms);
        let mut msg = format!(
            "event storm: {} not recorded individually between {} and {} (limit {}/s sustained, burst {}); by severity: {}",
            crate::counted(sup.count, &format!("{} event was", self.source), &format!("{} events were", self.source)),
            format_rfc3339_ms(from),
            format_rfc3339_ms(to),
            self.cfg.per_sec,
            self.cfg.burst,
            sev.join(", ")
        );
        if !top.is_empty() {
            msg.push_str("; most frequent units: ");
            msg.push_str(&top.join(", "));
            if sup.other_units > 0 {
                let others = crate::counted(sup.other_units, "more event", "more events");
                msg.push_str(&format!(" (and {others} from other units)"));
            }
        }
        msg.push_str(". The source itself still holds them.");
        let mut e = recorder_event(ts, Severity::Warning, msg, &format!("ratelimit:{}:{}", self.source, self.seq));
        e.component = Some("event-rate-limit".into());
        Some(e)
    }
}

/// Everything a follower thread needs.
pub(crate) struct FollowCtx {
    pub reader: Arc<dyn EventSourceReader>,
    pub emitter: Emitter,
    pub cancel: CancelToken,
    pub status: Arc<Mutex<EventSourceStatus>>,
    pub limiter: Arc<Mutex<EventLimiter>>,
    pub poll: Duration,
    pub min_severity: Severity,
    pub clock: Arc<dyn Clock>,
}

/// Locator prefix of the event that says events of a source are missing from the recording.
const MISSED_PREFIX: &str = "missed:";

/// The counted event that says `count` events of `source` are not in the recording, and why. It is written
/// even in a storm: a hole in the evidence is itself evidence.
#[must_use]
pub fn missed_event(source: &str, count: u64, why: &str, ts: Timestamp) -> Event {
    let mut e = recorder_event(
        ts,
        Severity::Warning,
        format!(
            "{} not recorded: {why}",
            crate::counted(count, &format!("{source} event was"), &format!("{source} events were"))
        ),
        &format!("{MISSED_PREFIX}{source}:{count}:{}", ts.boot_ns),
    );
    e.component = Some("event-gap".into());
    e
}

/// How many missing events a [`missed_event`] announces.
fn missed_count(e: &Event) -> Option<u64> {
    let rest = e.origin.locator.strip_prefix(MISSED_PREFIX)?;
    rest.split(':').nth(1)?.parse().ok()
}

fn handle_event(ctx: &FollowCtx, e: Event) {
    if let Some(n) = missed_count(&e) {
        // Never filtered and never rate limited.
        if ctx.emitter.record(Record::Event(e)) {
            ctx.status.lock().missed += n;
        }
        return;
    }
    if !(e.severity.is_at_least(ctx.min_severity) || !e.tags.is_empty()) {
        ctx.status.lock().filtered += 1;
        return;
    }
    let admitted = ctx.limiter.lock().admit(&e, Instant::now());
    if admitted {
        if ctx.emitter.record(Record::Event(e)) {
            ctx.status.lock().recorded += 1;
        }
    } else {
        ctx.status.lock().suppressed += 1;
        ctx.emitter.live().suppressed.fetch_add(1, Ordering::Relaxed);
    }
}

use hypsicare_core::Record;

/// Flushes a pending summary of `limiter`.
pub(crate) fn flush_summary(limiter: &Mutex<EventLimiter>, emitter: &Emitter, clock: &dyn Clock, force: bool) {
    let ev = limiter.lock().summary(Instant::now(), clock.read().ts, force);
    if let Some(e) = ev {
        emitter.record(Record::Event(e));
    }
}

/// Thread body: follows one source until cancelled, retrying with back-off while it is unavailable.
pub(crate) fn run_follower(ctx: &FollowCtx) {
    let mut backoff = Duration::from_secs(2);
    let mut announced: Option<String> = None;
    // Where a journal follow resumes after it ended or failed: nothing logged meanwhile is skipped.
    let mut cursor: Option<String> = None;
    let mut failures_with_cursor = 0_u32;
    while !ctx.cancel.is_cancelled() {
        {
            let mut s = ctx.status.lock();
            s.following = true;
        }
        let q = EventQuery { limit: 2000, after_cursor: cursor.clone(), ..EventQuery::default() };
        let res = ctx.reader.follow(&q, &ctx.cancel, ctx.poll, &mut |e| {
            if e.origin.kind == "journal" {
                cursor = Some(e.origin.locator.clone());
            }
            handle_event(ctx, e);
            !ctx.cancel.is_cancelled()
        });
        match res {
            Reading::Value(summary) => {
                failures_with_cursor = 0;
                if summary.last_cursor.is_some() {
                    cursor = summary.last_cursor;
                }
                if ctx.cancel.is_cancelled() {
                    break;
                }
                // The follow ended by itself: start it again from "now" after a pause.
                if ctx.cancel.sleep(backoff) {
                    break;
                }
            }
            Reading::Unavailable(m) => {
                let text = m.to_string();
                {
                    let mut s = ctx.status.lock();
                    s.following = false;
                    s.unavailable = Some(text.clone());
                }
                if cursor.is_some() {
                    failures_with_cursor += 1;
                    if failures_with_cursor >= 4 {
                        // The saved position may be what the source refuses: start over from "now" and say
                        // that the time in between is not covered.
                        cursor = None;
                        failures_with_cursor = 0;
                        let name = ctx.status.lock().name.clone();
                        let e = recorder_event(
                            ctx.clock.read().ts,
                            Severity::Warning,
                            format!(
                                "event source `{name}` was unavailable for a long time and its resume position was dropped: events logged in the meantime are not in the recording"
                            ),
                            &format!("source-resume-lost:{name}"),
                        );
                        ctx.emitter.record(Record::Event(e));
                    }
                }
                if announced.as_deref() != Some(text.as_str()) {
                    let name = ctx.status.lock().name.clone();
                    let e = recorder_event(
                        ctx.clock.read().ts,
                        Severity::Notice,
                        format!(
                            "event source `{name}` cannot be followed: {text}. Events of this source are missing from the recording until it becomes available."
                        ),
                        &format!("source-unavailable:{name}"),
                    );
                    ctx.emitter.record(Record::Event(e));
                    announced = Some(text);
                }
                if ctx.cancel.sleep(backoff) {
                    break;
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
    ctx.status.lock().following = false;
    flush_summary(&ctx.limiter, &ctx.emitter, ctx.clock.as_ref(), true);
}

/// Follows the kernel ring buffer by polling it: `/dev/kmsg` cannot be followed through a cursor like the
/// journal, so each poll reads the ring and delivers records with a sequence number above the last seen.
/// The first poll only establishes the baseline: what was already in the ring is not re-recorded.
#[derive(Debug)]
pub struct KmsgFollower {
    inner: KmsgReader,
    /// Newest sequence number handed on. Kept across `follow` calls: a restarted follow resumes here instead
    /// of taking a new baseline, so what the ring held in between is delivered or counted as missed.
    last_seq: Mutex<Option<u64>>,
}

impl KmsgFollower {
    /// A follower over `root`'s `/dev/kmsg`.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self { inner: KmsgReader::new(root), last_seq: Mutex::new(None) }
    }
}

fn seq_of(e: &Event) -> Option<u64> {
    e.origin.locator.rsplit(':').next()?.parse().ok()
}

impl EventSourceReader for KmsgFollower {
    fn name(&self) -> &str {
        "kmsg"
    }

    fn read(&self, query: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch> {
        self.inner.read(query, cancel)
    }

    fn follow(
        &self,
        _query: &EventQuery,
        cancel: &CancelToken,
        poll_interval: Duration,
        sink: &mut dyn FnMut(Event) -> bool,
    ) -> Reading<FollowSummary> {
        let q = EventQuery { limit: 5000, ..EventQuery::default() };
        let mut summary = FollowSummary { delivered: 0, polls: 0, last_cursor: None, cancelled: false, malformed: 0 };
        let mut failures = 0_u32;
        loop {
            if cancel.is_cancelled() {
                summary.cancelled = true;
                return Reading::Value(summary);
            }
            summary.polls += 1;
            match self.inner.read(&q, cancel) {
                Reading::Unavailable(m) => {
                    failures += 1;
                    if self.last_seq.lock().is_none() || failures >= 3 {
                        return Reading::Unavailable(m);
                    }
                }
                Reading::Value(batch) => {
                    failures = 0;
                    summary.malformed += batch.malformed;
                    let mut events: Vec<(u64, Event)> =
                        batch.events.into_iter().filter_map(|e| Some((seq_of(&e)?, e))).collect();
                    events.sort_by_key(|(s, _)| *s);
                    let prev = *self.last_seq.lock();
                    match prev {
                        None => *self.last_seq.lock() = Some(events.last().map_or(0, |(s, _)| *s)),
                        Some(prev) if events.last().is_some_and(|(s, _)| *s < prev) => {
                            // The ring starts again below what was seen (not possible within one boot):
                            // take a new baseline rather than wait for numbers that never come.
                            *self.last_seq.lock() = events.last().map(|(s, _)| *s);
                        }
                        Some(prev) => {
                            let (fresh, missed) = fresh_after(events, prev);
                            if missed > 0 {
                                let why = "the kernel ring buffer overwrote them before they were read, or more arrived between two polls than one poll can take";
                                if !sink(missed_event("kernel", missed, why, Timestamp::now())) {
                                    return Reading::Value(summary);
                                }
                            }
                            for (s, e) in fresh {
                                *self.last_seq.lock() = Some(s);
                                summary.last_cursor = Some(e.origin.locator.clone());
                                summary.delivered += 1;
                                if !sink(e) {
                                    return Reading::Value(summary);
                                }
                            }
                        }
                    }
                }
            }
            if cancel.sleep(poll_interval) {
                summary.cancelled = true;
                return Reading::Value(summary);
            }
        }
    }
}

/// The records newer than `prev` (in order) and how many sequence numbers between `prev` and the newest are
/// absent from `events`: those records are gone from the ring or were not parseable.
fn fresh_after(events: Vec<(u64, Event)>, prev: u64) -> (Vec<(u64, Event)>, u64) {
    let (mut expected, mut missed) = (prev.saturating_add(1), 0_u64);
    let mut fresh = Vec::new();
    for (s, e) in events {
        if s > prev && s >= expected {
            missed += s - expected;
            expected = s.saturating_add(1);
            fresh.push((s, e));
        }
    }
    (fresh, missed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, EventSource};

    fn ev(sev: Severity, unit: Option<&str>, i: i64) -> Event {
        let mut e = Event::new(
            Timestamp::new(1_700_000_000_000 + i, 0),
            sev,
            EventSource::Journal,
            "m",
            EventOrigin::new("journal", format!("c{i}")),
        );
        e.unit = unit.map(String::from);
        e
    }

    fn cfg() -> EventRate {
        EventRate { per_sec: 10.0, burst: 5, summary_interval_ms: 1000 }
    }

    #[test]
    fn bursts_pass_then_storms_are_counted_not_dropped_silently() {
        let mut l = EventLimiter::new("journal", cfg());
        let t0 = Instant::now();
        let mut passed = 0;
        for i in 0..100 {
            if l.admit(&ev(Severity::Info, Some("noisy.service"), i), t0) {
                passed += 1;
            }
        }
        assert_eq!(passed, 5, "burst size passes at once");
        assert_eq!(l.total_suppressed(), 95);
        assert!(l.summary(t0, Timestamp::new(1_700_000_001_000, 0), false).is_none(), "interval not over");
        let s = l.summary(t0 + Duration::from_secs(2), Timestamp::new(1_700_000_002_000, 0), false).expect("summary");
        assert_eq!(s.source, EventSource::Recorder);
        assert!(s.message.contains("95 journal events were not recorded"), "{}", s.message);
        assert!(s.message.contains("info 95"), "{}", s.message);
        assert!(s.message.contains("noisy.service (95)"), "{}", s.message);
        assert!(l.summary(t0 + Duration::from_secs(9), s.ts, true).is_none(), "counters were reset");
    }

    #[test]
    fn errors_have_their_own_budget() {
        let mut l = EventLimiter::new("journal", cfg());
        let t0 = Instant::now();
        for i in 0..50 {
            l.admit(&ev(Severity::Debug, None, i), t0);
        }
        assert!(l.admit(&ev(Severity::Error, None, 99), t0), "a flood of debug lines must not hide an error");
        assert!(l.admit(&ev(Severity::Critical, None, 100), t0));
    }

    #[test]
    fn tokens_refill_over_time() {
        let mut l = EventLimiter::new("journal", cfg());
        let t0 = Instant::now();
        for i in 0..5 {
            assert!(l.admit(&ev(Severity::Info, None, i), t0));
        }
        assert!(!l.admit(&ev(Severity::Info, None, 6), t0));
        assert!(l.admit(&ev(Severity::Info, None, 7), t0 + Duration::from_millis(250)), "2.5 tokens refilled");
    }

    #[test]
    fn many_units_are_bounded() {
        let mut l = EventLimiter::new("journal", EventRate { per_sec: 0.001, burst: 1, summary_interval_ms: 100 });
        let t0 = Instant::now();
        for i in 0..1000 {
            l.admit(&ev(Severity::Info, Some(&format!("u{i}.service")), i), t0);
        }
        let s = l.summary(t0, Timestamp::new(1_700_000_000_000, 0), true).unwrap();
        assert!(s.message.contains("from other units"), "{}", s.message);
        assert!(s.message.len() < 1000);
    }

    #[test]
    fn kmsg_sequence_is_read_from_the_locator() {
        let mut e = ev(Severity::Info, None, 0);
        e.origin = EventOrigin::new("kmsg", "abcd:1234");
        assert_eq!(seq_of(&e), Some(1234));
        e.origin = EventOrigin::new("kmsg", "abcd:x");
        assert_eq!(seq_of(&e), None);
    }

    fn ring(first: u64, last: u64) -> String {
        (first..=last).map(|n| format!("6,{n},{},-;kernel line {n}\n", n * 1000)).collect()
    }

    fn kmsg_root(ring_text: &str) -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().unwrap();
        let root = SysRoot::new(d.path());
        for (p, c) in [
            ("dev/kmsg", ring_text),
            ("proc/stat", "cpu 1 2 3\nbtime 1700000000\n"),
            ("proc/sys/kernel/random/boot_id", "189bff63-5f8a-4670-82e6-b9d112526aff\n"),
        ] {
            let path = root.path(format!("/{p}"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, c).unwrap();
        }
        (d, root)
    }

    #[test]
    fn fresh_after_counts_sequence_numbers_that_never_arrived() {
        let ev = |n: u64| (n, ev(Severity::Info, None, n as i64));
        let (fresh, missed) = fresh_after(vec![ev(5), ev(6), ev(7)], 4);
        assert_eq!((fresh.len(), missed), (3, 0));
        let (fresh, missed) = fresh_after(vec![ev(1), ev(2), ev(10), ev(11), ev(14)], 4);
        assert_eq!((fresh.iter().map(|x| x.0).collect::<Vec<_>>(), missed), (vec![10, 11, 14], 5 + 2));
        assert_eq!(fresh_after(vec![ev(3)], 4).1, 0, "old records are neither delivered nor counted");
    }

    /// Runs `follower.follow` on a thread until `done` says stop; returns what was delivered.
    fn follow_until(
        follower: &Arc<KmsgFollower>,
        mut done: impl FnMut(&[Event]) -> bool + Send + 'static,
        mutate: impl FnOnce() + Send + 'static,
    ) -> Vec<Event> {
        let f = Arc::clone(follower);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            let mut got = Vec::new();
            let _ = f.follow(&EventQuery::default(), &c2, Duration::from_millis(20), &mut |e| {
                got.push(e);
                !done(&got)
            });
            got
        });
        std::thread::sleep(Duration::from_millis(150)); // baseline taken
        mutate();
        let t0 = Instant::now();
        while !h.is_finished() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        h.join().unwrap()
    }

    #[test]
    fn kmsg_burst_beyond_what_the_ring_kept_is_counted_not_dropped_silently() {
        let (_d, root) = kmsg_root(&ring(1, 10));
        let path = root.path("/dev/kmsg");
        let follower = Arc::new(KmsgFollower::new(&root));
        let got = follow_until(
            &follower,
            |g| g.len() >= 4,
            move || {
                // 89 lines (11..99) were overwritten before the next poll; 100..102 survive.
                std::fs::write(path, ring(100, 102)).unwrap();
            },
        );
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(missed_count(&got[0]), Some(89), "{}", got[0].message);
        assert!(got[0].message.contains("89 kernel events were not recorded"), "{}", got[0].message);
        assert_eq!(got[0].source, hypsicare_core::EventSource::Recorder);
        assert_eq!(got[1].message, "kernel line 100");
        assert_eq!(got[3].message, "kernel line 102");
    }

    #[test]
    fn kmsg_follow_restart_resumes_where_it_stopped_instead_of_rebaselining() {
        let (_d, root) = kmsg_root(&ring(1, 3));
        let path = root.path("/dev/kmsg");
        let follower = Arc::new(KmsgFollower::new(&root));
        // First follow: baseline at 3, then one new line (4) and stop.
        let p1 = path.clone();
        let got = follow_until(&follower, |g| !g.is_empty(), move || std::fs::write(p1, ring(1, 4)).unwrap());
        assert_eq!(got.len(), 1);
        // The source fails for a while, lines 5..8 are logged and 5..6 age out of the ring.
        std::fs::write(&path, ring(7, 8)).unwrap();
        // A restarted follow must report what it missed and deliver the rest; a new baseline would hide it all.
        let got = follow_until(&follower, |g| g.len() >= 3, || {});
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(missed_count(&got[0]), Some(2), "{}", got[0].message);
        assert_eq!(got[1].message, "kernel line 7");
        assert_eq!(got[2].message, "kernel line 8");
    }
}
