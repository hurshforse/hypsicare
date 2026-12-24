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

fn count(h: &Harness<'static, ()>, text: &str) -> usize {
    h.query_all_by_label_contains(text).count()
}

#[test]
fn a_failed_read_shows_the_state_and_a_retry_button() {
    let (h, ok) = render(BoardView::with_provider(Arc::new(Failing)), "read failed");
    assert!(ok, "the error state never appeared");
    assert!(count(&h, "Retry") > 0);
    assert!(count(&h, "Evidence worth investigating \u{2014} not a certification of the board or power supply.") > 0);
}

#[test]
fn an_empty_machine_says_what_is_missing_instead_of_drawing_zeros() {
    // A fixture root with nothing in it: no hwmon, no EDAC, no AER, no machine-check rows.
    let dir = tempfile::tempdir().expect("tempdir");
    let snap = BoardCollector::new(&SysRoot::new(dir.path())).snapshot_at(Some(Timestamp::new(1_797_735_600_000, 0)));
    let (h, ok) = render(BoardView::with_provider(Arc::new(Fixed(snap))), "Hardware error sources");
    assert!(ok);
    assert!(count(&h, "not present") > 0 || count(&h, "unsupported") > 0);
    assert!(count(&h, "journalctl not available") > 0, "last-seen must say the kernel log is unavailable");
    assert_eq!(count(&h, "0 errors"), 0, "no counter exists, so none may be drawn as zero");
}

#[test]
fn the_server_machine_shows_edac_controllers_and_machine_check_counts() {
    let (h, ok) = render(BoardView::demo_server(), "Corrected (CE)");
    assert!(ok);
    assert!(count(&h, "mc0") > 0);
    assert!(count(&h, "7 errors") > 0);
    assert!(count(&h, "rasdaemon found") > 0);
    assert!(count(&h, "Open event") > 0, "the EDAC event is linked");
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
    assert_eq!(count_text(1, "error"), "1 error");
    assert_eq!(count_text(3, "error"), "3 errors");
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
