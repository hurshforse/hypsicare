REPORT: e2e release-evidence suite review, crate <repo>/crates/hypsicare-e2e/ (only crate I touched; Cargo.toml unchanged; no scratch files left; nothing committed).

SUMMARY OF RUNS
- Three consecutive full default runs of the whole e2e crate were green (/tmp/e2e_full_1.log, _2.log, _3.log, summary /tmp/e2e_three.summary). These were before the last two edits to e2e_05 (stall allowance, new bug_ test).
- Since those edits I re-ran only e2e_05 default: 2 passed, 0 failed, 2 ignored (45 s soak and in-process rotation test pass).
- The 10-minute soak (HYPSICARE_SOAK=1 --ignored soak_) FAILED twice (/tmp/e2e_soak10.log, /tmp/e2e_soak10b.log): the newest sample was over 1.5 s old in 236 of 600 polls (allowed 1%). The pattern is periodic, not random: sampling stops for about 8 s near the end of every 20 s session (from about 12 s into the session) and resumes exactly when the test cycles the session. It appeared at host load 6 to 35 alike. I therefore do NOT write it off as host noise. It is handed over as a suspected product observation (open item 7 below) with a 60 s reproduction. I left the 10-minute soak strict, so it fails honestly. I did not loosen it.
- Ignored bug_ tests are reproductions of product bugs and are expected to fail when run.
- Safety rules were kept: no DISPLAY, no sudo, 127.0.0.1 only, state under tempdirs via HYPSICARE_HOME, CARGO_TARGET_DIR=<repo>/target/agents/e2e, CARGO_BUILD_JOBS=5.

PER-ITEM VERDICTS (all findings and spec gaps in the assignment were fixed or handed over; none were left unaddressed)
Fixed in the e2e crate (tests can now fail for the right reason):
- tests/common/mod.rs
  - Binary lookup has a freshness check and a locked build fallback.
  - Writer-lock fork race fixed with wait_writer_released (used by Rec::finish and abandon, and in e2e_02).
  - New helper placeholder_count.
  - Unique event locators {sid}-{ms}-{seq}.
- e2e_01_core_workflow
  - Exact checkpoint and interval constants.
  - Tightened assertions.
  - silent_tail asserted as consistent with last_record minus last_sample instead of .expect.
  - New daemon-mismatch test.
- e2e_02_forced_termination
  - Kill loop asserts the checkpoint contract and damage kinds (CutInLastFrame, FlipByte read after the data).
  - New tests: a failed fdatasync never produces a Checkpoint record; ENOSPC mid-frame is refused visibly and leaves no half frame (the live writer rolls back, so the test was reframed to match).
- e2e_03_known_answer_matrix
  - Per-row known_bugs, with KNOWN_SINK_ONLY and KNOWN_REFUSED_NOTE tables.
  - GPU rows run in a child process (child_gpu_rows, child_env_gate).
  - Responsiveness budget raised to 60 s.
  - Evidence lines name the known bugs.
- e2e_04_concurrency_failure
  - Real held-RAM constant.
  - Stop-one-of-many test.
  - RAM clamp notes.
  - Tightened storage assertions.
  - The ARCHITECTURE section 9 two-worker decision is documented in a comment.
- e2e_05_recorder_soak
  - Disk bound, rate checks and checkpoint-age checks.
  - soak_ rename with an env assertion.
  - Stall printing with the host load average, plus stall_allowance_percent.
  - In-process rotation and retention test (64 KiB segments).
  - New bug_sampling_stalls... test.
- e2e_06_consistency
  - Unique event keys.
  - Message and placeholder comparison.
  - Placeholder versus counter invariant.
  - Incident enabled for the current-view scope.
- e2e_07_mcp_security
  - Per-tool redaction list (list_boots replaced get_incident_report, which has no planted field).
  - Miscount checks.
  - Success assertions in the sweeps.
- e2e_08_helper_boundary: exit 2/3 asserted, positive controls added, ETXTBSY race fixed by copying the executable with a cp child.
- e2e_09_previous_boot: StoreJournal test added.

OPEN PRODUCT BUGS (not fixed by me; each has an ignored reproduction; run with `--ignored bug_`)
1. hypsicare-mcp: `bug_inventory_changes_between_sessions_are_redacted` (e2e_07). Inventory changes are not redacted.
2. hypsicare-mcp: `bug_credentials_in_basic_auth_form_and_free_text_serials_are_redacted` (e2e_07). Basic-auth credentials and free-text serials are not redacted.
3. hypsicare-mcp: `bug_get_previous_run_survives_a_one_megabyte_log_line` (e2e_07). get_previous_run does not survive a 1 MiB log line.
4. hypsicare-recorder and hypsicare-analyze: `bug_annotations_made_through_the_daemon_are_recognised_by_the_analysis` (e2e_01). Annotations made through the daemon are not recognised by the analysis.
5. hypsicare-sysmgmt: `bug_os_responsiveness_result_has_no_mismatches` (e2e_03). The os_responsiveness result reports mismatches.
6. hypsicare-gpu: `bug_refused_gpu_injection_is_labelled_active` (e2e_03). A refused GPU injection is labelled active.
7. SUSPECTED, hypsicare-recorder: `bug_sampling_stalls_late_in_a_long_session_under_annotation_load` (e2e_05). Reproduces in about 60 s: with 1 KB annotations every 20 ms and tiny caps, the newest sample reaches 8.5 s old, in every 20 s session. The 45 s soak (5 s cycles) does not show it. Root cause is not diagnosed (candidates: writer or queue back-pressure toward the sampler as a session grows, or the housekeeping or cap logic). It could also be an interaction with the test's feeder, so it needs the recorder owner to confirm. The same pattern appeared in the 10-minute soak.

REMAINING GAPS
- The 10-minute soak does not pass until item 7 is explained or fixed. No other spec gap is left open. Variants gated by environment (HYPSICARE_SOAK=1, HYPSICARE_E2E_NO_BUILD=1) run only when requested.
- The three green full runs predate the last two edits to e2e_05 only (the e2e_05 default pass was re-run green afterwards).