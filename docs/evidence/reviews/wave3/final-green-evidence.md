# Hypsicare final report

Final commit: af4ec18e4897cb15c722aba81816aef91f9a3a10. The working tree is clean and no cargo or xtask process is running.

Commits after the package run (b668aca):
- 353b0f0 changed one test file, `crates/hypsicare-app/tests/view_export.rs`.
- The others changed documents and evidence only.
- No crate source, packaging file or manifest changed, so the binaries and packages are the same. Only the source tarball differs.

## 1. Verifier findings and fixes

Each fix has a regression test.

- **Blocker A: finding ids built from old metric ids** (`thermal-ramp.`, `voltage-sag.`, `fan-stopped.`, `memory-pressure.`, `network-dropout.`).
  - `incident/mod.rs` has a new `stable_id()` (`MetricId::rewrite_legacy`) used for all five finding families.
  - The Redactor's `LEGACY_ID` now accepts a finding prefix and the `cpu` family.
  - `MetricId::rewrite_legacy` handles `cpu.hwmon.*`.
  - Tests:
    - `analyze/tests/incident.rs` pins `stable_id`.
    - `mcp/tests/gate_ids.rs` and `report/tests/gate_ids.rs` cover Celsius, Volts and Rpm legacy fixtures, `cpu.hwmon` ids, and export in both layouts plus the incident and finding snippets.
    - `core/tests/identifier_redaction.rs` covers the `cpu.hwmon` and finding-prefix cases.
- **Blocker B: volume names in mount paths.**
  - The home-path rule now includes the volume component under `/run/media` and `/media`.
  - Test: `identifier_redaction.rs`.
- **Major: account forms not redacted.**
  - New rules, each with the `not_system_account` guard:
    - accounts-daemon, generalised to any message quoting `user 'X'`
    - OpenDoas
    - proftpd, including `(Login failed`
    - gpasswd
    - sasl_username
    - AUID
    - sshd Starting session
    - passwd
    - userdel
    - newgrp
    - systemd-homed
    - cupsd
  - A rule that had two value groups only redacted the first, so I split it into two rules.
  - Test: `core/tests/auth_corpus.rs`, a 94-line corpus.
- **Minor: hostname placeholder consistency.** `normalize` for the Hostname category now drops `_`, `-` and spaces and lowercases. Test: `identifier_redaction.rs`.
- **Minor: GUI Overview named an interface by its opaque id.** New `interface_name()` in `views/overview.rs` uses the label. Test: `the_network_card_names_an_opaque_interface_by_its_label`.
- **Minor: ramoops slot reuse.**
  - `already_present` is now matched on (locator, message, wall time).
  - While making the fixtures realistic I found a separate bug. The next boot's time window never contained pstore records, because they are stamped by the record file's mtime, which is before that boot starts. `collect_next_boot_events` now also reads the next session's pstore header events, under the same boot filter.
  - Tests in `analyze/tests/crash_truth.rs`: ramoops slot reuse, an older-than-boot pstore record, and the stale-record case.
- **Minor: `get_incident_timeline` answered "too large" for 200 kernel lines of 4000 characters.** `tools::fit` now probes the size after bounding strings. Test: `mcp/tests/gate_sweep.rs`, covering the timeline, report and search with 200 x 4000-character lines.
- **Minor: GUI test flake.** `view_export::a_selected_export_holds_exactly_the_picked_events...` took the stale preview, marked "updating…", for the preview of the current choices.
  - `preview_ready` now also requires `!has_part(h, "updating")`.
  - The `review_gui2` `wait_until` deadline is now 30 s, and its preview test waits for "every recording stored now".
  - Round 5 (`gate-recheck5.json`) found the accounts-daemon forms only partly covered. I generalised that rule and re-did the host smoke, verify-install, repro, dist and evidence runs.

Regression tests seen failing without their fix: `auth_corpus`, the `gate_sweep` timeline test, the `crash_truth` ramoops and stale-record tests, and the `view_export` and `review_gui2` waits.

The MCP `gate_ids` test still passes with the `stable_id` fix reverted, because the Redactor prefix change also covers that path. `analyze/tests/incident.rs` is the test that pins `stable_id`.

## 2. Checks

All of these passed in the final evidence run:
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo deny check licenses bans`
- packaging-files
- release build of the four binaries (hypsicare, hypsicared, hypsicare-mcp, hypsicare-helper)
- `cargo test --workspace`

Full-workspace test runs (`HYPSICARE_HOME` in a tempdir, no display):

| Run | Code | Result |
|---|---|---|
| Run 1 | bd32a7f | 2488 passed, 0 failed, 15 ignored |
| Evidence run | bd32a7f | 2488/0/15 |
| Evidence run | ff6dfed | 2490/0/15 |
| Evidence run | f5b4195 | **failed once**: 2489 passed, 1 failed (the `view_export` race above, fixed at the root afterwards) |
| Evidence run | 353b0f0 | 2490/0/15 |
| Plain run 1 | HEAD af4ec18 | 2490/0/15 |
| Plain run 2 | HEAD af4ec18 | 2490/0/15 |

The three-consecutive-green requirement is met by the evidence run at 353b0f0 plus the two plain runs at HEAD, all green after the last code or test change.

Per-crate counts from the final evidence run (passed/failed/ignored). A "+" row is a shared test file counted under several packages.

| Package | Counts |
|---|---|
| hypsicare-analyze | 131/0/0 |
| hypsicare-app | 697/0/5 |
| hypsicare-collect | 117/0/0 |
| hypsicare-collect+hypsicare-inventory | 19/0/0 |
| hypsicare-core | 215/0/0 |
| hypsicare-e2e | 49/0/3 |
| hypsicare-engines | 161/0/6 |
| hypsicare-engines+hypsicare-helper | 7/0/0 |
| hypsicare-gpu | 113/0/0 |
| hypsicare-health | 76/0/0 |
| hypsicare-helper | 52/0/0 |
| hypsicare-inventory | 71/0/0 |
| hypsicare-inventory+hypsicare-app | 13/0/0 |
| hypsicare-mcp | 90/0/0 |
| hypsicare-net | 166/0/0 |
| hypsicare-recorder | 91/0/1 |
| hypsicare-recorder+hypsicare-mcp | 22/0/0 |
| hypsicare-report | 59/0/0 |
| hypsicare-report+hypsicare-mcp | 19/0/0 |
| hypsicare-report+hypsicare-mcp+hypsicare-app | 39/0/0 |
| hypsicare-store | 71/0/0 |
| hypsicare-sysmgmt | 195/0/0 |
| xtask | 17/0/0 |
| **Total** | **2490 passed, 0 failed, 15 ignored** |

The 15 ignored tests, with reasons:
- hypsicare-app (5):
  - three `shots` tests and `writes_selection_screenshots`: they write screenshots under `target/ui-shots` and are run by `xtask shots`.
  - one doc example in `views/mod.rs`.
- hypsicare-e2e (3):
  - `child_env_gate` and `child_gpu_rows` are child-process entry points.
  - the ten-minute soak.
- hypsicare-recorder (1): the three-minute soak.
- hypsicare-engines (6):
  - the real block-device test.
  - five `hw_*` tests: CPU benchmark, CPU stress all cores, per-core, RAM 1 GiB, storage 512 MiB. All are gated by `HYPSICARE_HW_TESTS=1`.

## 3. Host smoke on the final code

The smoke ran read-only and bounded, with no window, `DISPLAY` and `WAYLAND_DISPLAY` unset and tempdir state.

- **`hypsicared --once`:** 311 metrics, 299 with a value (the rest carry a reason), clean end.
- **20 s recording:** CleanStop, 2 checkpoints, no gaps or dropped records.
- **MCP stdio read-back with a grant:** 13 tools listed, and the inventory, metric, series and previous-run calls answered.
- **Report export:** done.
- **Live Overview screenshot, no `--demo`:** I inspected it. It shows no hostname, account or label.

GPU smoke (`docs/evidence/host/gpu-smoke.json`). The file is marked "SHORTENED RUNS, NOT COMPARABLE: Moose Bench 300 frames instead of 1800".
- **Adapter:** NVIDIA GeForce RTX 3080 Ti, Vulkan.
- **Driver:** NVIDIA 615.78.08.
- **Moose Bench, Calf preset, 300 frames, 1280x720:**
  - average 949.2 FPS
  - 1 % low 667.0 FPS (0.1 % low 666.3)
  - average frame time 1.05 ms, worst 1.5 ms
- **Integrity pass:** matched. Two renders were bit-identical (hash `af11f1bed1f15ab7`, 0 mismatching pixels). Verdict CompletedNoErrors.
- **VRAM test, 64 MiB:** CompletedNoErrors, 0 mismatches.
  - pattern write+verify 221.7 GiB/s
  - copy 21.6 GiB/s (a single chunk, so this is the texture round trip)
  - upload 8.8 GiB/s
  - download 5.4 GiB/s
- **Compute, about 2 s:** CompletedNoErrors, 8187 verified executions, 69.4 Gop/s, 0 mismatches.

Identifier grep over `docs/evidence/host/`: confirmed. I searched case-insensitively for account, hostname, MACs, drive serials/WWNs/WWIDs, filesystem and partition UUIDs and labels, machine id, boot id, and `/run/media`, `/media`, `/mnt` and `/home` mounts. I used fixed strings in each spelling variant: as is, lower/upper case, separators swapped or removed, `\x2d` escapes, and by-id tokens. I also searched `docs/evidence` and `docs/samples` outside `reviews/`.

The only hits are deliberate or generic:
- the kernel boot id `27073ffd...`, a random per-boot id that the interface shows on purpose
- the drive model name `CT1000MX500SSD1`, with no serial present
- the generic mount `/home`

No account name, hostname, MAC, drive serial, WWN, filesystem UUID or label appears. The pre-existing `docs/evidence/reviews/` files contain absolute paths and were left untouched.

## 4. Install results (commit b668aca), verbatim

| distro | image (digest) | packages built in | build | install | launch | upgrade | removal | overall |
|---|---|---|---|---|---|---|---|---|
| fedora | registry.fedoraproject.org/fedora:latest (60bbdfee13df) | fedora container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| debian | docker.io/library/debian:stable (5712f4963acc) | debian container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| ubuntu | docker.io/library/ubuntu:latest (5460c829cde1) | debian container (reused) | reused | PASS | PASS | PASS | PASS | **PASS** |
| arch | docker.io/archlinux/archlinux:latest (bb27bd49b4aa) | arch container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| cachyos | docker.io/cachyos/cachyos:latest (4d666fb1e755) | arch container (reused) | reused | PASS | PASS | PASS | PASS | **PASS** |

No failures or gaps were listed. The upgrade path was 0.1.0 to 0.1.1.

**Reproducibility:** at b668aca all four binaries were bit-identical across two builds in different directories, on the same host, user and CARGO_HOME. An earlier run at 4f228b5 also gave bit-identical results. This is same-machine reproducibility only.

**`dist`:** OK. The host-built deb needs libc6 >= 2.43 and is not a release artefact.

## 5. Evidence paths

All under `<repo>`:
- `docs/evidence/SUMMARY.md` (includes the ignored-tests table)
- `docs/evidence/evidence.json`
- `docs/evidence/screenshots/` (19 `<view>-dark.png` at 1280x720, demo data, plus a README)
- `docs/evidence/host/` (all smoke files and a README)
- `docs/evidence/install/`
- `docs/evidence/build/` (ARTEFACTS.md, SHA256SUMS, repro.json, repro.md)
- `docs/samples/`
- `docs/evidence/KNOWN_LIMITATIONS.md`
- `docs/evidence/reviews/wave3/` (`fix-round3.md`, `gate-recheck4.json`, `gate-recheck5.json`)

## 6. Open limitations: 72 in total

Each item in `docs/evidence/KNOWN_LIMITATIONS.md` states its user-visible effect.

| Area | Count |
|---|---|
| Verification gaps | 10 |
| Crash / previous-run | 12 |
| Redaction | 12 |
| MCP | 7 |
| Recorder / store | 5 |
| Collectors / network | 6 |
| Test engines | 7 |
| GUI | 8 |
| Helper | 1 |
| Packaging | 3 |
| Test suite | 1 |

## 7. Failing or unverified

Nothing is failing. These were not verified:
- No windowed GUI launch.
- The polkit prompt was never exercised.
- No live Claude or ChatGPT client connection.
- No full-power stress tests on hardware.
- Only the Calf Moose Bench preset was rendered on hardware. Monarch and Extreme Moose Bench presets were never rendered.
- Reproducibility was checked on the same machine only.
- Real `enx`/`wlx` interfaces, FAT volumes and identifier-like hwmon chips were exercised by tests only, because this host has one wired interface and no removable media.
- The MCP server redacts every dotted four-number string as an IP address, so the Vulkan conformance and VBIOS versions show as `<ip4-N>` in `*-mcp.json`. This over-redacts and never leaks.
- Four metric tables of the report export (760 kB) are left out of `docs/evidence/host/report-export/`. The log lists every file.
