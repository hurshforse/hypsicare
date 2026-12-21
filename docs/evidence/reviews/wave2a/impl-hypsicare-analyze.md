hypsicare-analyze: DONE. Edits are confined to crates/hypsicare-analyze/. Nothing is committed. Cargo.lock will also differ because my dependency edges changed (the lock is outside my crate; the other crates' lock edits are not mine).

RESULTS (CARGO_TARGET_DIR=target/agents/hypsicare-analyze, jobs=6, RUST_TEST_THREADS=2, HYPSICARE_HOME in a tempdir)
- cargo fmt -p hypsicare-analyze --check: clean.
- cargo clippy -p hypsicare-analyze --all-targets -- -D warnings: clean.
- cargo test -p hypsicare-analyze: green twice, 70 tests each run (17 lib unit, bucketing 1 proptest at 32 cases, compare 6, incident 14, params 1, previous_run 13, query 8, scope 5, timeline 5). The slowest test file takes 0.32 s.
- Isolation slips: early on, two cargo runs used the shared target/debug, and one test run used target/agents/hypsicare-recorder because a shared scratch wrapper script was overwritten by another agent. Everything after that used my own wrapper.

PUBLIC API
- Crate root: Query, Scope, AnalyzeError, Result.
- scope:
  - Scope is CurrentView(ViewScope{session, range, filter, metrics}) | Session{id} | All.
  - It uses deny_unknown_fields and has no catch-all variant, so it fails closed.
  - It is enforced on every request and again on every result.
  - Methods: allows_session/metric/event/time, clip_range, window, describe, fingerprint.
- query:
  - Query::new(&Store, Scope) with with_cancel, list_sessions, list_boots, session(id), earlier_sessions, later_sessions, and inventory_diff((session, First|Last), (session, First|Last)).
  - SessionQuery has summary, boot_spans, span, catalogue, series(metric, range, buckets), stats, events(&EventRequest), tests, gaps, service_changes, inventory, last_sample, last_record, is_active and state.
  - Series have explicit missing buckets and Stats. Events return total, has_more and a cursor.
  - Cursors look like ev1.<session>.<seg>.<off>.<digest>. The digest is an FNV-1a consistency check bound to scope, session, filter and order. It is not a security boundary, because scope is re-applied on every page.
  - Every item carries Provenance.
  - Unfinished tests are TestEntry{state: Unfinished, verdict: Interrupted{"recording ended while test was running"}} (const UNFINISHED_TEST_REASON). A test whose writer is still alive is reported as Running.
- timeline: build_timeline(&Query, &TimelineRequest) returns Timeline with lanes for tests, events (individual ticks or density buckets when zoomed out), services, recording state with gaps (Recorded, Gap, NotRecorded), boots, annotations (event source Recorder with origin.kind "annotation") and metric lanes (Reading<SeriesResult>).
- previous_run:
  - build_previous_run(&Query, &PreviousRunRequest, Option<&dyn JournalSource>) returns PreviousRunReport.
  - The report holds: last sample/record, RecordingEnd, EndingAssessment{EndingClass, confidence, reasons, evidence, missing}, next_boot (+ other evidence), gap_ms, final-N-minutes Timeline, unfinished tests, MissingSamples (expected interval, silent tail, gaps, unavailable metrics, torn and unsynced bytes, skipped frames), recorded events aligned to the last sample, PreviousBootLogs, caveats and a missing list.
  - EndingClass values: EvidenceOfCrash{kinds}, CleanShutdownSeen, PowerLossOrHardResetSuspected, RecorderStoppedOnly, Unknown.
  - Both caveat constants are always included: CAVEAT_RECORDING_INTERRUPTION and CAVEAT_POWER_LOSS.
  - JournalSource trait (boots, read_boot). Implementations: StaticJournal and StoreJournal.
- incident: build_incident(&Query, &IncidentRequest) returns IncidentReport.
  - Fields: windows, what_changed (inventory diff, services, metric shifts, annotations), findings (core Finding with Evidence, ranked), missing, suggested_tests (SuggestedTest{id, kind, spec: TestSpec, rationale, for_findings, needs_user_approval}), assessment, hypotheses, caveats, excluded.
  - Also exported: GroupKind and valid_block_device.
- compare: compare(&Query, &CompareRequest{baseline, candidate: RunRef::{Test{session, run}, Session{session, boot}}}) returns CompareReport.
  - Fields: run summaries, score deltas, params diff, error comparison (counts and time to first error), metric deltas, inventory changes, OverclockSummary, not_like_for_like, missing, caveats.
  - OverclockSummary holds neutral observations and a separate instability_signals list.

FULLY IMPLEMENTED
- Scope enforcement:
  - Fail-closed decoding.
  - Scope checked on request and on every result.
  - Cursors bound to scope, session, filter and order (crafted cursors rejected).
  - A narrow scope puts hidden data into `missing`, not errors.
- Query layer:
  - Series, events with total, has_more and cursors, tests, inventory and diff, gaps.
  - Output is deterministic (BTreeMap only, no now(), no NaN).
  - Bucketing is tested by a proptest against a naive reference: coverage invariants plus aggregates inside the store's bucket boundaries.
- Timeline: all lanes listed above.
- Previous run:
  - Evidence kinds recognised: kernel panic/oops, lockup, watchdog, fatal MCE, pstore dump (origin.kind "pstore"), and unclean-filesystem recovery in the next boot.
  - The next boot is found from the same session, a later session, or the injected journal boot list. The same boot id seen again means only the recorder stopped.
  - Journal absent, permission denied and boot-not-retained are each explained.
  - Torn tail is reported.
  - A quiet unterminated recording is Unknown/Uncertain with no crash claim.
  - Shutdown markers count only from Service or Kernel sources.
  - Unfinished tests are reported as Interrupted.
- Incident:
  - Rules: MCE, EDAC UE/CE, AER fatal/non-fatal/corrected, Xid table (hardware-class codes are Verified, app-triggerable ones Suspected, unknown codes Uncertain), explicit I/O errors, storage timeouts, OOM, thermal events and ramps (Theil-Sen slope), memory PSI pressure, fan 0 RPM, GPU resets, test findings.
  - Novelty comes from up to 8 earlier boots through a local mirror of `decide_novelty`. NearIncident is an overlay. Routine noise is demoted to Uncertain and listed in `excluded`.
  - Hidden history gives Novelty::Unknown plus a `missing` note, never "New".
  - Hertz shifts are descriptive only and never evidence. Unavailable::Asleep is excluded, not reported as a lost sensor.
  - Hostile device text never reaches a /dev path (strict charset, whole-disk reduction).
  - Suggested-test params are decoded in a test against the engines' own deny_unknown_fields structs (CpuStressParams, RamParams, StorageVerifyParams).
- Compare:
  - Scores with direction, param diff, errors, metric deltas, inventory diff.
  - Clock, temperature and power differences are neutral observations. Throttling is a performance limiter.
  - Instability signals are only: new or more MCE, uncorrectable memory errors, fatal PCIe errors, panics, lockups, watchdogs, Xid, GPU resets, more verified mismatches, an earlier first error, or a worse verdict.
  - "No new signals" never claims stability.

NOT IMPLEMENTED OR ONLY PARTLY IMPLEMENTED
- There is no real journalctl adapter. Only the JournalSource trait, StaticJournal and StoreJournal exist. StoreJournal derives its boot list and events from what the recorder stored, not from the system journal. Previous-boot logs from the system journal therefore need an adapter from another crate.
- Previous-run and incident event recognition relies on EventTag classifier output plus English kernel message text, so other locales or unusual formats can be missed. A pstore dump is recognised only if the collector stores it with origin.kind "pstore".
- The incident analysis reads only events the recorder stored. It never queries the live journal.
- The incident analysis does not read sensor-specific critical limits; thermal thresholds are constants (80 C ramp floor, 3 C/min, 95 C hot).
- No suggested tests exist for PCIe, network or process-crash findings.
- Suggested params for Vram ({"passes":2}) and GpuCompute ({}) are not decode-tested, because hypsicare-gpu must not be linked. VramParams was checked by reading its source (it is not strict). GpuCompute's keys are unverified.
- Compare has no automatic baseline selection (the caller supplies the baseline) and no statistical significance testing. Session-level metric deltas use whole-span stats, and different run lengths are only flagged.
- The inventory diff for incidents compares the previous session's last snapshot against this session's last, or first against last within a session. It does not align by boot.
- Timeline density and event caps are fixed constants (MAX_TIMELINE_EVENTS 100,000, MAX_ANALYSED_EVENTS 50,000).

CHANGE REQUESTS FOR OTHER CRATES
- recorder: store annotations as Event{source: Recorder, origin.kind: "annotation"}; store pstore dumps found at boot as events with origin.kind "pstore" and the next boot's id.
- collect (or a new adapter owner): implement `hypsicare_analyze::previous_run::JournalSource` over journalctl/sd-journal for `boots()` and `read_boot()`. Use Unavailable::ServiceAbsent, PermissionDenied and NotPresent (boot not retained) as documented on the trait.
- core: move NoveltyInputs/decide_novelty out of hypsicare-sysmgmt into core. I could not depend on sysmgmt because the MCP server links this crate, so I mirrored it in crates/hypsicare-analyze/src/incident/mod.rs and cited sysmgmt/src/stability/analysis.rs:222.
- store: SessionWriter::finish/checkpoint and open_append stamp Timestamp::now(). Test builders need controlled timestamps, so a variant taking a timestamp would let recovery and tests avoid hand-appended SessionEnd records.
- mcp/app: MCP now transitively links hypsicare-inventory (needed for snapshot decode and diff), so it also links the inventory collectors.
- gpu: consider deny_unknown_fields on VramParams, and document the GpuCompute params keys.

DEPENDENCIES (crates/hypsicare-analyze/Cargo.toml)
- Normal, all workspace entries: hypsicare-core, hypsicare-store and hypsicare-inventory (path crates), serde, serde_json, thiserror (MIT OR Apache-2.0).
- Dev only: tempfile, proptest (MIT OR Apache-2.0), hypsicare-engines (workspace path crate; used only to decode param structs).
- I removed `tracing` because the crate does not use it.
- No new third-party crates were added outside the existing workspace set; hypsicare-sysmgmt is deliberately not a dependency.