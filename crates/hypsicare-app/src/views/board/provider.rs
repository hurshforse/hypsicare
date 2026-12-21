//! Data access of the Board view: the provider trait, the real implementation and the shared data types.
//!
//! The view never reads `/sys` or runs a tool itself. It starts a job that calls [`BoardProvider::read`];
//! the real provider reads the kernel interfaces through [`hypsicare_health::board`], the demo provider
//! (`demo.rs`) returns synthetic, clearly labelled data.

use hypsicare_core::{
    CancelToken, CommandRunner, Event, Finding, Missing, Reading, RealCommandRunner, Severity, SysRoot, Timestamp,
};
use hypsicare_health::board::{BoardCollector, BoardSnapshot, board_findings};
use hypsicare_sysmgmt::events::{BootSelector, EventQuery, JournalReader, KmsgReader, UnifiedEvents};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the kernel events are reused between two reads (the journal is much more expensive than sysfs).
const EVENT_CACHE: Duration = Duration::from_secs(60);

/// Most kernel events considered when looking for "last seen" times.
const EVENT_LIMIT: usize = 3000;

/// What one read of the board produced.
#[derive(Debug, Clone)]
pub(crate) struct BoardBundle {
    /// Sensors and error counters, with the last-seen times filled in from kernel events.
    pub(crate) snapshot: BoardSnapshot,
    /// Evidence-framed findings derived from the snapshot.
    pub(crate) findings: Vec<Finding>,
    /// How many kernel events were available for the last-seen lookup, or why none were.
    pub(crate) events: Reading<usize>,
    /// When the snapshot was taken (unix ms).
    pub(crate) taken_ms: i64,
}

/// Where the Board view gets its data. Methods block and are only called from job threads.
pub(crate) trait BoardProvider: Send + Sync {
    /// `true` for synthetic data (the view says so).
    fn synthetic(&self) -> bool;

    /// Reads the board now.
    ///
    /// # Errors
    /// The read could not be done at all (individual missing readings are not errors, they are states
    /// inside the snapshot).
    fn read(&self, cancel: &CancelToken) -> Result<BoardBundle, Missing>;
}

/// Builds a bundle from a snapshot and the kernel events that were available: correlates the events and
/// derives the findings. Shared by the real and the demo provider so both run the same logic.
pub(crate) fn bundle_from(mut snapshot: BoardSnapshot, events: Reading<Vec<Event>>) -> BoardBundle {
    let taken_ms = snapshot.taken_at.map_or_else(|| Timestamp::now().wall_ms, |t| t.wall_ms);
    let count = match &events {
        Reading::Value(list) => {
            snapshot.correlate_events(list);
            Reading::Value(list.len())
        }
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };
    let findings = board_findings(&snapshot, None);
    BoardBundle { snapshot, findings, events: count, taken_ms }
}

/// The real system: sysfs and `/proc` through a [`SysRoot`], kernel events through the journal (falling
/// back to `/dev/kmsg`).
pub(crate) struct LiveBoard {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    cache: Mutex<Option<(Instant, Reading<Vec<Event>>)>>,
}

impl LiveBoard {
    /// The real machine.
    pub(crate) fn new() -> Self {
        Self::with(SysRoot::real(), Arc::new(RealCommandRunner::new()))
    }

    /// A provider over an arbitrary root and command runner (tests use a fixture tree and a fake runner).
    pub(crate) fn with(root: SysRoot, runner: Arc<dyn CommandRunner>) -> Self {
        Self { root, runner, cache: Mutex::new(None) }
    }

    fn kernel_events(&self, cancel: &CancelToken) -> Reading<Vec<Event>> {
        if let Some((at, r)) = self.cache.lock().as_ref()
            && at.elapsed() < EVENT_CACHE
        {
            return r.clone();
        }
        let unified = UnifiedEvents::new()
            .with_source(Box::new(JournalReader::new(Arc::clone(&self.runner))))
            .add_fallback(Box::new(KmsgReader::new(&self.root)));
        let query = EventQuery {
            boot: BootSelector::Current,
            min_severity: Some(Severity::Warning),
            kernel_only: true,
            limit: EVENT_LIMIT,
            ..EventQuery::default()
        };
        let result = unified.read(&query, cancel);
        let reading = if result.events.is_empty() {
            // Nothing delivered: if every source failed, say why; otherwise the log really was quiet.
            let reasons: Vec<&Missing> = result.sources.iter().filter_map(|s| s.unavailable.as_ref()).collect();
            let tried = result.sources.iter().filter(|s| !s.skipped_as_fallback).count();
            if !reasons.is_empty() && reasons.len() >= tried {
                Reading::Unavailable(reasons[0].clone())
            } else {
                Reading::Value(Vec::new())
            }
        } else {
            Reading::Value(result.events)
        };
        if !cancel.is_cancelled() {
            *self.cache.lock() = Some((Instant::now(), reading.clone()));
        }
        reading
    }
}

impl BoardProvider for LiveBoard {
    fn synthetic(&self) -> bool {
        false
    }

    fn read(&self, cancel: &CancelToken) -> Result<BoardBundle, Missing> {
        let snapshot = BoardCollector::new(&self.root).snapshot();
        if cancel.is_cancelled() {
            return Err(Missing::error("cancelled"));
        }
        let events = self.kernel_events(cancel);
        Ok(bundle_from(snapshot, events))
    }
}
