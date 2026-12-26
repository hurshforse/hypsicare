//! The Export view, headless: the selection collected in the shell decides what is exported, the preview is
//! a real dry run whose file list is the file list written, unsafe destinations are refused with the exact
//! reason, a cancelled export leaves nothing behind, redaction is on by default and needs a confirmation to
//! switch off, and demo mode shows every state without writing. Everything lives under temporary directories.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;
mod view_investigate_support;
mod view_sweep_support;

use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::state::ExportEntry;
use hypsicare_app::units::format_bytes;
use hypsicare_app::views::ExportView;
use hypsicare_core::{
    EndReason, EventFilter, EventOrigin, EventSource, MetricId, SessionId, Severity, TimeRange, Unit,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use view_investigate_support::*;

const SIZE: (f32, f32) = (1280.0, 3400.0);
type H = egui_kittest::Harness<'static, Rig<ExportView>>;

const ALPHA: &str = "MARKER-ALPHA-001";
const BRAVO: &str = "MARKER-BRAVO-002";
const CHARLIE: &str = "MARKER-CHARLIE-003";
const DELTA: &str = "MARKER-DELTA-004";
const PLANTED_IP: &str = "192.168.7.44";

struct World {
    session: SessionId,
    locators: [String; 4],
}

/// One finished recording with four warnings (one per minute, each carrying a marker) and a metric.
fn recording(home: &Home) -> World {
    let store = home.store();
    let mut r = Rec::start(&store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 10 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 25.0)]);
    let mut loc = Vec::new();
    for (i, m) in [ALPHA, BRAVO, CHARLIE, DELTA].iter().enumerate() {
        let msg = if i == 0 { format!("{m} peer {PLANTED_IP} dropped") } else { format!("{m} something happened") };
        loc.push(r.event(T0 + (i as i64 + 1) * MIN, Severity::Warning, EventSource::Journal, &msg, &[]));
    }
    let session = r.finish(EndReason::CleanStop);
    World { session, locators: [loc[0].clone(), loc[1].clone(), loc[2].clone(), loc[3].clone()] }
}

fn origin(loc: &str) -> EventOrigin {
    EventOrigin::new("journal", loc)
}

fn view_to(dest: &Path) -> ExportView {
    ExportView::with_debounce(Duration::from_millis(20)).with_destination(dest.to_string_lossy())
}

fn rig_with_selection(home: &Home, v: ExportView, setup: impl FnOnce(&mut Rig<ExportView>)) -> H {
    let mut h = rig(v, home, false, SIZE);
    setup(h.state_mut());
    h.state_mut().reshow();
    h
}

fn click_button(h: &mut H, label: &str) {
    h.get_by_role_and_label(Role::Button, label).click();
    steps(h, 3);
}

/// The preview of the current choices is on screen: a stale one from before the choices changed stays visible
/// while the new dry run works, marked "updating", and is not the answer yet.
fn preview_ready(h: &H) -> bool {
    has_part(h, "Files to be written (") && !has_part(h, "updating")
}

/// The files written, relative to `dir`, without the marker file.
fn written(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                walk(base, &p, out);
            } else {
                out.push(p.strip_prefix(base).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut v = Vec::new();
    walk(dir, dir, &mut v);
    v.retain(|f| f != hypsicare_report::MARKER_FILE);
    v.sort();
    v
}

fn all_text(dir: &Path) -> String {
    written(dir).iter().map(|f| std::fs::read_to_string(dir.join(f)).unwrap()).collect::<Vec<_>>().join("\n")
}

fn dest_in(home: &Home, name: &str) -> PathBuf {
    let outside = home.dir.path().join("out");
    std::fs::create_dir_all(&outside).unwrap();
    outside.join(name)
}

fn count(h: &H, text: &str) -> usize {
    texts(h).iter().filter(|t| *t == text).count()
}

/// The hand-off of an incident picks entries by hand; one click widens it to the recording, and the incident
/// report is then really written.
#[test]
fn a_narrowed_export_can_be_widened_to_include_the_incident_report() {
    let home = Home::new();
    let w = recording(&home);
    let dest = dest_in(&home, "widened");
    let mut h = rig_with_selection(&home, view_to(&dest), |r| {
        r.state.export.add(ExportEntry::Session(w.session.clone()));
        r.state.export.add(ExportEntry::Event(origin(&w.locators[0])));
        // what the Incident hand-off and the Timeline leave behind, each of which would narrow the export again
        let range = TimeRange::new(T0 + 30 * SEC, T0 + 150 * SEC);
        r.state.export.range = Some(range);
        r.state.export.event_filter = Some(EventFilter { min_severity: Some(Severity::Error), ..EventFilter::any() });
        r.state.export.filters.push("errors only".into());
        r.state.time_selection = Some(range);
    });
    assert!(pump(&mut h, preview_ready), "{:?}", texts(&h));
    assert!(has_part(&h, "Hand-picked entries narrow the export"));
    click_button(&mut h, "Export the whole recording, with these reports");
    assert!(!has_part(&h, "Hand-picked entries narrow the export"));
    let s = &h.state().state;
    assert!(s.export.range.is_none() && s.export.event_filter.is_none() && s.export.filters.is_empty());
    assert!(s.time_selection.is_none());
    assert!(pump(&mut h, |h| preview_ready(h) && !has_part(h, "picked by hand")), "{:?}", texts(&h));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    // one file or a folder of files: the report's heading is in what was written
    let text = all_text(&dest);
    assert!(
        text.contains("incident reports: 1"),
        "no incident report in what was written:\n{}",
        &text[..text.len().min(3000)]
    );
}

/// With no recording in the selection (only an event picked in Events), the button still widens to the one
/// recording the card names, never to everything retained; and the reports it names are included.
#[test]
fn widening_a_selection_that_names_no_recording_stays_on_the_one_the_card_names() {
    let home = Home::new();
    let w = recording(&home);
    let store = home.store();
    let mut other = Rec::start(&store, 2, T0 - 100 * MIN, 'b');
    other.event(T0 - 99 * MIN, Severity::Warning, EventSource::Journal, "MARKER-OTHER-005", &[]);
    other.finish(EndReason::CleanStop);
    let dest = dest_in(&home, "one");
    let mut h = rig_with_selection(&home, view_to(&dest), |_| {});
    assert!(pump(&mut h, preview_ready), "{:?}", texts(&h));
    // the user had unticked the reports before; the button names them, so it ticks them again
    for label in ["Include the incident report", "Include the previous-run analysis"] {
        h.get_by_role_and_label(Role::CheckBox, label).click();
        steps(&mut h, 3);
    }
    h.state_mut().state.export.add(ExportEntry::Event(origin(&w.locators[0])));
    h.state_mut().reshow();
    steps(&mut h, 3);
    assert!(pump(&mut h, |h| preview_ready(h) && has_part(h, "Hand-picked entries")), "{:?}", texts(&h));
    let named = texts(&h).into_iter().find(|t| t.starts_with("Session ")).expect("the card names a recording");
    let id = SessionId(named.trim_start_matches("Session ").to_string());

    click_button(&mut h, "Export the whole recording, with these reports");
    assert_eq!(h.state().state.export.entries, vec![ExportEntry::Session(id.clone())], "{named}");
    assert!(!has_part(&h, "Nothing is selected."), "{:?}", texts(&h));
    assert!(pump(&mut h, |h| preview_ready(h) && has_part(h, "1 session,")), "{:?}", texts(&h));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    let text = all_text(&dest);
    assert_eq!(text.contains("MARKER-OTHER-005"), id != w.session, "one recording only: {named}");
    assert_eq!(text.contains(BRAVO), id == w.session, "the whole of it: {named}");
    assert!(text.contains("incident reports: 1"), "no incident report");
}

#[test]
fn a_selected_export_holds_exactly_the_picked_events_and_the_preview_is_what_is_written() {
    let home = Home::new();
    let w = recording(&home);
    let dest = dest_in(&home, "picked");
    let mut h = rig_with_selection(&home, view_to(&dest), |r| {
        r.state.export.add(ExportEntry::Session(w.session.clone()));
        r.state.export.add(ExportEntry::Event(origin(&w.locators[0])));
        r.state.export.add(ExportEntry::Event(origin(&w.locators[2])));
    });
    assert!(pump(&mut h, preview_ready), "{:?}", texts(&h));
    assert!(has(&h, "Selected"));
    assert!(has_part(&h, "3 collected entries"), "{:?}", texts(&h));
    assert!(has_part(&h, "Events: 2 picked by hand"), "{:?}", texts(&h));
    assert!(has_part(&h, "1 session, 2 events"), "the preview counts the picked events only: {:?}", texts(&h));
    assert!(has_part(&h, "Hand-picked entries narrow the export"));
    assert!(!dest.exists(), "previewing writes nothing");

    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));

    let files = written(&dest);
    assert!(!files.is_empty());
    let text = all_text(&dest);
    for m in [ALPHA, CHARLIE] {
        assert!(text.contains(m), "{m} is in the export");
    }
    for m in [BRAVO, DELTA] {
        assert!(!text.contains(m), "{m} was not selected");
    }
    assert!(!text.contains(PLANTED_IP), "the planted address is redacted by default");

    // the preview is the export: the same paths, the same sizes, and the same count
    for f in &files {
        assert_eq!(count(&h, f), 4, "{f} is listed once in the preview and once in the result: {:?}", texts(&h));
        let len = std::fs::metadata(dest.join(f)).unwrap().len();
        assert!(texts(&h).iter().filter(|t| t.trim_start() == format_bytes(len as f64)).count() >= 2, "size of {f}");
    }
    assert!(has_part(&h, &format!("Files to be written ({})", files.len())));
    assert!(has_part(&h, &format!("in {} file", files.len())), "{:?}", texts(&h));
}

#[test]
fn the_timeline_brush_and_filter_decide_the_events_of_a_selected_export() {
    let home = Home::new();
    let w = recording(&home);
    let dest = dest_in(&home, "brushed");
    let range = TimeRange::new(T0 + 30 * SEC, T0 + 150 * SEC);
    let mut h = rig_with_selection(&home, view_to(&dest), |r| {
        r.state.selected_session = Some(w.session.clone());
        r.state.export.range = Some(range);
        r.state.export.add(ExportEntry::Metric { metric: MetricId::new("cpu.total.util"), range });
        r.state.export.event_filter = Some(EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::any() });
    });
    assert!(pump(&mut h, preview_ready), "{:?}", texts(&h));
    assert!(has_part(&h, "Events: warning or worse"), "{:?}", texts(&h));
    assert!(has_part(&h, "2 events, 1 metric series"), "{:?}", texts(&h));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    let text = all_text(&dest);
    assert!(text.contains(ALPHA) && text.contains(BRAVO));
    assert!(!text.contains(CHARLIE) && !text.contains(DELTA), "outside the brushed range");
}

#[test]
fn everything_retained_exports_every_event_and_without_a_selection_the_selected_card_is_off() {
    let home = Home::new();
    let _ = recording(&home);
    let dest = dest_in(&home, "all");
    let mut h = rig(view_to(&dest), &home, false, SIZE);
    assert!(pump(&mut h, preview_ready), "{:?}", texts(&h));
    assert!(has_part(&h, "Nothing is selected."), "{:?}", texts(&h));
    assert!(has_part(&h, "1 stored recording"));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    let text = all_text(&dest);
    for m in [ALPHA, BRAVO, CHARLIE, DELTA] {
        assert!(text.contains(m), "{m}");
    }
    let first_line = text.lines().find(|l| l.contains("MARKER-ALPHA")).unwrap_or("");
    assert!(!text.contains(PLANTED_IP) && first_line.contains("peer") && !first_line.contains("192."), "{first_line}");
}

#[test]
fn switching_redaction_off_asks_first_and_then_writes_identifiers_as_recorded() {
    let home = Home::new();
    let _ = recording(&home);
    let dest = dest_in(&home, "raw");
    let mut h = rig(view_to(&dest), &home, false, SIZE);
    assert!(pump(&mut h, preview_ready));
    h.get_by_label("Redact identifiers (recommended)").click();
    steps(&mut h, 3);
    assert!(pump(&mut h, |h| has(h, "Redactions: OFF")), "{:?}", texts(&h));
    assert!(has_part(&h, "Redaction is OFF: identifiers are written exactly as recorded."));
    click_button(&mut h, "Export");
    assert_eq!(h.state().state.confirm.pending().map(|p| p.id.as_str()), Some("export-unredacted"));
    assert!(!dest.exists(), "nothing is written before the answer");
    h.state_mut().state.confirm.confirm();
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    assert!(all_text(&dest).contains(PLANTED_IP));
}

#[test]
fn an_unsafe_destination_is_refused_with_the_exact_reason_and_nothing_is_written() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let _ = recording(&home);
    // a folder other users can write to
    let loose = dest_in(&home, "loose");
    std::fs::create_dir_all(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut h = rig(view_to(&loose), &home, false, SIZE);
    assert!(pump(&mut h, preview_ready));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Export failed")), "{:?}", texts(&h));
    assert!(has_part(&h, "unsafe destination"), "{:?}", texts(&h));
    assert!(has_part(&h, "Nothing was written."));
    assert!(written(&loose).is_empty());

    // a folder that holds somebody else's files
    let full = dest_in(&home, "full");
    std::fs::create_dir_all(&full).unwrap();
    std::fs::write(full.join("notes.txt"), "mine").unwrap();
    let mut h = rig(view_to(&full), &home, false, SIZE);
    assert!(pump(&mut h, preview_ready));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Export failed")), "{:?}", texts(&h));
    assert!(has_part(&h, "is not empty and is not a previous Hypsicare export"), "{:?}", texts(&h));
    assert_eq!(std::fs::read_to_string(full.join("notes.txt")).unwrap(), "mine");
    assert_eq!(std::fs::read_dir(&full).unwrap().count(), 1, "the foreign folder is untouched");

    // a path that is a file
    let file = dest_in(&home, "afile");
    std::fs::write(&file, "x").unwrap();
    let mut h = rig(view_to(&file), &home, false, SIZE);
    assert!(pump(&mut h, preview_ready));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Export failed")), "{:?}", texts(&h));
    assert!(has_part(&h, "is not a directory"), "{:?}", texts(&h));
}

#[test]
fn a_destination_that_is_not_a_full_path_is_caught_before_anything_runs() {
    let home = Home::new();
    let _ = recording(&home);
    let mut h =
        rig(ExportView::with_debounce(Duration::from_millis(20)).with_destination("relative/dir"), &home, false, SIZE);
    assert!(pump(&mut h, preview_ready));
    assert!(has(&h, "Use a full path starting with /."), "{:?}", texts(&h));
    let export = h.get_by_role_and_label(Role::Button, "Export");
    assert!(export.accesskit_node().is_disabled(), "Export is off while the destination is invalid");
    assert!(has(&h, "Fix the destination first."));
}

#[test]
fn cancelling_a_running_export_leaves_nothing_behind() {
    let home = Home::new();
    let _ = recording(&home);
    // a destination below folders that do not exist yet: the cleanup must take them away again
    let dest = dest_in(&home, "never").join("a").join("b");
    let gate = Arc::new(AtomicBool::new(false));
    let v = view_to(&dest).holding_exports_until(gate.clone());
    let mut h = rig(v, &home, false, SIZE);
    assert!(pump(&mut h, preview_ready));
    let before: Vec<_> = std::fs::read_dir(home.dir.path().join("out")).unwrap().map(|e| e.unwrap().path()).collect();
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Cancel")), "{:?}", texts(&h));
    assert!(has_part(&h, "Exporting:"));
    click_button(&mut h, "Cancel");
    assert!(pump(&mut h, |h| has(h, "Export cancelled")), "{:?}", texts(&h));
    assert!(has_part(&h, "Nothing was written"));
    assert!(!dest.exists(), "the folder the export would have created is gone");
    assert!(!dest.parent().unwrap().exists());
    let after: Vec<_> = std::fs::read_dir(home.dir.path().join("out")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(before, after);
    assert!(!gate.load(Ordering::SeqCst));
}

#[test]
fn the_layout_option_changes_the_files_and_the_preview_follows() {
    let home = Home::new();
    let _ = recording(&home);
    let dest = dest_in(&home, "folder");
    let mut h = rig(view_to(&dest), &home, false, SIZE);
    assert!(pump(&mut h, |h| preview_ready(h) && has_part(h, "one Markdown file")), "{:?}", texts(&h));
    h.get_by_role_and_label(Role::ComboBox, "Layout").click();
    steps(&mut h, 3);
    h.get_by_label("Folder of files").click();
    assert!(pump(&mut h, |h| has_part(h, "a folder of Markdown files")), "{:?}", texts(&h));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    let files = written(&dest);
    assert!(files.len() > 1, "{files:?}");
    assert!(has_part(&h, &format!("Files to be written ({})", files.len())), "{:?}", texts(&h));
    assert!(files.contains(&"index.md".to_string()), "{files:?}");
}

#[test]
fn demo_mode_renders_the_preview_and_a_simulated_result_without_writing() {
    let home = Home::new();
    let dest = dest_in(&home, "demo");
    let mut h = rig(view_to(&dest), &home, true, SIZE);
    assert!(pump(&mut h, preview_ready), "{:?}", texts(&h));
    assert!(has_part(&h, "Demo data: "));
    assert!(has_part(&h, "Missing data ("));
    assert!(has_part(&h, "Redactions ("), "{:?}", texts(&h));
    assert!(has_part(&h, "Demo data: Export only simulates the run; no file is written."));
    click_button(&mut h, "Export");
    assert!(pump(&mut h, |h| has(h, "Exported")), "{:?}", texts(&h));
    assert!(has_part(&h, "Demo data: no file was written."));
    assert!(!dest.exists(), "demo never writes");
}

/// Renders a finished export to PNGs for the look-and-fix rounds. Run on purpose:
/// `cargo test -p hypsicare-app --test view_export shots -- --ignored` with no display.
#[test]
#[ignore = "writes screenshots under target/ui-shots; run on purpose"]
fn shots() {
    for (name, theme) in [
        ("dark", hypsicare_app::theme::Theme::dark()),
        ("light", hypsicare_app::theme::Theme::light()),
        ("black", hypsicare_app::theme::Theme::black()),
    ] {
        let home = Home::new();
        let w = recording(&home);
        let dest = dest_in(&home, "shot");
        let mut h = rig_full(view_to(&dest), &home, false, (1280.0, 1700.0), true, true);
        h.state_mut().state.theme = theme;
        h.state_mut().state.export.add(ExportEntry::Session(w.session.clone()));
        h.state_mut().state.export.add(ExportEntry::Event(origin(&w.locators[0])));
        h.state_mut().reshow();
        assert!(pump(&mut h, preview_ready));
        click_button(&mut h, "Export");
        assert!(pump(&mut h, |h| has(h, "Exported")));
        let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-shots");
        std::fs::create_dir_all(&out).expect("dir");
        h.render().expect("render").save(out.join(format!("export-result-{name}.png"))).expect("save");
    }
}

/// The application in demo mode on this view, with something collected so that both choices are offered.
fn demo_app(render: bool) -> (view_sweep_support::H, common::Home) {
    let home = common::Home::new(true);
    let (mut init, _) = common::demo_init(&home);
    init.view = Some(hypsicare_app::nav::ViewId::Export);
    init.scale = Some(hypsicare_app::theme::UiScale::Percent(100));
    let mut h = if render { view_sweep_support::picture_app(init) } else { common::settled(init) };
    // two of the demo's recordings, so that the choice between them is offered
    let state = &mut h.state_mut().app.as_mut().expect("app").state;
    for (start, n) in [(common::NOW_MS - 5_025_000, 0xFACE), (common::NOW_MS - 180 * MIN, 0xD370)] {
        state.export.add(ExportEntry::Session(SessionId::new(start, n)));
    }
    state.export.add(ExportEntry::Event(origin("demo-1")));
    wait(&mut h);
    (h, home)
}

fn wait(h: &mut view_sweep_support::H) {
    for _ in 0..30 {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn type_destination(h: &mut view_sweep_support::H, text: &str) {
    view_sweep_support::resize(h, (1280.0, 3000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    h.get_by_role_and_label(Role::TextInput, "Destination folder").focus();
    h.run_steps(1);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run_steps(1);
    h.get_by_role_and_label(Role::TextInput, "Destination folder").type_text(text);
    wait(h);
}

/// The states the shared size sweep does not reach: the folder chooser, a long destination, a finished export.
fn states(h: &mut view_sweep_support::H, mut look: impl FnMut(&mut view_sweep_support::H, &str)) {
    let go = |h: &mut view_sweep_support::H, label: &str| {
        view_sweep_support::resize(h, (1280.0, 3000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
        // the navigation rail has an "Export" too: the view's button is the one furthest right
        h.query_all_by_role_and_label(Role::Button, label)
            .max_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
            .expect("the button")
            .click();
        wait(h);
    };
    look(h, "start");
    view_sweep_support::resize(h, (1280.0, 3000.0), 100, hypsicare_app::theme::ThemePreference::Dark);
    h.get_by_role_and_label(Role::RadioButton, "Selected").click();
    wait(h);
    h.get_by_role_and_label(Role::ComboBox, "Recording");
    h.get_by_label_contains("Hand-picked entries narrow the export");
    look(h, "selected");
    // the chooser opens beside the destination: point it at planted folders, not at this machine's own
    let planted = Home::new();
    for name in ["Alpha", &"a-folder-with-a-very-long-name-and-no-spaces-".repeat(4)] {
        std::fs::create_dir(planted.dir.path().join(name)).unwrap();
    }
    type_destination(h, &planted.dir.path().join("out").to_string_lossy());
    go(h, "Choose folder\u{2026}");
    look(h, "chooser");
    go(h, "Cancel");
    type_destination(h, &format!("/tmp/{}/export", "a-very-long-folder-name-without-any-space".repeat(4)));
    go(h, "Export");
    h.get_by_label("Exported");
    look(h, "done");
}

#[test]
fn every_export_state_fits_every_size() {
    let (mut h, _home) = demo_app(false);
    states(&mut h, view_sweep_support::sweep);
}

/// Pictures of the same states:
/// `cargo test -p hypsicare-app --test view_export app_shots -- --ignored`.
#[test]
#[ignore = "writes screenshots under target/ui-shots; run on purpose"]
fn app_shots() {
    let (mut h, _home) = demo_app(true);
    states(&mut h, |h, name| {
        view_sweep_support::picture(h, name, (1280.0, 1600.0));
        view_sweep_support::picture(h, name, (480.0, 1900.0));
        view_sweep_support::picture(h, name, (2560.0, 1440.0));
        if name == "chooser" || name == "start" {
            view_sweep_support::picture(h, name, (480.0, 480.0));
        }
    });
}
