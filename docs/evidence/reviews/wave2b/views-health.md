BRANCH: worktree-wf_4332fe55-efc-6
COMMIT: 09186d2 ("app: health views", ends with the Co-Authored-By: Claude Sonnet 5.5 line)

VERIFICATION
- `cargo clippy -p hypsicare-app --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-app`: green. That is 129 lib tests, which include 6 Board and 17 Storage unit tests, plus every integration test file. `view_board` has 6 tests and `view_storage` has 9.
- Everything ran headless (DISPLAY and WAYLAND_DISPLAY unset), with no pkexec, no services and no network. The real providers were exercised only against fixture roots and `ScriptedCommandRunner`.
- Screenshots are in <repo>/target/ui-shots/. I looked at them and did at least two look-and-fix rounds per view.
  - 1280x720: board-dark.png, board-light.png, storage-dark.png, storage-light.png.
  - Taller storage shots: storage-sdb-{dark,light}.png (findings), storage-sda-{dark,light}.png (locked, Unlock), storage-dm-0-{dark,light}.png (virtual device), storage-running-{dark,light}.png (self-test progress).
  - Taller board shots: board-tall-dark.png, board-tall-light.png.
  - The extra storage shots come from the test `screenshots_when_asked`, which does nothing unless `HYPSICARE_SHOT_DIR` is set.

FILES (only my own, all in crates/hypsicare-app)
- src/views/board.rs and src/views/board/{provider,demo,tests}.rs
- src/views/storage.rs and src/views/storage/{provider,demo,tests}.rs
- tests/view_board.rs and tests/view_storage.rs
- In board.rs, `card`, `dim` and `finding` are now `pub(super)`. Storage reuses them, so Storage depends on Board's finding and card rendering.

STORAGE vs UI_DESIGN section 5
Implemented:
- A device, partition, LUKS/LVM/md layer, filesystem and mount tree. It has usage bars (warn at 85 %, crit at 95 %), read-only chips, a class chip (HDD, SATA SSD, NVMe, USB, SD/MMC, virtual and so on), other mounts such as NFS and tmpfs, and the scan notes.
- Selecting a device (or any of its rows) opens an identity card. Virtual devices show "Backed by" links to the physical drives.
- Health panel rows: Overall, Temperature, Wear, Media errors, Reallocated sectors, Pending sectors, Power-on hours, Unsafe shutdowns, Interface CRC errors, Critical warning.
  - Overall is worded "Drive reports: passed/failed" and described as the drive's own claim.
  - The `HEALTH_DISCLAIMER` text is shown, and a "What was tried" list shows the exact commands run.
- Evidence-framed findings come from `assess_drive`, with evidence links to events.
- Full attribute table: ATA attributes or the NVMe SMART log, shown through `VirtualTable` with a filter and sorting. Missing cells show the state words, never 0.
- Self-test panel:
  - Short, Extended and Abort buttons each go through `ctx.confirm`.
  - The dialog shows the exact `pkexec hypsicare-helper smart-selftest <dev> <kind>` argv and the pkexec password note.
  - It also shows the drive's estimated duration.
  - Abort is enabled only while a test runs.
  - A progress bar and history are shown. History uses the verdict vocabulary: "No errors detected", "Interrupted — …", and "Problems detected — 1" with "the drive reported: …".
  - Progress is polled every 10 s without privileges.
- "Unlock SMART read…" flow: it appears whenever the health read returns an unlock offer. It shows the exact command and the confirm dialog, then a provider method runs it.
- Related kernel events, using `DeviceEventIdentity` matching. Each has a reason, a confidence chip and an evidence link to Events.
- The fixed footer sentence.
- The UI thread does no I/O. Every call is an `Async` job.

Argv safety:
- The provider runs only argv that start with `pkexec hypsicare-helper`, and refuses anything else.
- For a self-test it also requires the argv to equal the confirmed request's argv.

Missing or simulated:
- "waiting" shows only for the first progress poll after a start. "gap" does not apply to storage (no time series), so it is not drawn.
- No history graph and no "previous reading" baseline. Findings are always "new", and trend rules say they have nothing to compare against.
- The unlock result is kept for the current view only. Refresh drops it, so the user must unlock again.
- The SMART read does not run `smartctl -d sat` retries.
- Self-test progress needs unprivileged smartctl. If that is denied, the panel shows the state and the history from the health read.
- SCSI self-tests are shown as unsupported.
- The event list is capped at 40 rows.

BOARD vs UI_DESIGN section 5
Implemented:
- Grouped sensors (Temperatures, Fans, Voltages, Power) with mapping-confidence chips: "chip label" and "generic input — mapping uncertain".
- A "driver alarm" chip, limits shown only when they are values, and a closest-nominal-rail guess for voltages.
- Sparklines from the live histories where a series exists, otherwise "no history".
- EDAC, PCIe AER and machine-check sections with last-seen times (UTC, age, "Open event" evidence link). Absence is explained ("says nothing about the memory").
- Findings with confidence chips and "Not known / Next", a "What was checked" section, the header disclaimer, and auto-refresh every 5 s.

Missing:
- No rail-plausibility badge.
- `board_findings` is called with no baseline, so findings are always "new".
- Real-mode sparklines depend on history ids of the form `hwmon.<chip>.<label>` matching what the collector records. I did not verify this.

REAL BACKEND vs DEMO ONLY
- Real code (LiveStorage and LiveBoard) uses `scan_storage` with statvfs, `HealthReader`, `assess_drive`, `BoardCollector`, and kernel events from the journal with a kmsg fallback (cached for 60 s).
- It is exercised only against fixture roots and scripted runners. I never ran it against the real machine, and never ran a real pkexec, self-test or helper.
- Demo mode (`--demo` and the tests) uses deterministic providers. The demo helper only records argv in a log and moves an in-memory state machine.
- Demo covers every data state (value, not present, unsupported, needs permission, tool not available, waiting, asleep, read failed), plus happy and refused helper outcomes, an empty machine and a failed scan.
- Constructors for tests: `StorageView::{demo_recording, demo_refusing, demo_without_tools, demo_empty, demo_scan_failed, live}` and `BoardView::{demo_desktop, demo_server, live}`.

CHANGE REQUESTS (none done by me, not my files)
1. hypsicare-health `HelperInvocation` emits a bare `pkexec hypsicare-helper <verb> <dev>`. The real helper is `/usr/libexec/hypsicare/hypsicare-helper-<class> <verb> ...`. It prints a JSON `Envelope{ok,verb,data?,error,…}`. `parse_helper_output` expects raw tool JSON.
   - The Storage provider unwraps the envelope itself in `unwrap_envelope`. The shown and run argv is the bare form, from one function.
   - Please make `HelperInvocation` emit the per-class libexec path and make `parse_helper_output` unwrap the envelope.
2. Health findings' evidence text uses Debug formatting (for example "min None, max None, crit Some(105.0)"). It should be human text.
3. Evidence links on long pages can sit below the fold. The shell cannot scroll a link into view, so tests need tall harnesses. This is not a shell bug.
4. `StatvfsProvider` can block a job thread on a hung network mount. A timeout in the scan would help.
5. `confirm_dialog` has no cancel-by-id for a stale pending request. This is minor.
6. Shared helpers `card`, `dim` and `finding` would belong in widgets rather than being imported from Board.