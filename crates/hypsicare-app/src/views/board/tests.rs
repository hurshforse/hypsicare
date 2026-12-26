//! Unit tests of the Board view with injected providers: error, empty and alternative machines, and the real
//! provider over a fixture root with a scripted command runner (no real sysfs, no real tool).

use super::provider::{BoardBundle, BoardProvider, LiveBoard, bundle_from};
use super::*;
use crate::services::demo::ManualClock;
use crate::services::{ServiceParts, Services};
use crate::state::{AppState, Settings};
use crate::theme::Theme;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_core::{CancelToken, Missing, Paths, ScriptedCommandRunner, SysRoot, Timestamp, Unavailable};
use hypsicare_health::board::{BoardCollector, BoardSnapshot};
use std::time::{Duration, Instant};

struct Failing;

impl BoardProvider for Failing {
    fn synthetic(&self) -> bool {
        true
    }
    fn read(&self, _c: &CancelToken) -> Result<BoardBundle, Missing> {
        Err(Missing::error("sysfs went away (test)"))
    }
}

struct Fixed(BoardSnapshot);

impl BoardProvider for Fixed {
    fn synthetic(&self) -> bool {
        true
    }
    fn read(&self, _c: &CancelToken) -> Result<BoardBundle, Missing> {
        Ok(bundle_from(self.0.clone(), Reading::Unavailable(Missing::service_absent("journalctl"))))
    }
}

/// Renders `view` in an isolated harness until `until` appears in the accessibility tree (or 10 s pass).
fn render(view: BoardView, until: &str) -> (Harness<'static, ()>, bool) {
    render_sized(view, until, 1280.0)
}

fn render_sized(mut view: BoardView, until: &str, width: f32) -> (Harness<'static, ()>, bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let mut state = AppState::new(paths.clone(), Settings::load(&paths));
    let clock = ManualClock::new(1_797_735_600_000);
    let mut services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
    let mut styled = false;
    let mut h = Harness::builder().with_size(egui::vec2(width, 900.0)).build_ui(move |ui| {
        Theme::dark().apply(ui.ctx());
        if !styled {
            // The theme takes effect on the next pass; drawing the first pass would miss the text styles.
            styled = true;
            ui.ctx().request_repaint();
            return;
        }
        services.pump();
        let mut ctx = ViewCtx::new(&mut state, &mut services);
        view.ui(ui, &mut ctx);
        let _ = &dir;
    });
    let end = Instant::now() + Duration::from_secs(10);
    let mut found = false;
    while Instant::now() < end {
        h.step();
        if h.query_all_by_label_contains(until).count() > 0 {
            found = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    h.run_steps(2);
    (h, found)
}

fn found(h: &Harness<'static, ()>, text: &str) -> usize {
    h.query_all_by_label_contains(text).count()
}

#[test]
fn a_failed_read_shows_the_state_and_a_retry_button() {
    let (h, ok) = render(BoardView::with_provider(Arc::new(Failing)), "read failed");
    assert!(ok, "the error state never appeared");
    assert!(found(&h, "Try again") > 0);
    assert!(found(&h, "Sysfs went away (test)") > 0, "the reason reads as a sentence");
    assert!(found(&h, "Evidence worth investigating \u{2014} not a certification of the board or power supply.") > 0);
}

#[test]
fn an_empty_machine_says_what_is_missing_instead_of_drawing_zeros() {
    // A fixture root with nothing in it: no hwmon, no EDAC, no AER, no machine-check rows.
    let dir = tempfile::tempdir().expect("tempdir");
    let snap = BoardCollector::new(&SysRoot::new(dir.path())).snapshot_at(Some(Timestamp::new(1_797_735_600_000, 0)));
    let (h, ok) = render(BoardView::with_provider(Arc::new(Fixed(snap))), "Hardware error sources");
    assert!(ok);
    assert!(found(&h, "not present") > 0 || found(&h, "unsupported") > 0);
    assert!(found(&h, "journalctl not available") > 0, "last-seen must say the kernel log is unavailable");
    assert_eq!(found(&h, "0 errors"), 0, "no counter exists, so none may be drawn as zero");
}

#[test]
fn the_server_machine_shows_edac_controllers_and_machine_check_counts() {
    let (h, ok) = render(BoardView::demo_server(), "Corrected (CE)");
    assert!(ok);
    assert!(found(&h, "mc0") > 0);
    assert!(found(&h, "7 errors") > 0);
    assert!(found(&h, "rasdaemon found") > 0);
    assert!(found(&h, "Open event") > 0, "the EDAC event is linked");
}

#[test]
fn the_real_provider_over_an_empty_root_reports_states_and_never_runs_a_real_tool() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runner = Arc::new(ScriptedCommandRunner::new());
    runner.absent("journalctl");
    let p = LiveBoard::with(SysRoot::new(dir.path()), runner.clone());
    let b = p.read(&CancelToken::new()).expect("a bundle");
    assert!(b.snapshot.hwmon.is_unavailable());
    assert!(b.snapshot.edac.is_unavailable());
    assert_eq!(b.events.missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
    assert!(runner.calls().iter().all(|c| c[0] == "journalctl"), "only the journal reader runs a command");
    assert!(!p.synthetic());
}

#[test]
fn the_header_chip_texts_follow_the_design() {
    assert_eq!(mapping_chip_text(Confidence::Verified), "chip label");
    assert_eq!(mapping_chip_text(Confidence::Suspected), "chip label");
    assert_eq!(mapping_chip_text(Confidence::Uncertain), "generic input \u{2014} mapping uncertain");
}

#[test]
fn a_history_line_needs_a_change_that_matters_to_fill_its_height() {
    let points = |values: &[f64]| -> Vec<GraphPoint> {
        values.iter().enumerate().map(|(i, v)| GraphPoint::value(i as f64, *v)).collect()
    };
    // a few tenths of a degree stay a nearly flat line in the middle
    assert_eq!(spark_range(SensorKind::Temperature, &points(&[41.9, 42.1])), (39.5, 44.5));
    assert_eq!(spark_range(SensorKind::Fan, &points(&[800.0])), (700.0, 900.0));
    let (lo, hi) = spark_range(SensorKind::Voltage, &points(&[12.0, 12.0]));
    assert!((hi - lo - 0.6).abs() < 1e-9, "5 % of the value: {lo} to {hi}");
    // a real change fills the height with a little air
    let (lo, hi) = spark_range(SensorKind::Temperature, &points(&[40.0, 90.0]));
    assert!(lo < 40.0 && hi > 90.0 && hi - lo < 60.0);
    // nothing to draw, or a rail at zero, still gives a usable range
    for empty in [points(&[]), points(&[0.0]), points(&[f64::NAN])] {
        let (lo, hi) = spark_range(SensorKind::Power, &empty);
        assert!(lo < hi && lo.is_finite() && hi.is_finite());
    }
}

#[test]
fn only_functions_that_certainly_counted_nothing_are_folded_away() {
    let p = demo::DemoBoardProvider::new(DemoBoard::Desktop);
    let mut snap = p.read(&CancelToken::new()).expect("bundle").snapshot;
    let Reading::Value(aer) = &mut snap.aer else { panic!("the demo has AER") };
    let device = |address: &str| aer.devices.iter().find(|d| d.address == address).expect("device");
    let (counted, quiet, denied) = (device("0000:00:01.2"), device("0000:00:01.1"), device("0000:02:00.0"));
    assert!(aer_counted(counted) && !aer_quiet(counted));
    assert!(!aer_counted(quiet) && aer_quiet(quiet));
    assert!(!aer_counted(denied) && !aer_quiet(denied), "what cannot be read is not free of errors");
    // one unreadable counter is enough, and so is a line in the kernel log
    let mut partly = quiet.clone();
    partly.fatal = denied.fatal.clone();
    assert!(!aer_quiet(&partly));
    let mut logged = quiet.clone();
    logged.last_seen = snap_last_seen();
    assert!(!aer_quiet(&logged));
    // the machine has the counting function last: it is drawn first all the same
    aer.devices.reverse();
    let (h, ok) = render(BoardView::with_provider(Arc::new(Fixed(snap))), "1 function without errors");
    assert!(ok);
    let top = |text: &str| h.get_by_label(text).rect().top();
    assert!(top("0000:00:01.2") < top("0000:02:00.0"));
    assert_eq!(found(&h, "0000:00:01.1"), 0, "the section is closed");
}

#[test]
fn the_functions_without_errors_say_whether_the_kernel_log_was_read() {
    let snap = demo::DemoBoardProvider::new(DemoBoard::Desktop).read(&CancelToken::new()).expect("bundle").snapshot;
    let named_none = "All three counters of these read 0, and the kernel log names none of them.";
    let not_read = "All three counters of these read 0. The kernel log could not be read.";
    for (view, said, other) in [
        (BoardView::demo_desktop(), named_none, not_read),
        (BoardView::with_provider(Arc::new(Fixed(snap))), not_read, named_none),
    ] {
        let (mut h, ok) = render(view, "without errors");
        assert!(ok);
        h.get_by_label_contains("without errors").click_accesskit();
        h.run_steps(20);
        assert_eq!((found(&h, said), found(&h, other)), (1, 0), "{said}");
    }
}

/// A kernel message that reports an error.
fn snap_last_seen() -> Option<LastSeen> {
    let p = demo::DemoBoardProvider::new(DemoBoard::Desktop);
    let b = p.read(&CancelToken::new()).expect("bundle");
    b.snapshot.aer.value().and_then(|a| a.devices.iter().find_map(|d| d.last_seen.clone()))
}

#[test]
fn a_machine_without_histories_has_no_history_column() {
    let p = demo::DemoBoardProvider::new(DemoBoard::Desktop);
    let mut snap = p.read(&CancelToken::new()).expect("bundle").snapshot;
    let Reading::Value(hw) = &mut snap.hwmon else { panic!("the demo has sensors") };
    for ch in hw.chips.iter_mut().flat_map(|c| &mut c.channels) {
        ch.metric = hypsicare_core::MetricId::new(format!("unsampled.{}", ch.metric.0));
    }
    let (h, ok) = render(BoardView::with_provider(Arc::new(Fixed(snap))), "Temperatures");
    assert!(ok);
    assert_eq!(h.query_all_by_label("Reading").count(), 4, "the groups are tables");
    assert_eq!(h.query_all_by_label("History").count(), 0);
}

/// The columns of all sensor tables start at the same place in their card.
#[test]
fn the_sensor_tables_share_their_columns() {
    for width in [1280.0, 1920.0, 2560.0] {
        let (h, ok) = render_sized(BoardView::demo_desktop(), "Temperatures", width);
        assert!(ok);
        let starts = |head: &str| -> Vec<f32> { h.query_all_by_label(head).map(|n| n.rect().left()).collect() };
        let sensor = starts("Sensor");
        assert_eq!(sensor.len(), 4, "{width}");
        for head in ["Reading", "Limits", "Mapping"] {
            let offsets: Vec<f32> = starts(head).iter().zip(&sensor).map(|(x, first)| x - first).collect();
            assert_eq!(offsets.len(), 4, "{width}");
            assert!(offsets.iter().all(|o| (o - offsets[0]).abs() < 1.0), "{head} at {width}: {offsets:?}");
        }
    }
}

#[test]
fn the_demo_bundle_runs_the_real_correlation_and_finding_logic() {
    let p = demo::DemoBoardProvider::new(DemoBoard::Desktop);
    let b = p.read(&CancelToken::new()).expect("bundle");
    assert!(sensor_count(&b) >= 15);
    let aer = b.snapshot.aer.value().expect("aer");
    let dev = aer.devices.iter().find(|d| d.address == "0000:00:01.2").expect("device");
    assert!(dev.last_seen.is_some(), "an AER error line sets the last-seen time");
    let quiet = aer.devices.iter().find(|d| d.address == "0000:00:01.1").expect("device");
    assert!(quiet.last_seen.is_none(), "the boot-time AER line must not become evidence");
    assert!(!b.findings.is_empty());
}

/// Widgets past the right edge or cut off sideways.
fn overflow(h: &Harness<'static, ()>, width: f32) -> Vec<egui::Rect> {
    h.ctx.viewport(|v| {
        let all = v.prev_pass.widgets.layers().flat_map(|(_, list)| list.iter());
        all.filter(|w| {
            let cut = w.interact_rect.width() < w.rect.max.x.min(width) - w.rect.min.x.max(0.0) - 4.0;
            w.visible && w.rect.width() > 0.0 && (w.rect.max.x > width + 9.0 || cut)
        })
        .map(|w| w.rect)
        .collect()
    })
}

#[test]
fn edac_dimms_and_error_sources_stay_inside_narrow_and_wide_pages() {
    for width in [320.0, 480.0, 640.0, 900.0, 1280.0, 2400.0] {
        let (h, ok) = render_sized(BoardView::demo_server(), "7 errors", width);
        assert!(ok, "{width}");
        let over = overflow(&h, width);
        assert!(over.is_empty(), "{width}: {over:?}");
    }
}

#[test]
fn long_sensor_names_limits_and_alarms_stay_inside_the_page() {
    let p = demo::DemoBoardProvider::new(DemoBoard::Desktop);
    let mut snap = p.read(&CancelToken::new()).expect("bundle").snapshot;
    let Reading::Value(hw) = &mut snap.hwmon else { panic!("the demo has sensors") };
    for chip in &mut hw.chips {
        chip.name = "a_very_long_driver_chip_name".into();
        for ch in &mut chip.channels {
            ch.display_name = "Motherboard VRM MOSFET phase two temperature".into();
            ch.min = Reading::new(-40.0);
            ch.max = Reading::new(105.0);
            ch.crit = Reading::new(125.0);
            ch.alarm = Reading::new(true);
        }
    }
    for width in [320.0, 640.0, 960.0, 1060.0, 1280.0, 2400.0] {
        let (h, ok) = render_sized(BoardView::with_provider(Arc::new(Fixed(snap.clone()))), "driver alarm", width);
        assert!(ok, "{width}");
        assert_eq!(overflow(&h, width), Vec::<egui::Rect>::new(), "{width}");
    }
}
