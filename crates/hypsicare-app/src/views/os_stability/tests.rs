use super::demo::{DemoStability, data, example_result};
use super::*;
use crate::views::services::ui::testkit::{H, NOW_MS, harness, texts, wait};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};

const SIZE: (f32, f32) = (1280.0, 2400.0);

fn loaded(view: OsStabilityView) -> H<OsStabilityView> {
    let mut h = harness(view, SIZE);
    wait(&mut h, "the analysis", |v, _| v.loaded_once && !v.load.is_loading());
    h
}

fn has(h: &H<OsStabilityView>, needle: &str) -> bool {
    texts(h).iter().any(|t| t.contains(needle))
}

#[test]
fn findings_are_grouped_by_novelty_with_counts_and_the_design_names() {
    let h = loaded(OsStabilityView::demo());
    for needle in ["New near an incident (3)", "Repeated (2)", "Routine background (2)", "No history to compare (1)"] {
        assert!(has(&h, needle), "missing group {needle:?}");
    }
    // categories of the design: boot delays, failed units, crashes, kernel warnings, OOM, storage, thermal, GPU
    for cat in ["OOM kill", "Crash", "GPU reset", "Kernel warning", "Failed unit", "Boot delay"] {
        assert!(has(&h, cat), "missing category {cat:?}");
    }
    // confidence is always stated, with the exact words
    for c in ["Verified", "Suspected", "Uncertain"] {
        assert!(has(&h, c), "missing confidence {c:?}");
    }
}

#[test]
fn the_routine_group_starts_collapsed_and_opens_on_click() {
    let mut h = loaded(OsStabilityView::demo());
    assert!(!has(&h, "1 thermal event(s)"));
    h.get_by_label_contains("Routine background").click();
    h.run_steps(4);
    assert!(has(&h, "1 thermal event(s)"));
    assert!(has(&h, "1 storage timeout/I-O error event(s)"));
}

#[test]
fn the_filter_chip_shows_only_the_group_to_look_at_first() {
    let mut h = loaded(OsStabilityView::demo());
    h.get_by_label("Only new near an incident").click();
    h.run_steps(3);
    assert!(has(&h, "New near an incident (3)"));
    assert!(!has(&h, "Repeated (2)"));
    assert!(!has(&h, "Routine background"));
    h.get_by_label("Only new near an incident").click();
    h.run_steps(3);
    assert!(has(&h, "Repeated (2)"));
}

#[test]
fn evidence_links_quote_the_events_and_point_at_them() {
    let h = loaded(OsStabilityView::demo());
    assert!(has(&h, "Out of memory: Killed process 4242 (demo-render)"));
    assert!(h.query_all_by_label_contains("event 1 (evidence link)").count() >= 3);
    assert!(has(&h, "Missing: Memory use over time is only available while the recorder was running."));
    assert!(has(&h, "Next test: RAM test"));
}

#[test]
fn boot_timing_and_pressure_show_values_and_states() {
    let h = loaded(OsStabilityView::demo());
    for needle in ["Boot timing", "45.2 s", "NetworkManager-wait-online.service", "Pressure (5 min average)", "7.1 %"] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    // firmware time and CPU full pressure are not readable here: a state, never 0
    assert!(has(&h, "unsupported"));
    assert!(!has(&h, "0.0 s"));
}

#[test]
fn the_probe_shows_a_seeded_example_with_one_phase_that_could_not_run() {
    let h = loaded(OsStabilityView::demo());
    assert!(has(&h, "Responsiveness probe"));
    assert!(has(&h, "example, synthetic"));
    assert!(has(&h, "No errors detected"));
    assert!(has(&h, "118 us"));
    assert!(has(&h, "Process spawn"));
    assert!(has(&h, "spawn phase skipped"));
    assert!(has(&h, "unsupported"));
}

#[test]
fn running_the_probe_asks_first_and_then_starts_it_through_the_test_service() {
    let mut h = loaded(OsStabilityView::demo());
    h.get_by_role_and_label(Role::Button, "Run probe\u{2026}").click();
    h.run_steps(4);
    assert!(has(&h, "Run the responsiveness probe?"));
    assert!(h.state().1.services.tests.running().iter().all(|r| r.kind != TestKind::OsResponsiveness));
    h.get_by_label("Cancel").click();
    h.run_steps(4);
    assert!(h.state().1.services.tests.running().iter().all(|r| r.kind != TestKind::OsResponsiveness));
    // confirm
    h.get_by_role_and_label(Role::Button, "Run probe\u{2026}").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Run probe").click();
    wait(&mut h, "the test", |_, e| e.services.tests.running().iter().any(|r| r.kind == TestKind::OsResponsiveness));
    // while it runs the button is disabled
    assert!(h.get_by_role_and_label(Role::Button, "Run probe\u{2026}").accesskit_node().is_disabled());
}

/// A provider that cannot run the probe (a build or platform without it).
struct Blocked;

impl StabilityProvider for Blocked {
    fn load(&self, c: &CancelToken) -> Result<StabilityData, Missing> {
        DemoStability::new(NOW_MS).load(c)
    }
    fn probe_blocker(&self) -> Option<String> {
        Some("Could not run: the test engines in this build do not provide the responsiveness probe yet.".into())
    }
    fn is_demo(&self) -> bool {
        false
    }
}

#[test]
fn when_the_engines_do_not_provide_the_probe_the_panel_says_so_and_the_button_is_disabled() {
    let mut h = loaded(OsStabilityView::with_provider(Arc::new(Blocked)));
    assert!(has(&h, "Could not run: the test engines in this build do not provide the responsiveness probe yet."));
    assert!(h.get_by_role_and_label(Role::Button, "Run probe\u{2026}").accesskit_node().is_disabled());
    assert!(!has(&h, "example, synthetic"), "an example is only shown in the demo");
    h.get_by_role_and_label(Role::Button, "Run probe\u{2026}").click();
    h.run_steps(3);
    assert!(!h.state().1.state.confirm.is_open());
    assert!(RealStability.probe_blocker().is_none(), "the real probe runs on the shared runner");
}

#[test]
fn the_rail_badge_is_red_for_a_verified_error_near_an_incident() {
    let h = loaded(OsStabilityView::demo());
    assert_eq!(h.state().1.state.badges.get(&ViewId::OsStability), Some(&Badge::Errors));
    let mut only_routine = data(NOW_MS).report.findings;
    only_routine.retain(|f| f.novelty == Novelty::Routine);
    assert_eq!(badge_for(&only_routine), None);
    let mut suspected = data(NOW_MS).report.findings;
    suspected.retain(|f| f.id.starts_with("stability.gpu-reset"));
    assert_eq!(badge_for(&suspected), Some(Badge::Suspected));
}

#[test]
fn an_unreadable_journal_says_why_instead_of_an_empty_list() {
    let h = loaded(OsStabilityView::demo_unreadable());
    assert!(has(&h, "needs permission"));
    assert!(has(&h, "systemd-journal"));
    assert!(!has(&h, "The analysis found nothing to report"));
}

#[test]
fn a_clean_machine_renders_an_empty_state() {
    let h = loaded(OsStabilityView::demo_empty());
    assert!(has(&h, "The analysis found nothing to report in the logs it could read."));
    assert!(has(&h, "New near an incident (0)"));
    assert!(has(&h, "Nothing in this group."));
}

#[test]
fn probe_phases_without_scores_are_states_not_zeros() {
    let r = example_result(NOW_MS);
    let ph = phases_of(&r);
    assert_eq!(ph.len(), 3);
    assert!(ph[0].stats.is_value() && ph[1].stats.is_value());
    assert!(ph[2].stats.is_unavailable());
    // a finished result of the demo runner has no scores at all
    let bare = TestResult::with_verdict(
        hypsicare_core::TestRunId("x".into()),
        TestSpec::new(TestKind::OsResponsiveness, "p"),
        hypsicare_core::Timestamp::new(0, 0),
        hypsicare_core::Timestamp::new(1, 0),
        hypsicare_core::Verdict::CompletedNoErrors,
    );
    assert!(phases_of(&bare).iter().all(|p| p.stats.is_unavailable()));
}

#[test]
fn latencies_use_the_unit_that_reads_best() {
    assert_eq!(format_latency(118.0), "118 us");
    assert_eq!(format_latency(1850.0), "1.9 ms");
    assert!(format_latency(2_500_000.0).contains('s'));
}

#[test]
fn finding_ids_map_to_the_categories_of_the_design() {
    for (id, c) in [
        ("stability.boot-delay.ab12", "Boot delay"),
        ("stability.failed-units.ab12", "Failed unit"),
        ("stability.unit-failed.foo.service.ab12", "Failed unit"),
        ("stability.crash.gnome-shell.ab12", "Crash"),
        ("stability.kernel-warn.ab12", "Kernel warning"),
        ("stability.lockup.ab12", "Lockup"),
        ("stability.oom-kill.ab12", "OOM kill"),
        ("stability.resource-pressure.ab12", "Pressure"),
        ("stability.thermal.ab12", "Thermal"),
        ("stability.storage.ab12", "Storage timeout"),
        ("stability.gpu-reset.ab12", "GPU reset"),
        ("stability.something-new.ab12", "Other"),
    ] {
        assert_eq!(category(id), c, "{id}");
    }
}

#[test]
fn hostile_finding_text_is_sanitised() {
    let mut d = data(NOW_MS);
    d.report.findings[0].title = format!("\u{202e}evil\u{1b}[31m {}", "x".repeat(4000));
    d.report.findings[0].summary = "\u{202e}\u{0}".into();
    d.events[0].message = "\u{202e}hostile\u{1b}[0m".into();
    struct Fixed(StabilityData);
    impl StabilityProvider for Fixed {
        fn load(&self, _c: &CancelToken) -> Result<StabilityData, Missing> {
            Ok(self.0.clone())
        }
        fn probe_blocker(&self) -> Option<String> {
            None
        }
        fn is_demo(&self) -> bool {
            true
        }
    }
    let h = loaded(OsStabilityView::with_provider(Arc::new(Fixed(d))));
    assert!(!texts(&h).iter().any(|t| t.chars().any(|c| c == '\u{202e}' || c == '\u{1b}')));
}

#[test]
fn the_plain_answer_counts_every_group() {
    let all = data(NOW_MS).report.findings;
    let only = |n: Novelty| {
        let mut f = all[0].clone();
        f.novelty = n;
        answer_text(&[f])
    };
    let (text, urgent) = only(Novelty::Unknown);
    assert!(text.contains("1 with no earlier data"), "{text}");
    assert!(!urgent && !text.contains("nothing to report"), "{text}");
    let (text, urgent) = only(Novelty::New);
    assert!(urgent && text.contains("new or close to"), "{text}");
    assert!(answer_text(&[]).0.contains("nothing to report"));
}
