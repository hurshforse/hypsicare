Docs accuracy review finished. All work is committed (6 commits since 65cb266, HEAD 75d398f). Working tree is clean. No code was changed, and no zz_* or scratch files were committed. Every relative link in the ten files resolves except docs/RELEASE_VERIFICATION.md, which is kept on purpose for the coordinator.

PER DOCUMENT (counts are approximate)

README.md: rewritten, about 25 corrections.
- Helper: `service` verb removed, so four verbs.
- Commands: `cargo xtask` alias, `sudo sh install.sh`, per-class helper links.
- Settings: temperature-limit defaults and which sensor each test uses; grant expiry.
- Behaviour: Hardware "Unlock" is enabled when pkexec and the helper are installed; Overview long ranges are filled from the active recording; Processes network column reads "unsupported"; smartctl is read unprivileged first.
- Privacy: Export applies the Settings > Privacy policy, MCP does not.
- Evidence: install evidence now cites docs/evidence/install/results.md; docs list and artwork note updated; MCP says 13 tools plus a pointer to which client connections were tested.
- Added a Known limitations section taken from KNOWN_LIMITATIONS.md.

docs/USER_GUIDE.md: about 40 corrections plus a new Known limitations section.
- Removed the Haiku "contradiction to check" blocks.
- Every finished test is saved to the results store whether or not a recording runs; baseline wording corrected.
- Temperature limits, RAM margin (15% of installed), Moose stress limits and Save as baseline.
- Confirm dialog contents and Stop all.
- Overview and Processes live events; Overview range wording.
- Network tests run on the shared runner.
- Privacy policy applies to Export only.
- Quick check, kill-lag figures, search-box scope, previous-run headlines, Incident raw metric ids, install section, FAQ.
- Removed "healthy result".
- `app.log` marked reserved (nothing writes it); `hypsicared.log` described.

docs/MCP_SETUP.md: about 15 corrections.
- New section "What was tested, and what was not": protocol-level tests against the real server binary; no live Claude Desktop, Claude Code, ChatGPT or remote-connector client was connected; the tunnel was never tried.
- Per-tool parameter table from the real tools/list (13 tools).
- Four protocol versions and the negotiation rule.
- Redaction section rewritten as best effort, with the known gaps.
- `print-config claude-code` prints both stdio and HTTP forms.
- Limitations rebased on KNOWN_LIMITATIONS.md; links and vocabulary fixed.

docs/SECURITY.md: about 25 corrections.
- New "Redaction: the model and its limits" section: output-boundary redaction, opaque metric ids, the unsalted 32-bit FNV-1a note, the known unhandled INFO-level account-name forms, best effort, review the preview before sharing.
- Policy scope stated: Export and Copy as Markdown apply Settings > Privacy; MCP always masks every non-loopback address.
- Fixed the helper validation list numbering, the stale "talk to systemd" text, the net_monitor_probes targets (gateway and first resolver), the storage table and the stale privacy limitation.
- Updated the MCP dependency statement, result-size wording and audit-trail limits.
- Limitations now point to KNOWN_LIMITATIONS.md.
- Vocabulary fixes.

docs/TESTING.md: about 16 corrections.
- Alias claims removed; .cargo/config.toml holds only the alias, so LP_NUM_THREADS must still be set by hand.
- Added e2e_10_crash_truth.
- Journal limitation rewritten (KNOWN_LIMITATIONS #12).
- Block-device test described correctly (read-only, no root needed).
- NVIDIA smoke documented (`hardware_smoke` example; one run, non-comparable).
- Added the list of the 15 ignored tests, the `CARGO_PROFILE_DEV_DEBUG=0` tip and the planted-secrets test.
- Skip behaviour worded accurately; limitations added (no windowed launch, no polkit prompt, no live AI client).

docs/DEVELOPER_GUIDE.md: about 20 corrections.
- Alias exists.
- `Reading::NotSampled` example fixed.
- Helper section: `service` verb, `UnitName` and Service class removed; exit codes 0-12; policy path and three actions.
- MCP protocol versions; `report` is only a dev-dependency of mcp.
- Redaction and opaque-id rule added.
- Section 15 rewritten as a list of real doc/code contradictions; the "did not read" notes were removed or resolved.
- Section 16 now lists wave1 to wave3 and the docs notes; model-role attributions dropped (not confirmable).

docs/BUILD.md and docs/COMPATIBILITY.md: about 8 vocabulary edits. They were already accurate against the spec, PKGBUILD, install.sh and results.md. The remaining "PASS" strings in BUILD.md are the install tool's own table labels, quoted with a note that no certification is implied.

CHANGELOG.md: created (0.1.0 first release; features by area; pointer to known limitations).

CONTRIBUTING.md: created. Covers build and checks, the headless testing rule, review expectations, GPL-3.0-or-later contributions, and artwork (logo is the owner's; Moose Bench artwork is procedural and original).

NOT VERIFIABLE (left stated as unverified, or removed)
- No live AI client connection of any kind.
- The polkit prompt (never exercised).
- A windowed GUI launch.
- Whether Claude Desktop and similar clients expand `${HYPSICARE_MCP_TOKEN}` in config.
- The exact Claude Desktop config file location.
- Wave1 and wave2a limitations (chatty-engine back-pressure, recorder runtime caps, analyze limits) are carried over from the review reports and marked "not re-checked".
- The Gate-2 Settings and Storage details were checked by code reads and a UI-label presence script, not line by line.
- Whether the helper drops supplementary groups was not tested.

CODE AND DOC BUGS NOTICED (not fixed, outside scope)
- `packaging/BUILD.txt` and the header of `xtask/src/main.rs` still say there is no cargo alias; `.cargo/config.toml` defines one.
- `docs/ARCHITECTURE.md` lists 12 MCP tools (code has 13, `get_previous_run` missing), the old protocol range, and says `report` is used by `mcp`. It and `UI_DESIGN.md` use an older verdict vocabulary (no "Problems detected") and Ctrl+1..9 (code has Ctrl+1..8).
- KNOWN_LIMITATIONS #63 says the top-bar search works in Processes only; the code makes it work in Devices, Events, Processes, Results and Services.
- `app.log` is defined in `paths.rs` but nothing writes it.
- The workspace `repository` URL is a placeholder (example.invalid), also in the spec, PKGBUILD and metainfo.
- SECURITY has no real vulnerability contact.
- Incident "What changed" shows raw metric ids.
- The UI string "Drive reports: passed" in `views/storage.rs` is the drive's own SMART self-assessment but uses the word "passed"; the USER_GUIDE quotes it as the drive's report. Consider rewording.
- Possible: helper `CHILD_UMASK` and the unprivileged self-test progress behaviour (not examined further).