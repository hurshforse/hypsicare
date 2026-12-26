//! Notes the recorder itself stored about its own limits: wall-clock steps and degradation of the store
//! (events-only, stopped). They are facts about the *recording*, not about the machine, and they decide how far
//! the wall-clock windows and the "last saved" times of an analysis can be trusted. Every analysis lists them under
//! "missing".

use crate::error::Result;
use crate::query::SessionQuery;
use hypsicare_core::{Event, EventFilter, EventSource, TimeRange};

/// `Event::origin.locator` of the recorder's wall-clock step notice.
pub(crate) const CLOCK_STEP_LOCATOR: &str = "clock-step";

/// `true` if `e` is the recorder's notice that the wall clock was stepped.
pub(crate) fn is_clock_step(e: &Event) -> bool {
    e.source == EventSource::Recorder && e.origin.kind == "recorder" && e.origin.locator == CLOCK_STEP_LOCATOR
}

/// Recorder notes found in a range.
#[derive(Debug, Default)]
pub(crate) struct RecorderNotes {
    pub(crate) clock_steps: Vec<Event>,
    pub(crate) store_notes: Vec<Event>,
}

impl RecorderNotes {
    /// Sorts the recorder-sourced events among `events` into notes.
    pub(crate) fn from_events<'a>(events: impl Iterator<Item = &'a Event>) -> Self {
        let mut n = Self::default();
        for e in events {
            if is_clock_step(e) {
                n.clock_steps.push(e.clone());
            } else if hypsicare_store::is_degrade_note(e) {
                n.store_notes.push(e.clone());
            }
        }
        n.clock_steps.sort_by_key(|e| e.ts);
        n.store_notes.sort_by_key(|e| e.ts);
        n
    }

    /// Reads the notes in `range` of a session.
    pub(crate) fn scan(sq: &SessionQuery, range: TimeRange) -> Result<Self> {
        let mut f = EventFilter::any();
        f.range = Some(range);
        f.sources = vec![EventSource::Recorder];
        let (hits, _) = sq.collect_events(&f, 5000)?;
        Ok(Self::from_events(hits.iter().map(|h| &h.event)))
    }

    /// Lines for a `missing` list. `what` names the analysed range ("boot", "window").
    pub(crate) fn missing_lines(&self, what: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(first) = self.clock_steps.first() {
            let msg: String = crate::trust::keep(&first.message);
            out.push(format!(
                "the wall clock was stepped {} in this {what} (first at {}: {}); records are kept in the order they were written, but wall-clock times on either side of a step do not line up, so windows, offsets and gaps near a step can be wrong",
                crate::counted(self.clock_steps.len(), "time", "times"),
                hypsicare_core::time::format_rfc3339_ms(first.ts.wall_ms),
                msg.replace(['\n', '\r'], " ")
            ));
        }
        for e in self.store_notes.iter().take(5) {
            let msg: String = crate::trust::keep(&e.message);
            out.push(format!(
                "the recorder's store reported at {}: {}; records after that point were not saved; how long is unknown unless a gap is recorded",
                hypsicare_core::time::format_rfc3339_ms(e.ts.wall_ms),
                msg.replace(['\n', '\r'], " ")
            ));
        }
        out
    }
}
