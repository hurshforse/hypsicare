//! One-shot background queries: [`Jobs`], [`Job`] and the [`Async`] state helper.
//!
//! The UI thread never does I/O. A view that needs data from disk, a tool or a store spawns a job; the job
//! runs on a small worker pool with a [`CancelToken`]; the result comes back over a channel and the UI
//! polls it with [`Async::poll`]. Every job has a [`JobId`]; restarting an [`Async`] cancels the previous
//! job and drops its result, so a stale answer can never overwrite a newer request.
//!
//! ```
//! use hypsicare_app::services::jobs::{Async, Jobs};
//! let jobs = Jobs::new(1);
//! let mut answer: Async<u32> = Async::default();
//! answer.start(&jobs, "demo", |_cancel| Ok(41 + 1));
//! # for _ in 0..200 { answer.poll(); if !answer.is_loading() { break; } std::thread::sleep(std::time::Duration::from_millis(5)); }
//! assert_eq!(answer.value(), Some(&42));
//! ```

use crate::repaint::RepaintGate;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, bounded, select};
use hypsicare_core::{CancelToken, Missing};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

/// Identifies one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(pub u64);

type Work = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct Counters {
    spawned: AtomicU64,
    completed: AtomicU64,
    panicked: AtomicU64,
    rejected: AtomicU64,
}

/// Snapshot of the job counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobStats {
    /// Jobs accepted.
    pub spawned: u64,
    /// Jobs that finished (including panicked and cancelled ones).
    pub completed: u64,
    /// Jobs that panicked (reported as an error result).
    pub panicked: u64,
    /// Jobs refused because the queue was full.
    pub rejected: u64,
}

struct Inner {
    tx: Sender<Work>,
    next_id: AtomicU64,
    counters: Counters,
    repaint: Mutex<Option<RepaintGate>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

/// The worker pool. Cheap to clone; all clones share the pool. The workers stop when the last clone is dropped.
#[derive(Clone)]
pub struct Jobs {
    inner: Arc<Inner>,
    _guard: Arc<Guard>,
}

/// Owns the only sender of the workers' stop channel: dropping it wakes and ends them. (The work channel cannot
/// say this: queued work holds a sender of it.)
struct Guard {
    _stop: Sender<()>,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jobs").field("stats", &self.stats()).finish()
    }
}

/// Maximum queued jobs before [`Jobs::spawn`] refuses new ones.
pub const QUEUE_CAPACITY: usize = 64;

impl Jobs {
    /// A pool with `workers` threads (at least one).
    #[must_use]
    pub fn new(workers: usize) -> Self {
        let (tx, rx) = bounded::<Work>(QUEUE_CAPACITY);
        let (stop_tx, stop_rx) = bounded::<()>(0);
        let inner = Arc::new(Inner {
            tx,
            next_id: AtomicU64::new(1),
            counters: Counters::default(),
            repaint: Mutex::new(None),
            workers: Mutex::new(Vec::new()),
        });
        let mut handles = Vec::new();
        for i in 0..workers.max(1) {
            let rx = rx.clone();
            let stop = stop_rx.clone();
            let h = std::thread::Builder::new().name(format!("hyp-job-{i}")).spawn(move || {
                // blocks without a timeout, so that an idle worker costs nothing
                loop {
                    let work = match rx.try_recv() {
                        // what was queued before the stop still runs
                        Ok(work) => work,
                        Err(_) => select! {
                            recv(rx) -> work => match work {
                                Ok(work) => work,
                                Err(_) => break,
                            },
                            // both can be ready at once, and `select!` picks any: look again before leaving
                            recv(stop) -> _ => match rx.try_recv() {
                                Ok(work) => work,
                                Err(_) => break,
                            },
                        },
                    };
                    work();
                }
            });
            if let Ok(h) = h {
                handles.push(h);
            }
        }
        *inner.workers.lock() = handles;
        Self { inner, _guard: Arc::new(Guard { _stop: stop_tx }) }
    }

    /// Lets finished jobs wake the UI, rate-limited by the repaint policy (see [`RepaintGate`]).
    pub fn set_repaint(&self, gate: RepaintGate) {
        *self.inner.repaint.lock() = Some(gate);
    }

    /// Runs `f` on a worker. The closure receives the job's [`CancelToken`] and should poll it during
    /// long work. A panic inside `f` is caught and reported as an error result.
    pub fn spawn<T: Send + 'static>(
        &self,
        name: &'static str,
        f: impl FnOnce(&CancelToken) -> Result<T, Missing> + Send + 'static,
    ) -> Job<T> {
        let id = JobId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let cancel = CancelToken::new();
        let (tx, rx) = bounded::<Result<T, Missing>>(1);
        let job = Job { id, name, cancel: cancel.clone(), rx };
        let inner = Arc::clone(&self.inner);
        let work: Work = Box::new(move || {
            let result = if cancel.is_cancelled() {
                Err(Missing::error("cancelled before it started"))
            } else {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&cancel))) {
                    Ok(r) => r,
                    Err(p) => {
                        inner.counters.panicked.fetch_add(1, Ordering::Relaxed);
                        let msg = p
                            .downcast_ref::<&str>()
                            .map(|s| (*s).to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "unknown panic".to_string());
                        Err(Missing::error(format!("job `{name}` panicked: {msg}")))
                    }
                }
            };
            let _ = tx.send(result);
            inner.counters.completed.fetch_add(1, Ordering::Relaxed);
            if let Some(gate) = inner.repaint.lock().as_ref() {
                gate.wake();
            }
        });
        match self.inner.tx.try_send(work) {
            Ok(()) => {
                self.inner.counters.spawned.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.inner.counters.rejected.fetch_add(1, Ordering::Relaxed);
                let (tx2, rx2) = bounded::<Result<T, Missing>>(1);
                let _ = tx2.send(Err(Missing::error("too many background jobs queued")));
                return Job { id, name, cancel: CancelToken::new(), rx: rx2 };
            }
        }
        job
    }

    /// Counters, for the status bar and tests.
    #[must_use]
    pub fn stats(&self) -> JobStats {
        let c = &self.inner.counters;
        JobStats {
            spawned: c.spawned.load(Ordering::Relaxed),
            completed: c.completed.load(Ordering::Relaxed),
            panicked: c.panicked.load(Ordering::Relaxed),
            rejected: c.rejected.load(Ordering::Relaxed),
        }
    }
}

/// A running job.
pub struct Job<T> {
    /// The request id.
    pub id: JobId,
    /// The name given at spawn (for logs).
    pub name: &'static str,
    cancel: CancelToken,
    rx: Receiver<Result<T, Missing>>,
}

impl<T> std::fmt::Debug for Job<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job").field("id", &self.id).field("name", &self.name).finish()
    }
}

impl<T> Job<T> {
    /// The result if the job has finished; `None` while it runs.
    pub fn try_take(&self) -> Option<Result<T, Missing>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(Missing::error("the job ended without a result"))),
        }
    }

    /// Blocks until the job has finished, for at most `limit`; `None` when it still runs. For the end of the program:
    /// the process does not wait for the workers.
    pub fn wait(&self, limit: std::time::Duration) -> Option<Result<T, Missing>> {
        match self.rx.recv_timeout(limit) {
            Ok(r) => Some(r),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Err(Missing::error("the job ended without a result"))),
        }
    }

    /// Asks the job to stop. Its result is then usually an error and is ignored.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Where an [`Async`] value stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncStatus {
    /// Nothing was requested yet.
    Idle,
    /// A request is running.
    Loading,
    /// A value is available.
    Ready,
    /// The last request failed.
    Failed,
}

/// `loading / error / ready` state of one background query. The previous value stays available while a
/// reload runs, so a view can keep showing it and mark it as refreshing.
pub struct Async<T> {
    value: Option<T>,
    error: Option<Missing>,
    job: Option<Job<T>>,
}

impl<T> Default for Async<T> {
    fn default() -> Self {
        Self { value: None, error: None, job: None }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Async<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Async").field("status", &self.status()).field("value", &self.value).finish()
    }
}

impl<T: Send + 'static> Async<T> {
    /// Starts (or restarts) the query. A running previous request is cancelled and its result discarded.
    pub fn start(
        &mut self,
        jobs: &Jobs,
        name: &'static str,
        f: impl FnOnce(&CancelToken) -> Result<T, Missing> + Send + 'static,
    ) -> JobId {
        let job = jobs.spawn(name, f);
        let id = job.id;
        self.job = Some(job); // dropping the old job cancels it
        self.error = None;
        id
    }
}

impl<T> Async<T> {
    /// Collects a finished result. Returns `true` when the state changed.
    pub fn poll(&mut self) -> bool {
        let Some(job) = &self.job else { return false };
        match job.try_take() {
            None => false,
            Some(Ok(v)) => {
                self.value = Some(v);
                self.error = None;
                self.job = None;
                true
            }
            Some(Err(e)) => {
                self.error = Some(e);
                self.job = None;
                true
            }
        }
    }

    /// The current status.
    #[must_use]
    pub fn status(&self) -> AsyncStatus {
        if self.job.is_some() {
            AsyncStatus::Loading
        } else if self.error.is_some() {
            AsyncStatus::Failed
        } else if self.value.is_some() {
            AsyncStatus::Ready
        } else {
            AsyncStatus::Idle
        }
    }

    /// `true` while a request runs.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.job.is_some()
    }

    /// The latest value, if any (also while a reload runs).
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    /// Removes and returns the value.
    pub fn take_value(&mut self) -> Option<T> {
        self.value.take()
    }

    /// The error of the last request.
    #[must_use]
    pub fn error(&self) -> Option<&Missing> {
        self.error.as_ref()
    }

    /// The id of the running request.
    #[must_use]
    pub fn running_id(&self) -> Option<JobId> {
        self.job.as_ref().map(|j| j.id)
    }

    /// Cancels the running request, if any.
    pub fn cancel(&mut self) {
        self.job = None;
    }

    /// Forgets value, error and request.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait<T>(a: &mut Async<T>) {
        let end = Instant::now() + Duration::from_secs(5);
        while a.is_loading() && Instant::now() < end {
            a.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn result_arrives_and_status_walks_idle_loading_ready() {
        let jobs = Jobs::new(2);
        let mut a: Async<u32> = Async::default();
        assert_eq!(a.status(), AsyncStatus::Idle);
        let (go_tx, go_rx) = crossbeam_channel::bounded::<()>(1);
        a.start(&jobs, "t", move |_| {
            let _ = go_rx.recv_timeout(Duration::from_secs(5));
            Ok(7)
        });
        assert_eq!(a.status(), AsyncStatus::Loading);
        let _ = go_tx.send(());
        wait(&mut a);
        assert_eq!(a.status(), AsyncStatus::Ready);
        assert_eq!(a.value(), Some(&7));
    }

    #[test]
    fn restarting_discards_the_stale_result_and_cancels_the_old_job() {
        let jobs = Jobs::new(2);
        let mut a: Async<&'static str> = Async::default();
        let (seen_tx, seen_rx) = crossbeam_channel::bounded::<bool>(1);
        let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);
        let first = a.start(&jobs, "slow", move |c| {
            let _ = started_tx.send(());
            let cancelled = c.sleep(Duration::from_secs(3));
            let _ = seen_tx.send(cancelled);
            Ok("old")
        });
        started_rx.recv_timeout(Duration::from_secs(2)).expect("the first job started");
        let second = a.start(&jobs, "fast", |_| Ok("new"));
        assert!(second > first);
        wait(&mut a);
        assert_eq!(a.value(), Some(&"new"));
        assert_eq!(seen_rx.recv_timeout(Duration::from_secs(2)), Ok(true), "the old job saw its cancellation");
        assert_eq!(a.value(), Some(&"new"));
    }

    #[test]
    fn errors_and_panics_become_failed_not_crashes() {
        let jobs = Jobs::new(1);
        let mut a: Async<u8> = Async::default();
        a.start(&jobs, "err", |_| Err(Missing::permission_denied("root only")));
        wait(&mut a);
        assert_eq!(a.status(), AsyncStatus::Failed);
        assert_eq!(a.error().map(|e| e.kind), Some(hypsicare_core::Unavailable::PermissionDenied));
        a.start(&jobs, "boom", |_| -> Result<u8, Missing> { panic!("kaput") });
        wait(&mut a);
        assert_eq!(a.status(), AsyncStatus::Failed);
        assert!(a.error().is_some_and(|e| e.detail.contains("kaput")));
        assert_eq!(jobs.stats().panicked, 1);
        a.start(&jobs, "ok", |_| Ok(1));
        wait(&mut a);
        assert_eq!(a.status(), AsyncStatus::Ready);
        assert!(a.error().is_none());
    }

    #[test]
    fn the_old_value_stays_while_reloading() {
        let jobs = Jobs::new(1);
        let mut a: Async<u8> = Async::default();
        a.start(&jobs, "one", |_| Ok(1));
        wait(&mut a);
        let (go_tx, go_rx) = crossbeam_channel::bounded::<()>(1);
        a.start(&jobs, "two", move |_| {
            let _ = go_rx.recv_timeout(Duration::from_secs(5));
            Ok(2)
        });
        assert_eq!(a.status(), AsyncStatus::Loading);
        assert_eq!(a.value(), Some(&1));
        let _ = go_tx.send(());
        wait(&mut a);
        assert_eq!(a.value(), Some(&2));
    }

    #[test]
    fn a_full_queue_rejects_instead_of_blocking() {
        let jobs = Jobs::new(1);
        let (hold_tx, hold_rx) = crossbeam_channel::bounded::<()>(0);
        let _blocker = jobs.spawn("block", move |_| {
            let _ = hold_rx.recv_timeout(Duration::from_secs(5));
            Ok(())
        });
        std::thread::sleep(Duration::from_millis(50));
        let mut keep = Vec::new();
        for _ in 0..(QUEUE_CAPACITY + 5) {
            keep.push(jobs.spawn("fill", |_| Ok(())));
        }
        assert!(jobs.stats().rejected >= 5);
        let rejected = keep.iter().filter(|j| matches!(j.try_take(), Some(Err(_)))).count();
        assert!(rejected >= 5);
        drop(hold_tx);
    }

    /// How often this thread gave up the processor by itself (each wake of a sleeping thread counts).
    fn sleeps(task: &std::path::Path) -> u64 {
        let status = std::fs::read_to_string(task.join("status")).expect("the thread lives");
        let line = status.lines().find(|l| l.starts_with("voluntary_ctxt_switches")).expect("counter");
        line.rsplit(char::is_whitespace).next().and_then(|n| n.parse().ok()).expect("a number")
    }

    #[test]
    fn an_idle_worker_sleeps_until_there_is_work() {
        let jobs = Jobs::new(1);
        let mut a: Async<std::path::PathBuf> = Async::default();
        a.start(&jobs, "who", |_| {
            Ok(std::path::Path::new("/proc").join(std::fs::read_link("/proc/thread-self").unwrap_or_default()))
        });
        wait(&mut a);
        let task = a.take_value().expect("the worker's own directory");
        std::thread::sleep(Duration::from_millis(50));
        let before = sleeps(&task);
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(sleeps(&task), before, "it woke up with nothing to do");
        // and still takes work at once
        let mut b: Async<u8> = Async::default();
        b.start(&jobs, "later", |_| Ok(3));
        wait(&mut b);
        assert_eq!(b.value(), Some(&3));
    }

    #[test]
    fn the_workers_stop_with_the_last_clone_after_what_was_queued() {
        let jobs = Jobs::new(3);
        let handles = std::mem::take(&mut *jobs.inner.workers.lock());
        assert_eq!(handles.len(), 3);
        let ran = Arc::new(AtomicU64::new(0));
        // kept: a dropped job is a cancelled one
        let queued: Vec<_> = (0..20)
            .map(|_| {
                let ran = Arc::clone(&ran);
                jobs.spawn("queued", move |_| {
                    std::thread::sleep(Duration::from_millis(2));
                    ran.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .collect();
        let other = jobs.clone();
        drop(jobs);
        std::thread::sleep(Duration::from_millis(100));
        assert!(handles.iter().all(|h| !h.is_finished()), "a clone still uses the pool");
        drop(other);
        let end = Instant::now() + Duration::from_secs(3);
        while handles.iter().any(|h| !h.is_finished()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(handles.iter().all(JoinHandle::is_finished));
        assert_eq!(ran.load(Ordering::SeqCst), 20);
        drop(queued);
    }

    #[test]
    fn waiting_for_a_job_gives_its_result_or_ends_at_the_limit() {
        let jobs = Jobs::new(1);
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let job = jobs.spawn("slow", move |_| gate.recv().map(|()| 7).map_err(|_| Missing::error("gone")));
        assert!(job.wait(Duration::from_millis(20)).is_none(), "still running");
        go.send(()).expect("the job waits");
        assert!(matches!(job.wait(Duration::from_secs(5)), Some(Ok(7))));
    }

    #[test]
    fn work_queued_right_before_the_last_clone_goes_is_not_lost() {
        // a new worker can look for work, find none, and then find the work and the stop together
        let ran = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..500 {
                        let (tx, rx) = std::sync::mpsc::channel();
                        let jobs = Jobs::new(1);
                        let job = jobs.spawn("last", move |_| tx.send(()).map_err(|_| Missing::error("gone")));
                        drop(jobs);
                        let done = rx.recv_timeout(Duration::from_secs(5)).is_ok();
                        ran.fetch_add(u64::from(done), Ordering::SeqCst);
                        drop(job);
                    }
                });
            }
        });
        assert_eq!(ran.load(Ordering::SeqCst), 4_000);
    }

    #[test]
    fn a_finished_job_wakes_the_ui_through_the_rate_limited_gate() {
        use std::sync::atomic::AtomicUsize;
        let wakes = Arc::new(Mutex::new(Vec::new()));
        let n = Arc::new(AtomicUsize::new(0));
        let (w2, n2) = (Arc::clone(&wakes), Arc::clone(&n));
        let gate = RepaintGate::from_fn(move |d| {
            w2.lock().push(d);
            n2.fetch_add(1, Ordering::SeqCst);
        });
        gate.set_min_interval(std::time::Duration::from_millis(250));
        let jobs = Jobs::new(1);
        jobs.set_repaint(gate);
        let mut a: Async<u8> = Async::default();
        a.start(&jobs, "t", |_| Ok(1));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while n.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(wakes.lock().as_slice(), [std::time::Duration::from_millis(250)]);
    }
}
