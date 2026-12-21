//! The sampler: runs collectors on their own threads and publishes batches.
//!
//! * One thread per collector, started by [`Sampler::start`]. Intervals are clamped to
//!   [`MIN_INTERVAL`]..=[`MAX_INTERVAL`] (0.25 s to 10 s) and can be changed while running
//!   ([`SamplerHandle::set_interval`]).
//! * Every cycle produces one [`Batch`] per collector. Batches go to a drop-oldest *live* queue (for the GUI;
//!   drops are counted) and optionally to a back-pressured *lag* queue (for the recorder; a slow consumer makes the
//!   collector wait, and the wait is counted as lag).
//! * A collector that panics does not stop anything: the panic is caught, every metric the collector has ever
//!   described becomes `Unavailable(Error)` for that cycle, and sampling continues on the next tick.
//! * The sampler measures itself: per collector duration and thread CPU time, plus process CPU time; the numbers are
//!   available through [`SamplerHandle::overhead`] and as the metrics `sampler.<collector>.duration_ms` and
//!   `sampler.<collector>.cpu_ms` inside each batch.
//! * Cancellation is prompt *between* reads: the sleep between cycles is cancellable and queue sends poll the token.
//!   A `sample()` that is already running cannot be interrupted (a `/proc/<pid>/cmdline` read of a process stuck in
//!   the kernel, an amdgpu sysfs read during a GPU reset, an NVML call on a GPU falling off the bus, `statvfs` on a
//!   wedged mount). [`SamplerHandle::join_timeout`], [`SamplerHandle::join`] and `Drop` therefore wait only a bounded
//!   grace period for such threads and then *detach* them: the thread exits on its own when the read returns,
//!   publishes nothing, and is counted in [`SamplerHandle::detached_threads`]. Dropping the handle never hangs.
//! * A collector that is slower than the interval does not run back-to-back: after an overrun the next cycle waits
//!   for the next interval boundary (at least half an interval), and the skipped ticks are counted.

use crate::collector::Collector;
use crate::util::desc;
use hypsicare_core::{
    CancelToken, Confidence, LagReceiver, LagSender, LiveReceiver, LiveSender, MetricDesc, MetricId, Missing,
    QueueStats, Reading, Sample, Timestamp, Unit, lag_channel, live_channel,
};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Shortest allowed sampling interval.
pub const MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Longest allowed sampling interval.
pub const MAX_INTERVAL: Duration = Duration::from_secs(10);

/// Clamps an interval to [`MIN_INTERVAL`]..=[`MAX_INTERVAL`].
#[must_use]
pub fn clamp_interval(d: Duration) -> Duration {
    d.clamp(MIN_INTERVAL, MAX_INTERVAL)
}

/// Sampler settings.
#[derive(Debug, Clone)]
pub struct SamplerConfig {
    /// Time between two cycles of one collector (clamped on use).
    pub interval: Duration,
    /// Capacity of the live (drop-oldest) queue, in batches.
    pub live_capacity: usize,
    /// Capacity of the recorder (back-pressure) queue in batches; `None` disables it.
    pub lag_capacity: Option<usize>,
}

impl Default for SamplerConfig {
    fn default() -> Self {
        Self { interval: Duration::from_secs(1), live_capacity: 256, lag_capacity: None }
    }
}

/// One collector's output for one cycle.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    /// Collector name ([`Collector::name`]).
    pub collector: &'static str,
    /// Per-collector cycle counter starting at 0.
    pub seq: u64,
    /// When the cycle started.
    pub ts: Timestamp,
    /// The readings (including the `sampler.*` self-measurement samples).
    pub samples: Vec<Sample>,
    /// Descriptors of metrics that appeared for the first time in this batch (the whole set in the first batch).
    pub new_metrics: Vec<MetricDesc>,
}

#[derive(Debug, Default)]
struct CollectorStats {
    samples: AtomicU64,
    panics: AtomicU64,
    overruns: AtomicU64,
    skipped_ticks: AtomicU64,
    last_ns: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    cpu_ns: AtomicU64,
}

/// Self-measurement of one collector.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectorOverhead {
    /// Collector name.
    pub name: &'static str,
    /// Completed cycles.
    pub cycles: u64,
    /// Cycles in which the collector panicked.
    pub panics: u64,
    /// Cycles that took longer than the interval (the next one started late).
    pub overruns: u64,
    /// Interval ticks skipped because a cycle overran (the collector waited for the next boundary instead of
    /// sampling back-to-back).
    pub skipped_ticks: u64,
    /// Duration of the last `sample()` call.
    pub last_duration: Duration,
    /// Mean duration of `sample()`.
    pub mean_duration: Duration,
    /// Longest `sample()` call.
    pub max_duration: Duration,
    /// Total CPU time of the collector's thread.
    pub cpu_time: Duration,
}

/// Self-measurement of the whole sampler.
#[derive(Debug, Clone, PartialEq)]
pub struct OverheadSnapshot {
    /// Time since the sampler started.
    pub uptime: Duration,
    /// CPU time of the whole process since the sampler started.
    pub process_cpu: Duration,
    /// Sum of the collector threads' CPU time.
    pub collector_cpu: Duration,
    /// `collector_cpu / uptime` as a fraction of one logical CPU.
    pub collector_cpu_fraction: f64,
    /// One entry per collector.
    pub collectors: Vec<CollectorOverhead>,
    /// Live queue counters (including dropped batches).
    pub live: QueueStats,
    /// Recorder queue counters (including lagged sends), when enabled.
    pub lag: Option<QueueStats>,
}

struct Shared {
    stats: Vec<(&'static str, CollectorStats)>,
    interval_ms: AtomicU64,
    started: Instant,
    process_cpu_at_start: Duration,
}

/// Collects collectors and starts them.
pub struct Sampler {
    collectors: Vec<Box<dyn Collector>>,
    config: SamplerConfig,
}

impl std::fmt::Debug for Sampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sampler")
            .field("collectors", &self.collectors.iter().map(|c| c.name()).collect::<Vec<_>>())
            .field("config", &self.config)
            .finish()
    }
}

impl Sampler {
    /// A sampler with no collectors yet.
    #[must_use]
    pub fn new(config: SamplerConfig) -> Self {
        Self { collectors: Vec::new(), config }
    }

    /// Adds a collector.
    #[must_use]
    pub fn with<C: Collector + 'static>(mut self, c: C) -> Self {
        self.collectors.push(Box::new(c));
        self
    }

    /// Adds an already boxed collector.
    #[must_use]
    pub fn with_boxed(mut self, c: Box<dyn Collector>) -> Self {
        self.collectors.push(c);
        self
    }

    /// Starts one thread per collector. They stop when `cancel` (or the returned handle's
    /// [`stop`](SamplerHandle::stop)) fires.
    ///
    /// # Errors
    /// A thread could not be spawned; already started threads are stopped again.
    pub fn start(self, cancel: &CancelToken) -> std::io::Result<SamplerHandle> {
        let cancel = cancel.child();
        let (live_tx, live_rx) = live_channel::<Batch>(self.config.live_capacity.max(1));
        let (lag_tx, lag_rx) = match self.config.lag_capacity {
            Some(cap) => {
                let (t, r) = lag_channel::<Batch>(cap.max(1));
                (Some(t), Some(r))
            }
            None => (None, None),
        };
        let interval = clamp_interval(self.config.interval);
        let shared = Arc::new(Shared {
            stats: self.collectors.iter().map(|c| (c.name(), CollectorStats::default())).collect(),
            interval_ms: AtomicU64::new(interval.as_millis() as u64),
            started: Instant::now(),
            process_cpu_at_start: process_cpu(),
        });
        let mut threads = Vec::new();
        for (idx, c) in self.collectors.into_iter().enumerate() {
            let ctx = Ctx {
                idx,
                shared: Arc::clone(&shared),
                cancel: cancel.clone(),
                live: live_tx.clone(),
                lag: lag_tx.clone(),
            };
            let name = format!("hyp-collect-{}", c.name());
            match std::thread::Builder::new().name(name).spawn(move || run(c, &ctx)) {
                Ok(h) => threads.push(h),
                Err(e) => {
                    cancel.cancel();
                    let mut stuck = SamplerHandle {
                        live: live_rx,
                        lag: lag_rx,
                        shared: Arc::clone(&shared),
                        cancel: cancel.clone(),
                        threads,
                        detached: 0,
                    };
                    stuck.shutdown(JOIN_GRACE);
                    return Err(e);
                }
            }
        }
        Ok(SamplerHandle { live: live_rx, lag: lag_rx, shared, cancel, threads, detached: 0 })
    }
}

/// Running sampler.
#[derive(Debug)]
pub struct SamplerHandle {
    live: LiveReceiver<Batch>,
    lag: Option<LagReceiver<Batch>>,
    shared: Arc<Shared>,
    cancel: CancelToken,
    threads: Vec<JoinHandle<()>>,
    detached: usize,
}

/// How long [`SamplerHandle::join`] and `Drop` wait for collector threads that are inside a read.
pub const JOIN_GRACE: Duration = Duration::from_millis(250);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared").field("collectors", &self.stats.len()).finish_non_exhaustive()
    }
}

impl SamplerHandle {
    /// The live (drop-oldest) batch queue, for the GUI.
    #[must_use]
    pub fn live(&self) -> &LiveReceiver<Batch> {
        &self.live
    }

    /// The recorder (back-pressure) batch queue, if enabled.
    #[must_use]
    pub fn lag(&self) -> Option<&LagReceiver<Batch>> {
        self.lag.as_ref()
    }

    /// Changes the interval of all collectors (clamped); takes effect from the next cycle.
    pub fn set_interval(&self, d: Duration) {
        self.shared.interval_ms.store(clamp_interval(d).as_millis() as u64, Ordering::Relaxed);
    }

    /// The current interval.
    #[must_use]
    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.shared.interval_ms.load(Ordering::Relaxed))
    }

    /// Asks all collector threads to stop (does not wait).
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    /// Stops and waits up to [`JOIN_GRACE`] for the threads. Returns the number of threads that were still inside
    /// a read and were detached (normally `0`).
    pub fn join(self) -> usize {
        self.join_timeout(JOIN_GRACE)
    }

    /// Stops and waits up to `grace` (in total, not per thread) for the threads; threads that are still inside a
    /// `sample()` afterwards are detached and exit by themselves once the read returns. Returns how many were
    /// detached.
    pub fn join_timeout(mut self, grace: Duration) -> usize {
        self.shutdown(grace);
        self.detached
    }

    /// Threads detached by an earlier shutdown because a read did not return in time.
    #[must_use]
    pub fn detached_threads(&self) -> usize {
        self.detached
    }

    fn shutdown(&mut self, grace: Duration) {
        self.cancel.cancel();
        let deadline = Instant::now() + grace;
        let mut pending = std::mem::take(&mut self.threads);
        loop {
            let (done, rest): (Vec<_>, Vec<_>) = pending.into_iter().partition(JoinHandle::is_finished);
            for t in done {
                let _ = t.join();
            }
            pending = rest;
            if pending.is_empty() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !pending.is_empty() {
            self.detached += pending.len();
            tracing::warn!(
                threads = pending.len(),
                "collector threads are still inside a read; detached (they exit when the read returns)"
            );
            drop(pending); // dropping a JoinHandle detaches the thread
        }
    }

    /// Current self-measurement.
    #[must_use]
    pub fn overhead(&self) -> OverheadSnapshot {
        let collectors: Vec<CollectorOverhead> = self
            .shared
            .stats
            .iter()
            .map(|(name, s)| {
                let n = s.samples.load(Ordering::Relaxed);
                CollectorOverhead {
                    name,
                    cycles: n,
                    panics: s.panics.load(Ordering::Relaxed),
                    overruns: s.overruns.load(Ordering::Relaxed),
                    skipped_ticks: s.skipped_ticks.load(Ordering::Relaxed),
                    last_duration: Duration::from_nanos(s.last_ns.load(Ordering::Relaxed)),
                    mean_duration: Duration::from_nanos(s.total_ns.load(Ordering::Relaxed).checked_div(n).unwrap_or(0)),
                    max_duration: Duration::from_nanos(s.max_ns.load(Ordering::Relaxed)),
                    cpu_time: Duration::from_nanos(s.cpu_ns.load(Ordering::Relaxed)),
                }
            })
            .collect();
        let uptime = self.shared.started.elapsed();
        let collector_cpu: Duration = collectors.iter().map(|c| c.cpu_time).sum();
        OverheadSnapshot {
            uptime,
            process_cpu: process_cpu().saturating_sub(self.shared.process_cpu_at_start),
            collector_cpu,
            collector_cpu_fraction: collector_cpu.as_secs_f64() / uptime.as_secs_f64().max(1e-9),
            collectors,
            live: self.live.stats(),
            lag: self.lag.as_ref().map(LagReceiver::stats),
        }
    }
}

impl Drop for SamplerHandle {
    fn drop(&mut self) {
        self.shutdown(JOIN_GRACE);
    }
}

struct Ctx {
    idx: usize,
    shared: Arc<Shared>,
    cancel: CancelToken,
    live: LiveSender<Batch>,
    lag: Option<LagSender<Batch>>,
}

fn clock_ns(id: rustix::time::ClockId) -> u64 {
    let t = rustix::time::clock_gettime(id);
    u64::try_from(t.tv_sec)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::try_from(t.tv_nsec).unwrap_or(0))
}

fn process_cpu() -> Duration {
    Duration::from_nanos(clock_ns(rustix::time::ClockId::ProcessCPUTime))
}

fn thread_cpu_ns() -> u64 {
    clock_ns(rustix::time::ClockId::ThreadCPUTime)
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".into())
}

fn run(mut c: Box<dyn Collector>, ctx: &Ctx) {
    let name = c.name();
    let stats = &ctx.shared.stats[ctx.idx].1;
    let mut known: HashSet<MetricId> = HashSet::new();
    let mut cached: Vec<MetricDesc> = Vec::new();
    let dur_id = MetricId(format!("sampler.{name}.duration_ms"));
    let cpu_id = MetricId(format!("sampler.{name}.cpu_ms"));
    let self_descs = [
        desc(&dur_id, Unit::Millis, format!("{name} collector: time per cycle"), "sampler", Confidence::Verified),
        desc(
            &cpu_id,
            Unit::Millis,
            format!("{name} collector: thread CPU time per cycle"),
            "sampler",
            Confidence::Verified,
        ),
    ];
    let mut seq = 0u64;
    loop {
        if ctx.cancel.is_cancelled() {
            return;
        }
        let interval = Duration::from_millis(ctx.shared.interval_ms.load(Ordering::Relaxed));
        let started = Instant::now();
        let cpu0 = thread_cpu_ns();
        let ts = Timestamp::now();
        let sampled = catch_unwind(AssertUnwindSafe(|| c.sample()));
        let took = started.elapsed();
        if ctx.cancel.is_cancelled() {
            return; // a long read finished after cancel: publish nothing
        }
        let cpu = thread_cpu_ns().saturating_sub(cpu0);
        let mut new_metrics: Vec<MetricDesc> = Vec::new();
        let mut samples = match sampled {
            Ok(s) => {
                if let Ok(d) = catch_unwind(AssertUnwindSafe(|| c.describe())) {
                    cached = d;
                }
                s
            }
            Err(p) => {
                stats.panics.fetch_add(1, Ordering::Relaxed);
                let msg = panic_text(p.as_ref());
                tracing::error!(collector = name, panic = %msg, "collector panicked; its metrics are unavailable this cycle");
                if cached.is_empty()
                    && let Ok(d) = catch_unwind(AssertUnwindSafe(|| c.describe()))
                {
                    cached = d;
                }
                let why = Missing::error(format!("collector `{name}` panicked: {msg}"));
                cached
                    .iter()
                    .map(|d| Sample { ts, metric: d.id.clone(), value: Reading::Unavailable(why.clone()) })
                    .collect()
            }
        };
        for d in self_descs.iter().chain(cached.iter()) {
            if known.insert(d.id.clone()) {
                new_metrics.push(d.clone());
            }
        }
        // samples of metrics the collector did not describe (it should, but never lose data)
        for s in &samples {
            if known.insert(s.metric.clone()) {
                new_metrics.push(desc(&s.metric, Unit::None, s.metric.0.clone(), name, Confidence::Uncertain));
            }
        }
        samples.push(Sample { ts, metric: dur_id.clone(), value: Reading::finite(took.as_secs_f64() * 1000.0) });
        samples.push(Sample { ts, metric: cpu_id.clone(), value: Reading::finite(cpu as f64 / 1e6) });
        let ns = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        stats.samples.fetch_add(1, Ordering::Relaxed);
        stats.last_ns.store(ns, Ordering::Relaxed);
        stats.total_ns.fetch_add(ns, Ordering::Relaxed);
        stats.max_ns.fetch_max(ns, Ordering::Relaxed);
        stats.cpu_ns.fetch_add(cpu, Ordering::Relaxed);
        let batch = Batch { collector: name, seq, ts, samples, new_metrics };
        seq += 1;
        match &ctx.lag {
            Some(lag) => {
                if ctx.live.send(batch.clone()).is_err() {
                    // nobody reads the live view any more: keep feeding the recorder
                }
                if lag.send(batch, &ctx.cancel).is_err() && ctx.cancel.is_cancelled() {
                    return;
                }
            }
            None => {
                if ctx.live.send(batch).is_err() {
                    return;
                }
            }
        }
        let now = Instant::now();
        let mut next = started + interval;
        if now >= next {
            stats.overruns.fetch_add(1, Ordering::Relaxed);
            // Wait for the next interval boundary instead of sampling back-to-back, and never less than half an
            // interval: a collector slower than the interval must not occupy a core (and distort the very CPU
            // metrics being recorded).
            let missed = now.duration_since(started).as_nanos() / interval.as_nanos().max(1);
            let missed = u32::try_from(missed).unwrap_or(u32::MAX);
            next = started + interval.saturating_mul(missed.saturating_add(1));
            let mut skipped = u64::from(missed);
            if next.saturating_duration_since(now) < interval / 2 {
                next += interval;
                skipped += 1;
            }
            stats.skipped_ticks.fetch_add(skipped, Ordering::Relaxed);
        }
        if ctx.cancel.sleep(next.saturating_duration_since(now)) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Fake {
        n: u32,
        panic_on: Option<u32>,
    }

    impl Collector for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn describe(&self) -> Vec<MetricDesc> {
            vec![desc(&MetricId::new("fake.value"), Unit::Count, "fake", "test", Confidence::Verified)]
        }
        fn sample(&mut self) -> Vec<Sample> {
            self.n += 1;
            if Some(self.n) == self.panic_on {
                panic!("boom {}", self.n);
            }
            vec![Sample::new(Timestamp::now(), "fake.value", Reading::Value(f64::from(self.n)))]
        }
    }

    struct Steady;
    impl Collector for Steady {
        fn name(&self) -> &'static str {
            "steady"
        }
        fn describe(&self) -> Vec<MetricDesc> {
            vec![desc(&MetricId::new("steady.v"), Unit::Count, "s", "test", Confidence::Verified)]
        }
        fn sample(&mut self) -> Vec<Sample> {
            vec![Sample::new(Timestamp::now(), "steady.v", Reading::Value(1.0))]
        }
    }

    fn collect(h: &SamplerHandle, name: &str, n: usize) -> Vec<Batch> {
        let mut out = Vec::new();
        let end = Instant::now() + Duration::from_secs(5);
        while out.len() < n && Instant::now() < end {
            if let Ok(Some(b)) = h.live().recv_timeout(Duration::from_millis(100))
                && b.collector == name
            {
                out.push(b);
            }
        }
        out
    }

    #[test]
    fn interval_is_clamped() {
        assert_eq!(clamp_interval(Duration::from_millis(1)), MIN_INTERVAL);
        assert_eq!(clamp_interval(Duration::from_secs(3600)), MAX_INTERVAL);
        assert_eq!(clamp_interval(Duration::from_secs(1)), Duration::from_secs(1));
    }

    #[test]
    fn panicking_collector_is_isolated_and_recovers() {
        let cancel = CancelToken::new();
        let h = Sampler::new(SamplerConfig { interval: Duration::from_millis(1), ..SamplerConfig::default() })
            .with(Fake { n: 0, panic_on: Some(2) })
            .with(Steady)
            .start(&cancel)
            .expect("start");
        assert_eq!(h.interval(), MIN_INTERVAL);
        let fake = collect(&h, "fake", 3);
        assert_eq!(fake.len(), 3, "fake batches");
        // batch 0 normal, batch 1 panicked => Error samples for the described metric, batch 2 normal again
        assert!(fake[0].samples[0].value.is_value());
        assert_eq!(fake[0].new_metrics.len(), 3, "value + two sampler.* metrics");
        let m = fake[1].samples.iter().find(|s| s.metric.0 == "fake.value").expect("value sample");
        let miss = m.value.missing_reason().expect("unavailable");
        assert_eq!(miss.kind, hypsicare_core::Unavailable::Error);
        assert!(miss.detail.contains("boom 2"), "{miss}");
        assert!(fake[2].samples.iter().any(|s| s.metric.0 == "fake.value" && s.value == Reading::Value(3.0)));
        assert!(fake[2].new_metrics.is_empty());
        // the other collector kept going
        let steady = collect(&h, "steady", 1);
        assert_eq!(steady.len(), 1);
        let o = h.overhead();
        let f = o.collectors.iter().find(|c| c.name == "fake").expect("fake stats");
        assert_eq!(f.panics, 1);
        assert!(f.cycles >= 3);
        h.join();
    }

    #[test]
    fn stops_promptly_on_cancel_even_with_long_interval() {
        let cancel = CancelToken::new();
        let h = Sampler::new(SamplerConfig { interval: Duration::from_secs(10), ..SamplerConfig::default() })
            .with(Steady)
            .start(&cancel)
            .expect("start");
        assert_eq!(collect(&h, "steady", 1).len(), 1);
        let t = Instant::now();
        cancel.cancel();
        h.join();
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    }

    /// Sleeps `ms` inside `sample()` and records when each cycle started.
    struct Slow {
        ms: u64,
        starts: Arc<parking_lot::Mutex<Vec<Instant>>>,
    }
    impl Collector for Slow {
        fn name(&self) -> &'static str {
            "slow"
        }
        fn describe(&self) -> Vec<MetricDesc> {
            vec![desc(&MetricId::new("slow.v"), Unit::Count, "s", "test", Confidence::Verified)]
        }
        fn sample(&mut self) -> Vec<Sample> {
            self.starts.lock().push(Instant::now());
            std::thread::sleep(Duration::from_millis(self.ms));
            vec![Sample::new(Timestamp::now(), "slow.v", Reading::Value(1.0))]
        }
    }

    #[test]
    fn drop_does_not_wait_for_a_stuck_read() {
        let cancel = CancelToken::new();
        let starts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let h = Sampler::new(SamplerConfig::default())
            .with(Slow { ms: 1500, starts: Arc::clone(&starts) })
            .start(&cancel)
            .expect("start");
        while starts.lock().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        cancel.cancel();
        drop(h);
        assert!(t.elapsed() < Duration::from_millis(700), "drop blocked for {:?}", t.elapsed());
        let h = Sampler::new(SamplerConfig::default())
            .with(Slow { ms: 1500, starts: Arc::new(parking_lot::Mutex::new(Vec::new())) })
            .start(&CancelToken::new())
            .expect("start");
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        assert_eq!(h.join_timeout(Duration::from_millis(100)), 1, "the stuck thread is reported as detached");
        assert!(t.elapsed() < Duration::from_millis(700));
    }

    #[test]
    fn overrunning_collector_does_not_sample_back_to_back() {
        let cancel = CancelToken::new();
        let starts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let h = Sampler::new(SamplerConfig { interval: Duration::from_millis(250), ..SamplerConfig::default() })
            .with(Slow { ms: 300, starts: Arc::clone(&starts) })
            .start(&cancel)
            .expect("start");
        let b = collect(&h, "slow", 3);
        assert_eq!(b.len(), 3);
        let o = h.overhead();
        assert!(o.collectors[0].overruns >= 2 && o.collectors[0].skipped_ticks >= 2, "{:?}", o.collectors[0]);
        h.join();
        let s = starts.lock();
        for w in s.windows(2) {
            // back-to-back sampling would start the next cycle right after the 300 ms read
            let gap = w[1].duration_since(w[0]);
            assert!(gap >= Duration::from_millis(440), "cycles {gap:?} apart: no idle time after an overrun");
        }
    }

    #[test]
    fn lag_channel_gets_every_batch_and_overhead_is_measured() {
        let cancel = CancelToken::new();
        let h = Sampler::new(SamplerConfig {
            interval: Duration::from_millis(1),
            live_capacity: 2,
            lag_capacity: Some(64),
        })
        .with(Steady)
        .start(&cancel)
        .expect("start");
        let lag = h.lag().expect("lag");
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_secs(5);
        while got.len() < 3 && Instant::now() < end {
            if let Ok(Some(b)) = lag.recv_timeout(Duration::from_millis(100)) {
                got.push(b);
            }
        }
        assert_eq!(got.iter().map(|b| b.seq).collect::<Vec<_>>(), [0, 1, 2]);
        let dur = got[0].samples.iter().find(|s| s.metric.0 == "sampler.steady.duration_ms").expect("self metric");
        assert!(dur.value.is_value());
        let o = h.overhead();
        assert!(o.collectors[0].cycles >= 3);
        assert!(o.lag.is_some());
        assert!(o.collector_cpu_fraction >= 0.0 && o.collector_cpu_fraction < 1.0);
        h.join();
    }

    #[test]
    fn describe_growth_is_announced_once() {
        struct Growing(AtomicUsize);
        impl Collector for Growing {
            fn name(&self) -> &'static str {
                "growing"
            }
            fn describe(&self) -> Vec<MetricDesc> {
                (0..=self.0.load(Ordering::Relaxed))
                    .map(|i| desc(&MetricId(format!("g.m{i}")), Unit::Count, "g", "t", Confidence::Verified))
                    .collect()
            }
            fn sample(&mut self) -> Vec<Sample> {
                let n = self.0.fetch_add(1, Ordering::Relaxed);
                vec![Sample::new(Timestamp::now(), format!("g.m{n}").as_str(), Reading::Value(1.0))]
            }
        }
        let cancel = CancelToken::new();
        let h =
            Sampler::new(SamplerConfig::default()).with(Growing(AtomicUsize::new(0))).start(&cancel).expect("start");
        h.set_interval(MIN_INTERVAL);
        let b = collect(&h, "growing", 2);
        assert_eq!(b.len(), 2);
        let names: Vec<&str> = b[1].new_metrics.iter().map(|d| d.id.0.as_str()).collect();
        assert_eq!(names, ["g.m2"]);
        h.join();
    }
}
