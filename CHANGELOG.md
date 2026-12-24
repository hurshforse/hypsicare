# Changelog

All notable changes to Hypsicare are listed here. The format follows Keep a Changelog.

## Unreleased

- The Hypsi Bench result card warns when the 90 C GPU temperature limit was not, or not always, enforced during a
  stress run or a timed benchmark because the sensor gave no readings. The Stability view no longer leaves that note
  out of a run's details.
- The saved result of a GPU compute, VRAM or GPU stress test started from Stability now says when its temperature
  limit was not, or not always, enforced. Before, only a live note said so, and it was not kept.
- A GPU error during an integrity pass run on its own now fails it and is counted on the result card. Before, the
  result could say that there were no errors.
- Every Hypsi Bench result records which revision of the scene it drew. Results (and the MCP `compare_runs` tool) give
  no better or worse verdict on the scores of two runs whose revisions differ, or when only one has a revision. The MCP
  test list shows `scene_revision`. Older files load as before, and older versions read the new note as any other.
- The window can now be as small as 480 x 480 (before: 1100 x 700), and every view rearranges itself to fit: the side
  rail becomes a menu, lists and their details take turns, tables leave out the least important columns and say which,
  and pages scroll.
- Theme: System, Light or Dark, from the status bar (the menu in a small window) or Settings. System follows the
  desktop's colour scheme.
- Interface size: automatic, or 75 % to 200 %, with `Ctrl` and `+`, `-` or `0`.
- Easier to see and hit: outlines around buttons, checkboxes and text fields; one button height; stronger text colours;
  a selected row or choice is marked by more than its tint.
- `Tab` scrolls to the control it moves to. On small windows the previous-run notice takes one line.
- A table is one `Tab` stop: arrows move through its rows and `Enter` picks or opens one.
- Results compares the older run (or the marked baseline) against the newer one, whatever the order of picking, so an
  improvement reads "better".
- A finished test appears above the graphs, and its notice says the verdict.
- Graph time axes relative to now stay still and end at "now".
- Screens now share one look: the same page header, **Refresh** for reading again (was also "Rescan" and "Re-scan"),
  and the same "Reading ..." line while something loads.
- Moose Bench is now Hypsi Bench. Both the preview and timed runs show a feathered Hypsilophodon with 5,110 separate
  feathers, a gold crest, a cream throat and green plumage. It is a different GPU workload, so do not compare scores
  with 0.1.0 or with earlier development builds.
- Hypsi can be grabbed at any time, also during timed and stress runs: drag to turn, `Shift` and drag to move, `Ctrl` and
  the wheel to zoom, double-click to reset. A timed run whose view was moved is marked as not comparable and cannot be
  a baseline.
- Hypsi Bench draws the same number of strands in much less time than its first development build. GPU time per frame
  on an RTX 3080 Ti: 720p 0.50 to 0.44 ms, 1080p 4.3 to 1.6 ms, 1440p 37 to 5.1 ms, 4K about 143 to 15.6 ms.
- The live preview of Hypsi Bench is drawn at 1280 x 720 or more on a discrete graphics card (before: 640 x 360).
- Live Events keeps the newest entries when there are more than it can show, and says which part is missing.
- Changing the window size during a GPU run no longer leaves the window black or adds false GPU errors to the result.
- On a small or scaled screen the first window opens maximised.
- A Hypsi Bench run whose GPU temperature sensor stops answering now says so, with the times at which the 90 C
  limit was not enforced. Before, only a stress run with a sensor that never answered was reported.

## 0.1.0 - first release

This is the first release. It is evidence, not certification: parts of it were verified only with fixtures,
scripted commands or synthetic data. See [docs/evidence/KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md)
and the Known limitations section of the [README](README.md) before you rely on it.

### Recording and data

- Background recorder (`hypsicared`) with a crash-tolerant local store: per-session and total size caps,
  retention, torn-tail recovery and a visible gap when the disk is low.
- Every finished test is saved to a results store, with or without a recording.
- Missing data is a state (not present, unsupported, permission denied, not sampled), never zero.
- Hardware inventory snapshots and snapshot comparison.

### Desktop window

- Views for Overview, Processes, Hardware, Stability, Moose Bench, Results, Storage, Board, Devices, Services,
  Events, OS stability, Network, Timeline, Previous run, Incident, AI access, Export and Settings.
- Stability tests for CPU, RAM, storage, GPU compute and VRAM, with presets, confirmation dialogs, a
  temperature limit (on by default, 90 C) and a Stop all control.
- Moose Bench: a GPU benchmark with four presets (Calf, Yearling, Bull, Monarch), a benchmark and a stress
  mode, and a result card. Its artwork is procedural.
- Previous-run and incident views that state what the evidence shows and do not claim a crash that cannot be
  established.
- Network tests, a responsiveness probe, read-only process table and a service view with confirmations.
- Light and dark themes, keyboard shortcuts, and demo and screenshot modes that run without a display.

### Sharing and AI access

- `hypsicare-mcp`: a read-only MCP server with 13 tools, over stdio or loopback HTTP with a bearer token.
  Access needs a grant made in the window; every call is audited.
- Markdown export with a preview and identifier redaction on by default.
- Best-effort redaction at the output boundary, with opaque metric ids. Review the preview before you share.

### Privileged helper

- `hypsicare-helper`, started through `pkexec`, with four fixed verbs (smart-read, smart-selftest, nvme-log,
  dmi-read), strict argument validation and one polkit action per class.

### Packaging

- RPM, deb, Arch and generic tarball packaging, a reproducible release build, and an install check recorded in
  Fedora, Debian, Ubuntu, Arch and CachyOS containers. Packages install under `/usr` and enable nothing.

### Known limitations

See [docs/evidence/KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md). Notable ones: no windowed launch of
the GUI was tested; no live AI client was connected to the MCP server; the polkit prompt was not exercised;
AMD and Intel GPU paths were tested with fixtures only; redaction does not handle some account-name forms in
INFO-level log lines.
