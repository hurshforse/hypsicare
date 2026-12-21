# Hypsicare release evidence

Generated 2026-12-21T09:33:18.318045249Z from commit `353b0f094ddfdf6117d561784249e64ede1d033e` (clean working tree).

## Environment

- rustc: rustc 1.98.1 (48a229cea 2026-09-01)
- cargo: cargo 1.98.1 (797e8a9bc 2026-08-05)
- kernel: 7.3.8-201.nobara.fc44.x86_64
- distro: Nobara
- cpu: AMD Ryzen 9 3950X 16-Core Processor
- podman: podman version 5.8.9

### GPU adapters (Vulkan, through hypsicare-gpu)

- NVIDIA GeForce RTX 3080 Ti (DiscreteGpu, Vulkan, driver NVIDIA 615.78.08)
- llvmpipe (LLVM 22.1.8, 256 bits) (Cpu, Vulkan, driver llvmpipe Mesa 26.3.2 (LLVM 22.1.8))

## Checks

| step | result | time | note |
|---|---|---|---|
| fmt | pass | 2.3 s |  |
| clippy | pass | 11.9 s |  |
| test | pass | 12.7 min |  |
| deny | pass | 1.1 s |  |
| packaging-files | pass | 0.0 s |  |
| release-build | pass | 0.3 s |  |

## Tests per package

| package | passed | failed | ignored |
|---|---|---|---|
| hypsicare-analyze | 131 | 0 | 0 |
| hypsicare-app | 697 | 0 | 5 |
| hypsicare-collect | 117 | 0 | 0 |
| hypsicare-collect+hypsicare-inventory | 19 | 0 | 0 |
| hypsicare-core | 215 | 0 | 0 |
| hypsicare-e2e | 49 | 0 | 3 |
| hypsicare-engines | 161 | 0 | 6 |
| hypsicare-engines+hypsicare-helper | 7 | 0 | 0 |
| hypsicare-gpu | 113 | 0 | 0 |
| hypsicare-health | 76 | 0 | 0 |
| hypsicare-helper | 52 | 0 | 0 |
| hypsicare-inventory | 71 | 0 | 0 |
| hypsicare-inventory+hypsicare-app | 13 | 0 | 0 |
| hypsicare-mcp | 90 | 0 | 0 |
| hypsicare-net | 166 | 0 | 0 |
| hypsicare-recorder | 91 | 0 | 1 |
| hypsicare-recorder+hypsicare-mcp | 22 | 0 | 0 |
| hypsicare-report | 59 | 0 | 0 |
| hypsicare-report+hypsicare-mcp | 19 | 0 | 0 |
| hypsicare-report+hypsicare-mcp+hypsicare-app | 39 | 0 | 0 |
| hypsicare-store | 71 | 0 | 0 |
| hypsicare-sysmgmt | 195 | 0 | 0 |
| xtask | 17 | 0 | 0 |
| **total** | 2490 | 0 | 15 |

## EVIDENCE lines from hypsicare-e2e

- `EVIDENCE: core-workflow/verified-mismatch — gate-open injected cpu_bench run forwarded through the daemon: stored VerifiedErrors x1, 1 mismatch record(s), first at `benchmark checksum, mode single (1 threads), pass ` after Some(778) ms`
- `EVIDENCE: core-workflow/targeted-suggestions — 3 findings, suggested tests ["cpu_stress.per_core", "ram.coverage", "ram.pattern"], 1 offline guidance items, assessment SuspectedCause`
- `EVIDENCE: core-workflow/previous-run — killed daemon: last sample 51 ms before kill, ending class PowerLossOrHardResetSuspected, next boot via LaterSession after 59 ms, 1 unfinished test reported Interrupted, incident WeakSignalsOnly with 4 missing items and 0 suggested tests`
- `EVIDENCE: forced-termination/enospc-mid-frame — ENOSPC inside a frame: the append was reported as Dropped(IoError) and the writer as EventsOnly(IoError); 0 torn bytes left for the reader, 24 records readable; reopen recorded 1 gap(s): ["writer reopened after an unterminated stop"]`
- `EVIDENCE: forced-termination/fsync-failure — with fdatasync failing, 3 checkpoint attempts wrote no Checkpoint record (count stayed 2); after recovery checkpoints resumed; all 20 metric records readable`
- `EVIDENCE: forced-termination/low-disk — free space below reserve -> EventsOnly(LowDisk), below a quarter of it -> Stopped; the stopped session reopens (0 torn bytes: nothing was cut, the writer had already stopped), 2 gaps recorded, writer back to Normal after recovery; ENOSPC itself is exercised in enospc_in_the_middle_of_a_frame_...`
- `EVIDENCE: forced-termination/kill-loop — 25 SIGKILLs of the real daemon (8930 annotations acked, 2315 of them behind a Checkpoint record and read back, 17 damaged tails of which 4 cut inside the last frame, 17 reported torn/corrupt, 12 gaps on reopen), max last-sample lag 249 ms, session list consistent (25 listed)`
- `EVIDENCE: known-answer-matrix/cpu-ram-storage-os — 23 engines/kernels/patterns: clean=CompletedNoErrors, injected=VerifiedErrors with location and time-to-first-error, closed gate refuses (23 rows)`
- `EVIDENCE: known-answer-matrix/gpu-software — GPU compute and VRAM rows on the software adapter: clean passes, injected faults detected, closed gate refuses, a refused request is not labelled active`
- `EVIDENCE: known-answer-matrix/net-guided — clean loopback run CompletedNoErrors, lossy DNS proxy run ProblemsDetected(1) localised to net.guided.dns (DNS resolution is failing while the local link is fine)`
- `EVIDENCE: known-answer-matrix/gate — HYPSICARE_ALLOW_FAULT_INJECTION=1 opens the gate only in a child that has it; the parent stays closed and refuses`
- `EVIDENCE: concurrency/panicking-test — panic -> Verdict::Failed("test panicked: ...") with an isolation note; neighbour completed; RSS 53 -> 85 (holding 32 MiB) -> 53 MiB; runner reusable; same session recorded all 23 test records with the Failed verdict and no damaged frames`
- `EVIDENCE: concurrency/sensor-loss — hwmon temp1_input deleted mid-recording: 9 buckets with 45 C before, 148 missing buckets after (7 explicitly Unavailable), no zero ever stored; series stats count values only`
- `EVIDENCE: concurrency/combined-load — CPU+RAM(32 MiB)+storage(8 MiB) ran together for 3263 ms; recorder at 250 ms took 13 samples, mean interval 250 ms, worst gap 252 ms; 36 test records forwarded, all 3 recorded CompletedNoErrors; temp file removed; daemon RSS 12 MiB`
- `EVIDENCE: concurrency/ram-margin — 5000 seeded plans: 4773 granted (all <= MemAvailable - margin and <= the request; 82 clamped, each with an explicit note), 227 refused; a 64 MiB request with 44 MiB usable runs clamped and says so; unreadable meminfo refused; budget caps the request; engine with 100 MiB available refused at once without allocating (4 KiB growth)`
- `EVIDENCE: concurrency/stop-one-others-continue — RAM test stopped in 14 ms (RSS 55 -> 96 -> 56 MiB baseline/loaded/after); CPU and write tests ran on for 1.5 s more with their temp file intact, then stopped (["Interrupted", "Interrupted"]); 23 records forwarded, 3 runs stored (none as a pass), recorder worst sample gap 250 ms`
- `EVIDENCE: concurrency/stop-releases — 3 tests under load stopped in 21 ms worst case (["ram 20ms", "cpu 20ms", "write 20ms"]); verdicts ["ram=Interrupted", "cpu=Interrupted", "write=Interrupted"]; RSS 56 -> 105 -> 57 MiB (baseline/loaded/after); temp file removed`
- `EVIDENCE: concurrency/low-disk-refusal — 10 MiB free with a 64 MiB reserve -> refused (low free space: 10 MiB available, the test needs 8 MiB plus ), nothing written; size + reserve - 1 byte free -> refused, size + reserve free -> runs; simulated ENOSPC after 2 MiB -> Failed { reason: "no space left on device after 2097152 bytes (simulat (no mismatch, temp file removed)`
- `EVIDENCE: recorder-soak — [45s] 45 s at 250 ms with a 1 MiB cap: disk peaked at 0.79 MiB after writing 3.5 MiB; RSS 13.1 -> 13.7 MiB; sample rate 8.1/s (nominal 8); lag <= 500 ms and not growing; checkpoints <= 2000 ms old; CPU 2.3%`
- `EVIDENCE: recorder-soak — [stall-regression] 60 s at 250 ms with a 1 MiB cap: disk peaked at 1.00 MiB after writing 3.0 MiB; RSS 12.9 -> 13.3 MiB; sample rate 8.1/s (nominal 8); lag <= 500 ms and not growing; checkpoints <= 2001 ms old; CPU 2.2%`
- `EVIDENCE: recorder-soak/rotation-retention — 24 s, 64 KiB segments, 512 KiB session cap, 1 MiB store cap: wrote 4.3 MiB in 11 sessions, up to 8 segments in one session, disk peaked at 0.79 MiB (bound 1.25 MiB), 1 sessions remain, none damaged`
- `EVIDENCE: consistency/current-view — 18 events (id, ts, severity; 8 messages modulo redaction with consistent placeholders), 44 metric buckets over 2 series, 2 tests (verdict, scores, errors), 2 incident findings agree across analysis, MCP and Markdown`
- `EVIDENCE: consistency/session-scope — 42 events (id, ts, severity; 32 messages modulo redaction with consistent placeholders), 87 metric buckets over 3 series, 3 tests (verdict, scores, errors), 3 incident findings agree across analysis, MCP and Markdown`
- `EVIDENCE: mcp-security/current-view — 11 events, all inside [1760000020000,1760000060000) and >= warning; wider requests do not widen; out-of-range window empty; un-granted metric refused; series clamped`
- `EVIDENCE: mcp-security/expiry — grant with a 3 s expiry: call before succeeds, call after refused; audited ok,refused`
- `EVIDENCE: mcp-security/session-scope — 13 calls inside the session grant succeed; 8+1 calls on another session refused identically to a missing session; listing and search never mention it`
- `EVIDENCE: mcp-security/hostile-logs — 6 hostile lines (injection, JSON/Markdown breakers, ANSI, NUL, bidi, 1 MB line) in 16 responses (largest 294454 bytes): all well-formed, nothing outside untrusted_content wrappers, no stray stdout lines`
- `EVIDENCE: mcp-security/http-auth — no token: 401, wrong token: 401, token in URL: 401, foreign Origin: 403, foreign Host: 403 (even with the valid token); valid request still served`
- `EVIDENCE: mcp-security/http-grants — over HTTP: no-grant and cross-session refusals, secret sweep clean over 763042 bytes (42 paged events), revocation mid-session refused; 31 audit lines, all transport=http, 3 refusals, no secret`
- `EVIDENCE: mcp-security/revocation — grant revoked mid-connection: next two calls refused, audit shows ok,ok,refused,refused`
- `EVIDENCE: mcp-security/no-grant — 13/13 tools refused with no grant, 13 audit lines (refused), no session id or secret in any refusal`
- `EVIDENCE: mcp-security/secret-sweep — 12 planted literals absent from 780957 response bytes over 13 tools x 2 sessions (every call succeeded) + 42 paged events + 8 free-text probes (1002 redactions, per tool in session 1: {"compare_runs": 0, "get_incident_report": 0, "get_incident_timeline": 159, "get_inventory": 5, "get_metric_series": 0, "get_previous_run": 487, "get_sharing_scope": 0, "get_test_result": 4, "list_boots": 2, "list_metrics": 0, "list_sessions": 0, "list_test_results": 0, "search_events": 164}) and from the audit log; invalid UTF-8 log lines cannot be stored (Event.message is a String), so none were planted`
- `EVIDENCE: helper-boundary/class-split — per-class install names enforced (other verbs: exit 9, unknown name: exit 9, own class: needs root)`
- `EVIDENCE: helper-boundary/unprivileged — 4 privileged verbs refused without root (exit 4, one JSON line, codes ["not_privileged", "not_privileged", "not_privileged", "not_privileged"]); capabilities works; no tool executed`
- `EVIDENCE: helper-boundary/hostile-argv — 26/26 hostile argument vectors rejected before any execution (non-zero exit, no marker file written)`
- `EVIDENCE: previous-boot/journal-not-retained — boot not listed and boot vanished while reading -> BootNotRetained (with the oldest retained time); absent / denied / failing / not-asked journals each get their own reason; the limits are written into `missing``
- `EVIDENCE: previous-boot/alignment — 3 journal lines of boot A aligned to the last sample (offsets [-90000, -5000, 20000]), 1 foreign-boot line dropped and counted, next boot B found 310 s later`
- `EVIDENCE: previous-boot/classification — journal quiet -> power loss suspected; Power-Off from PID 1 -> clean shutdown seen; kernel panic -> evidence of crash; forged shutdown line from a process ignored; no journal -> no claim, limits stated`
- `EVIDENCE: previous-boot/markdown — export of an unterminated session carries a previous-run section; journal wording: - only events the recorder stored were examined; the system journal itself was not consulted here`
- `EVIDENCE: previous-boot/store-journal — the analysis layer's own StoreJournal (no injected journal) returns 3 recorded events of boot A aligned to the last sample (offsets [-20000, -3000, 4000]), drops boot B, and states `not from the system journal`; ending class PowerLossOrHardResetSuspected`
- `EVIDENCE: previous-boot/torn-tail — 83 torn bytes at the end of boot A: analysis says `last write of the recording is incomplete` with the possible causes and cites it as a reason; Markdown export states the torn bytes and `may be missing` and lists it as missing data`
- `EVIDENCE: crash-truth/survived-stall — RCU stall 30 s before the last sample, clean shutdown 170 min later in the journal: classified PowerLossOrHardResetSuspected (Uncertain); MCP and export do not claim Verified`
- `EVIDENCE: crash-truth/default-incident-anchor — events-only tail after 20 min of metrics: GUI default request, MCP get_incident_report and the Markdown export all list ["kernel-panic", "machine-check"]; the report says metrics stopped early`

## Screenshots

19 of 19 rendered (`hypsicare --demo --screenshot <view>`, software Vulkan, 1280x720) into target/evidence/shots.

## Package install verification

See target/evidence/install/results.md (embedded in evidence.json).

## Ignored tests (15) and why

| test | crate | reason |
|---|---|---|
| `shots` (3 test binaries) | hypsicare-app | writes screenshots under `target/ui-shots`; run on purpose |
| `writes_selection_screenshots` | hypsicare-app | writes images under `target/ui-shots` |
| doc example `views/mod.rs - views (line 31)` | hypsicare-app | illustrative code, not compiled to run |
| `child_env_gate` | hypsicare-e2e | child entry point of `the_environment_variable_opens_the_gate_only_inside_the_child_that_has_it`; started by its parent only |
| `child_gpu_rows` | hypsicare-e2e | child entry point of `gpu_compute_and_vram_on_the_software_adapter`; started by its parent only |
| `soak_ten_minutes_of_recording_with_tiny_caps_stay_within_bounds` | hypsicare-e2e | ten-minute soak; run with `HYPSICARE_SOAK=1 ... --ignored soak_` |
| `three_minutes_of_recording_stay_within_bounds` | hypsicare-recorder | three-minute soak; run with `HYPSICARE_SOAK=1 --ignored` |
| `real_block_device_without_privilege_is_reported_not_escalated` | hypsicare-engines | opens real block devices; `HYPSICARE_HW_TESTS=1` |
| `hw_cpu_benchmark_default_checksum` | hypsicare-engines | full benchmark on all cores; `HYPSICARE_HW_TESTS=1` |
| `hw_cpu_stress_all_cores_30s` | hypsicare-engines | full-thread CPU load; `HYPSICARE_HW_TESTS=1` |
| `hw_cpu_stress_per_core_cycle` | hypsicare-engines | per-core cycling over all cores; `HYPSICARE_HW_TESTS=1` |
| `hw_ram_1gib_full_suite` | hypsicare-engines | allocates 1 GiB; `HYPSICARE_HW_TESTS=1` |
| `hw_storage_write_512mib_in_temp_dir` | hypsicare-engines | writes 512 MiB to disk; `HYPSICARE_HW_TESTS=1` |

None of the ignored tests is a failing test; the ones gated by `HYPSICARE_HW_TESTS` and the soaks were not run on this
machine on purpose (no full-power load).

## Notes on this evidence

* The per-package table is attributed from the test binaries' package. A row such as `hypsicare-report+hypsicare-mcp`
  is a test file shared by two packages through a `#[path]` include; every test is counted once.
* `evidence.json` paths are relative to the repository root (the original absolute paths held the account name).
* Screenshots: `docs/evidence/screenshots/<view>-dark.png`, one per view (19), dark theme, 1280x720, `--demo` data,
  software Vulkan. The live screenshot of the real machine is `docs/evidence/host/overview-live.png`.
* Install results: `docs/evidence/install/results.md`; reproducibility and artefacts: `docs/evidence/build/`; the real
  machine smoke run: `docs/evidence/host/README.md`; limitations: `docs/evidence/KNOWN_LIMITATIONS.md`.
