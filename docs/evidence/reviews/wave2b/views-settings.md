SETTINGS ASSIGNMENT REPORT

Branch: worktree-wf_4332fe55-efc-10
Commit: 9b573e2 ("app: settings views"), working tree clean.
Checks run: `cargo clippy -p hypsicare-app --all-targets -- -D warnings` is clean. `cargo test -p hypsicare-app` is green: 137 unit tests plus glyphs 2, hostile 1, recorder_link 2, review 12, screenshot 3, shell 11, view_settings 7. I used a private target dir (target/agents/settings) because the shared app-system dir was being overwritten by another agent's build.

IMPLEMENTED

1. Real recorder link. This is `RealRecorder` in crates/hypsicare-app/src/services/recorder.rs.
   - Status and overhead:
     - Status is polled off the UI thread with `probe_with_timeout`.
     - No daemon but a binary found gives NotRecording. No binary, an unresponsive daemon or a daemon shutting down gives Unreachable, with the reason.
     - Overhead is cached for the status bar, and nothing is invented. Unavailable readings stay unavailable.
   - Commands:
     - Start spawns the detached `hypsicared --no-record` if none runs, then calls `StartRecording` with the configured `RecorderConfig`. AlreadyRecording counts as success.
     - Stop, Annotate and `set_config` (live patch, with a report of what applied and what is deferred) each use a fresh connection.
     - Stop on an already-idle daemon is Ok, so a stale pill never produces an error toast.
   - Test records:
     - A bounded queue (1024) with one delivery thread that reconnects.
     - Only the four test record kinds are accepted. Counters track queued, sent, failed and dropped, and the last error is kept.
     - The `ForwardingTests` decorator, wired in `services::live()`, forwards runner events without touching testctl.rs.
   - Other links:
     - `detail()` returns the full daemon status, and `previous_run_notice()` is derived from it.
     - `daemon_binary()` serves the login unit.
     - `--demo` and tests use `FakeRecorder`, which records `set_config` and `test_record` in `calls()` and carries `demo_status()` for the demo.
   - Real link integration test, `tests/recorder_link.rs`:
     - It starts a real hypsicared child under a /tmp HYPSICARE_HOME, with `--no-events --no-services --no-inventory` and cpu and memory collectors only. It builds the binary if the test run has not.
     - It drives the link through not-recording, start, status recording and the configured interval reaching the daemon. It then forwards 3 test records (sent 3, failed 0, dropped 0), annotates and stops.
     - It reads the store back: one session ended with CleanStop, test_started, test_progress and test_finished in order, metrics present, and exactly one annotation event.
     - A second test covers a missing binary, which reports Unreachable and names hypsicared.

2. Settings view, in src/views/settings.rs and src/views/settings/{form,provider,recorder_section,interface,privacy,paths_section,about,tests}.rs.
   - Recorder section:
     - A status card with a Start/Stop pill that uses painted glyphs. The 7 overhead readings are laid out compactly, with exact states per reading and per collector and event source.
     - A previous unterminated-session note.
     - An options form with these fields:
       - interval (accepts "500ms" or "2s");
       - checkpoint period;
       - session, total and free-disk size limits;
       - retention days;
       - collectors;
       - events and metrics on/off;
       - event severity;
       - network monitor with an opt-in probe checkbox.
     - Inline errors use the recorder's own limits. Buttons are Save, Save and apply now, Revert and Defaults.
     - Start on login shows the unit text and the exact command, `systemctl --user enable|disable hypsicared.service`, in `ctx.confirm`. Tests never run it.
   - Interface section: theme, repaint cap and °C/°F, applied through AppState and the existing config mechanism.
   - Tests section: default workers (automatic or fixed, 1 to 4096) and memory safety margin (5 to 50), validated inline.
   - Privacy section: IP policy, extra host, user and SSID names, and a live before/after preview using `Redactor` with a replacement summary.
   - Paths section: all directories, Open folder (disabled in demo), and disk usage of retained sessions against the cap, with free space.
   - About section: version, GPL-3.0-or-later notice, "Logo artwork by the project owner.", and the third-party notices (bundled text or a placeholder).
   - Persistence: `[recorder]` and `[privacy]` in config.toml use atomic read-modify-write that preserves other tables, refuses invalid TOML and validates with the recorder's own `from_shared_toml`.
   - Development aid: the env var HYPSICARE_SETTINGS_SECTION=<name> opens a given section, used for `--screenshot` review.
   - Accessibility: all text inputs and combo boxes are labelled, as kittest enforces.

REAL VERSUS DEMO
- Normal mode: `RealRecorder` and `RealSettings`. This means real config.toml I/O, `df -P -B1` for free space, `systemctl --user is-enabled|enable|disable`, and real folder opening.
- `--demo` and tests: `FakeRecorder` with the demo status (every state seeded) and the in-memory `DemoSettings`. No file, `systemctl`, `df` or file manager is ever touched. Demo shows "(demo) ... nothing on this machine was changed".

TESTS ADDED
- src/views/settings/tests.rs, 19 headless kittest tests. They cover:
  - exact states and no bare zero for unavailable readings;
  - not-running and unreachable recorder;
  - inline form errors;
  - save, and save-and-apply reaching `FakeRecorder.calls()`;
  - a failing save;
  - the confirm dialog showing the exact command, confirm then `set_login`, and cancel doing nothing;
  - no daemon binary, and a missing systemctl;
  - privacy preview and save;
  - paths with open-folder disabled in demo, and unreadable free space named, not zeroed;
  - about with and without notices.
- tests/view_settings.rs, 7 whole-app demo tests: navigation, vocabulary, the login confirm flow with the config file unchanged, interval validation, privacy and paths, about, units.
- tests/recorder_link.rs, the 2 real-daemon tests above.
- recorder.rs unit tests: pill-state mapping, a full queue refused and counted, `ForwardingTests`, `previous_run_notice`.

SCREENSHOTS
1280x720, dark and light, in <repo>/target/ui-shots/. Names: settings-<section>-<dark|light>.png for recorder, interface, tests, privacy, paths and about, plus settings-dark.png and settings-light.png for the default Recorder view.

Two look-and-fix rounds:
- Round 1 caught tofu glyphs in the status chips (replaced with painted glyphs), an over-tall status card (now a 4-column readings grid) and unlabelled inputs.
- Round 2 caught an unreadable progress bar (text moved to a caption) and the privacy sample box lacking an accessible name.

MISSING / LIMITS
- Settings changes to the net monitor and event severity need a daemon restart. The UI says so, and `live_patch` lists them.
- The file cannot express "no cap", so size limits must be at least 1 MiB.
- Open folder and the real systemctl paths are not exercised by tests, by design.
- The Settings button in the nav rail sits below the fold at 720 px high, because the rail scrolls. Tests use `scroll_to_me`.

CHANGE REQUESTS FOR OTHERS
1. config.toml has a write race. The app, the recorder and the user can write it concurrently, and my read-modify-write is atomic but not locked.
2. `RecorderStatus::Recording.bytes` should be a `Reading<u64>` (currently a plain u64, so "not sampled" reads as 0 B).
3. `[privacy]` is saved but not yet consumed by Export or AI access. Those must build their Redactor from it.
4. `PrivacyPolicy` is not exported from the crate. Export and AI access need it exported (or moved to hypsicare-core).
5. services/mod.rs (not mine) got minimal edits to wire `RealRecorder`, `ForwardingTests` and the demo detail.
6. The "asleep" state does not apply to anything in Settings.
7. Shared CARGO_TARGET_DIR collisions between agents (app-system) produced a stale stub binary during screenshots. Agents should use separate target dirs.