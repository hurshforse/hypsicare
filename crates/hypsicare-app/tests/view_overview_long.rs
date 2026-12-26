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

#[test]
fn a_cards_detail_links_to_the_screen_that_has_more() {
    let (mut h, _home, _asked, _rec) = open(Answer::None, 300, RecorderStatus::NotRecording);
    h.get_by_role_and_label(Role::Button, "Disk card, busy time").scroll_to_me();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Disk card, busy time").click();
    h.run_steps(20);
    // the graph opened under the card and was scrolled into view
    h.get_by_label_contains("Disk detail");
    h.get_by_role_and_label(Role::Link, "Open Storage (evidence link)").scroll_to_me();
    h.run_steps(6);
    h.get_by_role_and_label(Role::Link, "Open Storage (evidence link)").click();
    h.run_steps(6);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), hypsicare_app::nav::ViewId::Storage);
}

/// Every visible widget of the last pass: its rectangle and the part of it that is not clipped away.
fn widget_rects(h: &H) -> Vec<(egui::Rect, egui::Rect)> {
    h.ctx.viewport(|v| {
        let mut out = Vec::new();
        for (_, list) in v.prev_pass.widgets.layers() {
            out.extend(list.iter().filter(|w| w.visible).map(|w| (w.rect, w.interact_rect)));
        }
        out
    })
}

/// Widgets that reach past the sides of the window (egui's root reaches 8 px past every edge).
fn past_the_window(h: &H) -> Vec<egui::Rect> {
    let width = h.ctx.content_rect().width();
    widget_rects(h)
        .into_iter()
        .map(|(r, _)| r)
        .filter(|r| r.width() > 0.0 && (r.max.x > width + 9.0 || r.min.x < -9.0))
        .collect()
}

/// Whether the widget at `rect` is drawn whole, not scrolled out of its area.
fn wholly_shown(h: &H, rect: egui::Rect) -> bool {
    widget_rects(h).iter().any(|(r, shown)| *r == rect && shown.height() >= rect.height() - 0.5)
}

#[test]
fn every_cards_detail_fits_a_480_window_and_shows_its_heading_and_close() {
    for card in ["CPU", "GPU", "Memory", "VRAM", "Disk", "Network"] {
        let (mut h, _home, _asked, _rec) = open(Answer::None, 300, RecorderStatus::NotRecording);
        hypsicare_app::headless::set_window_size(&mut h, (480.0, 480.0));
        h.run_steps(6);
        // the accessible name says what the big number is, where the title does not
        let name = match card {
            "Memory" | "VRAM" => format!("{card} card, used"),
            "Disk" => format!("{card} card, busy time"),
            "Network" => format!("{card} card, download"),
            _ => format!("{card} card"),
        };
        h.get_by_role_and_label(Role::Button, &name).scroll_to_me();
        h.run_steps(20);
        h.get_by_role_and_label(Role::Button, &name).click();
        h.run_steps(60);
        let over = past_the_window(&h);
        assert!(over.is_empty(), "{card}: past the sides of the window: {over:?}");
        let heading = h.get_by_label(&format!("{card} detail")).rect();
        assert!(wholly_shown(&h, heading), "{card}: the heading is out of view at {heading:?}");
        let close = h.get_by_role_and_label(Role::Button, "Close").rect();
        assert!(wholly_shown(&h, close), "{card}: Close is out of view at {close:?}");
    }
}

#[test]
fn the_welcome_card_fits_320_points_with_its_links() {
    let home = Home::new(false);
    let clock = ManualClock::new(NOW_MS);
    let mut init = AppInit::new(home.paths.clone());
    init.demo = true;
    init.parts = Some(ServiceParts::demo(clock.as_clock()));
    init.clock = Some(clock.as_clock());
    init.scale = Some(hypsicare_app::theme::UiScale::Percent(150));
    let mut h = settled(init);
    hypsicare_app::headless::set_window_size(&mut h, (480.0, 2400.0));
    wait_for(&mut h, "the looked-for tools", |h| h.query_by_label("Open Storage (evidence link)").is_some());
    h.run_steps(20);
    assert!(h.ctx.content_rect().width() < 321.0, "{:?}", h.ctx.content_rect());
    h.get_by_label("Welcome to Hypsicare");
    let over = past_the_window(&h);
    assert!(over.is_empty(), "past the sides of the window: {over:?}");
}

/// The selected card's thicker outline once made its row, and everything below it, wider than the other rows.
#[test]
fn an_open_detail_ends_where_the_cards_end() {
    let (mut h, _home, _asked, _rec) = open(Answer::None, 300, RecorderStatus::NotRecording);
    hypsicare_app::headless::set_window_size(&mut h, (2560.0, 1440.0));
    h.run_steps(6);
    h.get_by_role_and_label(Role::Button, "CPU card").click();
    h.run_steps(30);
    let first = h.get_by_role_and_label(Role::Button, "CPU card").rect();
    let last = h.get_by_role_and_label(Role::Button, "Network card, download").rect();
    let wider: Vec<_> = widget_rects(&h)
        .into_iter()
        .map(|(r, _)| r)
        .filter(|r| (r.min.x - first.min.x).abs() < 1.0 && r.width() > 1000.0 && r.max.x > last.max.x + 1.5)
        // the page's own area is as wide as the window
        .filter(|r| r.max.x < h.ctx.content_rect().width() - 9.0)
        .collect();
    assert!(wider.is_empty(), "cards end at {}: {wider:?}", last.max.x);
}

/// The cards of one row start and end together, at sizes with three cards across.
#[test]
fn the_cards_of_a_row_are_equally_tall() {
    let (mut h, _home, _asked, _rec) = open(Answer::None, 300, RecorderStatus::NotRecording);
    for size in [(1100.0, 700.0), (1600.0, 900.0)] {
        hypsicare_app::headless::set_window_size(&mut h, size);
        h.run_steps(12);
        for row in [
            ["CPU card", "GPU card", "Memory card, used"],
            ["VRAM card, used", "Disk card, busy time", "Network card, download"],
        ] {
            let r = row.map(|n| h.get_by_role_and_label(Role::Button, n).rect());
            for x in &r {
                assert!((x.min.y - r[0].min.y).abs() < 1.0, "{row:?} start at different heights at {size:?}: {r:?}");
                assert!((x.max.y - r[0].max.y).abs() < 1.0, "{row:?} end at different heights at {size:?}: {r:?}");
            }
        }
    }
}
