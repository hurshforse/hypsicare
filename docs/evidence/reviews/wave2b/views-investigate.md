REPORT: Hypsicare investigate views (Timeline, Previous run, Incident)

BRANCH / COMMITS
- Branch: worktree-wf_4332fe55-efc-9 (worktree <repo>/.claude/worktrees/wf_4332fe55-efc-9)
- HEAD 1f66027 "app: incident shift wording"; before it 79c22c6 "app: timeline, previous run and incident views"; checkpoint 6ac4ec5 (same title plus "(checkpoint)"). Diff against d2a7652 to see everything.
- Files changed vs d2a7652 (all owned): crates/hypsicare-app/src/views/{timeline.rs, previous_run.rs, incident.rs, timeline/demo.rs, timeline/lanes.rs} and tests/{view_timeline.rs, view_previous_run.rs, view_incident.rs}. EXTRA file: tests/view_investigate_support/mod.rs (shared test rig/fixtures). No Cargo.toml/Cargo.lock change, so NO new dependencies. The ignored screenshot test uses the image type already reachable through egui_kittest. No edits to views/mod.rs, state.rs, widgets, shell, or other views.

PER VIEW: IMPLEMENTED vs UI_DESIGN §5
Timeline
- Stacked lanes: recording state with hatched gaps, tests as bars (running/unfinished included), events as ticks (switches to density when crowded; severity-floor picker), service-change markers, boot boundaries labelled with boot-id suffix, annotations, metric graphs with a checkbox metric picker (defaults chosen from those that exist).
- Zoom/pan with synced axes (Zoom in/out/Earlier/Later/Fit buttons, Ctrl+scroll, horizontal scroll, right-drag pan, double-click reset); finer detail re-queried 0.3 s after zoom settles; live session refreshes every 5 s.
- Brush select enables Export selection / Share selection / Create incident report (set AppState selection/export and navigate), plus Zoom to / Clear selection. Click picks a test/event/etc. into a detail card with "Open in Results" style links.
- Session picker (live or any stored session, newest first); consumes EvidenceTarget::Metric focus (adds metric, zooms, selects).
- States: empty ("No recordings are stored yet"), error with "Try again", per-lane unavailable reasons (needs permission, unsupported, not present, asleep) via shared widgets, "no samples in range", never a 0 for missing data.
Previous run
- Headline facts; "How the recording ended" with careful wording (assessment chips, reasons, evidence links, "Not known", fixed CAVEAT text verbatim); Final minutes (shared lanes, "last saved sample" marker, window picker, buttons to open whole recording in Timeline / Create incident report); Unfinished tests ("Interrupted — recording ended while test was running"); previous-boot logs (aligned, or exact reason unavailable: permission, no journal, etc.); Missing samples. Session choice priority: focus Session target, own pick, banner notice, analyze default. Empty ("nothing to review") and error states.
Incident
- Confidence summary; four sections ("1. What changed before the failure?", "2. Which measurements and events support it?", "3. What is missing or inconclusive?", "4. Which test narrows it down?") with evidence chips/Open graph links; suggested-test buttons `Set up "<name>" in Stability`; Export Markdown and Share with AI (fill export selection with evidence, navigate to Export / AiAccess). Target resolution: Timeline selection, else chosen session, else newest unterminated, else newest. Empty and error states.
- Stability hand-off I defined: `StabilityHandoff{suggestion_id, spec: TestSpec, rationale, for_findings, session}` stored in egui temp memory under `IncidentView::stability_handoff_id()`; consumer calls `IncidentView::take_stability_handoff(&egui::Context)` (or `peek_`). Interim contract only (see change requests).

MISSING / SIMULATED (honest list)
- Incident "What changed" lists show raw metric/inventory keys (gpu.0.temp, kernel.release) rather than catalogue display names (Timeline shows "GPU temperature"); the analyze report carries only keys, so naming needs the catalogue wired in (app side, not done).
- Stability does not yet consume the hand-off (no AppState field); the button navigates to Stability and stores the hand-off only.
- Timeline brush/zoom are not synced with any other time-graph widget (TimeGraph sync state is private).
- Evidence links go through existing EvidenceTarget variants only; no Timeline-range or Test targets exist, so some clicks open the nearest equivalent view.
- No ctx.confirm used: none of these three views performs a system-changing action (all read-only plus navigation/selection state), so none was invented.
- Jobs pool has 3 workers (the shell's), slightly above the 2-worker test guideline; tests are small and quick.

REAL BACKEND vs DEMO
- Real: store listing/reading and the hypsicare-analyze layer (build_timeline, build_previous_run, build_incident) exercised in tests against tempdir stores written by the real store writer (finished and unterminated sessions, empty store, corrupt store).
- Real but only unit-tested with a scripted CommandRunner: SystemJournal (journalctl --list-boots / previous-boot read, argv only). Never run against the real journal or system.
- Demo only: DemoTimelineData/DemoPreviousRun/DemoIncident (deterministic synthetic world: live, previous-with-Xid-79-and-unfinished-GPU-test, clean, two-boot sessions; covers value, not present, unsupported, needs permission, asleep, gap, running/unfinished tests, density mode, two boots). Labelled synthetic ("demo data" badge in shell).
- UI thread does no I/O; every backend call goes through Async::start.

SCREENSHOTS (offscreen, DISPLAY unset, --demo, 1280x720, directory <repo>/target/ui-shots/)
- timeline-dark.png, timeline-light.png, previous-run-dark.png, previous-run-light.png, incident-dark.png, incident-light.png (via `hypsicare --demo --theme <t> --screenshot <view> <png> 1280x720`)
- timeline-selection-dark.png, timeline-selection-light.png (1280x900, brushed selection + picked test) from the ignored test: `HYPSICARE_SHOT_DIR=<dir> cargo test -p hypsicare-app --test view_timeline -- --ignored` (without the variable it writes under the crate's ../../target/ui-shots, i.e. the worktree's target).
- Look-and-fix rounds: Timeline 2 (round 1: truncated lane labels -> 2-row wrapping, stats label for lanes without samples, overlapping marker label; round 2 on the selection renders: no further defects). Previous run 2 and Incident 2 (tall 1280x1700 and 720 renders): round 1 found nothing needing change; round 2 found only the Incident wording "median 83.5 °C against 70.0 °C than the half hour before", fixed to "... against 70.0 °C in the half hour before" (commit 1f66027).

TESTS / LINT
- cargo clippy -p hypsicare-app --all-targets -- -D warnings: clean (run before the final wording-only commit; the wording change recompiled and passed view_incident).
- cargo test -p hypsicare-app (before last wording commit): all green; lib 124 passed (incl. 8 demo, 5 previous-run, lane unit tests); view_timeline 14 passed + 1 ignored (screenshot writer); view_previous_run 20; view_incident 13 (re-run after wording fix: 13 passed). Covers demo render, exact vocabulary, no "0" for unavailable readings, interactions (zoom/pan/brush/actions/pickers), empty, error, real-store, hostile text (lenient glyph rig), no real files touched. All state under tempdir via HYPSICARE_HOME. No pkexec/systemctl/network/self-tests run; rustfmt applied to owned files only.

CHANGE REQUESTS (shell / widgets / other crates)
1. Add AppState::stability_request (Option<StabilityHandoff>-like) so Stability can consume the hand-off; interim is the egui temp-memory handoff via IncidentView::take_stability_handoff.
2. Re-export StabilityHandoff from views/mod.rs (type currently carries #[allow(unreachable_pub)]).
3. Make the TimeGraph sync/zoom state public so other graphs can share the Timeline axis.
4. Add EvidenceTarget::Timeline{session, range, origin} and a Test target so evidence links can land precisely.
5. Provide a shared real JournalSource adapter (mine, SystemJournal in previous_run.rs, is app-local).
6. EvidenceTarget::Metric carries no session; Timeline uses the current session when it is focused.
7. hypsicare-analyze incident report should carry catalogue display names (or the app should pass the catalogue) so Incident can show names instead of raw keys.
8. (Info) DemoSource's previous-run session id already matches the demo world ((now-3h, 0xD370)); keep them in sync if either changes.