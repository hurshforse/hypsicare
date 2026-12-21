//! Bounded-queue helpers implementing the two policies of contract rule 5.
//!
//! * [`live_channel`]: **drop-oldest**. For live-view data bound for the GUI. A full queue never blocks
//!   the producer: the oldest queued item is discarded to make room and a drop counter is incremented.
//! * [`lag_channel`]: **back-pressure**. For recorder-bound data. A full queue makes the producer
//!   wait (cancellably, polling every 50 ms) and the wait is counted as lag.
//!
//! Both are thin wrappers over `crossbeam-channel` bounded channels, so every queue has a hard capacity.

use crate::cancel::CancelToken;
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError, bounded};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Interval at which a blocked producer re-checks its cancel token (must stay below 100 ms).
const POLL: Duration = Duration::from_millis(50);

/// Counters shared by both ends of a queue.
#[derive(Debug, Default)]
struct Counters {
    sent: AtomicU64,
    dropped: AtomicU64,
    lagged_sends: AtomicU64,
    blocked_ns: AtomicU64,
}

/// A point-in-time copy of a queue's counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueStats {
    /// Items accepted into the queue.
    pub sent: u64,
    /// Items discarded by the drop-oldest policy.
    pub dropped: u64,
    /// Sends that found the queue full and had to wait (back-pressure policy).
    pub lagged_sends: u64,
    /// Total time producers spent waiting, in nanoseconds.
    pub blocked_ns: u64,
    /// Items currently queued.
    pub len: usize,
    /// Hard capacity.
    pub capacity: usize,
}

impl Counters {
    fn snapshot(&self, len: usize, capacity: usize) -> QueueStats {
        QueueStats {
            sent: self.sent.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            lagged_sends: self.lagged_sends.load(Ordering::Relaxed),
            blocked_ns: self.blocked_ns.load(Ordering::Relaxed),
            len,
            capacity,
        }
    }
}

/// The receiving side is gone (or, for receivers, all senders are gone and the queue is empty).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("queue disconnected")]
pub struct Disconnected;

/// Why a cancellable back-pressure send failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// The receiver was dropped.
    #[error("queue disconnected")]
    Disconnected,
    /// The cancel token fired while waiting for room; the item was not sent.
    #[error("send cancelled")]
    Cancelled,
}

// ---------------------------------------------------------------------------------------
// drop-oldest
// ---------------------------------------------------------------------------------------

/// Producer end of a drop-oldest queue. Cloneable.
#[derive(Debug)]
pub struct LiveSender<T> {
    tx: Sender<T>,
    /// Used only to evict the oldest item when full.
    evict: Receiver<T>,
    counters: Arc<Counters>,
    /// Upgradable only while the consumer end is alive.
    alive: std::sync::Weak<()>,
}

impl<T> Clone for LiveSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            evict: self.evict.clone(),
            counters: Arc::clone(&self.counters),
            alive: self.alive.clone(),
        }
    }
}

/// Consumer end of a drop-oldest queue.
#[derive(Debug)]
pub struct LiveReceiver<T> {
    rx: Receiver<T>,
    counters: Arc<Counters>,
    _alive: Arc<()>,
}

/// Creates a drop-oldest queue holding at most `capacity` items (minimum 1).
#[must_use]
pub fn live_channel<T>(capacity: usize) -> (LiveSender<T>, LiveReceiver<T>) {
    let capacity = capacity.max(1);
    let (tx, rx) = bounded(capacity);
    let counters = Arc::new(Counters::default());
    let alive = Arc::new(());
    (
        LiveSender { tx, evict: rx.clone(), counters: Arc::clone(&counters), alive: Arc::downgrade(&alive) },
        LiveReceiver { rx, counters, _alive: alive },
    )
}

impl<T> LiveSender<T> {
    /// Enqueues `item` without ever blocking. If the queue is full the oldest item is discarded
    /// (and counted) to make room.
    ///
    /// # Errors
    /// [`Disconnected`] if the consumer was dropped.
    pub fn send(&self, item: T) -> Result<(), Disconnected> {
        if self.alive.strong_count() == 0 {
            return Err(Disconnected);
        }
        let mut item = item;
        // Bounded retries: with concurrent producers another may refill the slot we freed.
        for _ in 0..64 {
            match self.tx.try_send(item) {
                Ok(()) => {
                    self.counters.sent.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                Err(TrySendError::Disconnected(_)) => return Err(Disconnected),
                Err(TrySendError::Full(back)) => {
                    item = back;
                    if self.evict.try_recv().is_ok() {
                        self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        // Pathological contention: give up on this (newest) item rather than spin; it counts as dropped.
        self.counters.dropped.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Items dropped so far.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.counters.dropped.load(Ordering::Relaxed)
    }

    /// Counter snapshot.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        self.counters.snapshot(self.tx.len(), self.tx.capacity().unwrap_or(usize::MAX))
    }
}

impl<T> LiveReceiver<T> {
    /// Takes the next item if one is queued.
    #[must_use]
    pub fn try_recv(&self) -> Option<T> {
        self.rx.try_recv().ok()
    }

    /// Waits up to `timeout` for the next item.
    ///
    /// # Errors
    /// `Ok(None)` on timeout; [`Disconnected`] when every sender is gone and the queue is drained.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<T>, Disconnected> {
        match self.rx.recv_timeout(timeout) {
            Ok(v) => Ok(Some(v)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Disconnected),
        }
    }

    /// Takes everything currently queued, oldest first.
    #[must_use]
    pub fn drain(&self) -> Vec<T> {
        self.rx.try_iter().collect()
    }

    /// Items dropped so far because the consumer was too slow.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.counters.dropped.load(Ordering::Relaxed)
    }

    /// Counter snapshot.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        self.counters.snapshot(self.rx.len(), self.rx.capacity().unwrap_or(usize::MAX))
    }
}

// ---------------------------------------------------------------------------------------
// back-pressure
// ---------------------------------------------------------------------------------------

/// Producer end of a back-pressure queue. Cloneable.
#[derive(Debug)]
pub struct LagSender<T> {
    tx: Sender<T>,
    counters: Arc<Counters>,
}

impl<T> Clone for LagSender<T> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone(), counters: Arc::clone(&self.counters) }
    }
}

/// Consumer end of a back-pressure queue.
#[derive(Debug)]
pub struct LagReceiver<T> {
    rx: Receiver<T>,
    counters: Arc<Counters>,
}

/// Creates a back-pressure queue holding at most `capacity` items (minimum 1).
#[must_use]
pub fn lag_channel<T>(capacity: usize) -> (LagSender<T>, LagReceiver<T>) {
    let (tx, rx) = bounded(capacity.max(1));
    let counters = Arc::new(Counters::default());
    (LagSender { tx, counters: Arc::clone(&counters) }, LagReceiver { rx, counters })
}

impl<T> LagSender<T> {
    /// Sends `item`, waiting for room if the queue is full. A wait is recorded as lag.
    /// The wait is cancellable and re-checks `cancel` every 50 ms.
    ///
    /// # Errors
    /// [`SendError::Disconnected`] if the receiver is gone; [`SendError::Cancelled`] if `cancel` fired
    /// before room became available (the item is dropped, not queued).
    pub fn send(&self, item: T, cancel: &CancelToken) -> Result<(), SendError> {
        let mut item = match self.tx.try_send(item) {
            Ok(()) => {
                self.counters.sent.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            Err(TrySendError::Disconnected(_)) => return Err(SendError::Disconnected),
            Err(TrySendError::Full(back)) => back,
        };
        self.counters.lagged_sends.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let result = loop {
            if cancel.is_cancelled() {
                break Err(SendError::Cancelled);
            }
            match self.tx.send_timeout(item, POLL) {
                Ok(()) => break Ok(()),
                Err(SendTimeoutError::Timeout(back)) => item = back,
                Err(SendTimeoutError::Disconnected(_)) => break Err(SendError::Disconnected),
            }
        };
        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.counters.blocked_ns.fetch_add(ns, Ordering::Relaxed);
        if result.is_ok() {
            self.counters.sent.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    /// Sends without waiting; hands the item back if the queue is full.
    ///
    /// # Errors
    /// `Err(Some(item))` when full, `Err(None)` when disconnected.
    pub fn try_send(&self, item: T) -> Result<(), Option<T>> {
        match self.tx.try_send(item) {
            Ok(()) => {
                self.counters.sent.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(TrySendError::Full(back)) => Err(Some(back)),
            Err(TrySendError::Disconnected(_)) => Err(None),
        }
    }

    /// Number of sends that had to wait.
    #[must_use]
    pub fn lagged_sends(&self) -> u64 {
        self.counters.lagged_sends.load(Ordering::Relaxed)
    }

    /// Counter snapshot.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        self.counters.snapshot(self.tx.len(), self.tx.capacity().unwrap_or(usize::MAX))
    }
}

impl<T> LagReceiver<T> {
    /// Takes the next item if one is queued.
    #[must_use]
    pub fn try_recv(&self) -> Option<T> {
        self.rx.try_recv().ok()
    }

    /// Waits up to `timeout` for the next item.
    ///
    /// # Errors
    /// `Ok(None)` on timeout; [`Disconnected`] when every sender is gone and the queue is drained.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<T>, Disconnected> {
        match self.rx.recv_timeout(timeout) {
            Ok(v) => Ok(Some(v)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Disconnected),
        }
    }

    /// Takes everything currently queued, oldest first.
    #[must_use]
    pub fn drain(&self) -> Vec<T> {
        self.rx.try_iter().collect()
    }

    /// Number of producer sends that had to wait.
    #[must_use]
    pub fn lagged_sends(&self) -> u64 {
        self.counters.lagged_sends.load(Ordering::Relaxed)
    }

    /// Counter snapshot.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        self.counters.snapshot(self.rx.len(), self.rx.capacity().unwrap_or(usize::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn live_drops_oldest_and_counts() {
        let (tx, rx) = live_channel(3);
        for i in 0..10 {
            tx.send(i).unwrap();
        }
        assert_eq!(rx.drain(), vec![7, 8, 9]);
        assert_eq!(rx.dropped(), 7);
        assert_eq!(tx.dropped(), 7);
        assert_eq!(tx.stats().sent, 10);
        assert_eq!(tx.stats().capacity, 3);
    }

    #[test]
    fn live_never_blocks_without_consumer_activity() {
        let (tx, _rx) = live_channel(1);
        let start = Instant::now();
        for i in 0..10_000 {
            tx.send(i).unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(tx.dropped(), 9_999);
    }

    #[test]
    fn live_detects_dropped_consumer_and_producers() {
        let (tx, rx) = live_channel::<u8>(2);
        let tx2 = tx.clone();
        drop(rx);
        assert_eq!(tx.send(1), Err(Disconnected));
        assert_eq!(tx2.send(1), Err(Disconnected));
        let (tx, rx) = live_channel::<u8>(2);
        tx.send(1).unwrap();
        drop(tx);
        assert_eq!(rx.recv_timeout(Duration::from_millis(10)), Ok(Some(1)));
        assert_eq!(rx.recv_timeout(Duration::from_millis(10)), Err(Disconnected));
    }

    #[test]
    fn live_concurrent_producers_account_for_every_item() {
        let (tx, rx) = live_channel(8);
        let handles: Vec<_> = (0..4)
            .map(|p| {
                let tx = tx.clone();
                thread::spawn(move || {
                    for i in 0..500 {
                        tx.send(p * 1000 + i).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let kept = rx.drain().len() as u64;
        assert!(kept <= 8);
        assert_eq!(kept + rx.dropped(), 2000);
    }

    #[test]
    fn lag_blocks_then_proceeds_and_counts_lag() {
        let (tx, rx) = lag_channel(1);
        let cancel = CancelToken::new();
        tx.send(1, &cancel).unwrap();
        let tx2 = tx.clone();
        let c2 = cancel.clone();
        let h = thread::spawn(move || tx2.send(2, &c2));
        thread::sleep(Duration::from_millis(80));
        assert_eq!(rx.try_recv(), Some(1));
        h.join().unwrap().unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Ok(Some(2)));
        let s = rx.stats();
        assert_eq!((s.sent, s.lagged_sends, s.dropped), (2, 1, 0));
        assert!(s.blocked_ns > 0);
        assert_eq!(tx.lagged_sends(), 1);
    }

    #[test]
    fn lag_send_cancels_promptly() {
        let (tx, _rx) = lag_channel(1);
        let cancel = CancelToken::new();
        tx.send(1, &cancel).unwrap();
        let c2 = cancel.clone();
        let h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            c2.cancel();
        });
        let start = Instant::now();
        assert_eq!(tx.send(2, &cancel), Err(SendError::Cancelled));
        h.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(tx.stats().sent, 1);
    }

    #[test]
    fn lag_disconnected_and_try_send() {
        let (tx, rx) = lag_channel(1);
        let cancel = CancelToken::new();
        assert_eq!(tx.try_send(1), Ok(()));
        assert_eq!(tx.try_send(2), Err(Some(2)));
        drop(rx);
        assert_eq!(tx.send(3, &cancel), Err(SendError::Disconnected));
        assert_eq!(tx.try_send(4), Err(None));
    }

    #[test]
    fn minimum_capacity_is_one() {
        let (tx, rx) = live_channel(0);
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        assert_eq!(rx.drain(), vec![2]);
        let (tx, _rx) = lag_channel::<u8>(0);
        assert_eq!(tx.stats().capacity, 1);
    }
}
