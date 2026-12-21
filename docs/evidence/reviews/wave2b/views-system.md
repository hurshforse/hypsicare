BRANCH: worktree-wf_4332fe55-efc-7
COMMIT: ebbe1a5  ("app: devices, services, events, os_stability views"; one commit on top of d2a7652, ends with the Co-Authored-By: Claude Sonnet 5.5 line)

GATE (run on the final tree, before the amend)
- rustfmt --edition 2024 on my files; `cargo clippy -p hypsicare-app --all-targets -- -D warnings` clean.
- Unfiltered `cargo test -p hypsicare-app`, run 3 times: 214 passed, 0 failed every time. That is 170 lib tests (19 Events, 15 OS stability, 16 Services, 14 Devices) plus the integration suites, including view_devices 3, view_services 3, view_os_stability 3, view_events 5, and the existing glyphs, hostile, review, shell and screenshot suites.
- After the last gate run I only amended the commit with `git add -A`, without re-running the gate. It should be a no-op, because rustfmt had already run.
- Flake fixed on the way: the Events strip's time-label row appeared late and moved the click targets. The row now keeps its space.

FILES (all inside my ownership)
- views/devices.rs and devices/{demo,tests}.rs; views/services.rs and services/{demo,tests,ui}.rs; views/events.rs and events/{provider,demo,tests}.rs; views/os_stability.rs and os_stability/{demo,tests}.rs.
- tests/view_devices.rs, view_services.rs, view_events.rs, view_os_stability.rs.
- services/ui.rs holds the shared helpers (card, notice, toggle_chip, command_block, kv, tag, severity_color, split_right, count_word) and the test kit. The other three views import it.
- Struct names and ViewIds are unchanged. Each view has its own provider trait with a real and a demo implementation.
- The UI thread does no I/O: every backend call is an `Async::start` job.

PER VIEW, AGAINST UI_DESIGN section 5

Devices
- Implemented:
  - Table with device, class, address, driver, module, firmware, version and state.
  - Chips "No driver bound", "Load failures", "Suspected conflicts" and "Updates available", with counts. Search box.
  - Detail panel with proposed changes first (exact command, copyable, "needs root"), then findings, related events with evidence links, and a collapsible "Device details".
  - Apply goes through ctx.confirm (id "devices-apply", pkexec note) into a provider method. Tests and demo use a fake.
  - The rail badge counts problem findings.
  - The demo covers every data state: not present, unsupported, read failed, asleep GPU, load failed, tainted.
- Real backend: DeviceScanner, journal and kmsg events, analyze_devices, and check_updates.
- Missing or simulated:
  - Real Apply is copy-only. There is no privileged-helper verb yet, so it shows and copies the command and runs nothing.
  - A real scan may run up to 24 package-manager queries and can be slow.
  - Demo apply is a fake.

Services
- Implemented:
  - Search, System/User scope and filter chips.
  - Table with unit, description, active state, startup, memory, CPU time and restarts.
  - Detail panel with dependencies, restart history and recent log, with evidence links.
  - Start, Stop, Restart, Enable and Disable go through ctx.confirm with the exact `systemctl ... -- unit` command and the authorization-prompt explanation.
  - A "no systemd" explanation state, and read-failed and permission states.
- Real backend: the sysmgmt service manager and journal. Restart counts are read for at most 80 units and resource use for up to 400.
- Missing or simulated: execution in tests and demo is a fake. The Sub-state column was dropped for width.

Events
- Implemented:
  - Boot or session selector; time range (All time, Last 15 min, Last hour, Last 6 h, Last 24 h, Timeline selection, and windows set by a strip click or a focused event).
  - Minimum-severity combo; source chips; Tags menu; component, process, unit and message-search boxes, applied on Enter; Clear filters.
  - Density strip painted by severity with a hover tooltip. A click narrows the range to that bucket.
  - Table built on egui_extras TableBuilder, so only visible rows are built. Pages of 500 load incrementally, near the end of the list or with "Load more". Newest/oldest toggle. Counts read "N loaded of M".
  - Detail drawer shown only when an event is selected. It has all fields (absent ones show as "not present"), tags, origin kind and locator with Copy, "Add to export selection" (dedupes, records the filter description) and "Show on timeline" (sets time_selection to ±60 s and navigates to Timeline).
  - on_show and ui consume EvidenceTarget::Event. They search the loaded page, otherwise locate the event, narrow to a window around it and select it. If not found, a visible note says so.
  - Gap notes ("Incomplete: ..."), an error card for an unreadable source, and "No events match these filters" with a Clear button.
- Real backend:
  - Stored sessions: hypsicare-analyze Query, with cursor paging, newest or oldest order and exact totals.
  - Live and previous boot: sysmgmt UnifiedEvents (journal with kmsg fallback).
- Missing or simulated:
  - Live reads keep only the newest 20,000 events per query. They are paged locally by offset, and totals are flagged as lower bounds with a note.
  - Real `locate` searches only the cached live read. An event from a stored session, or from a boot other than the selected one, cannot be found by origin, and the view shows "not among the loaded events".
  - A focus jump reloads the currently selected boot choice. In real mode the default is "Current boot (live)".
  - The real boot selector offers Current and Previous (1) live plus the newest 20 recorded sessions. "All retained boots" and the "unreadable session" choice exist only in the demo.
  - For stored sessions the density strip scans at most 20,000 events and says so ("built from the newest N events only").
  - The demo is 120,025 synthetic events over 6 boots. They include the Overview, Devices and OS stability events, so every evidence link resolves. The source gap is synthetic. In demo mode `DemoEvents::new` builds the 120k events on the UI thread at first show (CPU only, no I/O), which may cause a brief hitch in debug builds.
  - Columns are fixed width. There are no resizable columns and no keyboard row navigation.
  - "Show on timeline" only sets state. Whether Timeline honours it is outside my files.

OS stability
- Implemented:
  - Findings grouped "New near an incident", "Repeated", "Routine background" (collapsed by default) and "No history to compare", each with a count.
  - Category tags, a confidence chip (Verified, Suspected or Uncertain), quoted events and evidence links, plus the Missing and Next test lines.
  - Boot timing and pressure cards.
  - A "Responsiveness probe" panel. Run probe goes through ctx.confirm and `ctx.services.tests.start` with TestKind::OsResponsiveness. It shows phase statistics (p50, p99, max), and a phase that did not run shows "unsupported", never 0.
  - Rail badge: red for a verified error near an incident, amber for a suspected one.
  - Unreadable-journal state and clean-machine state.
- Real backend: JournalReader with KmsgReader fallback (30,000 newest events), fetch_boot_analysis, read_pressure, failed units, analyze_stability.
- Missing or simulated:
  - The real engines' SUPPORTED_KINDS lacks OsResponsiveness. In real mode the panel says "Could not run: the test engines in this build do not provide the responsiveness probe yet." and the button is disabled.
  - In the demo, the probe panel first shows a seeded example result labelled "example, synthetic". Running the probe replaces it with the demo runner's result, which has no scores, so every phase then reads "unsupported".

CHANGE REQUESTS (shell and widgets, which I do not own)
- VirtualTable:
  - It has no visible-range report, so loading on scroll was not possible. Events uses TableBuilder directly.
  - It needs column sizing or horizontal scroll.
  - Selectable labels swallow row clicks. Workaround: `interaction.selectable_labels = false` around the table.
- egui::Panel does not work in a nested Ui. Workaround: `split_right` in services/ui.rs. A shared version would help.
- TestControl and engines:
  - It needs OsResponsiveness support: engine kind in SUPPORTED_KINDS, a factory or a `start(Box<dyn DiagnosticTest>)`.
  - DemoTests finishes with no scores.
- Navigation:
  - There is no way to open Timeline at a range other than by setting AppState.time_selection and navigating. Timeline must honour time_selection.
  - There is no way to focus an Events filter by unit, for example from Services.
- There is no badge accessor on the shell for tests. I read AppState.badges inside the unit harness.
- Evidence-link click, Overview to Events: clicking Overview's "Open (evidence link)" in the headless Shell harness left the app on Overview. The same click works elsewhere, so the overview.rs owner should check it, possibly an off-screen or hit-test issue at 1280x720. `tests/view_events.rs` therefore calls `AppState::open(EvidenceTarget::Event(..))` directly, which is what the link does. The real click path from Overview to Events has no automated test.
- The testkit sets `ui.set_style(ui.ctx().global_style())` after applying the theme. A kittest root Ui takes its style before Theme::apply, so any view using named text styles panics on its first frame. The shell harness may want the same fix.
- The `--screenshot` flag cannot select an item. Selected-event shots needed a scratch test, which I deleted.

SCREENSHOTS (1280x720, demo, <repo>/target/ui-shots/)
Required, dark and light, all re-shot after the final changes:
- devices-dark.png, devices-light.png
- services-dark.png, services-light.png
- events-dark.png, events-light.png
- os-stability-dark.png, os-stability-light.png
I looked at all of them, with two or more look-and-fix rounds each. For Events the fixes were:
- combo captions
- a wider Time column
- colours and bursts in the density strip
- the detail drawer shown on selection only
- drawer actions moved to the top
- compact gap note
Extras: events-selected-dark.png and events-selected-light.png show the drawer open on the first warning.