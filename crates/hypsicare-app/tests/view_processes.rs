//! The Processes view, headless: demo data, vocabulary of the data states, search, sort, tree, selection,
//! the side panel, the link to Services, virtualisation and the empty and error states.

mod common;

use common::{Home, NOW_MS};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::{ServiceParts, Services};
use hypsicare_app::state::{AppState, Settings};
use hypsicare_app::theme::ThemeKind;
use hypsicare_app::views::{ProcessesView, View, ViewCtx};
use hypsicare_core::{Missing, SysRoot};
use std::time::Duration;

struct World {
    view: ProcessesView,
    state: AppState,
    services: Services,
    _home: Home,
}

fn world(view: ProcessesView, theme: ThemeKind) -> World {
    let home = Home::new(true);
    let mut settings = Settings::load(&home.paths).settings;
    settings.theme = theme.into();
    let loaded = hypsicare_app::state::LoadedSettings { settings, first_run: false, warning: None };
    let mut state = AppState::new(home.paths.clone(), loaded);
    state.synthetic = true;
    let clock = ManualClock::new(NOW_MS);
    let services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
    let mut w = World { view, state, services, _home: home };
    let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
    w.view.on_show(&mut ctx);
    w
}

fn harness(view: ProcessesView) -> Harness<'static, World> {
    harness_sized(view, (1280.0, 720.0), ThemeKind::Dark)
}

fn harness_sized(view: ProcessesView, size: (f32, f32), theme: ThemeKind) -> Harness<'static, World> {
    let mut h = Harness::builder().with_size(egui::vec2(size.0, size.1)).build_ui_state(
        |ui, w: &mut World| {
            w.state.theme.apply(ui.ctx());
            let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
            w.view.ui(ui, &mut ctx);
        },
        world(view, theme),
    );
    pump(&mut h, |w| w.view.refreshes() > 0);
    h
}

/// Steps until `cond` holds (at most ~5 s), then a few frames more.
fn pump(h: &mut Harness<'static, World>, cond: impl Fn(&World) -> bool) {
    for _ in 0..500 {
        h.step();
        if cond(h.state()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    h.run_steps(3);
}

fn texts(h: &Harness<'static, World>) -> Vec<String> {
    let mut out = Vec::new();
    for n in h.query_all(egui_kittest::kittest::By::new()) {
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

fn has(h: &Harness<'static, World>, s: &str) -> bool {
    texts(h).iter().any(|t| t == s)
}

fn search(h: &mut Harness<'static, World>, text: &str) {
    let node = h.get_by_role(egui::accesskit::Role::TextInput);
    node.focus();
    node.type_text(text);
    h.run_steps(4);
}

fn y_of(h: &Harness<'static, World>, label: &str) -> f32 {
    h.get_by_label(label).rect().min.y
}

fn flat(h: &mut Harness<'static, World>) {
    h.get_by_label("Flat").click();
    h.run_steps(3);
}

#[test]
fn the_demo_table_shows_every_column_of_the_design_and_the_synthetic_marker() {
    let h = harness(ProcessesView::demo());
    for title in ["Name", "PID", "User", "CPU %", "Memory", "GPU %", "VRAM", "Disk I/O", "Service / unit", "Cgroup"] {
        assert!(has(&h, title), "column {title} is missing");
    }
    h.get_by_label("Processes");
    h.get_by_label("demo data");
    assert!(h.state().view.process_count() > 40);
    assert!(h.state().view.is_tree());
    // the tree starts at the root of the demo machine
    h.get_by_label("demo-init");
    h.get_by_label_contains("snapshot 03:00:00 UTC");
}

#[test]
fn unavailable_readings_are_states_never_zero() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-fresh");
    assert_eq!(h.state().view.row_count(), 1);
    // CPU % and disk I/O of a process that was just born: waiting, and no invented numbers
    assert!(texts(&h).iter().filter(|t| *t == "waiting").count() >= 2, "{:?}", texts(&h));
    for bad in ["0.0 %", "0 B/s", "0 B", "n/a", "NaN"] {
        assert!(!has(&h, bad), "{bad:?} must not be shown for a process that has no rates yet");
    }
    // other users' processes: disk I/O needs permission, and the table says so
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-journald");
    assert!(has(&h, "needs permission"));
    assert!(!has(&h, "0 B/s"));
    // a read failure
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-flaky");
    assert!(has(&h, "read failed"));
    // no passwd entry
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-orphan-uid");
    assert!(has(&h, "not present"), "{:?}", texts(&h));
    // no cgroup information
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-legacy");
    assert!(has(&h, "unsupported"));
}

#[test]
fn gpu_columns_show_values_asleep_and_unsupported_honestly() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-game");
    h.get_by_label_contains("2.9 GiB");
    assert!(h.query_all_by_label_contains(" %").count() >= 2, "CPU and GPU percentages are shown");
    // NVML-style: memory known, engine use unsupported
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-render-worker");
    h.get_by_label_contains("1.4 GiB");
    assert!(has(&h, "unsupported"));
    // GPU in runtime suspend
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-browser");
    assert!(has(&h, "asleep"));
}

#[test]
fn a_machine_without_gpu_data_says_why_in_the_gpu_columns() {
    let mut h = harness(ProcessesView::demo_without_gpu(Missing::not_present("GPU")));
    flat(&mut h);
    search(&mut h, "demo-game");
    // no source at all: the two columns are left out, and the reason is said once
    assert!(!has(&h, "GPU %") && !has(&h, "VRAM"), "{:?}", texts(&h));
    h.get_by_label_contains("GPU use per process is not available on this system.");
    // the filter that needs GPU data is disabled
    let cb = h.get_by_label("GPU users only");
    assert!(cb.accesskit_node().is_disabled());
}

#[test]
fn a_column_without_any_source_is_left_out_and_said_once() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-compiler");
    assert!(!has(&h, "Net"), "{:?}", texts(&h));
    h.get_by_label_contains("Network per process is not available on this system.");
    h.get_by_label("demo-compiler").click();
    h.run_steps(4);
    // the side panel spells it out
    h.get_by_label("Network");
    assert!(has(&h, "unsupported"), "{:?}", texts(&h));
}

/// Typing, clearing and switching between tree and flat leave the rows where they were.
#[test]
fn the_table_does_not_move_when_one_types_or_changes_the_mode() {
    for width in [1280.0, 900.0] {
        let mut h = harness_sized(ProcessesView::demo(), (width, 720.0), ThemeKind::Dark);
        let header = |h: &Harness<'static, World>| y_of(h, "Name");
        let top = header(&h);
        flat(&mut h);
        assert_eq!(header(&h), top, "Flat at {width}");
        search(&mut h, "demo");
        assert_eq!(header(&h), top, "typing at {width}");
        h.get_by_label("Clear search").click();
        h.run_steps(3);
        assert_eq!(header(&h), top, "clearing at {width}");
        h.get_by_label("Tree").click();
        h.run_steps(3);
        assert_eq!(header(&h), top, "Tree at {width}");
    }
}

#[test]
fn sorting_by_a_column_reorders_the_flat_list_and_flips() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    // default: CPU, biggest first
    let (a, b, c) = (y_of(&h, "demo-compiler"), y_of(&h, "demo-game"), y_of(&h, "demo-browser"));
    assert!(a < b && b < c, "{a} {b} {c}");
    h.get_by_label("CPU %").click();
    h.run_steps(3);
    // second click: smallest first, so the busiest process leaves the first page
    assert!(!has(&h, "demo-compiler"), "ascending CPU should not start with the busiest process");
    h.get_by_label("CPU %").click();
    h.run_steps(3);
    h.get_by_label("demo-init"); // back to pid order
}

#[test]
fn name_sort_is_alphabetical_and_pid_sort_is_numeric() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    h.get_by_label("PID").click();
    h.run_steps(3);
    let (p1, p2) = (y_of(&h, "demo-init"), y_of(&h, "demo-journald"));
    assert!(p1 < p2);
    h.get_by_label("PID").click();
    h.run_steps(3);
    let first_pid_label = y_of(&h, "6006");
    let second = y_of(&h, "6005");
    assert!(first_pid_label < second, "descending PID puts 6006 above 6005");
}

#[test]
fn search_filters_by_name_user_unit_and_command_line() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    let total = h.state().view.row_count();
    search(&mut h, "demodb");
    let n = h.state().view.row_count();
    assert!(n > 0 && n < total, "{n} of {total}");
    h.get_by_label("demo-database");
    h.get_by_label("Clear search").click();
    h.run_steps(3);
    assert!(h.state().view.row_count() > n);
    search(&mut h, "--scene=forest");
    assert_eq!(h.state().view.row_count(), 1);
    h.get_by_label("demo-render-worker");
}

#[test]
fn a_search_without_hits_offers_to_clear() {
    let mut h = harness(ProcessesView::demo());
    search(&mut h, "zzzz-no-such-process");
    assert_eq!(h.state().view.row_count(), 0);
    h.get_by_label_contains("No processes match");
    h.get_by_label("Clear search and filters").click();
    h.run_steps(3);
    assert!(h.state().view.row_count() > 10);
}

#[test]
fn tree_mode_collapses_and_expands_branches() {
    let mut h = harness(ProcessesView::demo());
    let before = h.state().view.row_count();
    let chevron = h.query_all_by_label("Collapse children").next().expect("a collapsible row");
    chevron.click();
    h.run_steps(3);
    assert!(h.state().view.row_count() < before);
    h.get_by_label("Collapse all").click();
    h.run_steps(3);
    let collapsed = h.state().view.row_count();
    h.get_by_label("Expand all").click();
    h.run_steps(3);
    assert!(h.state().view.row_count() > collapsed);
    assert_eq!(h.state().view.row_count(), before);
    flat(&mut h);
    assert!(!h.state().view.is_tree());
    assert!(h.query_all_by_label("Collapse children").next().is_none());
}

#[test]
fn kernel_threads_are_hidden_by_default_and_can_be_shown() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    let hidden = h.state().view.row_count();
    h.get_by_label("Hide kernel threads").click();
    h.run_steps(3);
    assert!(h.state().view.row_count() > hidden);
    search(&mut h, "kworker");
    h.get_by_label("demo-kworker/0:");
}

#[test]
fn selecting_a_row_opens_the_side_panel_with_command_line_unit_and_events() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-indexer");
    h.get_by_label("demo-indexer").click();
    pump(&mut h, |w| w.view.selected_pid() == Some(2211));
    h.get_by_label("Command line");
    h.get_by_label_contains("/usr/bin/demo-indexer --watch /home/demo/projects");
    // the panel names the unit, and so may the table's column
    assert!(has(&h, "demo-indexer.service"), "{:?}", texts(&h));
    h.get_by_label("Open unit in Services");
    h.get_by_label("Related events");
    pump(&mut h, |_| false);
    h.get_by_label_contains("demo-indexer.service entered failed state");
    h.get_by_label("PID 2211");
}

#[test]
fn open_unit_in_services_navigates_with_the_unit_as_the_target() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-database");
    h.get_by_label("demo-database").click();
    h.run_steps(4);
    h.get_by_label("Open unit in Services").click();
    h.run_steps(3);
    let st = &h.state().state;
    assert_eq!(st.pending_view(), Some(ViewId::Services));
    assert_eq!(st.focus, Some(EvidenceTarget::Unit("demo-database.service".to_string())));
}

#[test]
fn a_scope_unit_is_explained_instead_of_linked() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-game");
    h.get_by_label("demo-game").click();
    h.run_steps(4);
    h.get_by_label_contains("This is a scope, not a service");
    assert!(h.query_all_by_label("Open unit in Services").next().is_none());
}

#[test]
fn the_side_panel_shows_hidden_command_lines_and_kernel_threads_as_states() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-orphan-uid");
    h.get_by_label("demo-orphan-uid").click();
    h.run_steps(4);
    assert!(has(&h, "needs permission"));
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    h.get_by_label("Hide kernel threads").click();
    h.run_steps(2);
    search(&mut h, "kswapd");
    h.get_by_label("demo-kswapd0").click();
    h.run_steps(4);
    h.get_by_label_contains("Kernel thread: it has no command line.");
}

#[test]
fn closing_the_panel_and_selecting_the_parent() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "demo-cc1");
    let node = h.query_all_by_label("demo-cc1").next().expect("a cc1 row");
    node.click();
    h.run_steps(4);
    let pid = h.state().view.selected_pid().expect("selected");
    assert!((4300..4308).contains(&pid));
    h.get_by_label_contains("demo-compiler (4242)").click();
    h.run_steps(4);
    assert_eq!(h.state().view.selected_pid(), Some(4242));
    h.get_by_label("Close").click();
    h.run_steps(3);
    assert_eq!(h.state().view.selected_pid(), None);
}

#[test]
fn untrusted_names_and_command_lines_never_reach_the_screen_raw() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    search(&mut h, "gpj");
    h.get_by_label("evilgpj.exe").click();
    h.run_steps(4);
    for t in texts(&h) {
        assert!(!t.contains('\u{202e}'), "bidi override leaked: {t:?}");
        assert!(!t.chars().any(|c| c.is_control() && c != '\n'), "control character leaked: {t:?}");
    }
    h.get_by_label_contains("--arg=[31mred");
}

#[test]
fn five_thousand_processes_lay_out_only_what_is_visible() {
    let mut h = harness(ProcessesView::demo_with_extra(5000));
    flat(&mut h);
    assert!(h.state().view.process_count() > 5000);
    assert!(h.state().view.row_count() > 5000);
    let rendered = h.state().view.rendered_rows();
    assert!(rendered > 5 && rendered < 60, "laid out {rendered} rows");
    // still true in tree mode
    h.get_by_label("Tree").click();
    h.run_steps(3);
    assert!(h.state().view.rendered_rows() < 60);
}

#[test]
fn the_table_refreshes_on_its_own() {
    let mut h = harness(ProcessesView::demo());
    let first = h.state().view.refreshes();
    // the refresh cadence is about two seconds of UI time; frames advance it
    for _ in 0..120 {
        h.step();
        std::thread::sleep(Duration::from_millis(40));
        if h.state().view.refreshes() > first {
            break;
        }
    }
    assert!(h.state().view.refreshes() > first);
}

#[test]
fn an_empty_process_table_is_said_plainly() {
    let h = harness(ProcessesView::empty());
    h.get_by_label("The system reported no processes.");
    assert_eq!(h.state().view.process_count(), 0);
}

#[test]
fn a_failing_read_shows_the_reason_and_can_be_retried() {
    let mut h = harness_sized_failing();
    h.get_by_label("Could not read the process table");
    assert!(has(&h, "needs permission"));
    h.get_by_label("Try again").click();
    pump(&mut h, |_| false);
    h.get_by_label("Could not read the process table");
}

fn harness_sized_failing() -> Harness<'static, World> {
    let mut h = Harness::builder().with_size(egui::vec2(1280.0, 720.0)).build_ui_state(
        |ui, w: &mut World| {
            w.state.theme.apply(ui.ctx());
            let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
            w.view.ui(ui, &mut ctx);
        },
        world(ProcessesView::failing(Missing::permission_denied("/proc is hidden (hidepid)")), ThemeKind::Dark),
    );
    pump(&mut h, |w| w.view.read_error().is_some());
    h
}

#[test]
fn a_failed_refresh_keeps_the_last_snapshot_and_says_so() {
    let mut h = harness(ProcessesView::failing_after(1, Missing::error("EIO while reading /proc")));
    assert!(h.state().view.process_count() > 40);
    // wait for the second (failing) read
    for _ in 0..300 {
        h.step();
        std::thread::sleep(Duration::from_millis(15));
        if texts(&h).iter().any(|t| t == "refresh failed") {
            break;
        }
    }
    h.get_by_label("refresh failed");
    h.get_by_label_contains("showing the snapshot from 03:00:00 UTC");
    assert!(h.state().view.process_count() > 40, "the table keeps its rows");
    h.get_by_label("demo-init");
}

#[test]
fn a_process_that_ended_keeps_its_last_known_values_with_a_notice() {
    let mut h = harness(ProcessesView::where_process_exits(6005, 1));
    h.state_mut().view.set_paused(true);
    flat(&mut h);
    search(&mut h, "demo-defunct");
    h.get_by_label("demo-defunct").click();
    h.run_steps(4);
    assert!(h.query_all_by_label("process ended \u{2014} last known values").next().is_none());
    h.get_by_label_contains("Empty command line");
    // the next read no longer lists it
    let before = h.state().view.refreshes();
    h.state_mut().view.refresh_now();
    for _ in 0..200 {
        h.step();
        std::thread::sleep(Duration::from_millis(10));
        if h.state().view.refreshes() > before {
            break;
        }
    }
    h.run_steps(3);
    h.get_by_label("process ended \u{2014} last known values");
    h.get_by_label("PID 6005");
    assert_eq!(h.state().view.selected_pid(), Some(6005), "the selection does not jump to another process");
}

#[test]
fn the_view_reads_the_real_proc_without_a_gpu_source() {
    // Read-only: the real /proc, no GPU collector, no tools.
    let mut h = harness(ProcessesView::reading(SysRoot::real()));
    assert!(h.state().view.process_count() > 0);
    let me = std::process::id().to_string();
    flat(&mut h);
    search(&mut h, &me);
    assert!(h.state().view.row_count() >= 1);
    // no GPU source: the columns are left out, and the reason is said instead of showing zeros
    assert!(!has(&h, "GPU %"), "{:?}", texts(&h));
    h.get_by_label_contains("GPU use per process is not available on this system.");
}

#[test]
fn it_renders_in_the_light_theme_and_at_a_small_size() {
    let h = harness_sized(ProcessesView::demo(), (1100.0, 700.0), ThemeKind::Light);
    h.get_by_label("Name");
    h.get_by_label("Processes");
    let h2 = harness_sized(ProcessesView::demo(), (700.0, 500.0), ThemeKind::Dark);
    h2.get_by_label("Name");
    h2.get_by_label("CPU %");
    assert!(h2.query_all_by_label("Cgroup").next().is_none(), "narrow tables drop the right-most columns");
}

#[test]
fn a_narrow_view_shows_details_on_their_own_and_esc_goes_back() {
    let mut h = harness_sized(ProcessesView::demo(), (480.0, 700.0), ThemeKind::Dark);
    // the columns that do not fit are named, and nothing is open before the user chooses
    h.get_by_label_contains("Hidden at this width:");
    assert!(h.query_by_label("Back to the list").is_none());
    h.get_by_label("demo-database").click();
    h.run_steps(5);
    h.get_by_label("Back to the list");
    h.get_by_label("Command line");
    h.key_press(egui::Key::Escape);
    h.run_steps(4);
    assert!(h.query_by_label("Back to the list").is_none());
    h.get_by_label_contains("Show details").click();
    h.run_steps(5);
    h.get_by_label("Close").click();
    h.run_steps(5);
    assert_eq!(h.state().view.selected_pid(), None);
    assert!(h.query_by_label_contains("Show details").is_none());
    h.get_by_label("demo-database");
}

#[test]
fn a_row_chosen_far_down_the_list_stays_in_view_when_the_details_open_beside_it() {
    let mut h = harness(ProcessesView::demo());
    flat(&mut h);
    // by name, the last process of the demo machine is far below the first screen
    h.get_by_label("Name").click();
    h.run_steps(3);
    for _ in 0..80 {
        h.key_press(egui::Key::ArrowDown);
        h.run_steps(1);
    }
    h.run_steps(5);
    let pid = h.state().view.selected_pid().expect("selected");
    h.get_by_label("Close").click();
    h.run_steps(5);
    // the list is where it was; choose a row that is on screen now, low in the window
    let low = h
        .query_all_by_label_contains("demo-")
        .map(|n| {
            let a = n.accesskit_node();
            (n.rect(), a.label().or_else(|| a.value()).unwrap_or_default().to_string())
        })
        .filter(|(r, n)| r.min.x < 200.0 && r.max.y < 700.0 && r.min.y > 450.0 && n.starts_with("demo-"))
        .max_by(|a, b| a.0.min.y.total_cmp(&b.0.min.y));
    let (rect, name) = low.expect("a row low in the window");
    let pos = rect.center();
    h.hover_at(pos);
    h.drag_at(pos);
    h.drop_at(pos);
    h.run_steps(6);
    assert!(h.state().view.selected_pid().is_some(), "{name} (last by keys: {pid})");
    // still on screen, beside the panel (its name is also the panel's heading)
    assert!(
        h.query_all_by_label(&name).any(|n| n.rect().min.x < 600.0 && (100.0..720.0).contains(&n.rect().min.y)),
        "{name} left the screen"
    );
}

#[test]
fn the_arrow_keys_move_the_selection_and_enter_opens_the_details() {
    let mut h = harness_sized(ProcessesView::demo(), (480.0, 700.0), ThemeKind::Dark);
    h.key_press(egui::Key::ArrowDown);
    h.run_steps(3);
    let first = h.state().view.selected_pid().expect("the first row");
    h.key_press(egui::Key::ArrowDown);
    h.run_steps(3);
    assert_ne!(h.state().view.selected_pid(), Some(first));
    h.key_press(egui::Key::ArrowUp);
    h.run_steps(3);
    assert_eq!(h.state().view.selected_pid(), Some(first));
    assert!(h.query_by_label("Back to the list").is_none());
    h.key_press(egui::Key::Enter);
    h.run_steps(5);
    h.get_by_label("Back to the list");
}

/// Renders screenshots of the view (offscreen, software adapter) when `HYPSICARE_SHOT_DIR` is set; used to
/// look at the layout of states the `--screenshot` command cannot reach (no selection, narrow, failing).
#[test]
fn screenshots_of_view_states_when_asked() {
    let Some(dir) = std::env::var_os("HYPSICARE_SHOT_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("shot dir");
    type Build = fn() -> ProcessesView;
    let cases: [(&str, Build, bool); 4] = [
        ("processes-wide-flat", ProcessesView::demo, true),
        ("processes-wide-tree", ProcessesView::demo, false),
        ("processes-empty", ProcessesView::empty, false),
        (
            "processes-failed",
            || ProcessesView::failing(Missing::permission_denied("/proc is hidden (hidepid=2)")),
            false,
        ),
    ];
    for (kind, kind_name) in [(ThemeKind::Dark, "dark"), (ThemeKind::Light, "light"), (ThemeKind::Black, "black")] {
        for (name, build, flat_mode) in &cases {
            let mut h = Harness::builder()
                .with_size(egui::vec2(1090.0, 560.0))
                .wgpu_setup(hypsicare_app::headless::software_setup())
                .build_ui_state(
                    |ui, w: &mut World| {
                        w.state.theme.apply(ui.ctx());
                        let bg = w.state.theme.tokens.bg_window;
                        egui::Frame::new().fill(bg).inner_margin(egui::Margin::symmetric(16, 0)).show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
                            w.view.ui(ui, &mut ctx);
                        });
                    },
                    world(build(), kind),
                );
            pump(&mut h, |w| w.view.refreshes() > 0 || w.view.read_error().is_some());
            if *flat_mode {
                flat(&mut h);
            }
            h.run_steps(4);
            let img = h.render().expect("render");
            img.save(dir.join(format!("{name}-{kind_name}.png"))).expect("save png");
        }
        let mut h = Harness::builder()
            .with_size(egui::vec2(480.0, 700.0))
            .wgpu_setup(hypsicare_app::headless::software_setup())
            .build_ui_state(
                |ui, w: &mut World| {
                    w.state.theme.apply(ui.ctx());
                    let bg = w.state.theme.tokens.bg_window;
                    egui::Frame::new().fill(bg).inner_margin(egui::Margin::symmetric(16, 0)).show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
                        w.view.ui(ui, &mut ctx);
                    });
                },
                world(ProcessesView::demo(), kind),
            );
        pump(&mut h, |w| w.view.refreshes() > 0);
        h.get_by_label("demo-database").click();
        h.run_steps(6);
        let img = h.render().expect("render");
        img.save(dir.join(format!("processes-narrow-details-{kind_name}.png"))).expect("save png");
    }
}
