//! Previous-run reconstruction: what the recording shows about a run that ended without a clean stop.
//!
//! The report answers, with evidence and with its limits stated:
//!
//! * when was the last sample saved, and how did the recording end (stop record, signal, or no end record);
//! * what is the first evidence of the next boot (the next `SessionStart`, or the system journal's boot
//!   list, injected through [`JournalSource`]) and how long is the gap;
//! * what did the last minutes look like (an embedded [`Timeline`]), which tests were still running
//!   (reported as `Interrupted { "recording ended while test was running" }`), and which samples are missing;
//! * what the previous boot's logs say, aligned by boot id, or exactly why they are unavailable.
//!
//! Records are ordered by write order within a boot (never by the largest wall time), and the recorder's own notes
//! (wall-clock steps, a store that stopped saving) are listed under `missing`.
//!
//! The ending is classified honestly ([`EndingClass`]): *crash* only with positive evidence, *clean shutdown*
//! only when an orderly shutdown was seen, *power loss or hard reset* only as a suspicion, and *unknown*
//! when nothing decides. Two caveats are embedded in every report ([`CAVEAT_RECORDING_INTERRUPTION`],
//! [`CAVEAT_POWER_LOSS`]).

mod classify;
mod journal;

pub use classify::{
    CrashEvidenceKind, crash_evidence, is_fatal_evidence, pstore_crash_evidence, shutdown_marker,
    unclean_recovery_marker,
};
pub use journal::{JournalBatch, JournalBoot, JournalSource, StaticJournal, StoreJournal};

use crate::error::{AnalyzeError, Result};
use crate::query::{GapItem, Query, SessionQuery, TestEntry, TestState};
use crate::recorder_notes::RecorderNotes;
use crate::timeline::{Timeline, TimelineRequest, build_timeline};
use hypsicare_core::{
    BootId, Confidence, EndReason, Event, EventFilter, EventOrigin, MetricId, Missing, Reading, SessionId, TimeRange,
    Timestamp, Unavailable, Unit,
};
use hypsicare_store::{KindSet, SessionState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// First fixed caveat (from `docs/UI_DESIGN.md`, "Previous run").
pub const CAVEAT_RECORDING_INTERRUPTION: &str = "A recording that stops does not by itself show that Linux crashed.";
/// Second fixed caveat (from `docs/UI_DESIGN.md`, "Previous run").
pub const CAVEAT_POWER_LOSS: &str = "Sudden power loss can erase the last few seconds of unsaved data.";

/// Events this close before the last sample count as possible causes of the stop (milliseconds).
pub const CRASH_EVIDENCE_LOOKBACK_MS: i64 = 120_000;
/// Kernel reports logged up to this long after the last saved record still count as possibly ending the recording
/// (milliseconds; the recorder's sampling interval is added). A report logged later than that, with the boot still
/// running, cannot be what stopped the recording.
pub const CRASH_EVIDENCE_LOOKAHEAD_MS: i64 = 30_000;
/// A lockup, stall or plain oops followed by more than this much activity of the same boot (records, journal
/// lines) was survived (milliseconds).
pub const SURVIVED_SOFT_MS: i64 = 15_000;
/// A panic, reset watchdog or fatal machine check followed by more than this much activity of the same boot was
/// survived (milliseconds). Much longer than [`SURVIVED_SOFT_MS`]: kernel timestamps of a dying machine are
/// imprecise, and a machine that logged on for five minutes after a "fatal" report did not die of it.
pub const SURVIVED_HARD_MS: i64 = 300_000;
/// The boot is said to have kept running after the recording stopped when its own system journal continues at
/// least this long after the last saved record (milliseconds).
pub const BOOT_CONTINUED_MS: i64 = 30_000;

/// A fatal kernel report that is followed by no more than this much of its own boot's log (the panic trailer,
/// the reboot countdown) is the end of the boot (milliseconds).
pub const TERMINAL_REPORT_MS: i64 = 30_000;
/// Items of one kind that a report lists in full: the first and the last few. A storm of identical reports (hundreds
/// of lockup lines) is summarised, so the result stays within what a client can read.
const EVIDENCE_HEAD: usize = 4;
/// Recorded events of the final window that the report lists: the first and the last.
const LISTED_EVENTS_HEAD: usize = 25;
const LISTED_EVENTS_TAIL: usize = 25;
const EVIDENCE_TAIL: usize = 2;
/// How long after the next boot's first evidence its logs are searched for unclean-shutdown recovery.
pub const NEXT_BOOT_WINDOW_MS: i64 = 10 * 60_000;
/// Events read from a journal at most.
pub const JOURNAL_EVENT_LIMIT: usize = 5000;

/// What to analyse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviousRunRequest {
    /// The session; default: the newest session that is unterminated and not being written.
    pub session: Option<SessionId>,
    /// The boot inside the session; default: its newest boot.
    pub boot: Option<BootId>,
    /// Length of the final window in minutes (default 10).
    pub final_minutes: u32,
    /// The boot that is running now, if the caller knows it. If it equals the analysed boot, Linux
    /// demonstrably kept running after the recording stopped.
    pub current_boot: Option<BootId>,
    /// At most this many metrics are drawn on the final-minutes timeline.
    pub max_key_metrics: usize,
}

impl Default for PreviousRunRequest {
    fn default() -> Self {
        Self { session: None, boot: None, final_minutes: 10, current_boot: None, max_key_metrics: 8 }
    }
}

/// How the recording of the analysed boot ended, according to the recording itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordingEnd {
    /// A stop record (`CleanStop`) was written.
    CleanStop,
    /// The recorder wrote an end record because it received a signal.
    Signal,
    /// The recorder wrote an end record because the system was shutting down.
    Shutdown,
    /// An end record with a reason this build does not know.
    OtherReason,
    /// No end record. This alone does **not** establish that Linux crashed.
    NoEndRecord,
}

/// What kind of ending this was, as far as the evidence goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndingClass {
    /// Positive evidence of a crash or of an unclean stop: a panic, reset watchdog, fatal machine check or
    /// pstore dump (`Verified`), a lockup, stall or plain oops that nothing contradicts, or the next boot
    /// recovering an unclean filesystem (both `Suspected` at most). Never inferred from the recording merely
    /// stopping, and never claimed when the same boot demonstrably logged on afterwards.
    EvidenceOfCrash {
        /// The kinds of evidence found, sorted.
        kinds: Vec<CrashEvidenceKind>,
    },
    /// The system's own log (or the recorder's end record) shows an orderly shutdown: the recorder was
    /// simply stopped late.
    CleanShutdownSeen,
    /// The recording ended abruptly, the machine started again, and neither a shutdown sequence nor a kernel
    /// error was seen. Stated as *suspected*: it fits a power loss or a hard reset, and it fits other
    /// causes too.
    PowerLossOrHardResetSuspected,
    /// Only the recorder stopped; Linux kept running (or the recording was stopped on request).
    RecorderStoppedOnly,
    /// The evidence does not decide.
    Unknown,
}

/// One piece of evidence behind the classification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceItem {
    /// What it shows.
    pub description: String,
    /// `"recording"`, `"journal"` or `"store"`.
    pub from: String,
    /// The event it rests on, if any.
    pub origin: Option<EventOrigin>,
    /// Its time (unix ms), if any.
    pub at_ms: Option<i64>,
}

/// The classification of the ending with its reasons.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndingAssessment {
    /// Class.
    pub class: EndingClass,
    /// How sure.
    pub confidence: Confidence,
    /// One honest sentence.
    pub summary: String,
    /// Why this class.
    pub reasons: Vec<String>,
    /// Supporting evidence.
    pub evidence: Vec<EvidenceItem>,
    /// What would be needed to be sure, or what could not be read.
    pub missing: Vec<String>,
}

/// Where the first evidence of the next boot came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NextBootSource {
    /// A later `SessionStart` record inside the same session.
    SameSession,
    /// The first record of the next recording session.
    LaterSession,
    /// The system journal's boot list.
    JournalBootList,
}

/// First evidence of the boot after the analysed one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextBoot {
    /// Where this came from.
    pub source: NextBootSource,
    /// The next boot, if the source names it.
    pub boot_id: Option<BootId>,
    /// First time it is seen (unix ms).
    pub first_seen_ms: i64,
    /// The recording session that holds it, if any.
    pub session: Option<SessionId>,
}

/// Why logs of the previous boot are unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogsUnavailable {
    /// No journal source was supplied (nothing was asked).
    NotQueried,
    /// The journal is absent: not installed, not running, or not configured.
    JournalAbsent,
    /// The journal exists but the current user may not read it.
    PermissionDenied,
    /// The journal does not retain this boot (rotated or vacuumed away, or it never ran persistently).
    BootNotRetained,
    /// Reading failed.
    Error,
}

/// An event placed on the timeline of the final minutes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedEvent {
    /// The event (message text is untrusted).
    pub event: Event,
    /// `event time - last saved sample` in milliseconds (negative: before it).
    pub offset_ms: i64,
}

/// Logs of the previous boot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PreviousBootLogs {
    /// The journal returned events of the boot.
    Available {
        /// The boot, as filtered by boot id.
        boot_id: BootId,
        /// Events in chronological order, aligned to the last saved sample.
        events: Vec<AlignedEvent>,
        /// More events existed.
        truncated: bool,
        /// Events returned for other boots and dropped.
        dropped_other_boot: u64,
        /// Unparseable journal entries.
        malformed: u64,
        /// Remarks of the source.
        notes: Vec<String>,
    },
    /// The journal could not supply them.
    Unavailable {
        /// Why.
        reason: LogsUnavailable,
        /// Details from the source.
        detail: String,
    },
}

/// A metric that had unavailable samples in the final window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnavailableMetric {
    /// The metric.
    pub metric: MetricId,
    /// Unavailable samples by reason.
    pub reasons: Vec<(Unavailable, u64)>,
    /// `true` if it never had a value in the window.
    pub never_had_a_value: bool,
}

/// What is missing from the final minutes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissingSamples {
    /// The configured sampling interval of the recorder, if known.
    pub expected_interval_ms: Option<u64>,
    /// Records other than samples (checkpoints, events) continued this long after the last sample.
    pub silent_tail_ms: Option<i64>,
    /// Recorded gaps in the final window.
    pub gaps: Vec<GapItem>,
    /// Metrics with unavailable samples in the final window (at most 50, sorted by id).
    pub unavailable_metrics: Vec<UnavailableMetric>,
    /// Bytes of a torn final frame in the newest segment (the recording ends mid-write).
    pub torn_tail_bytes: u64,
    /// Bytes written after the last checkpoint: not known to be durable, may be lost on power loss.
    pub unsynced_tail_bytes: u64,
    /// Damaged or undecodable frames met while reading.
    pub skipped_frames: u64,
}

/// The report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviousRunReport {
    /// The session analysed.
    pub session: SessionId,
    /// The boot analysed.
    pub boot_id: Option<BootId>,
    /// The part of the session that belongs to the boot.
    pub boot_range: TimeRange,
    /// Last saved metric sample.
    pub last_sample: Option<Timestamp>,
    /// Last saved record of any kind.
    pub last_record: Option<Timestamp>,
    /// How the recording ended.
    pub recording_end: RecordingEnd,
    /// What kind of ending it was.
    pub ending: EndingAssessment,
    /// First evidence of the next boot.
    pub next_boot: Option<NextBoot>,
    /// Other places the next boot showed up (for transparency).
    pub other_next_boot_evidence: Vec<NextBoot>,
    /// Time from the last saved sample to the next boot's first evidence (ms).
    pub gap_ms: Option<i64>,
    /// The final window (`last sample - N minutes ..= last sample`).
    pub final_window: TimeRange,
    /// The final minutes as unified lanes.
    pub timeline: Timeline,
    /// Tests that had no result when the recording ended, as `Interrupted`.
    pub unfinished_tests: Vec<TestEntry>,
    /// Missing samples.
    pub missing_samples: MissingSamples,
    /// Events the recorder itself stored for this boot in the final window, aligned.
    pub recorded_events: Vec<AlignedEvent>,
    /// The system journal's view of the boot, or why it is unavailable.
    pub previous_boot_logs: PreviousBootLogs,
    /// The two fixed caveats ([`CAVEAT_RECORDING_INTERRUPTION`], [`CAVEAT_POWER_LOSS`]).
    pub caveats: Vec<String>,
    /// Everything that limits this report.
    pub missing: Vec<String>,
}

struct BootWindow {
    boot: Option<BootId>,
    range: TimeRange,
    is_last: bool,
    interval_ms: Option<u64>,
    checkpoint_secs: Option<u64>,
}

/// `true` for the all-zero id the recorder stores when the system's boot id could not be read. Two recordings
/// carrying it say nothing about whether they belong to the same boot.
fn is_placeholder_boot(b: &BootId) -> bool {
    let s = b.as_str();
    s.is_empty() || s.chars().all(|c| c == '0' || c == '-')
}

fn map_logs_unavailable(m: &Missing) -> (LogsUnavailable, String) {
    let reason = match m.kind {
        Unavailable::ServiceAbsent | Unavailable::NotPresent | Unavailable::Unsupported => {
            LogsUnavailable::JournalAbsent
        }
        Unavailable::PermissionDenied => LogsUnavailable::PermissionDenied,
        _ => LogsUnavailable::Error,
    };
    (reason, m.to_string())
}

fn align(events: Vec<Event>, reference_ms: i64) -> Vec<AlignedEvent> {
    events
        .into_iter()
        .map(|event| AlignedEvent { offset_ms: event.ts.wall_ms.saturating_sub(reference_ms), event })
        .collect()
}

/// Builds the previous-run report.
///
/// `journal` supplies the system journal (`None`: not queried). All store data is read through `q`, so the
/// report contains nothing outside its scope; under a narrow scope the next session and other boots are
/// simply not visible, and the report says so.
///
/// # Errors
/// [`AnalyzeError::NotApplicable`] if there is no unterminated session (or the chosen one is still being
/// written, or holds no time); [`AnalyzeError::OutOfScope`]; store failures; cancellation.
pub fn build_previous_run(
    q: &Query,
    req: &PreviousRunRequest,
    journal: Option<&dyn JournalSource>,
) -> Result<PreviousRunReport> {
    let cancel = q.cancel_token().clone();
    let sessions = q.list_sessions()?;
    let chosen: SessionId = match &req.session {
        Some(id) => {
            q.session(id)?;
            id.clone()
        }
        None => sessions
            .iter()
            .filter(|s| s.state == Some(SessionState::Unterminated))
            .map(|s| s.id.clone())
            .next_back()
            .ok_or_else(|| AnalyzeError::NotApplicable("no unterminated recording session is stored".into()))?,
    };
    let sq = q.session(&chosen)?;
    if sq.is_active() {
        return Err(AnalyzeError::NotApplicable(format!(
            "session {chosen} is still being recorded; the previous-run view is for recordings that ended"
        )));
    }
    let summary = sq.summary();
    let mut missing: Vec<String> = Vec::new();
    if summary.state.is_none() {
        missing.push(
            "how the recording ended lies outside the shared view, so the end of the recording is not shown".into(),
        );
    }
    if !q.scope().is_all() {
        missing.push(format!(
            "the sharing scope ({}) limits what could be examined: later sessions, other boots and data outside the range are not visible",
            q.scope().describe()
        ));
    }

    // Which boot.
    let spans = sq.boot_spans()?;
    let win = pick_boot(&sq, &spans, req, &summary)?;
    let session_end = match (&summary.state, win.is_last) {
        (Some(SessionState::EndedCleanly(r)), true) => Some(*r),
        _ => None,
    };
    let recording_end = match session_end {
        Some(EndReason::CleanStop) => RecordingEnd::CleanStop,
        Some(EndReason::Signal) => RecordingEnd::Signal,
        Some(EndReason::Shutdown) => RecordingEnd::Shutdown,
        Some(_) => RecordingEnd::OtherReason,
        None => RecordingEnd::NoEndRecord,
    };

    // Last saved times inside this boot.
    let (last_sample, last_record) =
        if win.is_last { (sq.last_sample(), sq.last_record()) } else { scan_last_times(&sq, win.range)? };
    let Some(reference) = last_sample.or(last_record) else {
        return Err(AnalyzeError::NotApplicable("the boot holds no saved sample or record".into()));
    };
    let ref_ms = reference.wall_ms;
    let last_data = last_data_time(&sq, win.range, last_sample)?.or(last_record);
    if last_sample.is_none() {
        missing.push("no metric sample was saved for this boot; the reference time is the last saved record".into());
    }
    if let (Some(smp), Some(rec)) = (last_sample, last_data) {
        let silent = rec.wall_ms.saturating_sub(smp.wall_ms);
        let interval = win.interval_ms.map_or(1000, |i| i64::try_from(i).unwrap_or(i64::MAX));
        if silent > (interval.saturating_mul(3)).max(60_000) {
            missing.push(format!(
                "metric samples stopped {} before the recording ended (events were still being saved): the last sample is not the end of the recording",
                crate::previous_run::human_ms(silent)
            ));
        }
    }
    let final_start = ref_ms.saturating_sub(i64::from(req.final_minutes.max(1)) * 60_000).max(win.range.start_ms);
    let final_window = TimeRange::new(final_start, ref_ms.saturating_add(1));
    let boot_end = win.range.end_ms.max(ref_ms.saturating_add(1));

    // Which boot: a placeholder id (the system's boot id could not be read) identifies nothing.
    let boot_known = win.boot.as_ref().is_some_and(|b| !is_placeholder_boot(b));
    if win.boot.is_some() && !boot_known {
        missing.push("the recording could not read the system's boot id (it is stored as all zeros), so a later recording cannot be matched to this boot and whether the same boot kept running is unknown".into());
    }

    // Next boot evidence.
    let (next_boot, others, resumed_same_boot) = find_next_boot(q, &sq, &win, boot_known, journal)?;
    let gap_ms = next_boot.as_ref().and_then(|n| {
        let g = n.first_seen_ms.saturating_sub(ref_ms);
        (g >= 0).then_some(g)
    });
    if let Some(n) = &next_boot
        && n.first_seen_ms < ref_ms
    {
        missing.push(format!(
            "the next boot's first evidence ({}) is dated {} s before the last saved sample: the wall clock stepped back, or the clocks of the two recordings disagree, so the time between the two is not known",
            hypsicare_core::time::format_rfc3339_ms(n.first_seen_ms),
            ref_ms.saturating_sub(n.first_seen_ms) / 1000
        ));
    }

    // Notes the recorder stored about its own limits (wall-clock steps, a store that stopped saving).
    let notes = RecorderNotes::scan(&sq, TimeRange::new(win.range.start_ms, boot_end))?;
    missing.extend(notes.missing_lines("boot"));

    // Events recorded in the final window and after it, for this boot.
    let tail_filter = EventFilter { range: Some(TimeRange::new(final_start, boot_end)), ..EventFilter::any() };
    let (recorded, rec_truncated) = sq.collect_events(&tail_filter, 20_000)?;
    if rec_truncated {
        missing.push("more than 20000 events were recorded in the final window; only the first are examined".into());
    }
    let recorded_events: Vec<Event> = recorded
        .into_iter()
        .map(|h| h.event)
        .filter(|e| win.boot.as_ref().is_none_or(|b| e.boot_id.as_ref().is_none_or(|eb| eb == b)))
        .collect();

    // Journal of the analysed boot.
    let mut journal_last_ms: Option<i64> = None;
    let logs = read_previous_boot_logs(journal, win.boot.as_ref(), final_start, ref_ms, &cancel, &mut journal_last_ms);
    let journal_events: &[AlignedEvent] = match &logs {
        PreviousBootLogs::Available { events, .. } => events,
        PreviousBootLogs::Unavailable { .. } => &[],
    };
    if let PreviousBootLogs::Unavailable { reason, detail } = &logs {
        let why = match reason {
            LogsUnavailable::NotQueried => "the system journal was not queried".to_string(),
            LogsUnavailable::JournalAbsent => format!("the system journal is absent ({detail})"),
            LogsUnavailable::PermissionDenied => format!("the system journal may not be read by this user ({detail})"),
            LogsUnavailable::BootNotRetained => format!("the journal does not retain this boot ({detail})"),
            LogsUnavailable::Error => format!("reading the journal failed ({detail})"),
        };
        missing.push(format!("previous-boot logs unavailable: {why}"));
    }

    // Next-boot logs (unclean recovery markers) from the recording and from the journal.
    let mut next_logs = collect_next_boot_events(q, next_boot.as_ref(), journal, &cancel)?;
    // A pstore record that this boot's own recording already shows (it stayed in pstore: nothing cleared it, or
    // systemd-pstore is not running) was left by an earlier boot and says nothing about how this boot ended.
    next_logs.already_present = own_pstore_records(&sq, win.boot.as_ref(), boot_end);

    // Classification.
    let recovery = &summary.recovery;
    let newest_torn = if win.is_last { recovery.as_ref().map_or(0, |r| r.newest_segment_torn_bytes) } else { 0 };
    let journal_available =
        matches!(logs, PreviousBootLogs::Available { .. }) && journal.is_some_and(JournalSource::is_system_journal);
    let ending = classify_ending(&ClassifyInput {
        recording_end,
        session_end,
        win: &win,
        boot_known,
        ref_ms,
        last_sample_ms: last_sample.map(|t| t.wall_ms),
        last_data_ms: last_data.map(|t| t.wall_ms),
        next_boot: next_boot.as_ref(),
        resumed_same_boot,
        current_boot: req.current_boot.as_ref(),
        recorded: &recorded_events,
        journal_events,
        // The recorder's own stored events (`StoreJournal`) hold nothing after the last saved record, so
        // they cannot rule out a late orderly shutdown or a kernel error: only the system journal counts.
        journal_available,
        journal_last_ms: if journal_available { journal_last_ms } else { None },
        next_logs: &next_logs,
        torn_tail_bytes: newest_torn,
    });

    // Final minutes timeline.
    let key = key_metrics(&sq, req.max_key_metrics)?;
    let mut tl_req = TimelineRequest::new(chosen.clone());
    tl_req.range = Some(TimeRange::new(final_start, boot_end));
    tl_req.metrics = key;
    // Log text is kept whole now (consumers cut after redacting), so fewer individual ticks keep the report readable.
    tl_req.max_event_ticks = 60;
    let timeline = build_timeline(q, &tl_req)?;

    // Unfinished tests of this boot.
    let tests = sq.tests()?;
    let unfinished_tests: Vec<TestEntry> = tests
        .tests
        .into_iter()
        .filter(|t| t.state == TestState::Unfinished)
        .filter(|t| {
            t.span().is_some_and(|s| s.start_ms < win.range.end_ms.max(boot_end) && s.end_ms > win.range.start_ms)
        })
        .collect();

    // Missing samples.
    let missing_samples =
        missing_samples(&sq, &win, final_window, last_sample, last_record, summary.recovery.as_ref(), win.is_last)?;
    if missing_samples.torn_tail_bytes > 0 {
        missing.push(format!(
            "the last write of the recording is incomplete ({} bytes at the end of the newest segment are not a valid record): the data after the last complete record is missing. This happens when the recorder is killed in the middle of a write, when the disk fills up, and when the machine stops; the incomplete write alone does not say which",
            missing_samples.torn_tail_bytes
        ));
    }
    if win.is_last
        && let Some(r) = recovery
        && r.torn_bytes > r.newest_segment_torn_bytes
    {
        missing.push(format!(
            "older segments of this session also end in torn data ({} bytes in all segments)",
            r.torn_bytes
        ));
    }
    if recording_end == RecordingEnd::NoEndRecord
        && let Some(secs) = win.checkpoint_secs.filter(|s| *s > 0)
    {
        missing.push(format!(
            "the recorder forces its data to disk every {secs} s: after a sudden power cut, data written in the last up to {secs} s before the end may be missing even though it is not torn (the bytes that survived cannot show how much was lost)"
        ));
    }

    // The listing keeps the first and the last events of the final window (the ending is in the last ones); the
    // classification above saw all of them.
    let mut listed_events = align(recorded_events, ref_ms);
    if listed_events.len() > LISTED_EVENTS_HEAD + LISTED_EVENTS_TAIL {
        let omitted = listed_events.len() - LISTED_EVENTS_HEAD - LISTED_EVENTS_TAIL;
        listed_events.drain(LISTED_EVENTS_HEAD..listed_events.len() - LISTED_EVENTS_TAIL);
        missing.push(format!(
            "{omitted} more recorded events of the final window lie between the first {LISTED_EVENTS_HEAD} and the last {LISTED_EVENTS_TAIL} listed and are not itemised"
        ));
    }

    let mut listed_logs = logs;
    if let PreviousBootLogs::Available { events, notes, .. } = &mut listed_logs
        && events.len() > LISTED_EVENTS_HEAD + LISTED_EVENTS_TAIL
    {
        let omitted = events.len() - LISTED_EVENTS_HEAD - LISTED_EVENTS_TAIL;
        events.drain(LISTED_EVENTS_HEAD..events.len() - LISTED_EVENTS_TAIL);
        notes.push(format!(
            "{omitted} more journal events lie between the first {LISTED_EVENTS_HEAD} and the last {LISTED_EVENTS_TAIL} listed and are not itemised"
        ));
    }

    Ok(PreviousRunReport {
        session: chosen,
        boot_id: win.boot.clone(),
        boot_range: win.range,
        last_sample,
        last_record,
        recording_end,
        ending,
        next_boot,
        other_next_boot_evidence: others,
        gap_ms,
        final_window,
        timeline,
        unfinished_tests,
        missing_samples,
        recorded_events: listed_events,
        previous_boot_logs: listed_logs,
        caveats: vec![CAVEAT_RECORDING_INTERRUPTION.to_string(), CAVEAT_POWER_LOSS.to_string()],
        missing,
    })
}

fn pick_boot(
    sq: &SessionQuery,
    spans: &[crate::query::BootSpan],
    req: &PreviousRunRequest,
    summary: &crate::query::SessionSummary,
) -> Result<BootWindow> {
    if spans.is_empty() {
        let range = summary
            .span
            .ok_or_else(|| AnalyzeError::NotApplicable("the session holds no records with a time".into()))?;
        let boot = req.boot.clone().or_else(|| summary.boot_ids.last().cloned());
        return Ok(BootWindow { boot, range, is_last: true, interval_ms: None, checkpoint_secs: None });
    }
    let span = match &req.boot {
        Some(b) => spans
            .iter()
            .find(|s| &s.boot_id == b)
            .ok_or_else(|| AnalyzeError::NotApplicable(format!("boot {b} was not recorded in session {}", sq.id())))?,
        None => spans.last().ok_or_else(|| AnalyzeError::NotApplicable("no boot recorded".into()))?,
    };
    Ok(BootWindow {
        boot: Some(span.boot_id.clone()),
        range: span.range(),
        is_last: span.is_last,
        interval_ms: Some(span.metrics_interval_ms),
        checkpoint_secs: Some(span.checkpoint_interval_secs),
    })
}

/// The last saved sample and the last saved record of a boot that is not the newest of its session, in the
/// order they were written. The wall clock can step, so the largest wall time is *not* the last write; the store
/// itself (`last_sample`, `last_record` of the newest boot) goes by write order too.
/// The last saved *data* of a boot: the later of its last metric sample and its newest event. Checkpoints and
/// gap markers are not data (and a checkpoint says the recorder was alive, not what was captured), so they do
/// not move this time.
pub(crate) fn last_data_time(
    sq: &SessionQuery,
    range: TimeRange,
    last_sample: Option<Timestamp>,
) -> Result<Option<Timestamp>> {
    let mut filter = EventFilter::any();
    filter.range = Some(range);
    let req = crate::query::EventRequest {
        filter,
        limit: 1,
        cursor: None,
        order: hypsicare_store::Order::Newest,
        want_total: false,
    };
    let newest = sq.events(&req)?.events.first().map(|h| h.event.ts);
    Ok(match (last_sample, newest) {
        (Some(a), Some(b)) => Some(if b.wall_ms > a.wall_ms { b } else { a }),
        (a, b) => a.or(b),
    })
}

pub(crate) fn scan_last_times(sq: &SessionQuery, range: TimeRange) -> Result<(Option<Timestamp>, Option<Timestamp>)> {
    let mut sample: Option<Timestamp> = None;
    let mut record: Option<Timestamp> = None;
    let mut n = 0_u32;
    for item in sq.reader().records(Some(range), KindSet::ALL) {
        n = n.wrapping_add(1);
        if n.is_multiple_of(512) {
            sq.check()?;
        }
        let rec = item?;
        let Some(t) = rec.record.timestamp() else { continue };
        if !range.contains(t.wall_ms) {
            continue;
        }
        record = Some(t);
        if matches!(rec.record, hypsicare_core::Record::Metrics { .. }) {
            sample = Some(t);
        }
    }
    Ok((sample, record))
}

type NextBootSearch = (Option<NextBoot>, Vec<NextBoot>, bool);

fn find_next_boot(
    q: &Query,
    sq: &SessionQuery,
    win: &BootWindow,
    boot_known: bool,
    journal: Option<&dyn JournalSource>,
) -> Result<NextBootSearch> {
    let mut cands: Vec<NextBoot> = Vec::new();
    let mut resumed_same_boot = false;
    if win.is_last {
        for s in q.later_sessions(sq.id())?.into_iter().take(3) {
            let Ok(later) = q.session(&s.id) else { continue };
            if let Some(first) = later.boot_spans()?.first() {
                // A placeholder id on either side cannot tell two boots apart.
                let identifiable = boot_known && !is_placeholder_boot(&first.boot_id);
                if identifiable && Some(&first.boot_id) == win.boot.as_ref() {
                    resumed_same_boot = true;
                } else {
                    cands.push(NextBoot {
                        source: NextBootSource::LaterSession,
                        boot_id: (!is_placeholder_boot(&first.boot_id)).then(|| first.boot_id.clone()),
                        first_seen_ms: first.start.wall_ms,
                        session: Some(s.id.clone()),
                    });
                }
                break;
            }
        }
    } else {
        let spans = sq.boot_spans()?;
        if let Some(next) =
            spans.iter().find(|s| s.start.wall_ms >= win.range.end_ms && Some(&s.boot_id) != win.boot.as_ref())
        {
            cands.push(NextBoot {
                source: NextBootSource::SameSession,
                boot_id: Some(next.boot_id.clone()),
                first_seen_ms: next.start.wall_ms,
                session: Some(sq.id().clone()),
            });
        }
    }
    if let Some(j) = journal
        && let Reading::Value(boots) = j.boots(q.cancel_token())
    {
        // Boots the journal knows that started after the analysed one *started* (not after its last sample: a
        // wall clock that stepped back would otherwise hide the next boot).
        let best = boots
            .into_iter()
            .filter(|b| Some(&b.boot_id) != win.boot.as_ref() && b.first_ms > win.range.start_ms)
            .min_by_key(|b| (b.first_ms, b.boot_id.clone()));
        if let Some(b) = best {
            cands.push(NextBoot {
                source: NextBootSource::JournalBootList,
                boot_id: Some(b.boot_id),
                first_seen_ms: b.first_ms,
                session: None,
            });
        }
    }
    cands.sort_by(|a, b| (a.first_seen_ms, a.source, &a.boot_id).cmp(&(b.first_seen_ms, b.source, &b.boot_id)));
    let mut it = cands.into_iter();
    let best = it.next();
    Ok((best, it.collect(), resumed_same_boot))
}

fn read_previous_boot_logs(
    journal: Option<&dyn JournalSource>,
    boot: Option<&BootId>,
    from_ms: i64,
    ref_ms: i64,
    cancel: &hypsicare_core::CancelToken,
    last_entry_ms: &mut Option<i64>,
) -> PreviousBootLogs {
    let Some(j) = journal else {
        return PreviousBootLogs::Unavailable { reason: LogsUnavailable::NotQueried, detail: String::new() };
    };
    let Some(boot) = boot else {
        return PreviousBootLogs::Unavailable {
            reason: LogsUnavailable::BootNotRetained,
            detail: "the recording does not name the boot".into(),
        };
    };
    match j.boots(cancel) {
        Reading::Unavailable(m) => {
            let (reason, detail) = map_logs_unavailable(&m);
            return PreviousBootLogs::Unavailable { reason, detail };
        }
        Reading::Value(list) => {
            *last_entry_ms = list.iter().find(|b| &b.boot_id == boot).map(|b| b.last_ms);
            if !list.iter().any(|b| &b.boot_id == boot) {
                let oldest = list.iter().map(|b| b.first_ms).min();
                let detail = match oldest {
                    Some(ms) => format!(
                        "the journal's oldest retained boot starts at {}",
                        hypsicare_core::time::format_rfc3339_ms(ms)
                    ),
                    None => "the journal lists no boots".to_string(),
                };
                return PreviousBootLogs::Unavailable { reason: LogsUnavailable::BootNotRetained, detail };
            }
        }
    }
    match j.read_boot(boot, Some(TimeRange::new(from_ms, i64::MAX)), JOURNAL_EVENT_LIMIT, cancel) {
        Reading::Unavailable(m) => {
            let (reason, detail) = if m.kind == Unavailable::NotPresent {
                (LogsUnavailable::BootNotRetained, m.to_string())
            } else {
                map_logs_unavailable(&m)
            };
            PreviousBootLogs::Unavailable { reason, detail }
        }
        Reading::Value(batch) => {
            let mut dropped = 0_u64;
            let events: Vec<Event> = batch
                .events
                .into_iter()
                .filter(|e| match &e.boot_id {
                    Some(b) if b != boot => {
                        dropped += 1;
                        false
                    }
                    _ => true,
                })
                .collect();
            let mut events = events;
            events.sort_by_key(|e| e.ts);
            PreviousBootLogs::Available {
                boot_id: boot.clone(),
                events: align(events, ref_ms),
                truncated: batch.truncated,
                dropped_other_boot: dropped,
                malformed: batch.malformed,
                notes: batch.notes,
            }
        }
    }
}

/// Events of the first minutes of the next boot, from the recording and the journal.
struct NextBootLogs {
    recorded: Vec<Event>,
    journal: Vec<Event>,
    journal_state: Option<String>,
    /// `(locator, message, record time)` of the pstore records the analysed boot's own recording already contains.
    /// The record time (the file's modification time) tells a reused slot (`dmesg-ramoops-0` after every boot) of
    /// a new dump from the stale one.
    already_present: HashSet<(String, String, i64)>,
}

/// The pstore records the recording of the analysed boot itself holds, by `(origin locator, text, time)`.
fn own_pstore_records(sq: &SessionQuery, boot: Option<&BootId>, boot_end: i64) -> HashSet<(String, String, i64)> {
    let filter = EventFilter { text: Some("previous boot saved a kernel dump".to_string()), ..EventFilter::any() };
    let Ok((hits, _)) = sq.collect_events(&filter, 5_000) else { return HashSet::new() };
    hits.into_iter()
        .map(|h| h.event)
        .filter(|e| {
            e.origin.kind == "pstore"
                && e.ts.wall_ms <= boot_end
                && boot.is_none_or(|b| e.boot_id.as_ref().is_none_or(|eb| eb == b))
        })
        .map(|e| (e.origin.locator, e.message, e.ts.wall_ms))
        .collect()
}

fn collect_next_boot_events(
    q: &Query,
    next: Option<&NextBoot>,
    journal: Option<&dyn JournalSource>,
    cancel: &hypsicare_core::CancelToken,
) -> Result<NextBootLogs> {
    let mut out = NextBootLogs {
        recorded: Vec::new(),
        journal: Vec::new(),
        journal_state: None,
        already_present: HashSet::new(),
    };
    let Some(next) = next else { return Ok(out) };
    let window =
        TimeRange::new(next.first_seen_ms.saturating_sub(1000), next.first_seen_ms.saturating_add(NEXT_BOOT_WINDOW_MS));
    if let Some(id) = &next.session
        && let Ok(sq) = q.session(id)
    {
        let filter = EventFilter { range: Some(window), ..EventFilter::any() };
        let (hits, _) = sq.collect_events(&filter, 20_000)?;
        out.recorded = hits
            .into_iter()
            .map(|h| h.event)
            .filter(|e| next.boot_id.as_ref().is_none_or(|b| e.boot_id.as_ref().is_none_or(|eb| eb == b)))
            .collect();
        // A pstore record is stamped with the time its dump was written, which is before the next boot began:
        // the window by time would never contain it. Its header events are taken from the whole session.
        let pstore = EventFilter { text: Some("previous boot saved a kernel dump".to_string()), ..EventFilter::any() };
        if let Ok((hits, _)) = sq.collect_events(&pstore, 5_000) {
            let in_next_boot =
                |e: &Event| next.boot_id.as_ref().is_none_or(|b| e.boot_id.as_ref().is_none_or(|eb| eb == b));
            for e in hits.into_iter().map(|h| h.event).filter(|e| e.origin.kind == "pstore" && in_next_boot(e)) {
                let same = |o: &Event| o.origin == e.origin && o.message == e.message && o.ts.wall_ms == e.ts.wall_ms;
                if !out.recorded.iter().any(same) {
                    out.recorded.push(e);
                }
            }
        }
    }
    if let (Some(j), Some(boot)) = (journal, &next.boot_id) {
        match j.read_boot(boot, Some(window), JOURNAL_EVENT_LIMIT, cancel) {
            Reading::Value(b) => out.journal = b.events,
            Reading::Unavailable(m) => out.journal_state = Some(m.to_string()),
        }
    }
    Ok(out)
}

struct ClassifyInput<'a> {
    recording_end: RecordingEnd,
    session_end: Option<EndReason>,
    win: &'a BootWindow,
    boot_known: bool,
    ref_ms: i64,
    last_sample_ms: Option<i64>,
    last_data_ms: Option<i64>,
    next_boot: Option<&'a NextBoot>,
    resumed_same_boot: bool,
    current_boot: Option<&'a BootId>,
    recorded: &'a [Event],
    journal_events: &'a [AlignedEvent],
    journal_available: bool,
    /// Time of the analysed boot's last journal entry, when the system journal says it.
    journal_last_ms: Option<i64>,
    next_logs: &'a NextBootLogs,
    torn_tail_bytes: u64,
}

/// "N min" / "N s" for a duration in milliseconds.
pub(crate) fn human_ms(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s >= 3600 {
        format!("{} h {} min", s / 3600, s % 3600 / 60)
    } else if s >= 120 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

/// One piece of crash evidence found in the failed boot.
struct Found {
    kind: CrashEvidenceKind,
    fatal: bool,
    ts_ms: i64,
    item: EvidenceItem,
}

/// The first [`EVIDENCE_HEAD`] and the last [`EVIDENCE_TAIL`] items of each kind, in order, and how many of each
/// kind were left out.
fn cap_per_kind(items: &[Found]) -> (Vec<&Found>, Vec<(CrashEvidenceKind, usize)>) {
    let mut seen: BTreeMap<CrashEvidenceKind, usize> = BTreeMap::new();
    let mut totals: BTreeMap<CrashEvidenceKind, usize> = BTreeMap::new();
    for f in items {
        *totals.entry(f.kind).or_insert(0) += 1;
    }
    let mut shown = Vec::new();
    for f in items {
        let n = seen.entry(f.kind).or_insert(0);
        *n += 1;
        let total = totals.get(&f.kind).copied().unwrap_or(0);
        if *n <= EVIDENCE_HEAD || *n + EVIDENCE_TAIL > total {
            shown.push(f);
        }
    }
    let omitted = totals
        .into_iter()
        .filter_map(|(k, total)| {
            let kept = shown.iter().filter(|f| f.kind == k).count();
            (total > kept).then_some((k, total - kept))
        })
        .collect();
    (shown, omitted)
}

fn note_omitted(omitted: &[(CrashEvidenceKind, usize)], reasons: &mut Vec<String>) {
    for (k, n) in omitted {
        reasons.push(format!(
            "{} of the same kind ({}) between the ones listed {} not itemised",
            crate::counted(*n, "more report", "more reports"),
            k.describe(),
            if *n == 1 { "is" } else { "are" }
        ));
    }
}

fn evidence_of(e: &Event, from: &str, what: String) -> EvidenceItem {
    EvidenceItem { description: what, from: from.into(), origin: Some(e.origin.clone()), at_ms: Some(e.ts.wall_ms) }
}

fn classify_ending(c: &ClassifyInput<'_>) -> EndingAssessment {
    let mut reasons: Vec<String> = Vec::new();
    let mut evidence: Vec<EvidenceItem> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let crash_from = c.ref_ms.saturating_sub(CRASH_EVIDENCE_LOOKBACK_MS);
    let last_record = c.last_data_ms.unwrap_or(c.ref_ms).max(c.ref_ms);
    let interval_ms = c.win.interval_ms.map_or(0, |i| i64::try_from(i).unwrap_or(0));
    let crash_to = last_record.saturating_add(CRASH_EVIDENCE_LOOKAHEAD_MS).saturating_add(interval_ms);

    // The latest sign of life of the analysed boot: its own saved records, its journal lines, and the journal's
    // last entry for the boot. Whatever the kernel reported *before* a later sign of life was survived.
    let mut alive_until = last_record;
    for e in c.recorded {
        alive_until = alive_until.max(e.ts.wall_ms);
    }
    for a in c.journal_events {
        alive_until = alive_until.max(a.event.ts.wall_ms);
    }
    if c.journal_available
        && let Some(l) = c.journal_last_ms
    {
        alive_until = alive_until.max(l);
    }

    // 1. Crash evidence in the failed boot: from shortly before the last sample to shortly after the last saved
    // record. Evidence that the boot ran on past it is set aside as "survived".
    let mut standing: Vec<Found> = Vec::new();
    let mut survived: Vec<Found> = Vec::new();
    let mut outside: Vec<Found> = Vec::new();
    let failed_boot_events =
        c.recorded.iter().map(|e| ("recording", e)).chain(c.journal_events.iter().map(|a| ("journal", &a.event)));
    let mut shutdown_seen: Option<EvidenceItem> = None;
    // Fatal reports long after the recorder stopped; resolved below once the boot's last sign of life is known.
    let shutdown_from = c.last_sample_ms.unwrap_or(c.ref_ms).saturating_sub(2000);
    for (from, e) in failed_boot_events {
        if shutdown_seen.is_none() && e.ts.wall_ms >= shutdown_from && shutdown_marker(e) {
            shutdown_seen = Some(evidence_of(e, from, format!("orderly shutdown logged: {}", snippet(&e.message))));
        }
        if e.ts.wall_ms < crash_from {
            continue;
        }
        let Some(k) = crash_evidence(e) else { continue };
        let fatal = is_fatal_evidence(k, e);
        let found = Found {
            kind: k,
            fatal,
            ts_ms: e.ts.wall_ms,
            item: evidence_of(e, from, format!("{}: {}", k.describe(), snippet(&e.message))),
        };
        let margin = if fatal { SURVIVED_HARD_MS } else { SURVIVED_SOFT_MS };
        if e.ts.wall_ms > crash_to {
            outside.push(found);
        } else if alive_until > e.ts.wall_ms.saturating_add(margin) {
            survived.push(found);
        } else {
            standing.push(found);
        }
    }
    // A fatal report long after the recorder stopped is still the end of the boot when nothing of the boot
    // follows it: the recorder hung or died first, then the kernel panicked as the last thing the journal
    // saw. That counts as the failure it is. A report the boot logged on after is not the end.
    let (terminal, outside): (Vec<Found>, Vec<Found>) =
        outside.into_iter().partition(|f| f.fatal && alive_until.saturating_sub(f.ts_ms) <= TERMINAL_REPORT_MS);
    let terminal_first = terminal.iter().map(|f| f.ts_ms).min();
    // One reason for the burst (the panic and its "end Kernel panic" trailer are one ending), and no "not counted"
    // line for earlier reports of the same burst.
    if let Some(f) = terminal.iter().min_by_key(|f| f.ts_ms) {
        reasons.push(format!(
            "{} at {}: nothing of this boot follows it, so it is the end of the boot; the recorder had stopped {} earlier",
            f.kind.describe(),
            hypsicare_core::time::format_rfc3339_ms(f.ts_ms),
            human_ms(f.ts_ms.saturating_sub(last_record))
        ));
    }
    // The boot ended in that panic: earlier out-of-window reports are context, not a competing explanation.
    let outside: Vec<Found> = if terminal_first.is_some() { Vec::new() } else { outside };
    for mut f in terminal {
        let earlier = human_ms(f.ts_ms.saturating_sub(last_record));
        f.item
            .description
            .push_str(&format!(" (the last entry of the boot; the recorder had stopped {earlier} earlier)"));
        standing.push(f);
    }
    // pstore dumps found after the reboot (their stamps may fall in either boot).
    for e in c.next_logs.recorded.iter().chain(c.next_logs.journal.iter()) {
        if e.origin.kind == "pstore"
            && c.next_logs.already_present.contains(&(e.origin.locator.clone(), e.message.clone(), e.ts.wall_ms))
        {
            continue;
        }
        if let Some(kind) = pstore_crash_evidence(e, c.win.range.start_ms) {
            standing.push(Found {
                kind,
                fatal: is_fatal_evidence(kind, e),
                ts_ms: e.ts.wall_ms,
                item: evidence_of(e, "recording", format!("{}: {}", kind.describe(), snippet(&e.message))),
            });
        }
    }
    // Reports that were survived: said so, with the boot's own later records as the proof.
    survived.sort_by_key(|f| f.ts_ms);
    survived.dedup_by(|a, b| a.kind == b.kind && a.item.origin == b.item.origin);
    let (shown_survived, omitted_survived) = cap_per_kind(&survived);
    for f in shown_survived {
        let mut item = f.item.clone();
        item.description.push_str(" (the system kept running afterwards)");
        evidence.push(item);
    }
    note_omitted(&omitted_survived, &mut reasons);
    // The panic that ended the boot is not a sign of life that proves the earlier reports were survived.
    let survived_until = terminal_first.unwrap_or(alive_until);
    if !survived.is_empty() {
        let mut kinds: Vec<CrashEvidenceKind> = survived.iter().map(|f| f.kind).collect();
        kinds.sort();
        kinds.dedup();
        let what = kinds.iter().map(|k| k.describe()).collect::<Vec<_>>().join("; ");
        reasons.push(format!(
            "{what}; the system kept running: the same boot logged until {} ({} after the report){}",
            hypsicare_core::time::format_rfc3339_ms(survived_until),
            human_ms(survived_until.saturating_sub(survived.first().map_or(survived_until, |f| f.ts_ms))),
            if terminal_first.is_some() { ", and then ended in the panic listed below" } else { "" }
        ));
    }
    if let Some(f) = outside.first() {
        reasons.push(format!(
            "{} at {}, {} after the last saved record; that is too long after to be what stopped the recording, so it is not counted",
            f.kind.describe(),
            hypsicare_core::time::format_rfc3339_ms(f.ts_ms),
            human_ms(f.ts_ms.saturating_sub(last_record))
        ));
    }
    // 2. Unclean recovery in the next boot.
    let mut unclean = false;
    for (from, e) in
        c.next_logs.recorded.iter().map(|e| ("recording", e)).chain(c.next_logs.journal.iter().map(|e| ("journal", e)))
    {
        if unclean_recovery_marker(e) {
            unclean = true;
            evidence.push(evidence_of(e, from, format!("next boot: {}", snippet(&e.message))));
            break;
        }
    }
    let mut kinds: Vec<CrashEvidenceKind> = standing.iter().map(|f| f.kind).collect();
    kinds.sort();
    kinds.dedup();
    let fatal = standing.iter().any(|f| f.fatal);
    let (shown_standing, omitted_standing) = cap_per_kind(&standing);
    evidence.extend(shown_standing.into_iter().map(|f| f.item.clone()));
    note_omitted(&omitted_standing, &mut reasons);
    if unclean {
        kinds.push(CrashEvidenceKind::UncleanFilesystemRecovery);
    }
    // The same boot continuing (recorded again, or running now) proves Linux did not die at the end of this
    // recording; whatever the kernel logged earlier was survived. This outranks every crash indication.
    let linux_kept_running =
        c.boot_known && (c.resumed_same_boot || (c.current_boot.is_some() && c.current_boot == c.win.boot.as_ref()));
    if linux_kept_running && !kinds.is_empty() {
        reasons.push(format!(
            "{}, but the same boot kept running afterwards, so the system did not fail at the end of the recording",
            kinds.iter().map(|k| k.describe()).collect::<Vec<_>>().join("; ")
        ));
        kinds.clear();
    }

    if c.next_boot.is_none() {
        missing.push("no evidence of a later boot was found, so what followed the last saved sample is unknown".into());
    } else if let Some(msg) = &c.next_logs.journal_state {
        missing.push(format!("the next boot's journal could not be read ({msg})"));
    }
    if !c.journal_available {
        missing.push("the analysed boot's journal was not available, so a late orderly shutdown or a kernel error after the last sample cannot be ruled out".into());
    }
    if c.torn_tail_bytes > 0 {
        reasons.push(format!(
            "the last write of the recording is incomplete ({} bytes): it was cut short by a killed recorder, a full disk or a machine that stopped, and the incomplete write alone does not say which",
            c.torn_tail_bytes
        ));
    }

    // An orderly shutdown of the same boot outranks a kernel report that is not a panic, reset or fatal machine
    // check: the oops, stall or lockup was survived, whatever its timestamp says.
    let orderly_shutdown = c.session_end == Some(EndReason::Shutdown) || shutdown_seen.is_some();
    if !kinds.is_empty() && !fatal && !unclean && orderly_shutdown {
        reasons.push(format!(
            "{}, but the system was then shut down in an orderly way, so it was survived",
            kinds.iter().map(|k| k.describe()).collect::<Vec<_>>().join("; ")
        ));
        kinds.clear();
    }

    if !kinds.is_empty() {
        let only_unclean = kinds.iter().all(|k| *k == CrashEvidenceKind::UncleanFilesystemRecovery);
        for k in &kinds {
            reasons.push(k.describe().to_string());
        }
        let (summary, confidence) = if fatal {
            (
                "Positive evidence that the system itself failed (see the listed log lines).".to_string(),
                Confidence::Verified,
            )
        } else if only_unclean || unclean {
            ("The previous shutdown was not orderly (the next boot recovered an unclean filesystem), but whether the kernel crashed, the machine was reset, or power was lost is not established.".to_string(), Confidence::Suspected)
        } else {
            reasons.push("a lockup, stall or oops is often survived; no panic, reset watchdog, fatal machine check or crash dump was found".into());
            ("Suspected, not established: the kernel reported a lockup, stall or oops shortly before the recording ended. The system often survives these, and nothing else shows that it failed.".to_string(), Confidence::Suspected)
        };
        return EndingAssessment {
            class: EndingClass::EvidenceOfCrash { kinds },
            confidence,
            summary,
            reasons,
            evidence,
            missing,
        };
    }

    // 3. Orderly shutdown.
    if c.session_end == Some(EndReason::Shutdown) {
        reasons.push("the recorder wrote an end record because the system was shutting down".into());
        return EndingAssessment {
            class: EndingClass::CleanShutdownSeen,
            confidence: Confidence::Verified,
            summary: "The system was shut down in an orderly way; the recording stopped with it.".into(),
            reasons,
            evidence,
            missing,
        };
    }
    if let Some(item) = shutdown_seen {
        let delay = item.at_ms.map_or(0, |t| t.saturating_sub(last_record));
        let late = delay > BOOT_CONTINUED_MS;
        let mut summary = if late {
            reasons.push(format!(
                "the system journal shows an orderly shutdown {} after the last saved record: the system kept running after the recording stopped, then shut down in an orderly way",
                human_ms(delay)
            ));
            "The system kept running after the recording stopped and later shut down in an orderly way; the end of the recording was not a failure of the system.".to_string()
        } else {
            reasons.push("the system journal shows an orderly shutdown after the last saved sample: the recorder was stopped late, not the system".into());
            "An orderly shutdown was logged after the last saved sample; the recording simply ended late in it."
                .to_string()
        };
        if !survived.is_empty() {
            summary.push_str(" The kernel reports listed under the reasons were survived.");
        }
        evidence.push(item);
        return EndingAssessment {
            class: EndingClass::CleanShutdownSeen,
            confidence: Confidence::Verified,
            summary,
            reasons,
            evidence,
            missing,
        };
    }

    // 4. Only the recorder stopped.
    let journal_continued = c.journal_available && alive_until > last_record.saturating_add(BOOT_CONTINUED_MS);
    if linux_kept_running || journal_continued {
        if linux_kept_running {
            reasons.push(
                "the same boot was recorded again (or is running now): Linux kept running after the recording stopped"
                    .into(),
            );
        } else {
            reasons.push(format!(
                "the system journal shows the same boot running until {}, {} after the last saved record: Linux kept running after the recording stopped",
                hypsicare_core::time::format_rfc3339_ms(alive_until),
                human_ms(alive_until.saturating_sub(last_record))
            ));
        }
        let mut summary = "Only the recorder stopped; the same boot continued.".to_string();
        if !survived.is_empty() {
            summary.push_str(" The kernel reports listed under the reasons were survived.");
        }
        return EndingAssessment {
            class: EndingClass::RecorderStoppedOnly,
            confidence: Confidence::Verified,
            summary,
            reasons,
            evidence,
            missing,
        };
    }
    if matches!(c.recording_end, RecordingEnd::CleanStop | RecordingEnd::Signal | RecordingEnd::OtherReason) {
        reasons.push(match c.recording_end {
            RecordingEnd::CleanStop => "the recording was stopped with a stop record".to_string(),
            RecordingEnd::Signal => "the recorder wrote an end record after receiving a signal".to_string(),
            _ => "the recorder wrote an end record".to_string(),
        });
        missing.push("nothing in the recording says whether the system itself kept running afterwards".into());
        return EndingAssessment {
            class: EndingClass::RecorderStoppedOnly,
            confidence: Confidence::Suspected,
            summary: "The recorder was stopped; nothing indicates a failure of the system.".into(),
            reasons,
            evidence,
            missing,
        };
    }

    // 5. Abrupt end followed by another boot.
    if let Some(n) = c.next_boot {
        reasons.push(format!(
            "no end record was written, and the system started again ({}); no shutdown sequence and no fatal kernel failure report were found",
            match n.source {
                NextBootSource::SameSession => "next boot recorded in the same session",
                NextBootSource::LaterSession => "next boot recorded in a later session",
                NextBootSource::JournalBootList => "next boot listed by the system journal",
            }
        ));
        let confidence = if c.journal_available { Confidence::Suspected } else { Confidence::Uncertain };
        if !c.journal_available {
            reasons.push("the analysed boot's journal could not be read, so this rests on the recording alone".into());
        }
        return EndingAssessment {
            class: EndingClass::PowerLossOrHardResetSuspected,
            confidence,
            summary: "Suspected: the machine stopped abruptly (power loss or a hard reset fits; so can other causes). Not established.".into(),
            reasons,
            evidence,
            missing,
        };
    }

    // 6. Nothing decides.
    reasons.push("the recording has no end record and nothing else decides what happened".into());
    EndingAssessment {
        class: EndingClass::Unknown,
        confidence: Confidence::Uncertain,
        summary: "Inconclusive: the recording ended without an end record, and no evidence shows why.".into(),
        reasons,
        evidence,
        missing,
    }
}

fn snippet(msg: &str) -> String {
    let s = crate::trust::keep(msg);
    s.replace(['\n', '\r'], " ")
}

fn key_metrics(sq: &SessionQuery, max: usize) -> Result<Vec<MetricId>> {
    let mut ranked: Vec<(u8, MetricId)> = sq
        .catalogue()?
        .into_iter()
        .filter_map(|m| {
            let id = m.id.as_str();
            let rank = if id == "cpu.total.util" {
                0
            } else if id == "mem.used" {
                1
            } else if m.unit == Unit::Celsius {
                2
            } else if id.starts_with("psi.") && id.ends_with(".some.avg10") {
                3
            } else if id.starts_with("gpu.") && id.ends_with(".util") {
                4
            } else if id.starts_with("gpu.") && id.ends_with("vram.used") {
                5
            } else if m.unit == Unit::Watts {
                6
            } else if m.unit == Unit::Rpm {
                7
            } else {
                return None;
            };
            Some((rank, m.id))
        })
        .collect();
    ranked.sort();
    Ok(ranked.into_iter().take(max).map(|(_, id)| id).collect())
}

fn missing_samples(
    sq: &SessionQuery,
    win: &BootWindow,
    window: TimeRange,
    last_sample: Option<Timestamp>,
    last_record: Option<Timestamp>,
    recovery: Option<&hypsicare_store::RecoveryReport>,
    is_last: bool,
) -> Result<MissingSamples> {
    let gaps = sq.gaps(Some(window))?;
    let mw = sq.metric_window(window, 60, &|_| true)?;
    let mut unavailable: BTreeMap<MetricId, UnavailableMetric> = BTreeMap::new();
    for (id, acc) in &mw.metrics {
        if acc.unavailable_total() == 0 {
            continue;
        }
        unavailable.insert(
            id.clone(),
            UnavailableMetric {
                metric: id.clone(),
                reasons: acc.unavailable.iter().map(|(k, n)| (*k, *n)).collect(),
                never_had_a_value: acc.stats.count() == 0,
            },
        );
    }
    let silent_tail_ms = match (last_sample, last_record) {
        (Some(s), Some(r)) if r.wall_ms > s.wall_ms => Some(r.wall_ms - s.wall_ms),
        _ => None,
    };
    Ok(MissingSamples {
        expected_interval_ms: win.interval_ms,
        silent_tail_ms,
        gaps: gaps.gaps,
        unavailable_metrics: unavailable.into_values().take(50).collect(),
        torn_tail_bytes: if is_last { recovery.map_or(0, |r| r.newest_segment_torn_bytes) } else { 0 },
        unsynced_tail_bytes: if is_last { recovery.map_or(0, |r| r.unsynced_tail_bytes) } else { 0 },
        skipped_frames: gaps.skipped_frames + mw.skipped_frames,
    })
}
