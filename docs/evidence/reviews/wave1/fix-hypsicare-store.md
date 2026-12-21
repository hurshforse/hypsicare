REPORT: hypsicare-store review fixes

STATUS
- cargo fmt -p hypsicare-store --check: clean.
- cargo clippy -p hypsicare-store --all-targets -- -D warnings: clean.
- RUSTDOCFLAGS="-D warnings" cargo doc: clean.
- cargo test -p hypsicare-store: green on two consecutive runs, 68 tests per run. Breakdown: lib 22, concurrent 1, crash_consistency 8, degradation 5, kill 2, queries 7, retention 4, review_fixes 10 (new), rotation_and_reopen 7, roundtrip_props 2.
- Only crates/hypsicare-store/ was touched.
- "Fails without the fix" holds for most new tests, because they call new APIs or new report fields. Two tests were not run against the unfixed code: the resync read-volume test and the failed-fdatasync test.

FINDINGS

1. Sidecar hides mid-file corruption (major): FIXED.
   - Segment loading now refuses a sidecar unless three frames match the data by CRC: the last frame, the last state-changing frame and the last Metrics frame (new `state_anchor` and `last_metric_anchor` in the sidecar, INDEX_VERSION bumped to 2).
   - Block reads compare any damage they meet with what the index knew. Unknown damage is folded into `recovery()` as `corrupt_regions`, `skipped_frames` and the new `damaged_blocks_seen`.
   - The report now has `unverified_bytes`, the number of bytes whose figures rest on a sidecar and were not re-read. `is_verified()` is true only when that is 0.
   - New `SessionReader::reverify(&mut self, cancel)` rebuilds the reader from the data alone, so counts, clean_end and recovery become exact.
   - Limit: the covered bytes are not re-read on open (that is what the index is for). Damage inside them shows up when a read touches the block, or after `reverify` / `verify_full`.
   - Tests: `midfile_damage_under_a_valid_sidecar_is_reported_not_hidden`; the keep_sidecar branch of `flipped_bytes_lose_only_the_damaged_frame` now asserts `!is_clean()`; the `arbitrary_damage...` proptest now asserts that a reader which has read everything reports damage whenever `verify_full` does.

2. Clean end taken from the sidecar (major): FIXED.
   - The state anchor from finding 1 is verified on load. A damaged SessionEnd frame therefore causes a rescan, and `clean_end` / `state` / `open_append` agree with a sidecar-less read.
   - Test: `a_damaged_session_end_is_not_reported_as_a_clean_end_when_a_sidecar_exists`. It compares the result with and without the sidecar and then reopens for append.

3. Events evicted from the I/O-failure buffer leave no Gap (major): FIXED.
   - Eviction now extends the pending Gap, with the evicted record's timestamp.
   - The Gap reason states how many held events were lost to buffer overflow.
   - Eviction takes the oldest non-precious record first. Events with severity Error or worse are evicted last.
   - Tests: `events_evicted_from_the_failure_buffer_are_recorded_in_a_gap` (3000 events, 952 evicted, Gap with count and from=T0) and `error_events_outlive_ordinary_ones_when_the_buffer_overflows`.

4. Skipped-frame counts dropped by gaps/tests/inventories/session_starts (minor): FIXED.
   - New `Scan<T> { items, skipped_frames }` with `gaps_scan`, `tests_scan`, `inventories_scan` and `session_starts_scan`.
   - The old methods keep their signatures and delegate.
   - `Series.skipped_frames` now includes the gap-scan skips. New field `Series.gap_frames_skipped` tells a caller that a `NoSamples` bucket may really be a lost gap.
   - Reads of damaged blocks also feed `recovery()` (finding 1).
   - Tests: `skipped_frames_are_counted_by_gaps_tests_inventories_and_series` and `damaged_test_and_session_start_frames_are_counted_by_their_scans`.

5. Live reader misses a segment recreated under the same sequence number (minor): FIXED.
   - `SessionReader::refresh` compares dev/ino of the open fd with the path (`Segment::is_replaced`) and reloads the segment on mismatch. This is the reviewer's first option; the writer still reuses the sequence number.
   - Test: `a_live_reader_follows_a_segment_that_open_append_recreated`.

6. Resync reads a whole candidate payload before the cheap `{` check (minor): FIXED.
   - `frame_at` first checks that the payload fits before `end`, then reads one byte and checks it is `{`, and only then fetches the payload.
   - Resync also polls an optional cancel token every 4096 candidate offsets.
   - Tests: `resync_over_garbage_reads_linearly_not_a_payload_window_per_candidate` (512 KiB of garbage in a 12 MiB segment; asserts total bytes read < 4x the segment size) and `a_cancelled_scan_stops_even_inside_garbage`.

7. Open, list, refresh and metric_table take no CancelToken; rotation retention uses a never-cancelled token on the writer thread (minor): FIXED.
   - `FrameScanner::with_cancel` is polled at least every 4096 candidate offsets during resync and at every frame step.
   - New cancellable entry points (see API below). The store's unindexed tail scan, `refresh_with`, `reverify`, `verify_full` (now cancellable inside the scan) and the metric functions use them.
   - Rotation-time retention now runs on a helper thread (`hypsicare-retention`), one sweep at a time, cancelled and joined on finish or drop.
   - Tests: `cancellation_reaches_open_list_refresh_and_metric_table` and `retention_at_rotation_does_not_run_on_the_append_path`. The existing `a_writer_applies_retention_at_rotation...` test now calls `wait_for_retention()`.
   - Not covered by a dedicated test: that the append path no longer waits for the sweep. `retention_at_rotation_does_not_run_on_the_append_path` only checks that a rotating writer dropped right away neither hangs nor panics.
   - Limit: `Store::list_sessions` and `session_info` without `_with` still use a never-cancelled token. `metric_table()` without `_with` swallows errors and returns an empty table for that call.

8. fsync counters under-report (minor): FIXED.
   - `fsync_count`, `fsync_total`, `fsync_max` and `fsync_last` now include segment fdatasyncs, the sidecar write-and-sync (`write_atomic`) and directory syncs on segment creation. Docs updated.
   - Test: `stats_report_overhead_and_checkpoints_are_the_durability_marker` now expects +2 syncs per checkpoint (it expected +1 before).

9. A later successful checkpoint can mark data durable after an fdatasync failure (minor): FIXED.
   - A failed sync marks the segment `sync_failed`.
   - The writer never syncs or checkpoints that segment again: the next write or checkpoint rotates first. Rotation skips the re-sync, writes no sidecar for that segment, and writes an Event "fdatasync failed on segment N; its X bytes are not known to be durable...".
   - Test: `a_failed_fdatasync_is_never_followed_by_a_checkpoint_in_the_same_segment`.

SPEC GAPS
1. Report only for unindexed tails or explicit verify_full: fixed (findings 1 and 2).
2. Tests did not prove damage is reported with a sidecar: fixed. The flip test and the proptest now assert it, and `review_fixes` has dedicated tests.
3. Skip-and-count only partial: fixed (finding 4).
4. "Never loses data silently" does not hold for buffer eviction: fixed (finding 3).
5. Long operations not cancellable: fixed (finding 7), with the limits listed there.
6. Index performance not measured: measured with the new `examples/index_scale.rs`. It is bounded by its argument; I ran it at 32 MiB (release build, 24.5k ticks):

   | | with sidecars | without sidecars |
   |---|---|---|
   | open | 0.22 ms | 356 ms |
   | narrow 10 s range (records) | 4.1 ms | 2.9 ms |
   | narrow 10 s range (series) | 3.0 ms | 3.0 ms |
   | event page, newest 100 | 0.7 ms | 0.6 ms |
   | whole-session series, 500 buckets | 364 ms | 362 ms |

   - Narrow range and event-page queries stay in single-digit milliseconds with or without sidecars, because block skipping uses the in-memory index.
   - A whole-session series decodes every Metrics frame and costs about 11 ms/MiB, so a few seconds at 300 MiB. That is my linear extrapolation, not a measurement; I did not run hundreds of MiB because of the temp-file budget.
   - Without sidecars, open is a full scan of about 11 ms/MiB.
   - Resync over garbage is now linear in the segment size.

PUBLIC API CHANGES (all additive; no existing signature changed)
- `RecoveryReport`: new fields `unverified_bytes` and `damaged_blocks_seen`, new method `is_verified()`. `is_clean()` keeps its meaning (nothing known is damaged); read it together with `is_verified()`.
- `Series`: new field `gap_frames_skipped`. `Series.skipped_frames` now includes it.
- New `Scan<T>` with `gaps_scan`, `tests_scan`, `inventories_scan`, `session_starts_scan`.
- New `SessionReader::reverify(&mut self, &CancelToken) -> Result<RecoveryReport>`, `refresh_with`, `metric_table_with`, `open_dir_cancellable`.
- New `Store::open_session_with`, `list_sessions_with`, `session_info_with`, and `SessionWriter::open_append_with`.
- New `SessionWriter::wait_for_retention(&mut self)`.
- New `format::{ScanCancelled, scan_cancelled, FrameScanner::with_cancel}`.
- Behaviour changes:
  - Sidecars written by the old version are rejected and rebuilt (version 2).
  - `fsync_*` counters count more events.
  - Retention at rotation is asynchronous.

CURRENT PUBLIC API OVERVIEW (hypsicare-store)
- `format` (pub mod): byte-level format.
  - Header functions: `segment_header`, `check_header`, `HeaderStatus`.
  - Frame functions: `append_frame`, `encode_record`, `decode_record`.
  - Types: `RecordKind`, `KindSet`, the `ReadAt` trait, `Frame`, `ScanItem {Frame|Corrupt|Torn}`.
  - `FrameScanner` (recovering and cancellable via `with_cancel`), `scan_cancelled`.
- `io` (pub mod): `SegmentFile` and `StoreIo` traits, `RealIo`, `io::testing::{LimitedIo, Limits}` for ENOSPC / free-space / sync-failure injection.
- `SessionWriter`:
  - `create(store, NewSession, WriterConfig)`.
  - `open_append` / `open_append_with(.., cancel)`: lock, recover, truncate the torn tail, continue in a new segment with Gap, tables and a SessionStart if the boot changed.
  - `append(&Record) -> AppendOutcome {Written|Redundant|Dropped|Buffered}`.
  - `checkpoint`, `tick`, `finish(EndReason) -> FinishReport`.
  - `verify(cancel)`.
  - Accessors and helpers: `stats() -> WriterStats`, `mode() -> WriterMode`, `next_checkpoint_in`, `wait_for_retention`, `id`, `dir`, `segment_paths`.
- `WriterConfig` (+ `from_recorder`), `NewSession`, `DegradeReason`, `WriterMode`.
- `WriterStats` (bytes/s, records/s, latency p50/p99/max, sync count/total/max/last, counters).
- `Store`:
  - Construction: `at`, `new(Paths)`, `with_io`.
  - Session access: `create_session`, `reopen_session`, `open_session[_with]`, `list_sessions[_with]`, `session_info[_with]`.
  - Housekeeping: `pin`, `unpin`, `is_pinned`, `delete_session`, `total_bytes`, `retention_sweep[_at]`, `sessions_dir`, `session_dir`.
  - Types: `RetentionPolicy`, `RetentionReport`, `RemovedSession`, `RemovalReason`.
- `SessionReader`:
  - Open and refresh: `open_dir[_cancellable]`, `refresh[_with]`.
  - Metadata: `info() -> SessionInfo`, `recovery() -> RecoveryReport`, `clean_end`, `last_sample_time`, `last_record_time`, `boot_ids`, `segment_range`.
  - Records: `records(range, KindSet) -> RecordIter` (with `skipped_frames()`).
  - Metrics: `metric_table[_with]`, `metric_series`, `metric_stats`, `metric_samples`.
  - Queries: `events(&EventQuery) -> EventPage` (stable `RecordPos` cursor, Oldest/Newest), `gaps[_scan]`, `tests[_scan]`, `inventories[_scan]`, `session_starts[_scan]`.
  - Verification: `verify_full`, `reverify`.
  - Types: `StoredRecord`, `StoredEvent`, `GapInfo`, `StoredInventory`, `SessionStartInfo`, `TestRunInfo`, `MetricTable`, `Scan<T>`.
- `SessionInfo` (id, boot_ids, start_ms, last_record, last_sample, end, writer_active, size_bytes, segments, pinned, record_counts, recovery; `state()`, `count(kind)`), `SessionState {Active|EndedCleanly|Unterminated}`, `RecoveryReport`, `RecordPos`, `SessionMeta`.
- `Series`, `Bucket`, `BucketStats`, `BucketStatus {Data|Unavailable|Gap|NoSamples}`, `MAX_BUCKETS`, `MAX_PAGE`.
- `StoreError`, `Result`, `is_disk_full`.
- Examples: `overhead`, `index_scale`, `proc_smoke`.

REMAINING KNOWN LIMITATIONS
- `list_sessions` and `SessionInfo.recovery` are index-derived for sidecar-covered data (`unverified_bytes` says so). Hidden bit rot in old covered bytes shows only after a read touches it or after `reverify` / `verify_full`; a fully verified listing would mean reading everything.
- Damage newly found by reads is attributed per index block, so `corrupt_bytes` is not known for it. Exact figures need `reverify`.
- `list_sessions`, `session_info` and `metric_table()` without `_with` are not cancellable.
- After a failed sync the old segment gets no sidecar and is rescanned on open. This is deliberate: its data is not known to be durable.
- `RecoveryReport::unsynced_tail_bytes` still describes only the last segment.
- The writer still reuses a segment sequence number after a header-short crash; the reader now copes with that.

REQUESTS FOR hypsicare-core CHANGES: none.

Files: all changes are under <repo>/crates/hypsicare-store/. New files are tests/review_fixes.rs and examples/index_scale.rs.