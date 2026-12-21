Wrote docs/USER_GUIDE.md (about 1000 lines, <repo>/docs/USER_GUIDE.md). It is the only file I created or edited. No builds, tests or heavy commands were run.

Sections: what Hypsicare is and is not; install and first run; reading the interface (data-state and verdict wording taken from widgets/reading.rs, chips.rs and frame.rs); the recorder (flags from recorder cli.rs, defaults from core record.rs and recorder config.rs, systemd unit, --detach, status, stop); Monitor (Overview, Processes, Hardware); Test (Stability, Moose Bench, Results); Health (Storage, Board); System (Devices, Services, Events, OS stability); Network; Investigate (Timeline, Previous run, Incident); Share (AI access, Export); Settings; workflow for an intermittent crash; overclocking guidance; troubleshooting and FAQ; data locations and deletion.

Verified against current code, not just the reports:
- Storage and Hardware helper argv use the per-class /usr/libexec/hypsicare/hypsicare-helper-<class> path. The wave2b report saying bare pkexec hypsicare-helper is stale.
- Network guided and throughput verdicts use ProblemsDetected, not VerifiedErrors. The stopgap is gone.
- Stability consumes Incident's suggested-test hand-off (stability.rs:379).
- The live recorder is RealRecorder, not UnreachableRecorder.
- Still true: Hardware unlock is disabled in live mode (can_unlock() is false). Devices Apply is blocked by the helper. Results marks only the running recording as baseline. Overview and Processes related events are NoEventSource in live. Per-process network is unsupported. Results_dir has no writer.

Unsure, or not confirmed from code:
1. Wayland and X11: only the eframe features (wayland, x11) are confirmed. Behaviour is marked not yet verified.
2. Live Moose Bench GPU path end to end, and Monarch and Extreme on hardware. Both are marked not yet verified (from the wave1 GPU report).
3. Live Responsiveness probe. The code path exists (start_prebuilt with ResponsivenessProbe), but I did not confirm a live run. Its phases come from probe.rs docs. It writes a small block to disk, and the guide says so.
4. Incident "What changed" may show raw keys (gpu.0.temp) rather than display names. Not verified in current code.
5. Board sparkline history-id matching: not verified.
6. Deleting single session directories by hand: not verified as safe. The guide advises stopping the recorder first.
7. Overhead table: figures are from the wave2a recorder report on one machine. Labelled as measurements, not guarantees.
8. The 13 MCP tool names come from the wave2b MCP report. I did not check them against the tools/ registry.
9. Settings: the memory margin default of 20 % and the 5-50 range come from tests.rs and the Settings report. The range is not checked in code.
10. Events boot selector options, Services 80/400 unit limits, Hardware "last driver reset" always unsupported, and export file modes (0600/0700): taken from reports, not re-checked in code.
11. Wi-Fi and DMI tool dependencies are from the install script and reports, not from a per-view call trace.

Contradictions to check:
1. UI_DESIGN says Ctrl+1…9 for rail groups. nav.rs has eight groups, so the guide documents Ctrl+1 to Ctrl+8.
2. Welcome text and UI_DESIGN §6 say recording "keeps going if the machine restarts". The recorder only resumes after a restart if start-at-login is enabled. A shutdown ends the session.
3. ARCHITECTURE §4 describes config.toml without the [recorder] table that the recorder reads (wave2a changed the name from recorder.toml).
4. ARCHITECTURE §5 and the helper description name one helper binary. Packaging (install.sh) installs per-class hard links, and the code uses them.
5. UI_DESIGN §3 lists a short verdict vocabulary. The code also uses Problems detected — N, Unknown outcome, and asleep / unavailable states. §3's service-absent glyph form is not what the code renders as text.
6. Preset labels: UI_DESIGN and stability/model.rs use "Quick check · 5 min" and "Sustained · 1 h". engine presets.rs uses "Quick check (5 min)". The GUI shows the UI_DESIGN form.
7. The privacy section says redaction applies, but Export and AI access do not read the saved [privacy] policy. They use the default policy (mask every address except loopback). The guide says so.
8. UI_DESIGN says every test result reaches Results. In code, only recorded tests are stored.
9. README.md is 10 lines and has no install section. packaging/BUILD.txt is the only build reference. The guide links to DEVELOPER_GUIDE.md and TESTING.md, which exist now.
10. Paths::results_dir is documented under data, but nothing writes to it.