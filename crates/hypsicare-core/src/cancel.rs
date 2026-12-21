//! Cooperative cancellation: [`CancelToken`].
//!
//! Every long operation takes a `&CancelToken` and checks it at least every 100 ms
//! (contract rule 6). Tokens are cheap to clone (clones share state), can have child tokens
//! (cancelling a parent cancels all children, never the reverse), can carry a deadline, and
//! offer a sleep that wakes immediately on cancellation.

use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Why a token reports cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// `cancel()` was called on this token or an ancestor.
    Cancelled,
    /// The deadline of this token or an ancestor passed.
    DeadlineExceeded,
}

/// Error returned by [`CancelToken::check`], suitable for `?`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("operation cancelled ({0:?})")]
pub struct Cancelled(pub CancelReason);

#[derive(Debug)]
struct Inner {
    flag: AtomicBool,
    /// Effective deadline: the earliest of this token's own and every ancestor's.
    deadline: Option<Instant>,
    lock: Mutex<()>,
    cv: Condvar,
    children: Mutex<Vec<Weak<Inner>>>,
}

impl Inner {
    fn new(deadline: Option<Instant>, cancelled: bool) -> Arc<Self> {
        Arc::new(Self {
            flag: AtomicBool::new(cancelled),
            deadline,
            lock: Mutex::new(()),
            cv: Condvar::new(),
            children: Mutex::new(Vec::new()),
        })
    }

    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        {
            // Taking the lock orders this store before any sleeper's re-check, so no wakeup is lost.
            let _g = self.lock.lock();
            self.cv.notify_all();
        }
        let children: Vec<_> = std::mem::take(&mut *self.children.lock());
        for c in children.iter().filter_map(Weak::upgrade) {
            c.cancel();
        }
    }
}

/// A cloneable cancellation handle. Clones refer to the same token.
#[derive(Debug, Clone)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

impl CancelToken {
    /// A fresh token with no deadline.
    #[must_use]
    pub fn new() -> Self {
        Self { inner: Inner::new(None, false) }
    }

    /// A fresh token that reports cancelled once `timeout` has elapsed (or earlier if cancelled).
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { inner: Inner::new(Instant::now().checked_add(timeout), false) }
    }

    /// A fresh token with an absolute deadline.
    #[must_use]
    pub fn with_deadline(deadline: Instant) -> Self {
        Self { inner: Inner::new(Some(deadline), false) }
    }

    /// Requests cancellation of this token, all its clones and all its children.
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// `true` if cancelled or past the deadline.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.reason().is_some()
    }

    /// Why the token is cancelled, or `None` if it is still live. An explicit cancel takes
    /// precedence over an expired deadline.
    #[must_use]
    pub fn reason(&self) -> Option<CancelReason> {
        if self.inner.flag.load(Ordering::SeqCst) {
            return Some(CancelReason::Cancelled);
        }
        match self.inner.deadline {
            Some(d) if Instant::now() >= d => Some(CancelReason::DeadlineExceeded),
            _ => None,
        }
    }

    /// `Ok(())` while live, `Err(Cancelled)` once cancelled; use with `?` in loops.
    ///
    /// # Errors
    /// Returns [`Cancelled`] when the token is cancelled or past its deadline.
    pub fn check(&self) -> Result<(), Cancelled> {
        self.reason().map_or(Ok(()), |r| Err(Cancelled(r)))
    }

    /// The effective deadline (earliest of own and inherited), if any.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.inner.deadline
    }

    /// Time left before the deadline (`None` without a deadline, zero once passed).
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        self.inner.deadline.map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// A child token: cancelled when this token is cancelled (or its deadline passes), but cancelling
    /// the child does not affect the parent. If the parent is already cancelled the child starts cancelled.
    #[must_use]
    pub fn child(&self) -> Self {
        self.child_inner(self.inner.deadline)
    }

    /// A child token that additionally expires after `timeout` (never later than the parent's deadline).
    #[must_use]
    pub fn child_with_timeout(&self, timeout: Duration) -> Self {
        let own = Instant::now().checked_add(timeout);
        let eff = match (self.inner.deadline, own) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.child_inner(eff)
    }

    fn child_inner(&self, deadline: Option<Instant>) -> Self {
        let child = Inner::new(deadline, false);
        {
            let mut kids = self.inner.children.lock();
            kids.retain(|w| w.strong_count() > 0);
            kids.push(Arc::downgrade(&child));
        }
        // Parent may have been cancelled before/while we registered; close that race.
        if self.inner.flag.load(Ordering::SeqCst) {
            child.cancel();
        }
        Self { inner: child }
    }

    /// Sleeps for `dur` but wakes early when cancelled or when the deadline passes.
    /// Returns `true` if the token is cancelled when the call returns (the sleep was cut short
    /// or the token was already cancelled), `false` if the full duration elapsed.
    #[must_use = "true means the operation was cancelled and should stop"]
    pub fn sleep(&self, dur: Duration) -> bool {
        let wake = Instant::now().checked_add(dur);
        let end = match (wake, self.inner.deadline) {
            (Some(w), Some(d)) => Some(w.min(d)),
            (w, d) => w.or(d),
        };
        let mut guard = self.inner.lock.lock();
        loop {
            if self.inner.flag.load(Ordering::SeqCst) {
                return true;
            }
            let Some(end) = end else {
                // Practically infinite sleep without deadline: wait for cancellation.
                self.inner.cv.wait(&mut guard);
                continue;
            };
            if Instant::now() >= end {
                break;
            }
            let _ = self.inner.cv.wait_until(&mut guard, end);
        }
        drop(guard);
        self.is_cancelled()
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn basic_cancel_and_clone_share_state() {
        let t = CancelToken::new();
        let c = t.clone();
        assert!(!t.is_cancelled());
        assert!(t.check().is_ok());
        c.cancel();
        assert!(t.is_cancelled());
        assert_eq!(t.reason(), Some(CancelReason::Cancelled));
        assert_eq!(t.check(), Err(Cancelled(CancelReason::Cancelled)));
        c.cancel(); // idempotent
    }

    #[test]
    fn child_follows_parent_not_reverse() {
        let p = CancelToken::new();
        let c = p.child();
        let gc = c.child();
        c.cancel();
        assert!(c.is_cancelled() && gc.is_cancelled());
        assert!(!p.is_cancelled());

        let p = CancelToken::new();
        let c = p.child();
        let gc = c.child();
        p.cancel();
        assert!(c.is_cancelled() && gc.is_cancelled());
    }

    #[test]
    fn child_of_cancelled_parent_starts_cancelled() {
        let p = CancelToken::new();
        p.cancel();
        assert!(p.child().is_cancelled());
    }

    #[test]
    fn deadline_expires_and_reports_reason() {
        let t = CancelToken::with_timeout(Duration::from_millis(30));
        assert!(!t.is_cancelled());
        assert!(t.deadline().is_some());
        thread::sleep(Duration::from_millis(60));
        assert_eq!(t.reason(), Some(CancelReason::DeadlineExceeded));
        assert_eq!(t.remaining(), Some(Duration::ZERO));
        t.cancel();
        assert_eq!(t.reason(), Some(CancelReason::Cancelled));
    }

    #[test]
    fn child_inherits_earlier_parent_deadline() {
        let p = CancelToken::with_timeout(Duration::from_millis(40));
        let c = p.child_with_timeout(Duration::from_secs(60));
        assert!(c.deadline().unwrap() <= p.deadline().unwrap());
        assert!(c.sleep(Duration::from_secs(5)));
        assert_eq!(c.reason(), Some(CancelReason::DeadlineExceeded));
        let c2 = CancelToken::new().child_with_timeout(Duration::from_millis(20));
        assert!(c2.sleep(Duration::from_secs(5)));
    }

    #[test]
    fn sleep_full_duration_returns_false() {
        let t = CancelToken::new();
        let start = Instant::now();
        assert!(!t.sleep(Duration::from_millis(40)));
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert!(!t.sleep(Duration::ZERO));
    }

    #[test]
    fn sleep_wakes_promptly_on_cancel() {
        let t = CancelToken::new();
        let t2 = t.clone();
        let h = thread::spawn(move || {
            let start = Instant::now();
            let cancelled = t2.sleep(Duration::from_secs(30));
            (cancelled, start.elapsed())
        });
        thread::sleep(Duration::from_millis(50));
        t.cancel();
        let (cancelled, took) = h.join().unwrap();
        assert!(cancelled);
        assert!(took < Duration::from_secs(5), "took {took:?}");
    }

    #[test]
    fn child_sleep_wakes_on_parent_cancel() {
        let p = CancelToken::new();
        let c = p.child();
        let h = thread::spawn(move || c.sleep(Duration::from_secs(30)));
        thread::sleep(Duration::from_millis(50));
        p.cancel();
        assert!(h.join().unwrap());
    }

    #[test]
    fn already_cancelled_sleep_returns_immediately() {
        let t = CancelToken::new();
        t.cancel();
        let start = Instant::now();
        assert!(t.sleep(Duration::from_secs(30)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn dropped_children_are_pruned() {
        let p = CancelToken::new();
        for _ in 0..100 {
            let _ = p.child();
        }
        let _keep = p.child();
        assert!(p.inner.children.lock().len() <= 2);
    }
}
