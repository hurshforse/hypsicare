//! The Overview's long ranges: a window the in-memory histories cannot serve is read from the active
//! recording (bucketed, gaps kept), and without a recording the page says so and offers to start one.

mod common;

use common::{Home, NOW_MS, all_texts, settled};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_app::app::AppInit;
use hypsicare_app::headless::Shell;
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::demo::{DemoSource, ManualClock};
use hypsicare_app::services::long_range::{LongRead, LongWindow};
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use hypsicare_app::services::source::{Capability, DataSource, EventSource, PreviousRunNotice, SamplerLink};
use hypsicare_app::state::Settings;
use hypsicare_app::widgets::graph::GraphPoint;
use hypsicare_core::{CancelToken, Missing, SessionId, Stats, Unavailable};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

type H = Harness<'static, Shell>;

/// What the stand-in recording answers.
#[derive(Clone, Copy)]
enum Answer {
    None,
    Data,
    /// A recording that began a moment ago: nothing older than the histories.
    Late,
    Broken,
}

/// The demo source with a canned answer for long windows.
struct LongSource {
    inner: DemoSource,
    answer: Answer,
    asked: Arc<AtomicUsize>,
}

impl DataSource for LongSource {
    fn label(&self) -> &'static str {
        "demo"
    }
    fn synthetic(&self) -> bool {
        true
    }
    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }
    fn start_sampler(&self, i: Duration, c: &CancelToken) -> Result<Box<dyn SamplerLink>, Missing> {
        self.inner.start_sampler(i, c)
    }
    fn probe_tools(&self) -> Vec<Capability> {
        self.inner.probe_tools()
    }
    fn previous_run(&self) -> Option<PreviousRunNotice> {
        None
    }
    fn events(&self) -> Arc<dyn EventSource> {
        self.inner.events()
    }
    fn long_window(
        &self,
        metric: &str,
        from_ms: i64,
        to_ms: i64,
        _buckets: usize,
        _cancel: &CancelToken,
    ) -> Result<LongRead, Missing> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        match self.answer {
            Answer::None => Ok(LongRead::NoRecording),
            Answer::Broken => Err(Missing::error("the recording's index is damaged")),
            Answer::Late => {
                let step = 30_000;
                let points = vec![
                    GraphPoint::missing((from_ms + 60_000) as f64, Unavailable::NotSampled),
                    GraphPoint::value((to_ms - step) as f64, 99.0),
                ];
                Ok(LongRead::Data(LongWindow {
                    session: SessionId::new(to_ms - 60_000, 2),
                    points,
                    bucket_ms: step,
                    stats: Some(Stats { current: 99.0, min: 99.0, max: 99.0, avg: 99.9, n: 1, missing: 0 }),
                    missing_buckets: 1,
                }))
            }
            Answer::Data => {
                if metric != "cpu.total.util" {
                    return Err(Missing::not_present("this recording never held that metric"));
                }
                let step = (to_ms - from_ms) / 4;
                let points = vec![
                    GraphPoint::missing((from_ms + step / 2) as f64, Unavailable::NotSampled),
                    GraphPoint::value((from_ms + step + step / 2) as f64, 77.0),
                    GraphPoint::value((from_ms + 2 * step + step / 2) as f64, 78.0),
                    GraphPoint::missing((from_ms + 3 * step + step / 2) as f64, Unavailable::Asleep),
                ];
                Ok(LongRead::Data(LongWindow {
                    session: SessionId::new(from_ms, 1),
                    points,
                    bucket_ms: step,
                    stats: Some(Stats { current: 78.0, min: 77.0, max: 78.0, avg: 77.5, n: 2, missing: 0 }),
                    missing_buckets: 2,
                }))
            }
        }
    }
}

fn open(answer: Answer, range_secs: u64, status: RecorderStatus) -> (H, Home, Arc<AtomicUsize>, Arc<FakeRecorder>) {
    let home = Home::new(true);
    Settings { welcome_dismissed: true, range_secs, ..Settings::default() }.save(&home.paths).expect("settings");
    let clock = ManualClock::new(NOW_MS);
    let mut init = AppInit::new(home.paths.clone());
    init.demo = true;
    let mut parts = ServiceParts::demo(clock.as_clock());
    let asked = Arc::new(AtomicUsize::new(0));
    parts.source =
        Arc::new(LongSource { inner: DemoSource::with_clock(clock.as_clock()), answer, asked: Arc::clone(&asked) });
    let rec = Arc::new(FakeRecorder::new(status));
    parts.recorder = rec.clone();
    init.parts = Some(parts);
    init.clock = Some(clock.as_clock());
    let mut h = settled(init);
    h.run_steps(4);
    (h, home, asked, rec)
}

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn wait_for(h: &mut H, what: &str, f: impl Fn(&H) -> bool) {
    for _ in 0..200 {
        h.run_steps(2);
        if f(h) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for {what}; texts: {:?}", all_texts(h));
}

fn recording() -> RecorderStatus {
    RecorderStatus::Recording {
        session: SessionId::new(NOW_MS - 600_000, 9),
        started_ms: NOW_MS - 600_000,
        bytes: hypsicare_core::Reading::Value(1000),
        last_saved_ms: Some(NOW_MS - 3000),
    }
}

#[test]
fn a_long_range_without_a_recording_says_so_and_offers_to_start_one() {
    let (mut h, _home, asked, rec) = open(Answer::None, 86_400, RecorderStatus::NotRecording);
    wait_for(&mut h, "the no-recording note", |h| has(h, "no recording is running"));
    assert!(asked.load(Ordering::SeqCst) > 0, "the source was asked");
    // the graphs still show what this process sampled, and the page does not claim more than that
    assert!(has(&h, "The graphs reach back to"), "{:?}", all_texts(&h));
    h.get_all_by_role_and_label(Role::Button, "Start recording").next().expect("a button").click();
    h.run_steps(4);
    wait_for(&mut h, "the start command", |_| rec.calls().iter().any(|c| c == "start"));
}

#[test]
fn a_recorder_that_says_it_records_is_not_offered_a_second_start() {
    // the top bar says "Recording"; the page must not say that none runs, nor offer to start one
    let (mut h, _home, _asked, _rec) = open(Answer::None, 86_400, recording());
    wait_for(&mut h, "the note", |h| has(h, "none that runs under this data folder"));
    assert!(!has(&h, "no recording is running"), "{:?}", all_texts(&h));
    assert!(h.query_by_role_and_label(Role::Button, "Start recording").is_none());
}

#[test]
fn a_short_range_never_asks_the_recording_or_shows_the_note() {
    let (mut h, _home, asked, _rec) = open(Answer::None, 300, RecorderStatus::NotRecording);
    h.run_steps(10);
    assert_eq!(asked.load(Ordering::SeqCst), 0, "the histories serve a 5 min window");
    assert!(!has(&h, "no recording is running"));
}

#[test]
fn a_long_range_draws_the_recordings_numbers_and_says_where_they_come_from() {
    let (mut h, _home, asked, _rec) = open(Answer::Data, 86_400, recording());
    wait_for(&mut h, "the recording's statistics on the CPU card", |h| has(h, "77.5"));
    wait_for(&mut h, "the note naming the recording", |h| has(h, "The part of this range before Hypsicare started"));
    assert!(!has(&h, "no recording is running"));
    assert!(asked.load(Ordering::SeqCst) > 0);
    assert!(h.query_by_role_and_label(Role::Button, "Start recording").is_none());
}

/// Regression: a recording that was started a moment ago (the user pressed Start recording) answers with
/// seconds of data. Replacing the histories' window with it would show less than before the click.
#[test]
fn a_recording_that_began_after_the_histories_adds_nothing_and_hides_nothing() {
    let (mut h, _home, asked, _rec) = open(Answer::Late, 86_400, recording());
    wait_for(&mut h, "the note about the young recording", |h| has(h, "started after Hypsicare did"));
    assert!(asked.load(Ordering::SeqCst) > 0);
    assert!(!has(&h, "99.9"), "the young recording's numbers replaced the histories': {:?}", all_texts(&h));
    assert!(!has(&h, "The part of this range before Hypsicare started"), "{:?}", all_texts(&h));
}

#[test]
fn a_recording_that_cannot_be_read_is_a_failure_with_its_reason_not_an_empty_graph() {
    let (mut h, _home, _asked, _rec) = open(Answer::Broken, 86_400, recording());
    wait_for(&mut h, "the failure", |h| has(h, "could not be read from the recording"));
}
