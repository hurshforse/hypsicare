# Changelog

All notable changes to Hypsicare are listed here. The format follows Keep a Changelog.

## Unreleased

- Redaction for AI clients is now a choice for each grant. A new grant made in the AI access wizard shows identifying
  details as recorded unless you tick "Hide identifying details from AI clients" in step 3. Host names, user names,
  home paths, MAC and IP addresses, serial numbers, UUIDs, Wi-Fi names and e-mail addresses are then visible to the
  assistant, and what it reads may be sent to its provider. Passwords, tokens and keys that Hypsicare recognises stay
  hidden as placeholders such as `<secret-1>`; recognition is by pattern and best effort. Ticking the box gives the
  earlier behaviour, with placeholders such as `<host-1>`. The same applies over stdio and HTTP, and a client cannot
  change it. Before, every grant redacted.
- If several grants are active and one of them hides details, everything is hidden.
- Grants made before this change stay redacted. There is no way to edit a grant: to show identifying details, revoke
  the grant (or revoke all) and start sharing again with the box unticked. An older build reads an unredacted grant as
  unknown and shares nothing for it, and an older app that writes `sharing.json` drops that grant from the file. A
  `hypsicare-mcp` process that was already running before the upgrade must be restarted to honour such a grant; until
  then it reports sharing as off.
- Results tell the client which redaction applies (`get_sharing_scope` and the `redactions.note` of a result), and each
  audit line records `unredacted`. The app's audit table does not show it.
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
- Theme: System, Light, Dark or Black, from the status bar (the menu in a small window) or Settings. System follows
  the desktop's colour scheme. Black ("Deep night") is darker than Dark, with a true black window; `--theme black`
  selects it.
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
- Moose Bench is now Hypsi Bench. Both the preview and timed runs show a feathered Hypsilophodon with 5,240 separate
  feathers, a gold crest, a cream throat and green plumage. It is a different GPU workload, so do not compare scores
  with 0.1.0 or with earlier development builds.
- Hypsi can be grabbed at any time, also during timed and stress runs: drag to turn, `Shift` and drag to move, `Ctrl` and
  the wheel to zoom, double-click to reset. A timed run whose view was moved is marked as not comparable and cannot be
  a baseline.
- Hypsi Bench draws the same number of strands in much less time than its first development build. GPU time per frame
  on an RTX 3080 Ti: 1080p 4.3 to about 1.8 ms, 1440p 37 to about 5.3 ms, 4K about 143 to about 16 ms.
- Hypsi Bench plumage changes colour with the way each feather faces the light: green shifts between emerald, teal and
  blue as the animal turns, and feathers have a soft silky sheen.
- The Hypsi Bench floor shows a clearer reflection of the feet and belly, which fades with height.
- The eyes of Hypsi Bench have a wet surface with catch lights, and its beak and claws are glossier.
- Hypsi's hands are mirror images, and their digits follow the forearm and curl down. Before, both leaned the same way.
- Hypsi's underfur has plush: three in every five underfur strands (45 % of all strands) are long and soft, stand off
  the feathers, lean together in tufts, are dark at the root and light at the tip, and move with the guard barbs. The
  other two in five lie flush on the vane as before. Plush grows only where the vane is open. Strand counts of the
  existing presets are unchanged.
- Hypsi Bench has an **8K** preset: 7680 x 4320, MSAA x4, 3,600 frames, Ultra feather mesh and 16 million strands.
  8K is also a custom resolution. It has no measured frame time, no completed benchmark run and no integrity check
  yet. One 8K still was rendered and read back correctly on an AMD Radeon integrated GPU, but a short 8K profiling run
  there ended in a GPU reset. On an integrated GPU an 8K run can make the driver reset the GPU, which can end the
  desktop session. The app warns before an 8K run starts. It is meant for strong discrete cards with at least 4 GB of
  free video memory: save your work first.
- The live preview of Hypsi Bench has more strands: 60,000 on a discrete graphics card (was 28,500) and 45,000 on
  other adapters (was 18,000).
- Results from before these changes are from another scene revision (the scene revision is now 4), so they are not
  compared with new results. Revision 4 is the first with the hands and plush changes above.
- Hypsi Bench's animal is more detailed: lidded eyes with a wet iris set back behind the cornea, grooved claws, pebbled
  skin, broad scales on the shanks and toes, a hooked beak with nostrils, small cream brow feathers, and feathers with
  more contrast and finer barbs. The scene became revision 3.
- The live preview of Hypsi Bench is drawn at 1280 x 720 or more on a discrete graphics card (before: 640 x 360).
- Live Events keeps the newest entries when there are more than it can show, and says which part is missing.
- Changing the window size during a GPU run no longer leaves the window black or adds false GPU errors to the result.
- On a small or scaled screen the first window opens maximised.
- A Hypsi Bench run whose GPU temperature sensor stops answering now says so, with the times at which the 90 C
  limit was not enforced. Before, only a stress run with a sensor that never answered was reported.
- Hypsi Bench has **Expand**, which fills the program window with the picture, and **Full screen** (also `F11`), which
  fills the monitor. `Esc` goes back one step. The control strip stays during a run.
- Timeline and Previous run show the details of a clicked item in a strip above the lanes. The strip keeps its height,
  so the lanes do not move.
- Previous run's headline reads "Power loss or hard reset". How sure the analysis is shows in a chip of its own.
- The top bar has no search box of its own. `Ctrl+F` goes to the search field of the screen.
- Overview cards say what their big figure is: used (Memory and VRAM), busy time (Disk) or download (Network).
- Processes leaves out columns that this computer has no source for, and names the columns it hides at the current
  width.
- Hardware labels each PCIe link as `full link`, `slot limit` or `degraded`.
- Stability keeps its Start button and the sentence beside it in a foot below the setup.
- OS stability has a group for findings with no earlier boot to compare with.
- OS stability names the crashed program when the audit log writes its name in hexadecimal. Before, such a crash was
  reported as one of "audit".
- Demo data is marked with a `demo data` chip wherever it is shown.
- Layout: scroll bars sit in the page margin, a list's details panel is at most 400 points wide, a disabled main
  button is grey rather than amber, cards in one row are equally tall, and headings use the strongest text colour.
- In a narrow number column a state shows only its sign; its words are in the tooltip.
- The program uses less processor time. It draws the window only when something has changed, and draws nothing while
  it is hidden or minimised (it still collects its samples). It reads `/proc` and `/sys` more cheaply. While the
  sampler runs, Processes uses the process scan it already makes. The GPU driver lookup at start waits until the
  window is up.
- Closing the window waits up to 3 seconds for settings and test results that are still being saved.
- **Refresh** in Events reads the log again, and a link to an event logged since then finds it.
- OS stability and the Crash tag recognise core dumps and general protection faults of programs with a space in their
  name.
- Settings: an invalid `[recorder]` or `[privacy]` section of `config.toml` can be repaired with **Save**.
- Snapshot comparison in Hardware tells devices with the same name apart and names what a changed value belongs to.
- A process or container that cannot be read no longer empties the process list. Values that cannot be read show as
  unavailable.
- Devices no longer reports no failures when the kernel log cannot be read. The rail badge shows no count instead.
- A failed Refresh in OS stability keeps the earlier result on screen and says so.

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
