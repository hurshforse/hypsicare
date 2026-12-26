//! The Network view: rendering in demo mode, vocabulary, honest data states, interactions (filters, sort,
//! selection, the guided and throughput tests through the confirmation dialog), forwarding and the empty and
//! error states. Everything runs headless against the synthetic provider and a fake recorder: nothing is
//! sent on any network and nothing leaves the temporary home.

mod common;

use common::{Home, NOW_MS, all_texts, demo_init, settled};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, kittest::By};
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use hypsicare_app::services::{ServiceParts, Services};
use hypsicare_app::state::{AppState, Settings};
use hypsicare_app::views::{NetworkView, View, ViewCtx};
use hypsicare_app::widgets::confirm_dialog;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The view on its own, with a fake recorder, inside a harness.
struct Host {
    view: NetworkView,
    state: AppState,
    services: Services,
    themed: bool,
    /// `false` simulates the user being on another view: only the services keep running.
    view_visible: bool,
    _home: Home,
}

struct Rig {
    h: Harness<'static, Host>,
    rec: Arc<FakeRecorder>,
}

fn rig_with(view: NetworkView, size: (f32, f32)) -> Rig {
    let home = Home::new(true);
    let rec = Arc::new(FakeRecorder::new(RecorderStatus::NotRecording));
    let clock = ManualClock::new(NOW_MS).as_clock();
    let mut parts = ServiceParts::demo(Arc::clone(&clock));
    parts.recorder = Arc::clone(&rec) as _;
    // the tests report into this recorder, like the real ones report into the real link
    parts.tests = Arc::new(hypsicare_app::services::recorder::ForwardingTests::new(
        Arc::new(hypsicare_app::services::testctl::DemoTests::new(clock, true)),
        Arc::clone(&rec) as _,
    ));
    let services = Services::new(parts, Duration::from_secs(1), None);
    let state = AppState::new(home.paths.clone(), Settings::load(&home.paths));
    let host = Host { view, state, services, themed: false, view_visible: true, _home: home };
    let h = Harness::builder().with_size(egui::vec2(size.0, size.1)).build_ui_state(
        |ui, host: &mut Host| {
            if !host.themed {
                host.state.theme.apply(ui.ctx());
                host.themed = true;
            }
            // the shell pumps the services every frame, whichever view is shown
            host.services.pump();
            if host.view_visible {
                let mut ctx = ViewCtx::new(&mut host.state, &mut host.services);
                host.view.ui(ui, &mut ctx);
            }
            confirm_dialog(ui.ctx(), &mut host.state.confirm);
        },
        host,
    );
    Rig { h, rec }
}

fn rig(view: NetworkView) -> Rig {
    rig_with(view, (1280.0, 1400.0))
}

impl Rig {
    /// Steps until `cond` holds on the texts, or fails after a few seconds.
    fn until(&mut self, what: &str, cond: impl Fn(&Harness<'static, Host>) -> bool) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) {
            self.h.run_steps(2);
            if cond(&self.h) {
                self.h.run_steps(2);
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("timed out waiting for {what}; texts: {:?}", texts(&self.h));
    }

    /// The recorder starts recording and the shell's cached status catches up.
    fn start_recording(&mut self) {
        self.rec.set_status(recording_status());
        self.h.state_mut().services.recorder.poll_once();
    }

    fn ready(&mut self) {
        self.until("the first snapshot", |h| {
            h.query_by_role_and_label(Role::Button, "Run guided test\u{2026}").is_some()
        });
    }

    fn click_button(&mut self, label: &str) {
        self.h.get_by_role_and_label(Role::Button, label).click();
        self.h.run_steps(3);
    }

    fn type_into(&mut self, field: &str, text: &str) {
        self.h.query_all_by_role_and_label(Role::TextInput, field).next().expect("field").focus();
        self.h.run_steps(1);
        self.h.query_all_by_role_and_label(Role::TextInput, field).next().expect("field").type_text(text);
        self.h.run_steps(3);
    }
}

fn texts<S>(h: &Harness<'static, S>) -> Vec<String> {
    let mut out = Vec::new();
    for n in h.query_all(By::new()) {
        let a = n.accesskit_node();
        if let Some(l) = a.label() {
            out.push(l.to_string());
        }
        if let Some(v) = a.value() {
            out.push(v.to_string());
        }
    }
    out
}

fn has<S>(h: &Harness<'static, S>, needle: &str) -> bool {
    texts(h).iter().any(|t| t.contains(needle))
}

fn full_app_network() -> (egui_kittest::Harness<'static, hypsicare_app::headless::Shell>, Home) {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::Network);
    let mut h = settled(init);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8)
        && h.query_by_role_and_label(Role::Button, "Run guided test\u{2026}").is_none()
    {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(15));
    }
    h.run_steps(3);
    (h, home)
}

#[test]
fn the_whole_application_shows_the_network_view_with_every_data_state_in_demo_mode() {
    let (h, _home) = full_app_network();
    let all = all_texts(&h);
    let joined = all.join("\n");
    for expect in [
        "Network",
        "Guided test",
        "Gateway",
        "DNS",
        "Destination",
        "Connection stages",
        "Throughput and responsiveness",
        "Routes",
        "Local connections",
        "Ethernet",
        "Wi-Fi",
        "iw not available",
        "asleep",
        "not present",
        "waiting",
        "Verified",
        "Problems detected",
        "Synthetic demo data",
    ] {
        assert!(joined.contains(expect), "missing `{expect}` in:\n{joined}");
    }
    // the SSID is masked until the user asks for it
    assert!(joined.contains("(hidden)"), "the network name is masked by default");
    assert!(!joined.contains("DemoNet-5G"), "no network name leaks while hidden");
}

#[test]
fn nothing_reaches_past_the_smallest_window_at_the_largest_size() {
    let (mut h, _home) = full_app_network();
    let state = &mut h.state_mut().app.as_mut().expect("app").state;
    state.scale_override = Some(hypsicare_app::theme::UiScale::Percent(200));
    h.run_steps(2);
    hypsicare_app::headless::set_window_size(&mut h, (480.0, 480.0));
    h.run_steps(8);
    let width = h.ctx.content_rect().width();
    assert!((width - 320.0).abs() < 1.0, "the window is {width} points wide");
    // the rectangles of the accessibility tree are in pixels
    let edge = f64::from(width * h.ctx.pixels_per_point()) + 0.5;
    let over: Vec<String> = h
        .query_all(By::new())
        .filter_map(|n| {
            let node = n.accesskit_node();
            let end = node.bounding_box().filter(|b| b.x1 > edge)?.x1;
            Some(format!("{:?} ends at {end}", node.label().or_else(|| node.value())?))
        })
        .collect();
    assert!(over.is_empty(), "{over:#?}");
}

#[test]
fn unavailable_readings_are_never_drawn_as_zero() {
    let (h, _home) = full_app_network();
    let all = all_texts(&h);
    for bad in ["0 dBm", "0 Mbit/s", "0 MHz", "ch 0", "0 bit/s", "0 B/s", "0.0 ms"] {
        assert!(!all.iter().any(|t| t == bad), "`{bad}` appears as a reading: {all:?}");
    }
}

#[test]
fn the_conclusion_carries_confidence_verdict_and_evidence_links() {
    let (h, _home) = full_app_network();
    let joined = all_texts(&h).join("\n");
    assert!(joined.contains("Loss starts at the gateway"), "{joined}");
    assert!(joined.contains("Evidence"));
    assert!(joined.contains("Guided test details"));
    assert!(joined.contains("Gateway latency (evidence link)"), "{joined}");
    assert!(!joined.contains("net.guided."), "a link has a name, not an id: {joined}");
}

#[test]
fn the_ssid_toggle_reveals_and_hides_the_network_name() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    assert!(has(&r.h, "(hidden)"));
    r.h.get_by_label("Show Wi-Fi network names").click();
    r.h.run_steps(3);
    assert!(!has(&r.h, "(hidden)"), "the name is shown after the toggle: {:?}", texts(&r.h));
    r.h.get_by_label("Show Wi-Fi network names").click();
    r.h.run_steps(3);
    assert!(has(&r.h, "(hidden)"));
}

#[test]
fn virtual_interfaces_are_hidden_until_asked_for() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    let before = texts(&r.h).iter().filter(|t| t.as_str() == "docker0").count();
    r.h.get_by_label("Show virtual interfaces").click();
    r.h.run_steps(4);
    let after = texts(&r.h).iter().filter(|t| t.as_str() == "docker0").count();
    assert!(after > before, "a card for the virtual interface appears ({before} -> {after})");
}

#[test]
fn the_route_filter_narrows_the_table() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    assert!(has(&r.h, "198.51.100.0/24"));
    r.type_into("Filter", "wlp3s0");
    assert!(!has(&r.h, "198.51.100.0/24"), "{:?}", texts(&r.h));
    assert!(!has(&r.h, "Nothing matches this filter."));
    // a filter that leaves nothing says so instead of leaving an empty box
    r.type_into("Filter", "zzz");
    assert!(has(&r.h, "Nothing matches this filter."), "{:?}", texts(&r.h));
}

/// Both tables are as tall as whole rows, so that the last one is neither cut through nor followed by a gap.
#[test]
fn the_tables_end_with_a_whole_row() {
    // the narrow one leaves columns out and says so on a line above the header
    for (width, line) in [(1280.0, false), (440.0, true)] {
        let mut r = rig_with(NetworkView::demo(NOW_MS), (width, 5000.0));
        r.ready();
        assert_eq!(has(&r.h, "Hidden at this width"), line, "{width}");
        // each filter field stands beside its name, on one line with it
        for field in r.h.query_all_by_role_and_label(Role::TextInput, "Filter") {
            let field = field.rect();
            let beside = r.h.query_all_by_role_and_label(Role::Label, "Filter").any(|l| {
                let l = l.rect();
                l.right() <= field.left()
                    && field.left() - l.right() < 16.0
                    && (l.center().y - field.center().y).abs() < 2.5
            });
            assert!(beside, "{width}: no name beside the field at {field}");
        }
        let place = |r: &Rig, text: &str| {
            let node = r.h.query_all_by_label_contains(text).last();
            node.unwrap_or_else(|| panic!("{text}: {:?}", texts(&r.h))).rect()
        };
        let rows = |r: &Rig| place(r, "Local connections").min.y - place(r, "Gateway MAC").min.y;
        let all = rows(&r);
        // the last row is inside the card, which ends 13 points below the table
        let last = place(&r, "198.51.100.0/24").max.y;
        let gap = place(&r, "Local connections").min.y - last;
        assert!((20.0..60.0).contains(&gap), "{width}: {gap} between the last route and the next heading");
        r.type_into("Filter", "198.51.100.0/24");
        let one = rows(&r);
        // the pitch of the rows is 24 points
        let gone = (all - one) / 24.0;
        assert!(gone >= 1.0 && (gone - gone.round()).abs() < 0.05, "{width}: {all} with every route, {one} with one");
    }
}

#[test]
fn the_connection_filters_and_text_search_work() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    assert!(has(&r.h, "demo-browser (4242)"), "{:?}", texts(&r.h));
    r.click_button("Listening");
    assert!(!has(&r.h, "demo-browser (4242)"), "an established connection is hidden by the Listening filter");
    r.click_button("All");
    assert!(has(&r.h, "demo-browser (4242)"));
}

#[test]
fn clicking_a_column_header_sorts_and_flips() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    // the position of two destination cells in the accessibility tree follows the table order
    let order = |h: &Harness<'static, Host>| {
        let t = texts(h);
        let a = t.iter().position(|s| s == "default").expect("default route");
        let b = t.iter().position(|s| s == "198.51.100.0/24").expect("docker route");
        a < b
    };
    r.h.query_all_by_label_contains("Destination").last().expect("the Destination header").click();
    r.h.run_steps(3);
    let first = order(&r.h);
    r.h.query_all_by_label_contains("Destination").last().expect("the Destination header").click();
    r.h.run_steps(3);
    assert_ne!(first, order(&r.h), "a second click reverses the order");
}

#[test]
fn an_invalid_destination_disables_the_button_and_says_why() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.type_into("Destination", "ftp://nope");
    assert!(has(&r.h, "This destination cannot be used"), "{:?}", texts(&r.h));
    let b = r.h.get_by_role_and_label(Role::Button, "Run guided test\u{2026}");
    assert!(b.accesskit_node().is_disabled(), "the run button is disabled for an unusable destination");
    b.click();
    r.h.run_steps(3);
    assert!(!r.h.state().state.confirm.is_open());
    assert!(r.h.state().view.calls().iter().all(|c| !c.starts_with("guided")));
}

#[test]
fn the_guided_test_asks_naming_the_targets_then_runs_exactly_that() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.type_into("Destination", "https://probe.example/path");
    r.click_button("Run guided test\u{2026}");
    assert!(r.h.state().state.confirm.is_open(), "nothing runs without a confirmation");
    assert!(r.h.state().view.calls().iter().all(|c| !c.starts_with("guided")), "nothing was probed yet");
    let summary = r.h.state().state.confirm.pending().expect("pending").summary.clone();
    assert!(summary.contains("probe.example"), "{summary}");
    assert!(summary.contains("192.0.2.1"), "the gateway is named: {summary}");
    r.click_button("Start test");
    r.until("the guided result", |h| has(h, "Problems detected") && !h.state().view.calls().is_empty());
    let calls = r.h.state().view.calls();
    assert!(calls.iter().any(|c| c == "guided destination=https://probe.example/path secs=20"), "{calls:?}");
    // the finished result went through the shared path: its records reached the recorder and the finished list
    let rec = Arc::clone(&r.rec);
    r.until("the recorded result", move |_| {
        let c = rec.calls();
        c.iter().any(|c| c == "test_record: TestStarted") && c.iter().any(|c| c == "test_record: TestFinished")
    });
    // nobody was recording: the page says so instead of claiming the timeline got the result
    r.until("the honest line", |h| has(h, "Not recorded: the recorder is not recording"));
    assert!(!has(&r.h, "sent to the recording"), "{:?}", texts(&r.h));
    assert!(
        r.h.state().services.tests.finished().any(|f| f.spec.kind == hypsicare_core::TestKind::NetGuided),
        "the result is in the shared finished list (Results, badges)"
    );
}

fn recording_status() -> RecorderStatus {
    RecorderStatus::Recording {
        session: hypsicare_core::SessionId::new(NOW_MS - 1000, 1),
        started_ms: NOW_MS - 1000,
        bytes: hypsicare_core::Reading::Value(10),
        last_saved_ms: None,
    }
}

#[test]
fn a_result_is_called_recorded_only_when_a_recording_took_the_records() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.start_recording();
    r.ready();
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("the recorded line", |h| has(h, "recorded in the recording's timeline"));
    assert!(!has(&r.h, "Not recorded"));
}

#[test]
fn records_the_recorder_refused_are_reported_not_hidden() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.start_recording();
    r.ready();
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("a result", |h| has(h, "Connection stages"));
    r.rec.set_forward(
        hypsicare_app::services::recorder::ForwardStats { queued: 3, sent: 1, failed: 2, dropped: 0 },
        Some("the recorder refused the request: not recording".into()),
    );
    r.until("the refusal", |h| has(h, "The recorder refused 2 test records:"));
}

#[test]
fn a_network_test_is_on_the_shared_runner_listed_stoppable_and_recorded_from_its_start() {
    let mut r = rig(NetworkView::demo_with_delay(NOW_MS, Duration::from_secs(30)));
    r.start_recording();
    r.ready();
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("the run in the runner's list", |h| {
        h.state().services.tests.running().iter().any(|t| t.kind == hypsicare_core::TestKind::NetGuided)
    });
    assert!(
        r.h.state().services.tests.running().iter().any(|t| t.kind == hypsicare_core::TestKind::NetGuided),
        "the chip lists it"
    );
    let rec = Arc::clone(&r.rec);
    r.until("TestStarted at the start", move |_| rec.calls().iter().any(|c| c == "test_record: TestStarted"));
    assert!(
        !r.rec.calls().iter().any(|c| c == "test_record: TestFinished"),
        "the start was recorded while the test still runs"
    );
    // the user is on another view; Stop all (Ctrl+.) still reaches the test
    r.h.state_mut().view_visible = false;
    r.h.state_mut().services.tests.stop_all();
    let rec = Arc::clone(&r.rec);
    r.until("the cancellation", move |h| {
        h.state().view.calls().iter().any(|c| c == "guided cancelled")
            && rec.calls().iter().any(|c| c == "test_record: TestFinished")
    });
    // adopted and recorded with no view to collect it
    assert!(
        r.h.state().services.tests.finished().any(|f| f.spec.kind == hypsicare_core::TestKind::NetGuided),
        "the stopped run is in the finished list"
    );
    assert!(
        r.h.state().services.tests.running().iter().all(|t| t.kind != hypsicare_core::TestKind::NetGuided),
        "no network test is left running"
    );
}

#[test]
fn a_test_that_finishes_while_another_view_is_shown_is_adopted_and_recorded() {
    let mut r = rig(NetworkView::demo_with_delay(NOW_MS, Duration::from_millis(400)));
    r.start_recording();
    r.ready();
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("the run", |h| {
        h.state().services.tests.running().iter().any(|t| t.kind == hypsicare_core::TestKind::NetGuided)
    });
    r.h.state_mut().view_visible = false;
    let rec = Arc::clone(&r.rec);
    r.until("the result without the view", move |h| {
        h.state().services.tests.finished().any(|f| f.spec.kind == hypsicare_core::TestKind::NetGuided)
            && rec.calls().iter().any(|c| c == "test_record: TestFinished")
    });
    // back on the view: the report is there
    r.h.state_mut().view_visible = true;
    r.until("the report", |h| has(h, "Connection stages"));
}

#[test]
fn cancelling_the_confirmation_runs_nothing() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.click_button("Run guided test\u{2026}");
    assert!(r.h.state().state.confirm.is_open());
    r.click_button("Cancel");
    r.h.run_steps(4);
    assert!(!r.h.state().state.confirm.is_open());
    assert!(r.h.state().view.calls().iter().all(|c| !c.starts_with("guided")), "{:?}", r.h.state().view.calls());
}

#[test]
fn a_test_without_a_destination_says_that_nothing_outside_is_contacted() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.click_button("Run guided test\u{2026}");
    let summary = r.h.state().state.confirm.pending().expect("pending").summary.clone();
    assert!(summary.contains("nothing outside your own gateway"), "{summary}");
    r.click_button("Start test");
    r.until("a run", |h| h.state().view.calls().iter().any(|c| c.starts_with("guided")));
    assert!(r.h.state().view.calls().iter().any(|c| c == "guided destination=none secs=20"));
}

#[test]
fn an_unresolvable_destination_is_reported_as_a_name_problem() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.type_into("Destination", "http://nothing.invalid/");
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("a finished run", |h| {
        h.state().view.calls().iter().any(|c| c.contains("nothing.invalid")) && has(h, "Connection stages")
    });
    let all = texts(&r.h).join("\n");
    assert!(!all.contains("Loss starts at the gateway"), "a failing name is not a gateway outage:\n{all}");
}

#[test]
fn a_running_test_can_be_stopped() {
    let mut r = rig(NetworkView::demo_with_delay(NOW_MS, Duration::from_secs(30)));
    r.ready();
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("the Stop button", |h| h.query_by_role_and_label(Role::Button, "Stop").is_some());
    r.click_button("Stop");
    r.until("the cancellation", |h| h.state().view.calls().iter().any(|c| c == "guided cancelled"));
}

#[test]
fn the_throughput_test_names_its_endpoints_and_contacts_nothing_by_default() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    assert!(has(&r.h, "Nothing is contacted by default"));
    let b = r.h.get_by_role_and_label(Role::Button, "Run throughput test\u{2026}");
    assert!(b.accesskit_node().is_disabled(), "no endpoint, no test");
    r.type_into("Download URL", "https://speed.example/big");
    r.click_button("Run throughput test\u{2026}");
    let summary = r.h.state().state.confirm.pending().expect("pending").summary.clone();
    assert!(summary.contains("speed.example"), "{summary}");
    assert!(r.h.state().view.calls().iter().all(|c| !c.starts_with("throughput")));
    r.click_button("Start throughput test");
    r.until("the throughput result", |h| has(h, "Responsiveness under load"));
    let calls = r.h.state().view.calls();
    assert!(calls.iter().any(|c| c.starts_with("throughput download=https://speed.example/big")), "{calls:?}");
}

#[test]
fn a_download_cut_short_by_the_server_is_reported_as_such() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.type_into("Download URL", "https://cut.example/big");
    r.click_button("Run throughput test\u{2026}");
    r.click_button("Start throughput test");
    r.until("the cut result", |h| has(h, "closed"));
}

#[test]
fn an_unreadable_network_state_is_explained_and_the_tests_stay_available() {
    let mut r = rig(NetworkView::demo_unreadable(NOW_MS));
    r.until("the error", |h| has(h, "could not be read"));
    assert!(has(&r.h, "Guided test"));
    assert!(r.h.query_by_role_and_label(Role::Button, "Run guided test\u{2026}").is_some());
}

#[test]
fn text_inputs_have_accessible_names() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    for name in ["Destination", "Download URL", "Upload URL", "Filter"] {
        assert!(
            r.h.query_all_by_role_and_label(Role::TextInput, name).next().is_some(),
            "no text input named `{name}`"
        );
    }
}

#[test]
fn a_healthy_destination_gives_a_calm_conclusion_without_problems() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    r.type_into("Destination", "https://healthy.example/");
    r.click_button("Run guided test\u{2026}");
    r.click_button("Start test");
    r.until("the healthy result", |h| has(h, "No errors detected"));
    assert!(!has(&r.h, "Problems detected"), "{:?}", texts(&r.h));
    assert!(!has(&r.h, "Loss starts at the gateway"));
}

#[test]
fn hostile_destination_text_never_panics() {
    let mut r = rig(NetworkView::demo(NOW_MS));
    r.ready();
    for s in ["\u{202e}evil", "http://[::1", "http://a b/", &"x".repeat(5000), "\u{0}\u{1}\u{7f}", "https://u:p@h/"] {
        r.type_into("Destination", s);
        r.h.run_steps(2);
    }
    assert!(r.h.query_by_role_and_label(Role::Button, "Run guided test\u{2026}").is_some());
}
