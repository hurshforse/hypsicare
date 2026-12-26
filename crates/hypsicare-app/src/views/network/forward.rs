//! What became of a finished network test in the recording.
//!
//! The test itself runs on the shared runner, which adopts its result (Results, the rail badge, the toast) and
//! hands `TestStarted` / `TestProgress` / `TestFinished` to the recorder link. The link only queues them, so
//! this line says what is actually known: the recorder was not recording, it could not be reached, the
//! records are still queued, a record was refused, or all of them were delivered. It never claims a record
//! reached the recording because it was merely queued.

use super::super::ViewCtx;
use crate::services::recorder::{ForwardStats, RecorderStatus};
use crate::theme;
use crate::widgets::sanitize_inline;
use egui::{RichText, Ui};
use hypsicare_core::TestResult;

/// What the panel knows about the recording of its last run.
#[derive(Default)]
pub(super) struct Forwarder {
    /// Queue counters when the run started.
    baseline: ForwardStats,
    /// The finished record, to queue it again on request.
    result: Option<TestResult>,
    /// The recorder's state when the result arrived.
    at_finish: Option<RecorderStatus>,
}

/// The line to show.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// Not recorded, and why.
    NotRecorded(String),
    /// Records are queued; not all were delivered yet.
    Queued,
    /// Every record was delivered.
    Delivered,
    /// The recorder refused records.
    Refused { count: u64, why: String },
}

/// Decides the line from the recorder state at the end of the run, the counters now and at the start.
fn line_for(at_finish: &RecorderStatus, now: ForwardStats, baseline: ForwardStats, last_error: Option<&str>) -> Line {
    match at_finish {
        RecorderStatus::NotRecording => Line::NotRecorded("the recorder is not recording".to_string()),
        RecorderStatus::Unreachable { reason } => {
            Line::NotRecorded(format!("the recorder cannot be reached ({})", sanitize_inline(reason, 120)))
        }
        RecorderStatus::Recording { .. } => {
            let failed = now.failed.saturating_sub(baseline.failed);
            let dropped = now.dropped.saturating_sub(baseline.dropped);
            if failed + dropped > 0 {
                return Line::Refused {
                    count: failed + dropped,
                    why: last_error.map_or_else(|| "queue full".to_string(), |e| sanitize_inline(e, 160)),
                };
            }
            if now.sent + now.failed >= now.queued { Line::Delivered } else { Line::Queued }
        }
    }
}

impl Forwarder {
    /// Remembers the queue counters at the start of a run and forgets the previous result.
    pub(super) fn arm(&mut self, ctx: &ViewCtx<'_>) {
        self.baseline = ctx.services.recorder.link().forward_stats();
        self.result = None;
        self.at_finish = None;
    }

    /// Notes that `result` has arrived: the runner already handed it to the recorder link.
    pub(super) fn observe(&mut self, ctx: &ViewCtx<'_>, result: &TestResult) {
        self.at_finish = Some(ctx.services.recorder.status());
        self.result = Some(result.clone());
    }

    /// Forgets the previous result.
    pub(super) fn clear(&mut self) {
        self.result = None;
        self.at_finish = None;
    }

    /// The line under a result.
    pub(super) fn show(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let (Some(at_finish), Some(_)) = (&self.at_finish, &self.result) else { return };
        let t = ctx.tokens();
        let link = ctx.services.recorder.link();
        let line = line_for(at_finish, link.forward_stats(), self.baseline, link.last_forward_error().as_deref());
        let mut retry = false;
        let small = |s: String, c| RichText::new(s).size(theme::SIZE_CAPTION).color(c);
        match &line {
            Line::Delivered => {
                ui.label(small("Result recorded in the recording's timeline and kept in Results.".into(), t.text_dim));
            }
            Line::Queued => {
                ui.label(small("Queued for the recording's timeline; kept in Results.".into(), t.text_dim));
            }
            Line::Refused { count, why } => {
                ui.label(small(
                    format!(
                        "The recorder refused {}: {why}. The result is kept in Results.",
                        crate::widgets::count(*count, "test record", "test records")
                    ),
                    t.warn,
                ));
            }
            Line::NotRecorded(why) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(small(format!("Not recorded: {why}. The result is kept in Results only."), t.warn));
                    retry = ui
                        .button("Try again")
                        .on_hover_text("Queues the result again, for a recording that is running now")
                        .clicked();
                });
            }
        }
        if retry && let Some(r) = self.result.clone() {
            // the result is already in the finished list: only the recorder part is queued again
            let started =
                hypsicare_core::Record::TestStarted { run: r.run.clone(), spec: r.spec.clone(), ts: r.started };
            let sent =
                link.test_record(started).and_then(|()| link.test_record(hypsicare_core::Record::TestFinished(r)));
            match sent {
                Ok(()) => {
                    self.at_finish = Some(ctx.services.recorder.status());
                    self.baseline = link.forward_stats();
                }
                Err(e) => ctx.toast_error(format!("The result could not be queued for the recording: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec() -> RecorderStatus {
        RecorderStatus::Recording {
            session: hypsicare_core::SessionId::new(1, 1),
            started_ms: 1,
            bytes: hypsicare_core::Reading::Value(1),
            last_saved_ms: None,
        }
    }

    fn st(queued: u64, sent: u64, failed: u64, dropped: u64) -> ForwardStats {
        ForwardStats { queued, sent, failed, dropped }
    }

    #[test]
    fn nothing_is_claimed_as_recorded_unless_a_recording_took_it() {
        let base = ForwardStats::default();
        // the queue accepted the records, but nobody was recording: that is not "sent to the timeline"
        assert!(matches!(line_for(&RecorderStatus::NotRecording, st(2, 0, 2, 0), base, None), Line::NotRecorded(_)));
        assert!(matches!(
            line_for(&RecorderStatus::Unreachable { reason: "gone".into() }, st(2, 0, 0, 0), base, None),
            Line::NotRecorded(why) if why.contains("gone")
        ));
        assert_eq!(line_for(&rec(), st(2, 0, 0, 0), base, None), Line::Queued);
        assert_eq!(line_for(&rec(), st(2, 1, 0, 0), base, None), Line::Queued);
        assert_eq!(line_for(&rec(), st(2, 2, 0, 0), base, None), Line::Delivered);
        assert_eq!(
            line_for(&rec(), st(4, 2, 2, 0), st(2, 2, 0, 0), Some("refused")),
            Line::Refused { count: 2, why: "refused".into() }
        );
        // failures from before the run are not this run's
        assert_eq!(line_for(&rec(), st(5, 3, 2, 0), st(2, 0, 2, 0), None), Line::Delivered);
    }
}
