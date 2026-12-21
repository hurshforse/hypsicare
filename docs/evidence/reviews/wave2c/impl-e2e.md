E2E RELEASE-EVIDENCE SUITE: crates/hypsicare-e2e/tests/ (only crates/hypsicare-e2e/ edited; nothing committed)

RESULT
- Full suite run 3 times in a row: all green each time.
- Command: `cargo test -p hypsicare-e2e -- --test-threads=2 --nocapture`, with CARGO_TARGET_DIR=.../target/agents/e2e, DISPLAY and WAYLAND_DISPLAY unset.
- Counts: 36 passing tests in 9 files, plus 5 `#[ignore]`d tests (4 are product-bug repros, 1 is the 10-minute soak). 41 test functions in total.
- Wall time per full run, with the binaries already built: 2m39, 3m14, 4m22. The 4m22 run was slowed by host contention: e2e_01 took 42 s against 11 s normally, and e2e_08 took 25 s against 0.2 s. Both waited on the cross-process build lock while colleagues were running cargo. Uncontended it is about 2m40.
- First-time compile of the suite plus the three binaries took 1 to 6 minutes on this busy machine.
- Per-file times when uncontended: S1 about 10 s, S2 about 26 s, S3 about 12 s, S4 about 17 s, S5 about 45 s, S6 about 1 s, S7 about 40-46 s, S8 under 1 s, S9 under 1 s.
- Each test prints `EVIDENCE: <criterion> — <summary>`. S5 also prints an `OVERHEAD |` line. S3 prints `MATRIX |` rows.

SCENARIO STATUS (all implemented)
- S1 core workflow (e2e_01, 2 pass, 1 ignored).
  - A real daemon records while real CPU and RAM tests are forwarded the way the GUI does, plus an annotation.
  - The daemon is then SIGKILLed and a second sysroot with a new boot id starts.
  - Last sample was 84 ms before the kill. The ending is PowerLossOrHardResetSuspected (never a crash claim). The next boot is found via LaterSession. The unfinished test is Interrupted with UNFINISHED_TEST_REASON. The incident is WeakSignalsOnly.
  - A companion test checks that evidence in the last minutes yields targeted test suggestions.
  - The ignored test is PRODUCT BUG 1.
- S2 forced termination (e2e_02, 2 pass).
  - 25 SIGKILLs of the real daemon with seeded damage modes (none, truncate, garbage, flipped byte).
  - Checks: gapless prefix of annotations (holes must be reported for the flipped byte), checkpointed data readable, a Gap written on reopen, consistent session list.
  - Low-disk test with LimitedIo: EventsOnly(LowDisk) at 6 MiB free, Stopped at 1 MiB, ENOSPC handling, recovery to Normal.
- S3 known-answer and injected-mismatch matrix (e2e_03, 6 pass).
  - 23 CPU/RAM/storage/responsiveness rows plus net guided with a lossy DNS proxy, GPU compute and VRAM (in a re-executed child with LP_NUM_THREADS=2), and the env-gate child test.
  - Clean runs give CompletedNoErrors. Injected runs give VerifiedErrors with a location and a time to first error. A closed gate refuses.
  - Net guided gives ProblemsDetected localised to net.guided.dns.
- S4 concurrency and failure (e2e_04, 6 pass).
  - Combined load: CPU, 32 MiB RAM and 8 MiB storage ran together for 3.3 s while the recorder sampled at 250 ms. Worst sample gap was 252 ms. All three tests recorded CompletedNoErrors and the temp file was removed.
  - Stop under load: 3 tests stopped in 20 ms worst case. RSS went 4 -> 56 -> 8 MiB (baseline, loaded, after stop). Temp file removed. Verdicts were Interrupted, not completed.
  - Panicking test: Verdict::Failed("test panicked...") with an isolation note. The neighbour test completed, RSS returned to baseline, the runner was reusable, and the same session recorded the Failed verdict with no damaged frames.
  - RAM margin: 5000 seeded `plan_memory` cases (4773 granted, all within MemAvailable minus margin; 227 refused). Unreadable meminfo is refused. An injected 100 MiB-available meminfo refuses at once without allocating.
  - Storage write: low-disk refusal writes nothing, and a simulated ENOSPC gives a clean failure with the temp file removed and no mismatch.
  - Sensor loss: a deleted hwmon file gives 9 buckets at 45 C, then 148 missing buckets, 7 explicitly Unavailable, and no zero ever stored.
  - Deviation: it uses 3 worker threads in total (1 per test) against the 2-thread guideline, which the combined-load criterion needs. Memory stayed at or below 56 MiB and temp files at or below 12 MiB.
- S5 soak (e2e_05, 1 pass, 1 ignored).
  - Real daemon at 250 ms with a 1 MiB store cap, a --config TOML, about 50 annotations per second of about 1 KB, and a new session every 5 s for 45 s.
  - Measured: disk peaked at 0.91 MiB after writing 3.9 MiB. RSS went 14.0 to 14.5 MiB. Sample rate 8.05/s (nominal 8, one metrics record per collector, 2 collectors). Newest-sample lag at most 501 ms and not growing. Checkpoint age at most 2.0 s with a 2 s schedule. Recorder CPU 2.6% of a core. Store write rate 84 KiB/s. 8 sessions cycled and 2 remain, none damaged.
  - The ignored 10-minute variant runs behind HYPSICARE_SOAK=1 with `--ignored`. I did not run it.
  - Partial: the daemon's minimum interval is 250 ms, so 0.1 s is impossible. Segment size is only settable in-process, so 16 MiB segment rotation is not exercised. Session rotation, per-session and total caps, and retention sweeps are.
- S6 consistency (e2e_06, 2 pass).
  - The same Scope is compared across `Query`/`build_incident` (the GUI path), the real hypsicare-mcp binary over stdio with a grant from the grants API, and a hypsicare-report Directory export parsed back from Markdown.
  - For the whole-session scope: 42 events (timestamp and severity, in order), event totals, 87 metric buckets over 3 series (min/avg/max/n), 3 tests (run id, start, errors, scores, headline) and 3 incident finding ids all agree.
  - A CurrentView scope (range, severity filter, 2 granted metrics) agrees as well.
  - Event ids are not comparable across the three. The export numbers events itself (S1-E000001) and MCP uses provenance locators. Free text is only compared through its non-sensitive parts.
- S7 MCP security (e2e_07, 9 pass, 3 ignored). Stdio and HTTP on 127.0.0.1.
  - No grant: 13 of 13 tools refuse, all audited as refused, and the session id is not even echoed.
  - Session grant: the other session is refused with text identical to a nonexistent session.
  - CurrentView grant: range, severity and metric limits hold, and wider requests do not widen.
  - Revocation mid-connection and expiry (real 3 s expiry) are enforced and audited.
  - Secret sweep: 12 planted literals absent from 459 KB of responses (13 tools, 2 sessions, 42 paged events, 8 free-text probes, 505 redactions) and from the audit log.
  - Hostile lines (including the 1 MB line, ANSI, NUL, bidi, a fake JSON-RPC reply) stay well-formed, sit only inside untrusted_content wrappers, and add no stray stdout lines.
  - HTTP: no token, wrong token and a token in the URL give 401. A foreign Origin or Host gives 403 even with the valid token. Grant, redaction, revocation and audit (transport=http) behave as on stdio.
  - Sweeps skip `get_incident_report` of session 2 (PRODUCT BUG 2) and `get_previous_run` of session 1 (PRODUCT BUG 4). Those are covered by the ignored tests.
- S8 helper boundary (e2e_08, 3 pass).
  - Unprivileged: 6 privileged verbs exit 4 with one JSON line and no tool runs.
  - 28 hostile argv vectors are rejected with no marker file written.
  - Per-class install names: other verbs and unknown names exit 9.
  - Not applicable: privileged execution (we never run as root).
- S9 previous-boot (e2e_09, 5 pass).
  - Two-boot store plus StaticJournal. Journal lines are aligned to the last sample by boot id (offsets -90000, -5000, +20000 ms) and a foreign-boot line is dropped and counted.
  - Classification: quiet journal gives power-loss-suspected, PID 1 Power-Off gives CleanShutdownSeen, kernel panic gives EvidenceOfCrash, a forged shutdown line is ignored, and no journal makes no claim.
  - Journal states: "boot not listed" and "listed but read says NotPresent" both give BootNotRetained. Absent, PermissionDenied, Error and NotQueried each get their own reason. All are written into `missing`.
  - Torn tail (83 bytes): the analysis says "torn frame ... final write was cut short" and cites it as a reason. The Markdown export states "N torn byte(s)" and "may be missing" and lists it as missing data.

PRODUCT BUGS (not fixed; each repro is an `#[ignore = "PRODUCT BUG: ..."]` test that fails with `--ignored`)
1. Annotations are invisible to the analysis (crates/hypsicare-e2e/tests/e2e_01_core_workflow.rs, test `annotations_made_through_the_daemon_are_recognised_by_the_analysis`).
   - The recorder stores annotations with origin kind `recorder`, locator `annotation:N`, component `annotation`.
   - hypsicare-analyze `ANNOTATION_ORIGIN_KIND = "annotation"` and `is_annotation` require `origin.kind == "annotation"`.
   - So the timeline annotation lane and incident `what_changed.annotations` are always empty for annotations made through the daemon.
   - Repro: run a daemon, call `RecorderClient::annotate("x")`, then `build_timeline` or `build_incident` over the session.
2. MCP leaks inventory values in change diffs (e2e_07, `inventory_changes_between_sessions_are_redacted`).
   - Repro: `get_incident_report` for a session whose inventory differs from the previous session.
   - `what_changed.changes[]` carries `old` and `new` raw, for example `{"path":"bios.serial_number","old":"SNPLANT12345X"}` and `{"path":"identity.ssid","old":"PlantedWifiNet"}`.
   - The key is in the sibling `path` field, so the value-only redactor never sees it.
   - hypsicare-report redacts the same data correctly (it uses the field names), so MCP should do the same.
   - This is the most serious finding: the MCP is an AI-facing exfiltration surface.
3. MCP redaction gaps (e2e_07, `credentials_in_basic_auth_form_and_free_text_serials_are_redacted`).
   - `curl --user plantuser:hunter2planted` in a log message: the user part is redacted but the password after the colon survives.
   - A bare `serial SNPLANT12345X` in free text (no `=` or `:`) is not redacted even though the same serial is in the session's inventory.
   - Suggestion: learn the serials and SSIDs from the inventory records into the redaction context, as hostnames are learned from SessionStart.
4. `get_previous_run` fails on a session that contains one 1 MB log line (e2e_07, `get_previous_run_survives_a_one_megabyte_log_line`).
   - It takes about 9 s in a debug build, then answers "the result exceeds the size limit; narrow the request" (audit: refused, `result_too_large`).
   - Every other tool truncates the long message. This one apparently embeds the full line, so a hostile log line makes the previous-run view unusable.
   - It is safe (nothing is disclosed) but it is a denial of the feature.
5. os_responsiveness engine: with an injected fault, `TestResult.mismatches` is empty although the mismatch was reported to the sink (and so recorded). The other engines fill both. Noted in e2e_03 output (`NOTE |`).
6. GPU engines: a run refused because the fault gate is closed carries the note "FAULT INJECTION ACTIVE", which says the opposite. Printed as `NOTE |` in e2e_03.
7. Observation, not isolated into a test: in `list_boots`, a boot with `end:"NoEndRecord"` showed `last_ms` equal to the current wall clock (1797763571606) rather than its last record time (the data ended at T0+25 min).
8. Doc nit: the mcp implementation report says "16 tools" but the server registers 13.
- Retracted: my earlier suspicion that `map_logs_unavailable` mislabels "boot not retained" is wrong. `read_previous_boot_logs` maps NotPresent from `read_boot` to BootNotRetained, and I tested both paths.
- Design note, not a bug: the incident report suggests no follow-up tests when it has no findings (a killed recorder alone gives WeakSignalsOnly with 0 suggestions).

FLAKINESS
- None in 3 consecutive full runs and many partial reruns.
- Only host-contention timing effects (build lock waits, tens of seconds).
- Soak and timing assertions have wide margins: worst sample gap 252 ms against a 1000 ms limit, cancel 20 ms against 500 ms.
- Homes are /tmp tempdirs with short names, HTTP ports are ephemeral, RSS tests take a process-wide `serial()` lock, and no process env is ever mutated.

SAFETY
- No window opened, no sudo, no services touched, nothing outside the repo, target and /tmp.
- Tests use 127.0.0.1 only. All children are killed on drop.

FILES
- <repo>/crates/hypsicare-e2e/Cargo.toml
- <repo>/crates/hypsicare-e2e/tests/common/mod.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_01_core_workflow.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_02_forced_termination.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_03_known_answer_matrix.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_04_concurrency_failure.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_05_recorder_soak.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_06_consistency.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_07_mcp_security.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_08_helper_boundary.rs
- <repo>/crates/hypsicare-e2e/tests/e2e_09_previous_boot.rs

Run logs of the three full runs: /tmp/e2e_run1.log, /tmp/e2e_run2.log, /tmp/e2e_run3.log.

Requests to other crates: none required to run the suite. Fixing bugs 1 to 4 should flip the four ignored repro tests (run with `--ignored`) to passing, after which the `#[ignore]` attributes should be removed and the S7 sweeps extended to cover `get_incident_report` of session 2 and `get_previous_run` of session 1.