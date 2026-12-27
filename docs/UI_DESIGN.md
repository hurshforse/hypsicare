# Hypsicare — interface design

Binding for `hypsicare-app`. The implementer may choose widget internals; navigation, layout,
wording of states, and theme tokens come from here.

## 1. Principles

1. **The investigation is the product.** From any screen the user is one click from: start/stop recording, what is running, and "what happened last time".
2. **Honest instruments.** A number on screen is a measured number. Anything else is drawn as a *state*, never as `0`, never as an empty graph that looks idle.
3. **Evidence is linkable.** Every finding, badge and report line opens the original event or the metric window it came from.
4. **Calm under load.** The UI stays at interactive frame rates during stress tests: all views render from snapshots; the UI thread never does I/O. The window is drawn when there is something new, not at a fixed rate: at most the repaint cap of the settings (30 Hz by default, 5 to 60 Hz) while the user interacts, 10 Hz when unfocused, 4 Hz during CPU/RAM tests unless the user is interacting; with nothing happening it only keeps a heartbeat of 2 Hz (4 Hz while a test runs or when sampling faster than twice a second, 1 Hz when unfocused), and the status bar says *UI idle*. A finished background job wakes it at once. So a view that animates or waits asks for its own next frame (`request_repaint_after`), never for "as soon as possible", and uses `widgets::spinner`, not egui's.
5. **Nothing destructive by accident.** Any action that changes the system (service control, self-test start, write tests, driver changes) shows what will happen, needs an explicit confirm, and says when a password prompt will follow.

## 2. Theme tokens

Dark is the default ("Night plumage"); light ("Eggshell") is a full second theme, not an inversion; black ("Deep night") is darker than dark, for those who want it: true black window, deeper grounds and a slightly softer text, with the dark theme's other colours. The palette is taken from the Hypsicare logo: deep navy ground, feather green, cream, and the amber of the bandage.

| Token | Dark | Light | Black | Use |
|---|---|---|---|---|
| `bg.window` | `#07131f` | `#f6f3ea` | `#000000` | window |
| `bg.panel` | `#0b1c2b` | `#fffdf7` | `#04090e` | side rail, panels |
| `bg.raised` | `#11283a` | `#ece8dc` | `#0a131b` | cards, table header, inputs |
| `bg.hover` | `#193549` | `#e0dccd` | `#14222d` | hover/selection |
| `line` | `#213d52` | `#d2cdbb` | `#1a2a36` | separators, grid, track of a progress bar |
| `line.control` | `#587890` | `#807b69` | `#587890` | outlines of buttons, checkboxes, radio buttons and text fields (3:1) |
| `text.strong` | `#fffbf0` | `#000a14` | `#f6f1e3` | sub-headings, titles of findings (the bundled face has no bold) |
| `text` | `#dedbce` | `#1f3344` | `#d3d0c4` | primary |
| `text.dim` | `#b0bfc3` | `#3d4f5c` | `#b0bfc3` | secondary |
| `text.faint` | `#92a3ac` | `#525d63` | `#92a3ac` | captions, disabled |
| `accent` | `#f0a92e` | `#805104` | `#f0a92e` | primary action, selection, focus ring |
| `accent.2` | `#3fb58a` | `#13674d` | `#3fb58a` | links, secondary emphasis |
| `ok` | `#5fc98b` | `#17683c` | `#5fc98b` | completed with no errors detected |
| `warn` | `#f08c3a` | `#904606` | `#f08c3a` | suspected / needs attention |
| `crit` | `#f37a7a` | `#a82929` | `#f37a7a` | verified error, failure |
| `info` | `#6aa9f0` | `#2159a6` | `#6aa9f0` | neutral notice |

Series colours (same in every graph, light only adjusts lightness, black uses the dark values): CPU `#6aa9f0`, GPU `#5fc98b`, RAM `#c58af9`, VRAM `#f78fb3`,
Disk `#e3aa3c`, Network `#4fd1d9`, Temperature `#ef7a5b`, Power `#f2d35e`, Fan `#9fb4c0`.

Type: egui's bundled proportional face for text, bundled monospace for all numbers that update (tabular alignment; drawn at 98 %, which puts it on the line of the words beside it), sizes 12.5 body / 11 caption / 15 section / 20 page title.
Spacing unit 4 px; cards have 12 px padding, 6 px radius, 1 px `line` border, no shadows. Minimum window 480×480. Every view must work from 480×480 to 2560×1440 in egui points and at any UI scale: nothing clipped sideways or overlapping, everything reachable by vertical scrolling, and large windows used sensibly. State is never shown by colour alone; text and labels keep a contrast of at least 4.5 (tested).

## 3. Data-state vocabulary (used everywhere, identical wording)

| State | Glyph + text | Colour | Tooltip pattern |
|---|---|---|---|
| value | the value | `text` | source path / API |
| not present | `—  not present` | `text.faint` | "This machine has no ⟨thing⟩." |
| unsupported | `⊘  unsupported` | `text.faint` | "⟨Driver/kernel⟩ does not expose ⟨thing⟩." |
| permission denied | `🔒 needs permission` | `warn` | "Readable only by root. ⟨Unlock…⟩ runs: ⟨exact helper command⟩" |
| service absent | `⏻  ⟨tool⟩ not available` | `info` | "Install ⟨package⟩ or start ⟨service⟩ to see this." |
| not sampled | `…  waiting` / `·· gap` | `text.faint` | "No sample yet" / "No data recorded from ⟨t1⟩ to ⟨t2⟩ (⟨reason⟩)." |
| error | `!  read failed` | `crit` | error detail |

Graphs draw gaps as breaks with a faint hatched band, never as a line to zero. Min/max/avg ignore gaps and show `n` and the count of missing samples on hover.
(Glyphs must exist in the bundled fonts; otherwise draw them with painter primitives. No emoji fonts are assumed.)

Verdict vocabulary (tests): **No errors detected** (`ok`, never "PASS" or "Healthy") · **Errors verified — N** (`crit`) · **Interrupted — ⟨reason⟩** (`warn`) ·
**Problems detected — N** (`warn`; completed, found problems that are not deterministic mismatches, e.g. packet loss) · **Could not run — ⟨reason⟩** (`crit` outline) · **Unsupported — ⟨reason⟩** (`text.faint`). Findings carry a confidence chip: **Verified** / **Suspected** / **Uncertain**.

## 4. Window frame

```
┌──────────────────────────────────────────────────────────────────────────────────────────────┐
│ ◆ Hypsicare   ● [Recording 01:23:45 · 11.8 MiB · saved 3 s ago]  [2 tests running]  [Stop all]     [range: Live · 5 min ▾] │
├───────────────┬──────────────────────────────────────────────────────────────────────────────┤
│ MONITOR       │  ⚠ The previous recording ended without a clean stop at 02:14:07. [Review previous run]  [Dismiss]   │
│  Overview     │──────────────────────────────────────────────────────────────────────────────│
│  Processes    │                                                                              │
│  Hardware     │                              active view                                     │
│ TEST          │                                                                              │
│  Stability    │                                                                              │
│  Hypsi Bench  │                                                                              │
│  Results      │                                                                              │
│ HEALTH        │                                                                              │
│  Storage      │                                                                              │
│  Board        │                                                                              │
│ SYSTEM        │                                                                              │
│  Devices      │                                                                              │
│  Services     │                                                                              │
│  Events       │                                                                              │
│  OS stability │                                                                              │
│ NETWORK       │                                                                              │
│  Network      │                                                                              │
│ INVESTIGATE   │                                                                              │
│  Timeline     │                                                                              │
│  Previous run │                                                                              │
│  Incident     │                                                                              │
│ SHARE         │                                                                              │
│  AI access    │                                                                              │
│  Export       │                                                                              │
│ ─────────     │                                                                              │
│  Settings     │                                                                              │
├───────────────┴──────────────────────────────────────────────────────────────────────────────┤
│ sampling 1 s · UI idle · dropped 0 · recorder overhead 0.3 % CPU, 1.1 kB/s · no root          │
└──────────────────────────────────────────────────────────────────────────────────────────────┘
```

- **Width classes**: compact (under 600 points), medium (under 960), wide. The full rail (196 pt) is docked from 960 pt of window width; below that the menu button in the top bar opens it as an overlay drawer, which closes on a choice, `Esc` or a click outside. On a wide window the same button hides and shows the rail (saved).
- **Top bar** degrades in steps and never clips or overlaps: the word mark goes, then the recorder pill shortens (`Recording 01:23:45`, then the clock; the full text is in its tooltip and menu). If that is not enough, the range moves to a second row and the first row is fitted again from the full bar (in compact width it stays on the first row when shorter texts make room for it); after the same steps it shortens the tests chip, drops the logo and *Start recording*, shows the pill as its glyph alone and finally drops the tests chip. *Stop all* is visible whenever tests run, and the drawer has one of its own. The pill keeps the width of its widest text while a recording goes on, so nothing beside it moves.
- **Search**: a view that filters by text has one field for it, on its page, and `Ctrl+F` leads there. The other views ignore it. A small filter inside a card (Network tables, drive attributes, Timeline metrics) belongs to its card and is reached with `Tab`. The top bar has no search box.
- **Compact previous-run banner** (compact width, or under 500 points high): one line, *Previous run did not end cleanly*, with its two buttons (*Unclean stop* and *Review* under 400 points wide); the whole sentence is the tooltip.
- **One button height** (`BUTTON_HEIGHT`, 24 points) for buttons, checkboxes and fields, with `CONTROL_PADDING` around the text, so that words, numbers, buttons and fields of a row stand on one line; the button that starts tests (Stability, Hypsi Bench) is `MAIN_BUTTON_HEIGHT` (32). Filter chips may be lower. Outlines of controls use `line.control`.
- **Header**: title, subtitle and controls share a row when they fit; the subtitle is at most about 90 characters wide. The control that reads something again is always **Refresh**.
- **Loading** is a spinner, *… waiting* and *Reading the …* (`loading`); a view's headline count is body text (`summary_line`).
- **Keyboard**: `Tab` scrolls the focused control into view; opening details in a narrow view starts at the top of the page. A table keeps its cursor row in the window (its own rows and the page around it) until the pointer or wheel is used; `Enter` does not move the cursor. Details opened by keyboard in a narrow view take the focus to *Back to the list*, which returns it to the row; `Esc` still goes back.
- **Page scrolling**: every page's scroll area has an id of its own.
- **First window**: 1280×800, else maximised where the screen has no room for it beside a title bar and a panel. eframe's own clamp to the monitor is off.
- **Banners** put their buttons on their own row when narrow; the text wraps. The **status bar** drops its least important parts (the full line is its tooltip).
- **Appearance controls**: at the right of the status bar `− 125 % +` (the value opens a menu with the steps and *Automatic*) and a System / Light / Dark / Black switch with painted glyphs; in compact width they are at the foot of the drawer.
- **Theme**: System (follow the desktop's colour scheme), Light, Dark (default) or Black (*Deep night*; `black` in `config.toml` and `--theme`, `darker` is accepted too). The desktop is asked only while System is chosen; without a readable preference it is dark, and System never picks Black.
- **UI scale**: Automatic (default; 100 %, 125 % from 2200×1200, 150 % from 3400×1900, never below 100 %) or a fixed 75–200 %. `Ctrl++`, `Ctrl+-` and `Ctrl+0` (automatic) change it. A small window limits an enlargement so that its shorter side keeps 320 points (never below 100 %); the saved choice is kept and Settings says what is drawn.
- **Selection** is marked by more than its tint: an accent bar at the left of a selected table row and an accent outline on a selected label or button.
- **Scroll bars** run in the page margin and never over content (`scroll_bar_room`).
- **Details panel** of a list (`master_detail`): 28 % of the width on a large window, at most 400 points, ending 8 points above the status bar.
- **Disabled main button**: neutral, not amber, with its label still readable.
- **Number columns**: a state may show only its sign in a narrow cell; its words are in the tooltip and the accessible name.
- **Cards in one row** are equally tall (`grid_card`).
- **Headings and strong text** use the colour `text.strong`.
- **Demo data**: a screen that shows demo data says so with a `demo data` chip.
- **View layout helpers** (`widgets`): `page_header`, `master_detail` (list beside details; narrow: list, then details with *Back to the list*), `card_grid`, `page_scroll`, table column priorities, `primary_button`, `selectable_label` / `selectable_value` (use them instead of egui's).
- **Menus** have the padding of other buttons; lines of text in them stand in line with the entries, and a button in a row of a menu looks like a button. A drop-down list shows up to eleven entries before it scrolls.
- **Dialogs** (`confirm::dialog_frame`): panel ground, a 1 px `line.control` outline, 16 px inside. The action is the filled button (`crit` when it destroys something), *Cancel* stands beside it; the command that will run is shown over the whole width.
- **Messages** (toasts): a sign for the level (`i`, a check mark, a warning triangle, `!`), a light tint of its colour over the panel ground, and a finished sentence (*Note added to the timeline.*). A click dismisses one; its tooltip says so.
- **Focus and pointer**: every control shows both. A rail item under the pointer gets a tint weaker than the selection, the one with the keyboard focus an accent outline. `Tab` walks each bar from left to right.
- **Recorder pill**: `○ Not recording  [Start recording]` / `● Recording …` / `◐ Recorder unreachable`. Its menu: stop, add a note to the timeline, recorder settings, "keeps running when this window closes".
- **Tests chip**: lists running tests with progress and per-test stop; *Stop all* is always one click.
- **Previous-run banner** appears when the newest earlier session has no clean end. Wording never says "crash" on that evidence alone.
- Rail items show badges: red dot = verified errors, amber = suspected findings, number = failed units, etc. Keyboard: `Ctrl+1…8` rail groups (one per group), `Ctrl+R` toggle recording, `Esc` closes dialogs, `Ctrl+F` focuses search, `Ctrl+.` stop all tests, `F11` Hypsi Bench in full screen and back.

## 5. Views

Narrow layouts: a list with a side panel (`master_detail`) shows the list, then the details with *Back to the list*; tables drop columns by priority and say which; card grids reflow to one column; every page scrolls vertically. The sections below describe the wide layout and what changes when narrow.

**Overview** — a 3×2 grid of live cards: CPU, GPU, Memory, VRAM, Disk, Network. Each card: big current value, sparkline area graph over the selected range,
`min / avg / max`, and two or three secondary readings (CPU: frequency, temperature, power, throttle count; GPU: temperature, clock, power, fan (rpm, or percent when the driver reports only a duty), driver package, driver update state and a compact last-reset line (day and boot; the whole line is the tooltip); Memory: used/cached/swap, pressure; Disk: read/write, busiest device; Network: down/up, active interface).
Clicking a card expands it to a full-width detail graph with per-core / per-device series toggles. Controls: sampling interval (0.25–10 s), range (1 min–24 h). The last 24 h since start are kept in memory; earlier time is read from the active recording when one is running, and only for the time before the in-memory histories begin (a recording that started later adds nothing). A note above the cards follows the recorder: no recorder and no recording (wording and a Start recording button), a recorder that says it records but no readable active recording under this data folder (wording only), reading, a failure with its reason, "started after Hypsicare did", or "read from the recording". Buckets without a value stay missing, never zero. The cards of one row are equally tall; long text is cut with an ellipsis and the full text is the tooltip. Beside the big figure, Memory and VRAM say *used*, Disk *busy time* and Network *download*.
Below: "Top processes" (5 rows) and "Recent notable events" (5 rows) with links to their views.

**Processes** — searchable tree table: name, PID, user, CPU %, memory, GPU %, VRAM, disk I/O, network (if available), service/unit, cgroup. Tree/flat toggle, column sort, row selection shows a side panel (command line, unit, open the unit in Services, related events). No kill buttons in 0.1 (read-only). Columns with no source on this computer (for example GPU or network) are left out, and the note above the table names the columns hidden at this width.

**Hardware** — inventory as collapsible sections (CPU & topology, caches, memory modules & timings, GPU, PCIe devices with link speed/width *current vs maximum* — degraded links flagged `warn` as `degraded`; `slot limit` (the port is the limit, nothing is wrong) and `full link` say why a link is as fast as it is, motherboard, BIOS/UEFI, firmware, drives, network adapters, kernel/distribution/drivers). The GPU section has a **Driver** block: kernel driver and module version, proprietary/open/in-tree, Mesa and Vulkan driver + API versions, VBIOS, firmware files, package and available update, last driver reset — the driver version is also printed on every Hypsi Bench and GPU test result. Header: `Snapshot saved ⟨date⟩ · [Save snapshot] · [Compare with ▾]`. Compare mode shows only changes: added / removed / changed with old → new. Narrow: *Go to section* jumps to a section and lists are stacked.

**Stability tests** — left: component checklist (CPU, RAM, GPU, VRAM, Storage) with per-component options revealed on select; presets row (`Quick check · 5 min`, `Sustained · 1 h`, `Alternating load/idle`, `Custom`); global controls (duration, stop on first error, temperature limit, max errors). A persistent estimate line: "Will use 16 of 32 threads, 8.0 GiB RAM, 0 B disk writes."
Right: live run panel — one lane per running test (phase, progress, errors, time to first error, key rates) above synchronized graphs of temperature, power, clocks, throttling. Finished lanes collapse into verdict rows. RAM lane always shows **covered X GiB of Y GiB installed; Z GiB not accessible while Linux is running** plus a link "When to use an offline memory test".
Under 840 points of page width the two columns become one page with the tabs *Set up* and *Live run*; it turns to the live run when tests run. The Start button and its sentence stay in a foot below the setup. Graphs use one to four columns.
Starting any test offers `Start recording too` if the recorder is off (default on).

**Hypsi Bench** — the picture leads the page at 16:9. Wide: Run/Stop, pinned above the options beside it (the result card joins them from 1500 points; messages then stay left of that column). Narrower: picture, progress and readings, result, options, with Run/Stop pinned at the bottom; detailed quality options sit under *Customise*. Modes: *Benchmark* (fixed frames), *Stress* (until stopped), *Integrity pass*. FPS, frame time and progress are shown off the picture. **Stage**: *Expand* gives the picture the whole window (no bars), *Full screen* (`F11`) the whole screen, at 16:9 on the studio colour. A control strip under it holds Run/Stop and the exits first, then the figures, then the view buttons; it wraps when narrow. `Esc` goes back one step (dialog, full screen, expanded), and going to another view leaves the stage. In full screen with no run the strip lies over the bottom of the picture and hides with the pointer after 3 s without input; in Expand it stays, and during a run it is docked. A run that ends there leaves one line with its result and a button to the result card. The picture draws its own frames: at most 60 times a second on the stage, at the repaint cap on the page, 10 times a second unfocused, none while rotation is paused or the picture is scrolled out of sight.

**Results** — table of all test results across sessions (date, test, preset, verdict, score, duration, session). Select two → comparison (deltas, side-by-side graphs, settings diff, "baseline" tag for user-restored stock settings). Narrow: the comparison takes the page, with *Back to the list* and *Swap baseline and candidate*, and its tables stack.

**Storage** — top: device → partition → filesystem → mount tree with size/usage bars and device class (HDD/SATA SSD/NVMe/USB/other). Selecting a device: health panel (overall, temperature, wear/percentage used, media errors, reallocated/pending, power-on hours, unsafe shutdowns), attribute table, self-test panel (`Short`, `Extended`, progress, history), related kernel events. If health needs privileges: one clear `Unlock SMART read…` button. A fixed footer line: "Hypsicare never writes to raw devices, edits partitions, or repairs filesystems." Narrow: the selected drive's summary comes first, then the device list; a click on a drive scrolls to its result.

**Board** (motherboard & sensors) — grouped sensors (temperatures, fans, voltages, power) with mapping-confidence chips (`chip label` vs `generic input — mapping uncertain`), then hardware error sources: EDAC memory-controller counts, PCIe AER, machine checks, with last-seen and links to events. Header disclaimer: "Evidence worth investigating — not a certification of the board or power supply." A card too narrow for its table shows the same values as stacked entries; none is dropped.

**Devices** — table: device, class, bus address, driver, module, firmware, version, state; filter chips `No driver bound`, `Load failures`, `Suspected conflicts`, `Updates available`. Detail panel shows evidence events and any proposed change with its exact command; nothing runs without confirm. Apply stays disabled (Hypsicare does not apply driver changes in this version): the exact command and a Copy button are shown, and the caption beside Apply reads "the command needs root".

**Services** — search + scope toggle (System / User), filters (failed, running, enabled), table (unit, description, active state, sub-state, startup state, memory, CPU, restarts). Detail: dependencies, restart history, recent log, buttons `Start` `Stop` `Restart` `Enable` `Disable` (each explains the authorization prompt). Without systemd: a clear explanation of what is and is not available.

**Events** — unified log table (time, severity, source, component/unit, process, message) with a filter bar (boot selector, time range, min severity, source chips, component, process, unit, free text, tags). Virtualized scrolling; a density strip above the table shows event counts over time coloured by severity. Detail drawer shows all fields and the origin locator. Buttons: `Add to export selection`, `Show on timeline`.

**OS stability** — findings list grouped *New near an incident / Repeated / Routine background / No history to compare* (the last for findings with no earlier boot to compare with); categories: boot delays, failed units, repeated crashes (coredumps), kernel warnings, lockups, OOM kills, pressure, thermal events, storage timeouts, GPU resets. A small "Responsiveness probe" panel runs the controlled latency/recovery test.

**Network** — interface cards (Ethernet: link, negotiated speed/duplex, errors, drops; Wi-Fi: SSID (redactable), signal, bitrate, channel, reconnect count), routes table, connections table (local), per-process bandwidth where available (state label otherwise). **Guided test** panel: three lanes — Gateway · DNS · Destination ⟨user entry⟩ — each with latency, jitter, loss and an outage timeline (the DNS lane: a small table of resolvers, and the timeline only when there was an outage); below, connection stages (DNS → TCP → TLS → first byte) as a stacked bar; optional throughput test with a user-supplied endpoint and a responsiveness-under-load number. A plain-language conclusion line ("Loss starts at the gateway: local link or Wi-Fi") with evidence links. Narrow: the guided-test lanes stack.

**Timeline** — the shared investigation surface. Stacked, time-aligned lanes: tests (bars), events (ticks coloured by severity, density when zoomed out), service changes, selected metric graphs, recording state (gaps hatched), boots (boundaries as vertical rules labelled with boot id suffix). Zoom/pan, brush-select a range → `Export selection`, `Share selection`, `Create incident report`; **Zoom to selection** is in the zoom bar. A strip of constant height above the lanes shows the hint, the selected range with its actions, or the picked item; the lanes never move when it changes. The same strip stands above the final minutes on Previous run. Works identically on the live session and any stored session.

**Previous run** — opens at the last saved sample of the last unterminated (or user-chosen) session: headline facts (last sample time, how the recording ended, the next boot's start, time gap), then *Final minutes* (timeline cropped to the last 10 min), *Unfinished tests*, *Previous-boot logs* (aligned; or exactly why they are unavailable), *Missing samples*. Fixed caveat text: "A recording that stops does not by itself show that Linux crashed. Sudden power loss can erase the last few seconds of unsaved data."

**Incident** — the four questions as four sections, each with evidence chips that open the source; a confidence summary; suggested next tests as buttons that preconfigure the Stability view. `[Export Markdown]` `[Share with AI]`.

**AI access** — big status: `Sharing is OFF` / `Sharing: ⟨scope⟩ until ⟨time⟩ [Revoke]`. Grant wizard: scope (current view / one session / everything retained) → expiry → redaction preview (step 3: the box "Hide identifying details from AI clients", unticked by default; counts by category, sample before/after) → confirm. Connection help tabs: Claude Desktop/Code (local bridge config snippet), remote (token + tunnel instructions), ChatGPT. Audit table of every MCP call (time, client, tool, scope, rows returned). States plainly what the AI can never do: run commands, read arbitrary files, control services, start tests.

**Export** — two cards: *Selected* (shows current selection: entries, filters, range) and *Everything retained*. Preview pane: scope summary, estimated size, files to be written, redactions by category, missing data list. `[Choose folder…]` `[Export]`. Local only.

**Settings** — recorder (interval, checkpoint period, disk cap, retention, start on login via user unit), UI (theme: system, light, dark or black; size: automatic or a percentage; repaint cap; units °C/°F; shortcuts), tests (default worker count, memory safety margin), privacy (redaction policy), paths, about/licences. Narrow: the sections are a row of tabs above the page.

## 6. First run

A three-line welcome on Overview, not a wizard: what Hypsicare is, "Start recording before you test — it keeps going if the window closes or the machine restarts", and a capability summary listing what was detected and what is unavailable with reasons (e.g. "CPU power: needs permission", "SMART: smartctl not installed").
