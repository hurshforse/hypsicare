//! The Export view, headless: the selection collected in the shell decides what is exported, the preview is
//! a real dry run whose file list is the file list written, unsafe destinations are refused with the exact
//! reason, a cancelled export leaves nothing behind, redaction is on by default and needs a confirmation to
//! switch off, and demo mode shows every state without writing. Everything lives under temporary directories.
#![allow(clippy::unwrap_used, missing_docs)]

mod view_investigate_support;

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
    assert!(has_part(&h, "1 session(s), 2 event(s)"), "the preview counts the picked events only: {:?}", texts(&h));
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
        assert!(texts(&h).iter().filter(|t| **t == format_bytes(len as f64)).count() >= 2, "size of {f}");
    }
    assert!(has_part(&h, &format!("Files to be written ({})", files.len())));
    assert!(has_part(&h, &format!("{} file(s), ", files.len())), "{:?}", texts(&h));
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
    assert!(has_part(&h, "2 event(s), 1 metric series"), "{:?}", texts(&h));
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
    for (name, theme) in
        [("dark", hypsicare_app::theme::Theme::dark()), ("light", hypsicare_app::theme::Theme::light())]
    {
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
