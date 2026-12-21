# Hypsicare — interface design

Binding for `hypsicare-app`. The implementer may choose widget internals; navigation, layout,
wording of states, and theme tokens come from here.

## 1. Principles

1. **The investigation is the product.** From any screen the user is one click from: start/stop recording, what is running, and "what happened last time".
2. **Honest instruments.** A number on screen is a measured number. Anything else is drawn as a *state*, never as `0`, never as an empty graph that looks idle.
3. **Evidence is linkable.** Every finding, badge and report line opens the original event or the metric window it came from.
4. **Calm under load.** The UI stays at interactive frame rates during stress tests: all views render from snapshots; the UI thread never does I/O; repaint is capped (default 30 Hz, 10 Hz when unfocused, 4 Hz during CPU/RAM tests unless the user is interacting).
5. **Nothing destructive by accident.** Any action that changes the system (service control, self-test start, write tests, driver changes) shows what will happen, needs an explicit confirm, and says when a password prompt will follow.

## 2. Theme tokens

Dark is the default ("Night plumage"); light ("Eggshell") is a full second theme, not an inversion. The palette is taken from the Hypsicare logo: deep navy ground, feather green, cream, and the amber of the bandage.

| Token | Dark | Light | Use |
|---|---|---|---|
| `bg.window` | `#07131f` | `#f6f3ea` | window |
| `bg.panel` | `#0b1c2b` | `#fffdf7` | side rail, panels |
| `bg.raised` | `#11283a` | `#ece8dc` | cards, table header, inputs |
| `bg.hover` | `#193549` | `#e0dccd` | hover/selection |
| `line` | `#213d52` | `#d2cdbb` | separators, grid |
| `text` | `#f1ecdd` | `#0f2233` | primary |
| `text.dim` | `#a3b4b8` | `#465a68` | secondary |
| `text.faint` | `#6b808c` | `#7b8a92` | captions, disabled |
| `accent` | `#f0a92e` | `#a86a05` | primary action, selection, focus ring |
| `accent.2` | `#3fb58a` | `#16795a` | links, secondary emphasis |
| `ok` | `#5fc98b` | `#1e8a4f` | completed with no errors detected |
| `warn` | `#f08c3a` | `#b85a08` | suspected / needs attention |
| `crit` | `#ef5b5b` | `#c22f2f` | verified error, failure |
| `info` | `#6aa9f0` | `#2563b8` | neutral notice |

Series colours (same in every graph, both themes adjust lightness only): CPU `#6aa9f0`, GPU `#5fc98b`, RAM `#c58af9`, VRAM `#f78fb3`,
Disk `#e3aa3c`, Network `#4fd1d9`, Temperature `#ef7a5b`, Power `#f2d35e`, Fan `#9fb4c0`.

Type: egui's bundled proportional face for text, bundled monospace for all numbers that update (tabular alignment), sizes 12.5 body / 11 caption / 15 section / 20 page title.
Spacing unit 4 px; cards have 12 px padding, 6 px radius, 1 px `line` border, no shadows. Minimum window 1100×700; the layout must remain usable at 1280×720 and scale with the system DPI.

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
│ ◆ Hypsicare   [● Recording 01:23:45 · 12.4 MB · saved 3 s ago ▾]  [2 tests running ▾ ■ Stop all]  [⌕ search]  [range: Live · 5 min ▾] │
├───────────────┬──────────────────────────────────────────────────────────────────────────────┤
│ MONITOR       │  ⚠ The previous recording ended without a clean stop at 02:14:07. [Review previous run]  [Dismiss]   │
│  Overview     │──────────────────────────────────────────────────────────────────────────────│
│  Processes    │                                                                              │
│  Hardware     │                              active view                                     │
│ TEST          │                                                                              │
│  Stability    │                                                                              │
│  Moose Bench  │                                                                              │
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
│ sampling 1 s · UI 30 fps · dropped 0 · recorder overhead 0.3 % CPU, 1.1 kB/s · no root        │
└──────────────────────────────────────────────────────────────────────────────────────────────┘
```

- **Recorder pill**: `○ Not recording  [Start recording]` / `● Recording …` / `◐ Recorder unreachable`. Its menu: stop, add a note to the timeline, recorder settings, "keeps running when this window closes".
- **Tests chip**: lists running tests with progress and per-test stop; *Stop all* is always one click.
- **Previous-run banner** appears when the newest earlier session has no clean end. Wording never says "crash" on that evidence alone.
- Rail items show badges: red dot = verified errors, amber = suspected findings, number = failed units, etc. Keyboard: `Ctrl+1…8` rail groups (one per group), `Ctrl+R` toggle recording, `Esc` closes dialogs, `Ctrl+F` focuses search, `Ctrl+.` stop all tests.

## 5. Views

**Overview** — a 3×2 grid of live cards: CPU, GPU, Memory, VRAM, Disk, Network. Each card: big current value, sparkline area graph over the selected range,
`min / avg / max`, and two or three secondary readings (CPU: frequency, temperature, power, throttle count; GPU: temperature, clock, power, fan (rpm, or percent when the driver reports only a duty), driver package, driver update state and a compact last-reset line (day and boot; the whole line is the tooltip); Memory: used/cached/swap, pressure; Disk: read/write, busiest device; Network: down/up, active interface).
Clicking a card expands it to a full-width detail graph with per-core / per-device series toggles. Controls: sampling interval (0.25–10 s), range (1 min–24 h). The last 24 h since start are kept in memory; earlier time is read from the active recording when one is running, and only for the time before the in-memory histories begin (a recording that started later adds nothing). A note above the cards follows the recorder: no recorder and no recording (wording and a Start recording button), a recorder that says it records but no readable active recording under this data folder (wording only), reading, a failure with its reason, "started after Hypsicare did", or "read from the recording". Buckets without a value stay missing, never zero. The cards of one row are equally tall; long text is cut with an ellipsis and the full text is the tooltip.
Below: "Top processes" (5 rows) and "Recent notable events" (5 rows) with links to their views.

**Processes** — searchable tree table: name, PID, user, CPU %, memory, GPU %, VRAM, disk I/O, network (if available), service/unit, cgroup. Tree/flat toggle, column sort, row selection shows a side panel (command line, unit, open the unit in Services, related events). No kill buttons in 0.1 (read-only).

**Hardware** — inventory as collapsible sections (CPU & topology, caches, memory modules & timings, GPU, PCIe devices with link speed/width *current vs maximum* — degraded links flagged `warn`, motherboard, BIOS/UEFI, firmware, drives, network adapters, kernel/distribution/drivers). The GPU section has a **Driver** block: kernel driver and module version, proprietary/open/in-tree, Mesa and Vulkan driver + API versions, VBIOS, firmware files, package and available update, last driver reset — the driver version is also printed on every Moose Bench and GPU test result. Header: `Snapshot saved ⟨date⟩ · [Save snapshot] · [Compare with ▾]`. Compare mode shows only changes: added / removed / changed with old → new.

**Stability tests** — left: component checklist (CPU, RAM, GPU, VRAM, Storage) with per-component options revealed on select; presets row (`Quick check · 5 min`, `Sustained · 1 h`, `Alternating load/idle`, `Custom`); global controls (duration, stop on first error, temperature limit, max errors). A persistent estimate line: "Will use 16 of 32 threads, 8.0 GiB RAM, 0 B disk writes."
Right: live run panel — one lane per running test (phase, progress, errors, time to first error, key rates) above synchronized graphs of temperature, power, clocks, throttling. Finished lanes collapse into verdict rows. RAM lane always shows **covered X GiB of Y GiB installed; Z GiB not accessible while Linux is running** plus a link "When to use an offline memory test".
Starting any test offers `Start recording too` if the recorder is off (default on).

**Moose Bench** — large preview (the scene, letterboxed on black) with a right-hand settings column: preset buttons (Calf / Yearling / Bull / Monarch / Custom), then strand density, simulation, shadows, reflections, lighting quality, resolution, MSAA; mode switch *Benchmark* (fixed frames) / *Stress* (until stopped, optional load transitions) / *Integrity pass*. `[Run]` shows a HUD strip under the preview: FPS, frame-time graph, 1 % low, GPU %, temperature, clock, power, VRAM. Result card after a run with *Compare to…* and *Save as baseline*.

**Results** — table of all test results across sessions (date, test, preset, verdict, score, duration, session). Select two → comparison (deltas, side-by-side graphs, settings diff, "baseline" tag for user-restored stock settings).

**Storage** — top: device → partition → filesystem → mount tree with size/usage bars and device class (HDD/SATA SSD/NVMe/USB/other). Selecting a device: health panel (overall, temperature, wear/percentage used, media errors, reallocated/pending, power-on hours, unsafe shutdowns), attribute table, self-test panel (`Short`, `Extended`, progress, history), related kernel events. If health needs privileges: one clear `Unlock SMART read…` button. A fixed footer line: "Hypsicare never writes to raw devices, edits partitions, or repairs filesystems."

**Board** (motherboard & sensors) — grouped sensors (temperatures, fans, voltages, power) with mapping-confidence chips (`chip label` vs `generic input — mapping uncertain`), then hardware error sources: EDAC memory-controller counts, PCIe AER, machine checks, with last-seen and links to events. Header disclaimer: "Evidence worth investigating — not a certification of the board or power supply."

**Devices** — table: device, class, bus address, driver, module, firmware, version, state; filter chips `No driver bound`, `Load failures`, `Suspected conflicts`, `Updates available`. Detail panel shows evidence events and any proposed change with its exact command; nothing runs without confirm. Apply stays disabled (Hypsicare does not apply driver changes in this version): the exact command and a Copy button are shown, and the caption beside Apply reads "the command needs root".

**Services** — search + scope toggle (System / User), filters (failed, running, enabled), table (unit, description, active state, sub-state, startup state, memory, CPU, restarts). Detail: dependencies, restart history, recent log, buttons `Start` `Stop` `Restart` `Enable` `Disable` (each explains the authorization prompt). Without systemd: a clear explanation of what is and is not available.

**Events** — unified log table (time, severity, source, component/unit, process, message) with a filter bar (boot selector, time range, min severity, source chips, component, process, unit, free text, tags). Virtualized scrolling; a density strip above the table shows event counts over time coloured by severity. Detail drawer shows all fields and the origin locator. Buttons: `Add to export selection`, `Show on timeline`.

**OS stability** — findings list grouped *New near an incident / Repeated / Routine background*; categories: boot delays, failed units, repeated crashes (coredumps), kernel warnings, lockups, OOM kills, pressure, thermal events, storage timeouts, GPU resets. A small "Responsiveness probe" panel runs the controlled latency/recovery test.

**Network** — interface cards (Ethernet: link, negotiated speed/duplex, errors, drops; Wi-Fi: SSID (redactable), signal, bitrate, channel, reconnect count), routes table, connections table (local), per-process bandwidth where available (state label otherwise). **Guided test** panel: three lanes — Gateway · DNS · Destination ⟨user entry⟩ — each with latency, jitter, loss, outage timeline; below, connection stages (DNS → TCP → TLS → first byte) as a stacked bar; optional throughput test with a user-supplied endpoint and a responsiveness-under-load number. A plain-language conclusion line ("Loss starts at the gateway: local link or Wi-Fi") with evidence links.

**Timeline** — the shared investigation surface. Stacked, time-aligned lanes: tests (bars), events (ticks coloured by severity, density when zoomed out), service changes, selected metric graphs, recording state (gaps hatched), boots (boundaries as vertical rules labelled with boot id suffix). Zoom/pan, brush-select a range → `Export selection`, `Share selection`, `Create incident report`. Works identically on the live session and any stored session.

**Previous run** — opens at the last saved sample of the last unterminated (or user-chosen) session: headline facts (last sample time, how the recording ended, the next boot's start, time gap), then *Final minutes* (timeline cropped to the last 10 min), *Unfinished tests*, *Previous-boot logs* (aligned; or exactly why they are unavailable), *Missing samples*. Fixed caveat text: "A recording that stops does not by itself show that Linux crashed. Sudden power loss can erase the last few seconds of unsaved data."

**Incident** — the four questions as four sections, each with evidence chips that open the source; a confidence summary; suggested next tests as buttons that preconfigure the Stability view. `[Export Markdown]` `[Share with AI]`.

**AI access** — big status: `Sharing is OFF` / `Sharing: ⟨scope⟩ until ⟨time⟩ [Revoke]`. Grant wizard: scope (current view / one session / everything retained) → expiry → redaction preview (counts by category, sample before/after) → confirm. Connection help tabs: Claude Desktop/Code (local bridge config snippet), remote (token + tunnel instructions), ChatGPT. Audit table of every MCP call (time, client, tool, scope, rows returned). States plainly what the AI can never do: run commands, read arbitrary files, control services, start tests.

**Export** — two cards: *Selected* (shows current selection: entries, filters, range) and *Everything retained*. Preview pane: scope summary, estimated size, files to be written, redactions by category, missing data list. `[Choose folder…]` `[Export]`. Local only.

**Settings** — recorder (interval, checkpoint period, disk cap, retention, start on login via user unit), UI (theme, repaint cap, units °C/°F), tests (default worker count, memory safety margin), privacy (redaction policy), paths, about/licences.

## 6. First run

A three-line welcome on Overview, not a wizard: what Hypsicare is, "Start recording before you test — it keeps going if the window closes or the machine restarts", and a capability summary listing what was detected and what is unavailable with reasons (e.g. "CPU power: needs permission", "SMART: smartctl not installed").
