PROC-HW REPORT (Processes and Hardware views)

BRANCH / COMMIT
Branch worktree-wf_4332fe55-efc-3, worktree <repo>/.claude/worktrees/wf_4332fe55-efc-3.
Final commit 6c08b38 "app: hardware view honesty fixes (empty lists, demo consistency, unlock disabled in live mode)", on top of 2c80476 "app: processes and hardware views". Both commits end with the Co-Authored-By trailer. The working tree is clean.
I edited only the files I own. No third-party dependency was added.

FILES
- crates/hypsicare-app/src/views/processes.rs, plus processes/model.rs and processes/provider.rs
- crates/hypsicare-app/src/views/hardware.rs, plus hardware/{provider,sections,compare,demo}.rs and hardware/demo_inventory.json (a copy of hypsicare-inventory/tests/golden/amd-desktop-nvidia.json)
- crates/hypsicare-app/tests/view_processes.rs and tests/view_hardware.rs

VERIFICATION
- cargo clippy -p hypsicare-app --all-targets -- -D warnings is clean.
- rustfmt was run on my files only.
- cargo test -p hypsicare-app is all green:
  - lib: 134 passed
  - glyphs: 2
  - hostile: 1
  - review: 12
  - screenshot: 3
  - shell: 11
  - view_hardware: 19
  - view_processes: 26
  - doctests: 1 passed, 1 ignored
- One test in each view file (screenshots_of_view_states_when_asked) is env-gated on HYPSICARE_SHOT_DIR. It passes trivially and does nothing unless that variable is set. I ran it with the variable set to produce the state shots below.
- Workstation safety: every other test file (shell, review, screenshot, hostile, glyphs) builds the app through demo_init, with ServiceParts::demo (synthetic=true). So no test in the crate visits Processes or Hardware with the real collectors. My own tests use the demo providers, or Hardware over the fixture tree with an empty ScriptedCommandRunner (no tool is spawned).
- Nothing ever ran pkexec, sudo, systemctl mutations or probes. No window was opened (DISPLAY and WAYLAND_DISPLAY were unset).

SCREENSHOTS (all under <repo>/target/ui-shots/)
- CLI, 1280x720 --demo --screenshot:
  - processes-dark.png, processes-light.png
  - hardware-dark.png, hardware-light.png
- Processes states (1090x560, from the env-gated test):
  - processes-wide-flat-{dark,light}.png
  - processes-wide-tree-{dark,light}.png
  - processes-empty-{dark,light}.png
  - processes-failed-{dark,light}.png
- Hardware states (from the env-gated test):
  - hardware-expanded-{dark,light}.png: every section open, 1090x5400
  - hardware-compare-{dark,light}.png: compare mode, which --screenshot cannot reach
  - hardware-failed-{dark,light}.png: scan failure
- Look-and-fix rounds done and looked at:
  - Processes, round 2: the table overlapped the side panel at 1280 px because column gaps were not counted in visible_columns. Fixed with COL_GAP and a unit test. Also added a tooltip on the Net header, and the "Showing X of Y" line is hidden when there are no processes.
  - Hardware round 1: the first-frame Section text style panic in the tests, and the PCIe table overflowing the width. Fixed with truncated cells, hover for the full text, and a horizontal scroll fallback on tables.
  - Hardware round 2: compare rows overlapped text for long added/removed values. Fixed with a short-value-inline or separate-line layout. Unavailable kinds in diffs now read as words (for example "unavailable (needs permission)") instead of "PermissionDenied". The default-open sections were retuned so the 1280x720 shot shows Memory with the unlock block and the start of GPU.
  - Hardware honesty pass: the demo iGPU had inherited NVIDIA PCI ids and kernel parameters, now fixed. Empty lists render "none" and empty strings render "(empty)", never a blank cell.

PROCESSES VIEW (UI_DESIGN section 5), read-only
Implemented:
- Searchable table, with a tree/flat toggle, that is virtualised: a test renders 5000 processes with fewer than 60 rows laid out.
- All 11 columns: name, PID, user, CPU %, memory, GPU %, VRAM, disk I/O, network (Net), service/unit, cgroup.
- Click-to-sort headers, cycling big-first, small-first, off. Values that are unavailable sort last in both directions, never as zero.
- Controls: Hide kernel threads (default on), Pause, Expand all / Collapse all, and GPU users only (disabled when GPU data is unavailable).
- The top-bar search is ANDed into the filter, with a "Clear top-bar search" button.
- Refresh every 2 s in a background job. If a refresh fails, a "refresh failed" chip is shown over the stale model. A first-load failure shows a box with "Try again".
- Side panel (selection kept by pid and start time):
  - command line with a copy button;
  - unit, with "Open unit in Services" (sets the search to the unit and opens the Services view; scopes are explained instead of linked);
  - slice and cgroup;
  - details (state, user, parent link, children, threads, CPU, and so on);
  - related events (job over events.recent(500), filtered by pid, unit or name);
  - a "process ended" chip with the last known values.
- Missing data is a glyph plus a hover word, and a shared state label in the side panel. All states are exercised in the demo: needs permission, not present, unsupported, asleep, read failed, waiting, plus a hostile name (bidi, control characters).
- The demo is clearly synthetic: a "synthetic data" chip and "demo-" names.
Missing or simulated, honestly:
- Network is always the compact "unsupported" state. There is no per-process network source in the backend.
- Related events are real only when an event source exists. The live app currently wires NoEventSource, so live mode shows a state instead of events.
- In tree mode a sort orders siblings only (children stay under their parent), so a hot descendant can sit below a low-CPU parent. Flat mode is the answer.
- Columns drop right-most first on narrow tables. With the side panel open at 1280 px the Disk, Net, Unit and Cgroup columns are hidden. Close the panel to see them, or widen the window.
- No kill or renice (read-only by design).

HARDWARE VIEW (hypsicare-inventory)
Implemented:
- Header: "Snapshot saved <UTC date>" (newest readable snapshot, or "No snapshot saved yet"), [Save snapshot], a [Compare with] menu with a caret, plus Re-scan, Expand all, Collapse all and a synthetic chip.
- A collapsible "Saved snapshots (N)" list with per-row Compare. An unreadable file is listed as "read failed" with its error and is disabled in the Compare menu.
- Sections, all collapsible:
  - CPU & topology (grid, flags, a topology table);
  - Caches;
  - Memory modules & timings (totals, DIMM table, EDAC, SPD);
  - GPU, per card, with a Driver block: kernel driver, module version, source hash, NVIDIA flavour chips (proprietary or open kernel module), in-tree or out-of-tree chips, a taint chip, Mesa, Vulkan, OpenGL, firmware files, kernel parameters, package, update available, and "Last driver reset" as an unsupported state;
  - PCIe devices with Link now and Link max, a degraded link flagged with a warn chip, row tint and hover note, and a warn line under the table;
  - Motherboard;
  - BIOS/UEFI;
  - Firmware (fwupd state);
  - Drives;
  - Network adapters;
  - USB devices;
  - Kernel, distribution & drivers (taint chips, cmdline, loaded modules with out-of-tree ones first).
- Compare mode (a job that loads the old snapshot and runs diff(old, current)):
  - A summary line (changes, notable, changed, added, removed).
  - A "Notable only" filter.
  - Changes grouped by section.
  - Each row shows kind, class chip (BIOS, microcode, kernel, GPU driver, memory modules, PCIe link, drive firmware), the item, the field, and old then new with a painted arrow.
  - Notable rows are tinted warn.
  - "Exit compare", and "No changes" for an identical snapshot.
  - Compare is recomputed after a re-scan.
- Unlock block for root-only DIMM details: an explanation, the exact command "pkexec /usr/libexec/hypsicare/hypsicare-helper-dmi-read dmi-read" in monospace, Copy command, and an "Unlock..." button.
  - The button calls ctx.confirm with the command shown and PasswordPrompt::Pkexec.
  - If confirmed, it starts a job that calls provider.unlock(argv).
  - The tests assert that the fake receives exactly that argv, and that Cancel calls nothing.
  - The board and chassis serials, the product UUID and the product serial show "needs permission" with a caption that no helper verb exists for them (only dmi-read exists, for memory), and no command is offered.
- Every data state is exercised in demo: value, not present, unsupported, needs permission, tool not available (vulkaninfo, fwupd), waiting, asleep, read failed. There are also two GPUs, a degraded PCIe link, an NVMe drive, a baseline snapshot saved two days earlier with 18 differences (13 notable), and one corrupt snapshot file.
Missing, simulated or limited:
- Unlock is DISPLAY-ONLY in live mode: the live provider's can_unlock() is false, so the button is disabled with a hover note, the copy-command and terminal route is explained, and nothing is spawned. In demo mode the button works against a recording fake that never runs anything. The privileged helper client is not wired in.
- Last driver reset is always "unsupported": the kernel exposes no such value.
- The live scan collects what hypsicare-inventory collects. The InventoryCollector with the real runner may run read-only tools (nvidia-smi, vulkaninfo, ethtool, dmidecode, and others) when the real app is used.
- The real Hardware provider was NEVER run against the live machine. It was exercised only against the inventory fixture tree with an empty ScriptedCommandRunner, saving, listing, loading and comparing under a temp HYPSICARE_HOME.
- Snapshot ids are validated against [A-Za-z0-9-] before they become paths.

REAL BACKEND vs DEMO-ONLY
- Processes, live: the real ProcessCollector reads /proc, and the real GpuCollector usage share is joined. It was tested against the real /proc in a unit test, without GPU, and against synthetic data otherwise. Demo-only: the GPU values, the failure and vanishing-process scenarios, and the related events. NoEventSource is the real events source, so live shows an events state.
- Hardware, live: the InventoryCollector, plus save_snapshot, list_snapshots and load_snapshot, plus diff. Demo-only: the saved baseline, the corrupt file, the iGPU, the NVMe drive, the degraded link, and the unlock fake.

CHANGE REQUESTS (outside my files)
1. SamplerLink should expose an Arc<ProcessSnapshot>, so Processes does not run its own ProcessCollector and GpuCollector.
2. Add an EvidenceTarget variant that carries a unit for Services. Today the unit is passed through state.search.
3. Wire a real EventSource (currently NoEventSource) so Processes related events work live.
4. Wire dmi-read execution through the privileged-helper client, and re-scan with its output (InventoryOptions::dmidecode_output). Then HardwareProvider::unlock and can_unlock can be enabled.
5. A per-process network source (Net column).
6. VirtualTable has no tree or stable selection support, so Processes uses its own egui_extras TableBuilder.
7. Shared test-harness helper in headless: kittest re-applies its own theme after with_context_setup, so a view that uses theme::section_style() on its first frame panics ("Failed to find Name(Section)"). My tests guard that by skipping the first frame. A shared fix would help other views.
8. hypsicare-inventory diff: degraded is in VOLATILE_FIELDS but degraded_width is not, so compare mode shows a non-notable "degraded width false -> true" row beside the notable PCIe link width change.

NOTES
- ConfirmState dialog drawing: the view tests call confirm_dialog themselves, as the shell does.
- kittest's missing-glyph policy is Panic, and tests/glyphs.rs allows only a short list of non-ASCII glyphs in source. I used "\u{...}" escapes (middle dot, ellipsis, em dash) and painter shapes for arrows and carets, with no curly quotes.
