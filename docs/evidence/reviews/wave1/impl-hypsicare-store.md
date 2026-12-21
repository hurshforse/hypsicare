hypsicare-store is finished and green. The checkpointed WIP was nearly complete and sound, so I kept all of it. The only change I made was one rustdoc ambiguity fix in src/lib.rs (line 12, `format` link changed to `mod@format`). I found no todo!/unimplemented! or placeholder code. I touched nothing outside crates/hypsicare-store/.

VERIFICATION (CARGO_TARGET_DIR=target/agents/hypsicare-store, -p hypsicare-store only)
- cargo fmt --check: clean.
- cargo clippy --all-targets -D warnings: clean.
- cargo test: 56 passed, 0 failed, run twice with no flakes. That is 20 unit tests plus 36 integration tests in 8 files: crash_consistency, kill, concurrent, rotation_and_reopen, degradation, retention, queries, roundtrip_props.
- cargo doc: 0 warnings.
- `examples/overhead` (release): 255k records/s, 300 MiB/s. A metrics batch of 40 values is 858 B (21.4 B/value) and an event is 309 B. Append latency p50 is 3 µs and p99 is 12.6 µs. Opening a reader on a 6.8 MB session with sidecar indexes took 83 µs. A one-metric, 200-bucket series over the whole session took 85 ms.
- `examples/proc_smoke` read this machine's real /proc and /sys read-only, wrote a session under a tempdir and read it back. It reported a clean recovery, `mem.available` series buckets, and `boot id: value`.

PUBLIC API (crate root re-exports)
- `Store` (`new(&Paths)` / `at(dir)` / `with_io`):
  - `create_session(NewSession, WriterConfig) -> SessionWriter`
  - `reopen_session(id, boot_id, cfg)`
  - `open_session(id) -> SessionReader`
  - `list_sessions() -> Vec<SessionInfo>`
  - `session_info`
  - `total_bytes`
  - `pin` / `unpin` / `is_pinned`
  - `delete_session` (refuses active and pinned sessions)
  - `retention_sweep(&RetentionPolicy, &CancelToken) -> RetentionReport`, plus `retention_sweep_at` for a given "now"
- `SessionWriter`: `create`, `open_append(store, id, boot_id, cfg)`.
  - Writing: `append(&Record) -> AppendOutcome`, `checkpoint`, `tick` (timer-driven checkpoint when the caller polls), `finish(EndReason) -> FinishReport`.
  - Status and checks: `stats() -> WriterStats`, `mode() -> WriterMode`, `next_checkpoint_in`, `verify`, `segment_paths`, `id`, `dir`.
  - Behaviour: it holds the advisory lock, rotates segments by size and re-emits the whole MetricTable at each segment start. On reopen it truncates the torn tail and writes a Gap. Retention runs at rotation.
- `WriterConfig`: segment size, checkpoint interval, per-session and global caps, free-space reserve, index block size, `from_recorder(&RecorderConfig)`.
- `WriterMode` / `DegradeReason`: normal, or events-only on low disk, cap or ENOSPC. Events are buffered, a Gap is emitted, and the writer recovers with hysteresis.
- `WriterStats`: bytes/s, records/s, append latency p50/p99/max, fsync count/total/max, bytes written.
- `SessionReader`:
  - `open_dir`, `refresh` (pick up appended data), `info`, `recovery() -> RecoveryReport` (torn_bytes, corrupt regions, undecodable and skipped frames, unsynced tail), `clean_end`.
  - `last_sample_time`, `last_record_time`, `boot_ids`, `metric_table`.
  - `records(Option<TimeRange>, KindSet) -> RecordIter`.
  - `metric_series(metric, range, buckets, cancel) -> Series`: Buckets are min/max/avg/n/missing, and each has a `BucketStatus` that marks missing and gap-aware buckets explicitly.
  - `metric_stats`, `metric_samples`, `gaps`, `inventories`, `session_starts`, `tests() -> Vec<TestRunInfo>` (includes unfinished runs), `verify_full`.
  - `events(&EventQuery, cancel) -> EventPage`: Takes an `EventFilter`, order and limit. It returns a stable, validated cursor in `next`.
- Info types: `SessionInfo` (id, boot ids, start, last sample time, `SessionState` EndedCleanly/Unterminated, size, pinned), `SessionMeta`, `RecordPos`.
- `format` (public): `FrameScanner` plus the byte-level format.
- `io` (public): the `StoreIo` traits and the `io::testing` fault injection (ENOSPC, size-limited writers).
- Encoding is JSON frames (`len u32 | crc32c u32 | payload`) with a `float_roundtrip` build of serde_json. Per-segment sidecar indexes are rebuildable hints and are validated or rejected against the data.

FULLY IMPLEMENTED
- Everything in the assignment, with tests as listed below:
  - Writer: lock, append, checkpoints with fdatasync, rotation, table re-emission, torn-tail truncation with Gap, low-disk/cap/ENOSPC degradation, overhead counters.
  - Store: listing, pin/unpin, retention by age and size.
  - Reader: concurrent-with-writer, post-SIGKILL, TimeRange iteration, series, events with cursor, tests, inventories, gaps, boot ids, and the sidecar index.
  - Examples: `examples/overhead.rs` and `examples/proc_smoke.rs`.
- Tests:
  - Truncation at every byte of the last frames, and at random offsets.
  - Byte flips.
  - A real SIGKILL test: the test binary re-executes itself as the child, then the parent reads and reopens for append.
  - Concurrent reader while writing.
  - Rotation, retention, caps.
  - Injected ENOSPC.
  - Downsampling with missing buckets.
  - Pagination stability under appends, rotation and segment removal.
  - Proptest round trips and arbitrary-damage fuzz.

GAPS (honest list)
- There is no internal timer thread. Checkpoints are driven by `append` and `tick()` calls, so the caller must call `tick()` while idle.
- Data after the last checkpoint can be lost on a power cut. The reader reports it as `unsynced_tail_bytes` but cannot recover it.
- Retention and the global cap look only at sessions under the same `Store` root.
- The kill test runs on Linux only and uses the real file system under a tempdir. Nothing exercises a real full disk, only injected ENOSPC.
- I did not measure a multi-hundred-MB session. Index behaviour is shown on a ~7 MB session plus the unit tests.

REQUESTS FOR hypsicare-core: none.

DEPENDENCIES (all in the crate's Cargo.toml, already present in the workspace)
- serde (MIT/Apache-2.0), serde_json with `float_roundtrip` (MIT/Apache-2.0), thiserror (MIT/Apache-2.0), tracing (MIT).
- crc32c (Apache-2.0/MIT), rustix with fs and process features (Apache-2.0/MIT).
- Dev only: tempfile (MIT/Apache-2.0), proptest (MIT/Apache-2.0).
- No new dependencies were added.

NOTE: `git status` shows modified files in crates/hypsicare-sysmgmt. Those belong to another engineer, not to me.