REPORT hypsicare-recorder review fixes. Every finding and gap is fixed, except two gaps that I deferred with reasons (see "Remaining known limitations").

== Per finding ==
1. BLOCKER, lock-order deadlock: FIXED.
   - How: one lock order everywhere (`session`, then `settings`), and `settings` is never held while waiting on anything.
   - `StartRecording` now calls `start_session(Some(config))`. The new settings are validated and installed under the session lock, and only if the session really starts.
   - `set_config` takes `session`, snapshots the settings, applies the patch to the snapshot, reconfigures without holding `settings`, then writes the snapshot back.
   - Tests in tests/daemon.rs:
     - `stop_setconfig_and_start_racing_each_other_never_deadlock`: the reviewer's repro. A slow inventory keeps Stop busy, then SetConfig and Start queue up. Status must answer within 5 s, both handlers must return, and `stop()` must finish.
     - `many_threads_issuing_every_control_request_leave_the_daemon_responsive_and_consistent`: 4 threads, about 2.5 s of random Start/Stop/SetConfig/Annotate/Status. Afterwards the settings are valid, shutdown has no problems, and every session is terminated.
   - Not run against the old code: I ran neither test against the unfixed code. The first is the reviewer's own sequence.
2. MAJOR, probe versus acquire race in `lock.rs`: FIXED.
   - How: `InstanceLock::acquire` retries EWOULDBLOCK for up to 10 attempts at 20 ms before it reports AlreadyRunning. A real holder keeps the lock for its whole life, so only the refusal is delayed by up to ~200 ms.
   - Test: `lock::tests::probing_never_makes_acquire_report_another_instance` (3000 acquire calls against a probe loop must have 0 refusals).
3. MAJOR, systemd unit: FIXED.
   - How: `ExecStop` is removed, so systemd's SIGTERM drives the stop and the Signal/Shutdown distinction applies.
   - `RestartPreventExitStatus=2 3 4` is added. Exit 4 is new: `run` stopped as asked but with problems. It used to exit 1, which would have triggered a restart.
   - Tests: the unit text test, and the cli `--help` text documents the exit codes.
4. MAJOR, kmsg and journal loss: FIXED.
   - kmsg:
     - `KmsgFollower` computes missing sequence numbers (`fresh_after`) and emits a counted, never-filtered, never-rate-limited event ("N kernel event(s) were not recorded: ...").
     - `EventSourceStatus.missed` counts them.
     - `last_seq` is kept across `follow` restarts, so an outage no longer re-baselines.
   - Journal:
     - `run_follower` tracks the last journal cursor from event locators and from `FollowSummary`, and passes it as `after_cursor` on restart.
     - After 4 failures with a saved cursor it drops the cursor and writes a counted warning event.
   - Tests:
     - events.rs: `fresh_after_counts_sequence_numbers_that_never_arrived`, `kmsg_burst_beyond_what_the_ring_kept_is_counted_not_dropped_silently`, `kmsg_follow_restart_resumes_where_it_stopped_instead_of_rebaselining`.
     - tests/sources.rs: `a_restarted_journal_follow_resumes_after_the_last_cursor_...`, `a_kernel_ring_overrun_is_written_as_a_counted_event_and_shown_in_status`.
5. MINOR, `previous_session` could name an old unterminated session: FIXED.
   - `detect_previous` now reports only if the newest session overall is unterminated. `unterminated_total` still counts the older ones.
   - Test: `an_old_unterminated_session_followed_by_clean_ones_is_not_called_the_previous_session`.
6. MINOR, `recorder.*` self-metrics written after the cap: FIXED.
   - `publish_self_metrics` now counts them in `capped_drops` while `cap_degraded` is set, so the closing Gap is accurate.
   - Test: `recorder_self_metrics_stop_while_the_runtime_session_cap_is_hit`. I verified it fails without the fix.
7. MINOR, Status reported unmeasured counters as 0: FIXED.
   - `SessionStatus.session_bytes`, `checkpoints`, `records_dropped` and `records_buffered` are now `Reading<u64>`, `not_sampled` until the writer's first publish.
   - `Status.queue` is `Option<QueueStatus>`, `None` while there is no session. `depth`, `capacity` and `lagged_sends` are `Reading<u64>`, `not_sampled` once the sender is gone.
   - No separate regression test: the existing tests were adapted and still pass; nothing asserts that the fields are `not_sampled` before the first publish.
8. MINOR, SetConfig said "applied" when the writer never got the field: FIXED.
   - `Session::reconfigure` now reports `record_metrics`, `max_session_bytes` and `checkpoint_interval_secs` as deferred when the send fails, and rolls the stored setting back.
   - A plain "resend" would not work, because an identical patch yields an empty `changed` list. That is why the rollback is needed.
   - Test: `a_change_the_writer_never_received_is_deferred_and_rolled_back_not_reported_applied`. It stalls the writer with a gated `StoreIo` and fills the queue.
9. MINOR, a refused Start overwrote the settings: FIXED together with finding 1 (settings are installed only on success).
   - Test: `a_refused_start_does_not_overwrite_the_stored_settings` (Start after shutdown was requested).
   - Not a true race test: the old code also overwrote settings in this sequence, but a deterministic two-Start race is not possible. The concurrency tests above cover the race.
10. MINOR, overhead numbers excluded the default daemon's work: FIXED.
    - The example now has `--full` (events, kmsg, services and inventory), and a scope line is printed with every run.
    - Measured numbers are below.
11. MINOR, config file name: FIXED in code (no docs touched).
    - The default is now `<config dir>/config.toml`, read through its `[recorder]` table only. Application keys in the same file are ignored.
    - Explicit `--config PATH` accepts either the `[recorder]` table or flat keys. Unknown keys inside the recorder table are still errors.
    - New API: `Settings::load_shared` and `from_shared_toml`. `from_toml` now also accepts a `[recorder]` table.
    - Tests: config.rs `the_shared_config_file_is_read_through_its_recorder_table_only`, cli.rs `the_default_settings_file_is_the_recorder_table_of_config_toml`.

== Spec gaps ==
1. Kill loop did not kill the real daemon: FIXED.
   - Test `killing_the_real_daemon_during_heavy_appends_twenty_times_always_recovers` (process.rs).
   - It runs 20 iterations in one home. Each iteration spawns `hypsicared`, floods it with annotations, and SIGKILLs it at a varying offset (40 to 1100 ms).
   - Each iteration checks:
     - the session is unterminated and its recovery shows 0 corrupt regions and no undecodable frames;
     - torn bytes are under 16 KiB;
     - the annotations form a gapless prefix of what was sent;
     - the last sample is under 1.5 s before the kill;
     - the next start reports exactly the previous killed session and begins a new one.
   - At the end all 20 killed sessions are still intact, and a final clean stop works.
2. SIGKILL tolerance: FIXED. The bound is now `-250..1000` ms (checkpoint period 1 s). The measured lag is ~72 ms.
3. `--once` with real inventory: FIXED. The test `once_with_the_real_inventory_stores_a_snapshot_on_this_machine` runs the real tools on this machine. It passes, and the run takes about 0.9 s.
4. Stall gaps in integration: FIXED.
   - Added `ManualClock::stall` (every clock moves, the monotonic one included).
   - The pump now stamps its overload gap with the injected clock (`Pump.clock`).
   - Tests: `an_overload_stall_of_the_recorder_is_recorded_as_a_gap_that_does_not_say_suspend`, `a_collector_overload_gap_is_stamped_with_the_injected_clock` (slow collector, clock an hour ahead), and a clock.rs unit test.
5. SetConfig `max_total_bytes`, `min_free_bytes` and a raised session cap: DEFERRED. This is genuinely blocked by the store (see limitations). The limits stay disclosed in `ConfigReport.deferred`. A lowered session cap is recorder-enforced, as before.
6. Concurrent control requests: FIXED (the two concurrency tests under finding 1).
7. Rotation through the daemon and cap-hit sweep: FIXED.
   - Added `RecorderOptions.segment_bytes` and `RecorderOptions.housekeeping: HousekeepingTiming`.
   - `segments_rotate_through_the_daemon_and_nothing_is_lost_or_reordered`: 64 KiB segments, at least 4 segment files, all accepted annotations present in order, clean end.
   - `a_session_that_fills_the_store_while_recording_gets_room_from_the_housekeeping_sweep`: the old sessions survive until the whole-store cap is hit, then the sweep removes them within seconds.

== Public API changes (none breaking for the GUI crate, which only uses `RecorderClient`) ==
- `SessionStatus.session_bytes`, `checkpoints`, `records_dropped`, `records_buffered`: `u64` became `Reading<u64>`.
- `Status.queue`: `QueueStatus` became `Option<QueueStatus>`.
- `QueueStatus.depth`, `capacity`, `lagged_sends`: `Reading<u64>`, and `Eq` was dropped.
- `EventSourceStatus.missed`: new field (`#[serde(default)]`).
- `RecorderOptions`: new fields `segment_bytes` and `housekeeping`. New type `HousekeepingTiming` in the `recorder` module.
- `ManualClock::stall`: new.
- `events::missed_event`: new.
- `Settings::load_shared` and `Settings::from_shared_toml`: new.
- Exit code 4 of `hypsicared run`: new. The default settings file name changed to `config.toml` with a `[recorder]` table (it was `recorder.toml`).

== Current public API overview (modules and main items) ==
- `recorder`: `Recorder` (start, dispatch, status, run, stop, request_shutdown), `RecorderOptions`, `HousekeepingTiming`, `ServiceSpec`, `InventorySpec`, `ShutdownReport`, `system_is_stopping`.
- `config`: `Settings`, `ConfigPatch`, `CollectorKind`, `EventRate`, `validate_recorder_config`.
- `proto`: `Request`, `Response`, `ConfigReport`, `ReadLimits`, and the frame codec.
- `ipc`: `IpcServer`, `IpcLimits`, `IpcStats`, `Handler`.
- `client`: `RecorderClient`, `ReconnectingClient`, `probe`, `probe_with_timeout`, `DaemonProbe`, `ClientError`.
- `spawn`: `spawn_detached`, `SpawnOptions`, `SpawnOutcome`, `systemd_user_unit`.
- `lock`: `InstanceLock`, `LockState`.
- `status`: `Status`, `SessionStatus`, `PreviousSession`, `OverheadStatus`, `QueueStatus`, `CollectorStatus`, `EventSourceStatus`, `InventoryStatus`, `DaemonState`.
- `clock`: `Clock`, `SystemClock`, `ManualClock`, `GapDetector`, `GapConfig`.
- `events`: `EventLimiter`, `KmsgFollower`, `missed_event`.
- `session`: `EventSourceSpec`.
- `inventory`: `InventoryProvider`, `SystemInventory`.
- `collectors`: `CollectorFactory`.
- `once`: `run_once`, `OnceReport`.
- `cli`: `main_with_args`.
- `error`: `RecorderError`, `ControlError`, `ErrorCode`.
- The `hypsicared` binary.

== Remaining known limitations ==
- Runtime changes to `max_total_bytes`, `min_free_bytes` and a raised `max_session_bytes` apply from the next session.
  - The store has no runtime setter for its limits.
  - Reopening the writer with `open_append` was rejected: it takes the writer lock again and writes a "writer reopened after an unterminated stop" Gap.
  - A lowered session cap is enforced by the recorder itself. A lowered total cap trims finished sessions immediately.
- After a cap-hit sweep the store's writer re-reads other sessions' sizes only every 10 s (`OTHERS_CHECK_INTERVAL`). Recording can therefore resume up to 10 s after the room exists, although the sweep itself is prompt.
- Starting the daemon scans every session (`list_sessions_with`). In the debug build the start took about 0.5 s with roughly 10 MB of killed sessions.
- Only the first start of the process after a collector's first sample can see a kmsg loss: a ring overrun while no baseline exists yet cannot be detected.
- Overhead numbers (release build, this machine, 10 s each; CPU is % of one core, "independent" is from /proc/self/stat and includes start-up):

  | Scope | Interval | Independent CPU | Recorder-reported CPU | Write rate | RSS |
  |---|---|---|---|---|---|
  | Collectors only | 1 s | 1.8 % | 1.35 % | 10.5 kB/s | 32 MiB |
  | Collectors only | 0.25 s | 5.0 % | 4.6 % | 41 kB/s | 32.5 MiB |
  | Full default daemon (events, services, inventory) | 1 s | 2.4 % | 1.26 % | 10.5 kB/s | 50 MiB |
  | Full default daemon (events, services, inventory) | 0.25 s | 5.0 % | 3.9 % | 40.9 kB/s | 49 MiB |

  CPU of the child tools (`journalctl`, `systemctl`, inventory tools) is not included.
- The soak test (HYPSICARE_SOAK=1) passed in 180 s after the Status type changes. RSS was 14.1 MiB early and 14.2 MiB late, worst disk use 4.6 MiB, and 12 sessions were rotated with 2 remaining.

== Change requests for other crates ==
- hypsicare-store: add `SessionWriter::set_limits(max_session_bytes, max_total_bytes, min_free_bytes)`, so the runtime caps can apply to the open session.
- hypsicare-store: add a way to invalidate the cached `others_bytes`, so the writer recovers right after a retention sweep.
- docs/ARCHITECTURE.md: add a `[recorder]` table to the `config.toml` description. The recorder reads that table now (I did not touch docs).

== Final checks (hypsicare-recorder) ==
- `cargo fmt -p hypsicare-recorder --check`: clean.
- `cargo clippy -p hypsicare-recorder --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-recorder`, run twice, both green: 100 passed, 1 ignored (the soak test, which passed separately).
  - 52 lib tests, 12 in daemon.rs, 5 in ipc_hardening.rs, 13 in process.rs, 18 in sources.rs.

Files touched: only <repo>/crates/hypsicare-recorder/ (src, tests, examples). Nothing committed.