use super::demo::DemoEvents;
use super::provider::{ChoiceKind, LIVE_EVENT_CAP, LiveKey, LiveRead};
use super::*;
use crate::views::services::ui::testkit::{H, NOW_MS, harness, texts, wait};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_core::{BootId, CancelToken, Paths, Timestamp};
use std::sync::atomic::{AtomicUsize, Ordering};

const SIZE: (f32, f32) = (1280.0, 900.0);

fn small() -> EventsView {
    EventsView::with_provider(Arc::new(DemoEvents::with_len(NOW_MS, 3_000)))
}

fn loaded(view: EventsView) -> H<EventsView> {
    let mut h = harness(view, SIZE);
    wait(&mut h, "the first page", |v, _| v.loaded_once && !v.first.is_loading() && !v.rows.is_empty());
    h
}

fn has(h: &H<EventsView>, needle: &str) -> bool {
    texts(h).iter().any(|t| t.contains(needle))
}

fn row_count(h: &H<EventsView>) -> usize {
    h.query_all_by_label_contains("[demo]").count()
}

#[test]
fn the_demo_renders_the_filter_bar_the_strip_the_table_and_the_drawer_hint() {
    let h = loaded(small());
    for needle in [
        "Events",
        "All retained boots (demo)",
        "All time",
        "Any severity",
        "Tags",
        "Clear filters",
        "Kernel",
        "Journal",
        "Services",
        "Network",
        "Hardware",
        "Log files",
        "Recorder",
        "Tests",
        "Newest first",
        "Time (UTC)",
        "Severity",
        "Unit / component",
        "Message",
        "Event density over time",
    ] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    assert!(has(&h, "loaded of 3,0"), "the counts are shown");
    assert!(has(&h, "Incomplete: kernel ring buffer: permission denied"), "a source gap is stated, not hidden");
    assert!(row_count(&h) > 5);
}

#[test]
fn unreadable_fields_in_the_drawer_are_states_never_zero_or_blank() {
    let mut h = loaded(small());
    h.query_all_by_label_contains("[demo]").next().expect("a row").click();
    h.run_steps(4);
    assert!(has(&h, "Where it came from"));
    assert!(has(&h, "Copy locator"));
    // the demo events carry no component or similar: the drawer says so with the shared vocabulary
    assert!(has(&h, "not present"));
    let bad: Vec<_> = texts(&h).into_iter().filter(|t| matches!(t.as_str(), "0 B" | "0 s" | "n/a" | "-")).collect();
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn a_source_chip_narrows_the_list_and_clear_filters_brings_everything_back() {
    let mut h = loaded(small());
    let all = h.state().0.total.expect("total");
    h.get_by_role_and_label(Role::Button, "Hardware").click();
    wait(&mut h, "the hardware events", |v, _| {
        v.applied.sources == vec![EventSource::Hardware] && !v.first.is_loading() && v.total.is_some_and(|t| t < all)
    });
    assert!(h.state().0.rows.iter().all(|e| e.source == EventSource::Hardware));
    assert!(!h.state().0.rows.is_empty());
    h.get_by_role_and_label(Role::Button, "Clear filters").click();
    wait(&mut h, "everything again", |v, _| v.applied.is_empty() && !v.first.is_loading() && v.total == Some(all));
}

#[test]
fn text_filters_apply_on_enter_and_an_empty_result_says_so() {
    let mut h = loaded(small());
    let boxes: Vec<_> = h.get_all_by_role(Role::TextInput).collect();
    let search = boxes.first().expect("the search box");
    search.focus();
    h.run_steps(2);
    h.get_all_by_role(Role::TextInput).next().expect("the search box").type_text("zzz-nothing-matches");
    h.run_steps(2);
    assert_eq!(h.state().0.draft.text, "zzz-nothing-matches", "typed text is a draft until Enter");
    assert!(h.state().0.applied.text.is_empty());
    h.key_press(egui::Key::Enter);
    wait(&mut h, "the filter", |v, _| {
        v.applied.text == "zzz-nothing-matches" && v.loaded_once && !v.first.is_loading()
    });
    assert!(has(&h, "No events match these filters"));
    h.get_all_by_role_and_label(Role::Button, "Clear filters").last().expect("a button").click();
    wait(&mut h, "events again", |v, _| v.applied.is_empty() && !v.rows.is_empty());
    assert!(!has(&h, "No events match these filters"));
}

#[test]
fn the_strip_click_narrows_the_range_and_the_boot_combo_lists_the_sources() {
    let mut h = loaded(small());
    wait(&mut h, "the strip", |v, _| v.density.value().is_some());
    let severity = h.get_by_role_and_label(Role::ComboBox, "Severity").rect();
    let strip = h.get_by_label_contains("Event density over time");
    strip.click();
    h.run_steps(3);
    // the click lands in the middle of the strip: a bucket is chosen
    wait(&mut h, "the narrowed range", |v, _| matches!(v.range, RangeChoice::Window(..)) && !v.first.is_loading());
    assert!(h.state().0.total.expect("total") < 3_100);
    assert_eq!(
        h.get_by_role_and_label(Role::ComboBox, "Severity").rect(),
        severity,
        "the picked time does not push the filters aside"
    );
    h.get_by_role_and_label(Role::ComboBox, "Boot").click();
    h.run_steps(3);
    for needle in ["Current boot (demo)", "Previous boot (demo)", "unreadable"] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
}

#[test]
fn an_unreadable_session_shows_why_instead_of_an_empty_table() {
    let mut h = loaded(small());
    h.get_by_role_and_label(Role::ComboBox, "Boot").click();
    h.run_steps(3);
    h.get_by_label_contains("unreadable").click();
    wait(&mut h, "the error", |v, _| v.error.is_some() && !v.first.is_loading());
    assert!(has(&h, "These events could not be read"));
    assert!(has(&h, "read failed"));
    assert!(!has(&h, "No events in this source"), "an error is not an empty list");
    assert!(h.state().0.rows.is_empty());
}

#[test]
fn selecting_a_row_fills_the_drawer_and_export_and_timeline_buttons_act() {
    let mut h = loaded(small());
    h.query_all_by_label_contains("[demo]").next().expect("a row").click();
    h.run_steps(4);
    let origin = h.state().0.rows[h.state().0.selected.expect("selected")].origin.clone();
    h.get_by_role_and_label(Role::Button, "Add to export selection").click();
    h.run_steps(4);
    assert_eq!(h.state().1.state.export.entries, vec![ExportEntry::Event(origin)]);
    assert!(!h.state().1.state.export.filters.is_empty(), "the filters in force are remembered");
    assert!(h.get_by_role_and_label(Role::Button, "In the export selection").accesskit_node().is_disabled());
    h.get_by_role_and_label(Role::Button, "Show on timeline").click();
    h.run_steps(3);
    let ts = h.state().0.rows[h.state().0.selected.expect("selected")].ts.wall_ms;
    let origin_of_selected = h.state().0.rows[h.state().0.selected.expect("selected")].origin.clone();
    let (_, env) = h.state_mut();
    assert_eq!(
        env.state.focus,
        Some(EvidenceTarget::Timeline {
            session: None,
            range: TimeRange::new(ts - 60_000, ts + 60_000),
            origin: Some(origin_of_selected),
        })
    );
    assert_eq!(env.state.take_pending_view(), Some(ViewId::Timeline));
}

fn focus(origin: EventOrigin) -> EvidenceTarget {
    EvidenceTarget::Event(origin)
}

fn focused(view: EventsView, origin: EventOrigin) -> H<EventsView> {
    let mut h = harness(view, SIZE);
    h.state_mut().1.state.focus = Some(focus(origin.clone()));
    wait(&mut h, "the focused event", |v, _| {
        v.selected_origin.as_ref() == Some(&origin) && v.selected.is_some() && v.focus == Focus::Idle
    });
    h
}

#[test]
fn evidence_links_of_the_other_views_land_on_their_event() {
    for (kind, loc) in [("demo", "demo:1"), ("demo", "demo:6"), ("kmsg", "demo:dev:3"), ("journal", "demo:stab:2")] {
        let o = EventOrigin::new(kind, loc);
        let h = focused(small(), o.clone());
        let v = &h.state().0;
        assert_eq!(v.rows[v.selected.expect("selected")].origin, o, "{loc}");
        assert!(has(&h, "Where it came from"), "{loc}: the drawer shows it");
        assert!(h.state().1.state.focus.is_none(), "the focus was taken");
    }
}

#[test]
fn an_old_event_outside_the_first_page_is_found_through_a_window_around_it() {
    let o = EventOrigin::new("demo", "demo:gen:5");
    let h = focused(small(), o);
    assert!(matches!(h.state().0.range, RangeChoice::Window(..)));
    assert!(has(&h, "Around the event"));
}

#[test]
fn an_event_that_cannot_be_found_is_said_so() {
    let mut h = harness(small(), SIZE);
    h.state_mut().1.state.focus = Some(focus(EventOrigin::new("journal", "does-not-exist")));
    wait(&mut h, "the explanation", |v, _| v.focus_note.is_some());
    assert!(has(&h, "The event is not among the loaded events"));
    assert!(h.state().0.selected.is_none());
}

#[test]
fn a_hundred_thousand_events_render_a_handful_of_rows_and_load_on_demand() {
    let mut h = loaded(EventsView::with_provider(Arc::new(DemoEvents::new(NOW_MS))));
    assert_eq!(h.state().0.total, Some(120_000 + 6 + 10 + 9));
    assert!(has(&h, "loaded of 120,025"));
    let visible = row_count(&h);
    assert!((10..80).contains(&visible), "{visible} rows rendered of 500 loaded");
    assert_eq!(h.state().0.rows.len(), 500);
    h.get_by_role_and_label(Role::Button, "Load more").click();
    wait(&mut h, "the second page", |v, _| v.rows.len() == 1000);
    assert!(row_count(&h) < 80);
}

#[test]
fn hostile_event_text_is_sanitised() {
    struct Fixed(Vec<Event>);
    impl EventsProvider for Fixed {
        fn choices(&self, _c: &CancelToken) -> (Vec<BootChoice>, Vec<String>) {
            (
                vec![BootChoice {
                    id: "x".into(),
                    label: "\u{202e}evil\u{1b}[31m source".into(),
                    kind: ChoiceKind::DemoAll,
                }],
                vec!["\u{202e}note\u{1b}[0m".into()],
            )
        }
        fn page(&self, _r: &PageRequest, _c: &CancelToken) -> Result<Page, Missing> {
            Ok(Page { events: self.0.clone(), ..Page::default() })
        }
        fn density(&self, _r: &PageRequest, _c: &CancelToken) -> Result<Density, Missing> {
            Ok(Density::of(self.0.iter(), None))
        }
        fn locate(&self, _o: &EventOrigin, _c: &CancelToken) -> Reading<Event> {
            Reading::Unavailable(Missing::not_present("x"))
        }
    }
    let mut e = Event::new(
        Timestamp::new(NOW_MS, 0),
        Severity::Error,
        EventSource::Kernel,
        format!("\u{202e}hostile\u{1b}[0m [demo] {}", "x".repeat(5000)),
        EventOrigin::new("kmsg", "\u{202e}loc"),
    );
    e.unit = Some("\u{202e}unit".into());
    let mut h = loaded(EventsView::with_provider(Arc::new(Fixed(vec![e]))));
    h.query_all_by_label_contains("hostile").next().expect("row").click();
    h.run_steps(4);
    assert!(!texts(&h).iter().any(|t| t.chars().any(|c| c == '\u{202e}' || c == '\u{1b}')));
}

#[test]
fn a_failed_count_is_said_and_never_left_counting() {
    struct NoCount(DemoEvents, AtomicUsize);
    impl EventsProvider for NoCount {
        fn choices(&self, c: &CancelToken) -> (Vec<BootChoice>, Vec<String>) {
            self.0.choices(c)
        }
        fn page(&self, r: &PageRequest, c: &CancelToken) -> Result<Page, Missing> {
            self.0.page(r, c)
        }
        fn density(&self, r: &PageRequest, c: &CancelToken) -> Result<Density, Missing> {
            // the first count succeeds, every later one fails
            if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
                return self.0.density(r, c);
            }
            Err(Missing::error("count failed"))
        }
        fn locate(&self, o: &EventOrigin, c: &CancelToken) -> Reading<Event> {
            self.0.locate(o, c)
        }
    }
    let mut h = loaded(EventsView::with_provider(Arc::new(NoCount(DemoEvents::with_len(NOW_MS, 3_000), 0.into()))));
    wait(&mut h, "the first count", |v, _| v.density.value().is_some());
    h.run_steps(2);
    assert!(has(&h, "errors or worse and"), "{:?}", texts(&h));
    h.get_by_role_and_label(Role::Button, "Refresh").click();
    wait(&mut h, "the failed count", |v, _| v.density.error().is_some());
    h.run_steps(2);
    assert!(has(&h, "errors and warnings could not be counted"), "{:?}", texts(&h));
    assert!(!has(&h, "Counting errors and warnings"));
    assert!(!has(&h, "errors or worse and"), "the old counts are gone");
}

// ---- the real provider, with a fake journal -----------------------------------------------------------------

fn fake_events(n: usize) -> Vec<Event> {
    (0..n)
        .map(|i| {
            let sev = if i % 10 == 0 { Severity::Error } else { Severity::Info };
            let mut e = Event::new(
                Timestamp::new(1_000_000 + i as i64 * 1000, 0),
                sev,
                EventSource::Journal,
                format!("event number {i}"),
                EventOrigin::new("journal", format!("c{i}")),
            );
            e.unit = Some(if i % 2 == 0 { "a.service" } else { "b.service" }.into());
            e.boot_id = Some(BootId("b".into()));
            e
        })
        .collect()
}

fn real(n: usize, truncated: bool) -> (RealEvents, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let p = RealEvents::with_loader(
        paths,
        Arc::new(move |_k: &LiveKey, _c: &CancelToken| {
            Ok(LiveRead {
                events: fake_events(n),
                truncated,
                gaps: vec!["kernel ring buffer: permission denied".into()],
            })
        }),
    );
    (p, dir)
}

/// A live boot that holds `counts[n]` events at its read number `n`, `None` for a read that fails. The last entry
/// stands for every later read. Also returns the number of reads so far.
fn growing(counts: &'static [Option<usize>]) -> (RealEvents, Arc<AtomicUsize>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let p = RealEvents::with_loader(
        Paths::under(dir.path()),
        Arc::new(move |_k: &LiveKey, _c: &CancelToken| {
            let n = counter.fetch_add(1, Ordering::SeqCst).min(counts.len() - 1);
            let n = counts[n].ok_or_else(|| Missing::error("journalctl timed out"))?;
            Ok(LiveRead { events: fake_events(n), ..LiveRead::default() })
        }),
    );
    (p, reads, dir)
}

fn counted(v: &EventsView) -> bool {
    !v.first.is_loading() && !v.more.is_loading() && !v.locate.is_loading() && v.density.value().is_some()
}

#[test]
fn refresh_reads_the_log_again_and_the_strip_and_further_pages_use_that_read() {
    let (p, reads, _dir) = growing(&[Some(700), Some(701)]);
    let mut h = harness(EventsView::with_provider(Arc::new(p)), SIZE);
    wait(&mut h, "the counts", |v, _| v.loaded_once && counted(v));
    assert_eq!((h.state().0.total, reads.load(Ordering::SeqCst)), (Some(700), 1));
    h.get_by_role_and_label(Role::Button, "Refresh").click();
    wait(&mut h, "the event logged since", |v, _| v.total == Some(701) && counted(v));
    assert_eq!(h.state().0.density.value().map(|d| d.buckets.iter().flatten().sum::<u32>()), Some(701));
    h.get_by_role_and_label(Role::Button, "Load more").click();
    wait(&mut h, "the second page", |v, _| v.rows.len() == 701);
    assert_eq!(reads.load(Ordering::SeqCst), 2, "one read for each time the user asks");
}

#[test]
fn a_failed_refresh_does_not_bring_the_old_read_back() {
    let (p, reads, _dir) = growing(&[Some(5), None, Some(6)]);
    let mut h = harness(EventsView::with_provider(Arc::new(p)), SIZE);
    wait(&mut h, "the counts", |v, _| v.loaded_once && counted(v));
    h.get_by_role_and_label(Role::Button, "Refresh").click();
    wait(&mut h, "the failure", |v, _| v.error.is_some());
    h.get_by_role_and_label(Role::Button, "Try again").click();
    wait(&mut h, "the third read", |v, _| v.error.is_none() && counted(v));
    assert_eq!((h.state().0.total, reads.load(Ordering::SeqCst)), (Some(6), 3));
}

#[test]
fn a_link_to_an_event_logged_after_the_list_was_read_finds_it() {
    let (p, _reads, _dir) = growing(&[Some(5), Some(9)]);
    let mut h = harness(EventsView::with_provider(Arc::new(p)), SIZE);
    wait(&mut h, "the counts", |v, _| v.loaded_once && counted(v));
    let newer = EventOrigin::new("journal", "c7");
    h.state_mut().1.state.focus = Some(focus(newer.clone()));
    wait(&mut h, "the look-up", |v, _| v.focus == Focus::Idle && counted(v));
    let v = &h.state().0;
    assert_eq!(v.selected.map(|i| &v.rows[i].origin), Some(&newer), "{:?}", v.focus_note);
}

#[test]
fn a_link_to_an_event_the_log_no_longer_holds_leaves_the_list_as_it_was() {
    let (p, reads, _dir) = growing(&[Some(700), Some(701)]);
    let mut h = harness(EventsView::with_provider(Arc::new(p)), SIZE);
    wait(&mut h, "the counts", |v, _| v.loaded_once && counted(v));
    h.state_mut().1.state.focus = Some(focus(EventOrigin::new("journal", "gone")));
    wait(&mut h, "the explanation", |v, _| v.focus_note.is_some() && counted(v));
    assert_eq!(reads.load(Ordering::SeqCst), 2, "it looks in the log once more, not again and again");
    h.get_by_role_and_label(Role::Button, "Load more").click();
    wait(&mut h, "the second page", |v, _| v.rows.len() >= 700);
    let mut seen: Vec<&str> = h.state().0.rows.iter().map(|e| e.origin.locator.as_str()).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 700, "the pages go on in the read the list came from");
}

fn req(kind: ChoiceKind, filter: EventFilter, order: Order, cursor: Option<String>, limit: usize) -> PageRequest {
    PageRequest {
        choice: BootChoice { id: "c".into(), label: "c".into(), kind },
        filter,
        order,
        cursor,
        limit,
        fresh: false,
    }
}

#[test]
fn live_pages_continue_without_gaps_or_repeats_in_both_orders() {
    let (p, _dir) = real(1_050, false);
    let c = CancelToken::default();
    for order in [Order::Newest, Order::Oldest] {
        let mut seen: Vec<String> = Vec::new();
        let mut cursor = None;
        loop {
            let page = p.page(&req(ChoiceKind::CurrentBoot, EventFilter::any(), order, cursor, 400), &c).expect("page");
            seen.extend(page.events.iter().map(|e| e.origin.locator.clone()));
            assert_eq!(page.total, Some(1_050));
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen.len(), 1_050);
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 1_050, "no repeats");
        let first = if order == Order::Newest { "c1049" } else { "c0" };
        assert_eq!(seen[0], first);
    }
}

#[test]
fn live_pages_apply_the_filters_the_reader_cannot_and_report_what_is_incomplete() {
    let (p, _dir) = real(1_000, true);
    let c = CancelToken::default();
    let f = EventFilter { text: Some("NUMBER 99".into()), unit: Some("b.service".into()), ..EventFilter::any() };
    let page = p.page(&req(ChoiceKind::CurrentBoot, f, Order::Oldest, None, 500), &c).expect("page");
    // 99 and 990..=999 contain "number 99"; only odd ones are b.service
    let got: Vec<_> = page.events.iter().map(|e| e.message.clone()).collect();
    assert_eq!(
        got,
        [
            "event number 99",
            "event number 991",
            "event number 993",
            "event number 995",
            "event number 997",
            "event number 999"
        ]
    );
    assert!(page.total_is_lower_bound, "a capped read is a lower bound");
    assert!(page.limit.as_ref().is_some_and(|n| n.contains("newest 20,000")), "a read limit is not a failure");
    assert!(!page.notes.iter().any(|n| n.contains("newest 20,000")));
    assert!(page.notes.iter().any(|n| n.contains("permission denied")));
    let d =
        p.density(&req(ChoiceKind::PreviousBoot, EventFilter::any(), Order::Newest, None, 10), &c).expect("density");
    assert_eq!(d.buckets.iter().map(|b| b.iter().sum::<u32>()).sum::<u32>(), 1_000);
    assert!(d.sampled.is_some());
}

#[test]
fn live_locate_only_finds_what_is_loaded_and_says_so_otherwise() {
    let (p, _dir) = real(10, false);
    let c = CancelToken::default();
    let o = EventOrigin::new("journal", "c3");
    assert!(p.locate(&o, &c).is_unavailable(), "nothing loaded yet");
    p.page(&req(ChoiceKind::CurrentBoot, EventFilter::any(), Order::Newest, None, 5), &c).expect("page");
    assert!(p.locate(&o, &c).is_value());
    assert!(p.locate(&EventOrigin::new("journal", "zzz"), &c).is_unavailable());
}

#[test]
fn a_read_that_was_replaced_while_it_ran_is_not_kept() {
    let (p, reads, _dir) = growing(&[Some(5), Some(6)]);
    let all = || req(ChoiceKind::CurrentBoot, EventFilter::any(), Order::Newest, None, 10);
    let replaced = CancelToken::new();
    replaced.cancel();
    p.page(&all(), &replaced).expect("page");
    let page = p.page(&all(), &CancelToken::new()).expect("page");
    assert_eq!((page.total, reads.load(Ordering::SeqCst)), (Some(6), 2));
}

#[test]
fn an_unreadable_live_source_is_an_error_with_the_reason() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = RealEvents::with_loader(
        Paths::under(dir.path()),
        Arc::new(|_k: &LiveKey, _c: &CancelToken| {
            Err(Missing::permission_denied("the user is not in the systemd-journal group"))
        }),
    );
    let e = p
        .page(&req(ChoiceKind::CurrentBoot, EventFilter::any(), Order::Newest, None, 10), &CancelToken::default())
        .expect_err("error");
    assert!(e.detail.contains("systemd-journal"));
    // sources of the demo are not readable by the real provider
    assert!(
        p.page(&req(ChoiceKind::DemoAll, EventFilter::any(), Order::Newest, None, 10), &CancelToken::default())
            .is_err()
    );
}

#[test]
fn the_real_choices_list_the_live_boots_even_when_no_session_was_recorded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = RealEvents::with_loader(
        Paths::under(dir.path()),
        Arc::new(|_k: &LiveKey, _c: &CancelToken| Ok(LiveRead::default())),
    );
    let (choices, _notes) = p.choices(&CancelToken::default());
    assert!(choices.iter().any(|c| c.kind == ChoiceKind::CurrentBoot));
    assert!(choices.iter().any(|c| c.kind == ChoiceKind::PreviousBoot));
}

#[test]
fn the_density_strip_counts_every_event_once_by_severity_class() {
    let evs = fake_events(1_000);
    let d = Density::of(evs.iter(), None);
    assert_eq!(d.buckets.len(), provider::DENSITY_BUCKETS);
    assert_eq!(d.buckets.iter().map(|b| b[0]).sum::<u32>(), 100);
    assert_eq!(d.buckets.iter().map(|b| b[2]).sum::<u32>(), 900);
    assert!(d.bucket_range(0).start_ms == d.start_ms && d.bucket_range(95).end_ms >= d.end_ms - 1);
    assert_eq!(Density::of(std::iter::empty(), None), Density::default());
}

/// Selecting a row and filtering down to nothing leave the list and the filters where they were.
#[test]
fn nothing_moves_when_a_row_is_selected_or_nothing_matches() {
    // narrow enough for the details beside the table to take a column from it
    let mut h = harness(small(), (1100.0, 900.0));
    wait(&mut h, "the first page", |v, _| v.loaded_once && !v.first.is_loading() && !v.rows.is_empty());
    h.run_steps(3);
    // the table names its header cell twice
    let header = |h: &H<EventsView>| h.query_all_by_label("Time (UTC)").next().expect("the header").rect().min.y;
    let (top, boot) = (header(&h), h.get_by_label("Boot").rect().min.y);
    h.query_all_by_label_contains("[demo]").next().expect("a row").click();
    h.run_steps(5);
    assert!(h.state().0.selected.is_some());
    assert_eq!(header(&h), top, "selecting a row");
    assert!(has(&h, "(shown in the details)"), "what the narrowed table left out is named");
    let search = h.get_all_by_role(Role::TextInput).next().expect("the search box");
    search.focus();
    search.type_text("zzz-nothing-matches");
    h.run_steps(2);
    h.key_press(egui::Key::Enter);
    wait(&mut h, "the filter", |v, _| !v.applied.text.is_empty() && v.loaded_once && !v.first.is_loading());
    h.run_steps(3);
    assert_eq!(h.get_by_label("Boot").rect().min.y, boot, "without matches");
}

/// The demo stream under the name a recorded session has in the boot box.
struct Recording(DemoEvents);

const RECORDING: &str = "Recorded session 2026-12-20 03:00:00";

impl EventsProvider for Recording {
    fn choices(&self, c: &CancelToken) -> (Vec<BootChoice>, Vec<String>) {
        let (mut choices, notes) = self.0.choices(c);
        choices[0].label = RECORDING.into();
        (choices, notes)
    }
    fn page(&self, r: &PageRequest, c: &CancelToken) -> Result<Page, Missing> {
        self.0.page(r, c)
    }
    fn density(&self, r: &PageRequest, c: &CancelToken) -> Result<Density, Missing> {
        self.0.density(r, c)
    }
    fn locate(&self, o: &EventOrigin, c: &CancelToken) -> Reading<Event> {
        self.0.locate(o, c)
    }
}

fn recording(range: RangeChoice) -> EventsView {
    let provider = Arc::new(Recording(DemoEvents::with_len(NOW_MS, 3_000)));
    EventsView { range, more_filters: Some(true), ..EventsView::with_provider(provider) }
}

/// The names of recorded sessions and of times picked on the strip are long; the filters stay inside the page.
#[test]
fn long_names_in_the_filters_never_widen_the_page() {
    let days = TimeRange::new(NOW_MS - 90_000_000, NOW_MS);
    let picked = RangeChoice::Window(days, window_label(days, NOW_MS));
    let mut wrong = Vec::new();
    for range in [RangeChoice::All, picked] {
        for size in [(296.0, 900.0), (320.0, 600.0), (380.0, 900.0), (456.0, 480.0), (480.0, 800.0), (716.0, 800.0)] {
            let mut h = harness(recording(range.clone()), size);
            wait(&mut h, "the page", |v, _| v.loaded_once && !v.rows.is_empty() && v.density.value().is_some());
            let [boot, picked] = ["Boot", "Range"].map(|n| h.get_by_role_and_label(Role::ComboBox, n).rect());
            // the end of the strip is as wide as the page
            let strip = h.get_by_label_contains("Event density over time").rect();
            for (name, r) in [("boot", boot), ("range", picked), ("strip", strip)] {
                if r.right() > size.0 {
                    wrong.push(format!("{size:?}, {}: {name} ends at {:.0}", range.label(), r.right()));
                }
            }
            if boot.width().min(picked.width()) < 130.0 {
                wrong.push(format!(
                    "{size:?}, {}: boxes of {:.0} and {:.0}",
                    range.label(),
                    boot.width(),
                    picked.width()
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_time_picked_on_the_strip_is_named_by_its_times() {
    let day = 86_400_000;
    let at = |s: i64, e: i64| TimeRange::new(10 * day + s, 10 * day + e);
    assert_eq!(window_label(at(3_600_000, 4_500_000), 10 * day + 1), "01:00 to 01:15 UTC");
    assert_eq!(window_label(at(3_600_000, 3_630_000), 10 * day), "01:00:00 to 01:00:30 UTC");
    assert_eq!(window_label(at(3_600_000, 4_500_000), 12 * day), "01-11 01:00 to 01:15 UTC");
    assert_eq!(window_label(at(3_600_000, 3_630_000), 12 * day), "01-11 01:00:00 UTC");
    // the times alone would say one hour
    assert_eq!(window_label(at(3_600_000, day + 7_200_000), 12 * day), "01-11 01:00 to 01-12 02:00 UTC");
    assert_eq!(window_label(at(3_600_000, day + 3_600_000), 10 * day), "01-11 01:00 to 01-12 01:00 UTC");
    assert_eq!(window_label(at(82_800_000, day + 3_600_000), 12 * day), "01-11 23:00 to 01:00 UTC");
}

#[test]
fn numbers_are_grouped_by_thousands() {
    assert_eq!(group(0), "0");
    assert_eq!(group(999), "999");
    assert_eq!(group(1_000), "1,000");
    assert_eq!(group(120_025), "120,025");
    assert_eq!(group(1_234_567), "1,234,567");
}

#[test]
fn the_plain_answer_counts_errors_and_warnings_and_admits_gaps() {
    let d = Density { buckets: vec![[1, 2, 5, 0], [0, 1, 0, 3]], ..Density::default() };
    assert_eq!(answer_text(&d, None, "Boot", false), "Boot: 1 error or worse and 3 warnings.");
    assert!(answer_text(&d, None, "Boot", true).ends_with("there may be more."));
    assert_eq!(answer_text(&d, Some(Severity::Error), "Boot", false), "Boot: 1 event at error or worse.");
    let quiet = Density { buckets: vec![[0, 0, 4, 0]], sampled: Some(2000), ..Density::default() };
    assert_eq!(
        answer_text(&quiet, None, "Boot", false),
        "Boot: no errors or warnings. Counted among the newest 2,000 events only."
    );
}

#[test]
fn a_capped_read_is_said_once_in_the_count_sentence() {
    let (p, _dir) = real(LIVE_EVENT_CAP, false);
    let mut h = harness(EventsView::with_provider(Arc::new(p)), SIZE);
    wait(&mut h, "the counts", |v, _| v.loaded_once && !v.rows.is_empty() && v.density.value().is_some());
    h.run_steps(3);
    assert!(has(&h, "Counted among the newest 20,000 events only."), "a read that filled the cap says so");
    assert!(has(&h, "of at least 20,000"));
    assert!(!has(&h, "At most the newest"), "the line below would say it a second time");
}
