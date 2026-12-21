//! Termination signals: `SIGTERM`, `SIGINT` and `SIGHUP` set a flag that the main loop polls.
//!
//! This is the only module of the crate with `unsafe`: registering a signal action is an unsafe call
//! because the action runs in signal context. Ours performs one atomic compare-and-swap on a plain
//! `AtomicUsize` and nothing else.
#![allow(unsafe_code)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Remembers the first termination signal received.
#[derive(Debug, Clone)]
pub struct SignalWatcher {
    first: Arc<AtomicUsize>,
}

impl SignalWatcher {
    /// Installs the handlers.
    ///
    /// # Errors
    /// The OS error if a handler cannot be registered.
    pub fn install() -> io::Result<Self> {
        let first = Arc::new(AtomicUsize::new(0));
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let slot = Arc::clone(&first);
            let num = usize::try_from(sig).unwrap_or(0);
            // SAFETY: the action only does an atomic compare-exchange on an `AtomicUsize` kept alive by
            // the `Arc` it owns. That is async-signal-safe: no allocation, no locks, no I/O, no panics.
            unsafe {
                signal_hook_registry::register(sig, move || {
                    let _ = slot.compare_exchange(0, num, Ordering::SeqCst, Ordering::SeqCst);
                })?;
            }
        }
        Ok(Self { first })
    }

    /// The first signal received, if any (`libc::SIGTERM`, ...).
    #[must_use]
    pub fn received(&self) -> Option<i32> {
        match self.first.load(Ordering::SeqCst) {
            0 => None,
            n => i32::try_from(n).ok(),
        }
    }
}
