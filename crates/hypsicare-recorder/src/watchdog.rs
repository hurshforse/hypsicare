//! The watchdog thread: finds suspend/resume and stalls, and flushes event-storm summaries.
//!
//! It runs independently of the writer queue, so a slow disk (which delays data but loses none) is not
//! mistaken for a stall of the recorder.

use crate::clock::{Clock, GapConfig, GapDetector};
use crate::events::{EventLimiter, flush_summary};
use crate::live::Emitter;
use crate::writer::recorder_event;
use hypsicare_core::{Record, Severity};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

/// How often the watchdog looks at the clocks.
pub const WATCHDOG_PERIOD: Duration = Duration::from_millis(250);

pub(crate) struct Watchdog {
    pub emitter: Emitter,
    pub clock: Arc<dyn Clock>,
    pub gap_cfg: GapConfig,
    pub limiters: Arc<Mutex<Vec<Arc<Mutex<EventLimiter>>>>>,
}

impl Watchdog {
    pub(crate) fn run(self) {
        let mut det = GapDetector::new(self.gap_cfg);
        det.observe(self.clock.read());
        loop {
            if self.emitter.cancel().sleep(WATCHDOG_PERIOD) {
                return;
            }
            let now = self.clock.read();
            let obs = det.observe(now);
            for g in obs.gaps {
                self.emitter.gap(g.from, g.to, g.reason());
            }
            if let Some(w) = obs.wall_step {
                let dir = if w.step_ms >= 0 { "forward" } else { "backward" };
                let e = recorder_event(
                    w.at,
                    Severity::Notice,
                    format!(
                        "the wall clock was stepped {dir} by {:.1} s (not a gap in the data); timestamps before and after are on different wall-clock offsets, boot-clock time is unaffected",
                        w.step_ms.unsigned_abs() as f64 / 1000.0
                    ),
                    "clock-step",
                );
                self.emitter.record(Record::Event(e));
            }
            let limiters: Vec<_> = self.limiters.lock().clone();
            for l in &limiters {
                flush_summary(l, &self.emitter, self.clock.as_ref(), false);
            }
        }
    }
}
