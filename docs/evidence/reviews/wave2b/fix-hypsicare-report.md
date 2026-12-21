REPORT: hypsicare-report review fixes. All in crates/hypsicare-report only. Nothing committed.

FINAL STATUS
- `cargo fmt -p hypsicare-report --check`: clean.
- `cargo clippy -p hypsicare-report --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-report`: green twice, 68 tests each run (37 unit, 10 export, 5 inject, 10 review, 6 safety). It was 46 before.
- The sample export was re-run into <repo>/target/sample-report/{dir,single,dir2} and skimmed. It reads fine. The golden files are unchanged.
- Cargo.lock gained only the rustix dependency edge for this crate. rustix is already a workspace dependency. I added the `fs` and `process` features in this crate's Cargo.toml.

FINDINGS

1. fsio, symlink deletion and forged marker (blocker). FIXED.
   - The marker is now version 2. It records size and SHA-256 per file. SHA-256 is hand-written in fsio.rs, checked against the standard vectors, so there is no new crate.
   - Version 1 markers are no longer recognised. They are treated as not-an-export.
   - A previous file is removed only if all of this holds:
     - It is reached by `openat`/`O_NOFOLLOW` steps from a descriptor of the destination.
     - It is a regular file.
     - Its size and digest still match.
     - The removal is done with `unlinkat` on that descriptor. Empty parent directories are removed the same way.
   - A symlink anywhere on a listed path stops the export with `UnsafeDestination` before anything changes. An edited, replaced or non-regular listed file is left alone. If the new export needs its name, you get `WouldOverwrite`.
   - Non-empty check: a marker no longer bypasses `DestinationNotEmpty` unless every other top-level entry is the first path component of a listed file.
   - The marker must be a regular file owned by the current user.
   - The destination must be owned by the current user and not group- or other-writable. The staging directory must have the same owner as the destination. Foreign staging leftovers are not deleted.
   - Tests: `fsio::tests::{a_symlinked_directory_of_the_old_export_is_never_followed_when_deleting, a_forged_marker_neither_bypasses..., a_marker_that_does_not_cover_every_entry..., a_file_edited_after_the_export..., a_destination_that_others_can_write_to_is_refused, sha256_matches_the_standard_vectors}`. `review.rs::{a_previous_export_behind_a_symlink_is_never_deleted_through_it (Repro A), a_forged_marker_cannot_delete_foreign_files (Repro B)}` run the same repros through the public API.
   - Not mutation-tested. The old fsio code is not recoverable, because the file is untracked.

2. Inventory change tables leak key-classified values (blocker). FIXED.
   - Both the export inventory section and the incident report now render changes through `analysis::change_rows`, which uses `Scrub::change_path` and `Scrub::change_value`.
   - `change_value` redacts the value with the field names on the path as context. It goes through the redactor's own `redact_json` rules, so password, serial, ssid, user, host and email keys force the whole value.
   - `change_path` replaces the serial inside `drives[<model> <serial>]`.
   - The clipboard snippets share this renderer, so they are fixed too.
   - Deviation from the review's suggestion: I did not diff `scrub.json(a)` against `scrub.json(b)`. `redact_json` rewrites the keys under a forced key, which breaks `{"Value": ...}` readings. Also, `IncidentReport` does not say which snapshots it compared, so the incident report cannot be re-diffed.
   - Test: `review.rs::key_identified_values_in_inventory_changes_never_leak`.
     - It uses an empty context, a changed drive serial (plain and Reading-wrapped), a changed wifi password, and a `firmware_rev` change.
     - It first asserts that the analysis output really contains the secrets.
     - It then walks every byte of the single-file and directory exports, the `Debug` text of the result and preview, and the snippet.
     - It also checks that the old and new password get different placeholders.
     - Mutation-checked: it fails with the old rendering.

3. Quadratic strip_ansi (major). FIXED.
   - String-sequence scanning now stops at the next ESC or C1 introducer, so the whole scan is linear.
   - `Scrub` also caps the redactor input at 16 KiB per field. The cut is moved back to whitespace. Only 2000 characters are ever written.
   - The cap is announced: `block()` now adds a truncation marker line inside the fenced block.
   - Tests: `text::tests::hostile_escape_floods_are_scanned_in_linear_time` (7 flood shapes at 260k characters, each under 400 ms; it took 3.6 s before, mutation-checked) and `scrub::tests::a_block_that_was_cut_before_redaction_says_so`.
   - `review.rs::hostile_escape_floods_cost_milliseconds` is an end-to-end timing check. It would not fail on its own with only the strip_ansi fix reverted, because the 16 KiB cap also bounds the cost.

4. Parts not bounded by max_part_bytes (minor). FIXED.
   - New `md::split_body` cuts any body between lines. It repeats a table's header in the next part and closes and reopens a split fenced block.
   - Tests, summary, inventory, incident and previous-run all go through it.
   - A single document becomes `<name>.md`. A split one becomes `<name>-001.md` and so on.
   - Events and metrics `Pager` now flush before an item would overflow, and cut oversized series blocks.
   - Evidence links to tests now point to the part that holds that run (`Links.test_runs`).
   - Narrow identifier columns are cut at 300 characters (`NARROW`) and change values at 500, so a line stays under about 32 KiB. The documented bound is `max_part_bytes` plus one line.
   - Missing-data details are cut to 300 characters, so index.md stays bounded.
   - Tests: `review.rs::{every_kind_of_part_is_bounded_by_max_part_bytes, the_session_summary_is_cut_to_size_too, the_missing_data_list_is_bounded_in_size}`, plus 3 `md` unit tests. They assert the size bound, that every test appears exactly once, and that links resolve (new helper `assert_links_resolve`).

5. Zero-width characters split secrets (minor). FIXED.
   - The redactor now runs once on a copy with all hidden characters and escape sequences removed.
   - If nothing was redacted, the usual visualised text is returned, so the output is unchanged. Otherwise the removed characters are named in a note.
   - Tests: `review.rs::zero_width_and_control_characters_cannot_split_a_secret` (mutation-checked; it also asserts the redaction count is exactly 1) and `text::tests::hidden_characters_are_removed_for_redaction_and_named`.
   - The text.rs header is corrected.

SPEC GAPS
- Destination safety: fixed, see 1.
- Key-identified values and the planted-values test: fixed, see 2. The new test uses an empty context and a key-only serial.
- Part bounds: fixed, see 4. Summary included.
- Default RedactionPolicy footgun: partly fixed.
  - `ExportRequest::new` and `everything()` now call `RedactionPolicy::for_machine(&SysRoot::real())`. That reads this machine's hostname, user, home and DMI serials.
  - `RedactionPolicy::default()` stays pattern-only, for deterministic tests, and its documentation says so. The tests use `with_redaction` through `common::pure`.
  - A preview warning fires when the caller supplied no user name, home directory or serial. Hostnames do not count, because they are learned from the recordings.
  - Test: `review.rs::the_default_policy_is_explicit_about_what_it_does_not_know`.
- §1.6 cancellation: fixed.
  - Cancel is now polled for every event row, and at the inventory, tests, summary and document steps.
  - Per-field work is bounded by the 16 KiB cap.
  - Test: `review.rs::cancellation_is_polled_per_event_row_not_per_page`. It cancels 300 ms into a page of 200 events (about 90 ms each in debug) and requires a stop within 1 s of the cancel. Mutation-checked: it fails with the per-row check removed (4.7 s).

CURRENT PUBLIC API
- `export`, `preview`, `preview_with`: write, dry-run, and dry-run with cancel and progress.
- `ExportRequest { scope, redaction, options }`:
  - `new`, `everything`: machine-aware redaction.
  - `for_root(scope, &SysRoot)`: new.
  - `with_redaction(scope, policy)`: new.
- `ExportScope::{Selected{scope, selection}, Everything}`, with `of` and `selection`.
- `Selection { events, metrics, tests }`.
- `RedactionPolicy { enabled, context, ip_policy, learn_hostnames_from_recordings }`, with `for_machine`.
- `ExportOptions`: incident, previous-run and inventory switches, `series_buckets`, `max_rows_per_file`, `max_part_bytes`, `single_file_max_bytes`, `layout`, `max_events_per_session`, `allow_non_empty_destination`, `generated_at_ms`.
- `Layout`, `LayoutUsed`, `SectionKind`.
- `ExportPreview`, `ExportResult`, `ExportFile`, `ExportCounts`, `SessionCoverage`, `MissingItem`, `MissingKind`, `Phase`, `Progress`.
- `ReportError`, `Result`, `MARKER_FILE`, `format_number`.
- `snippet::{incident_to_markdown, finding_to_markdown, test_result_to_markdown, test_entry_to_markdown}`.
- `Scrub`: `new`, `borrowed`, `counts`, `redactor`, `raw_line`, `plain`, `code`, `cell`, `block`, `json`.
  - New: `raw_line_n`, `cell_n`, `change_path`, `change_value`.
- `text`:
  - Existing: `strip_ansi`, `neutralise`, `single_line`, `truncate`, `escape_inline`, `code_span`, `fenced_block`, `slug`.
  - New: `is_hidden`, `remove_hidden`, `hidden_note`.

BEHAVIOUR CHANGES FOR CALLERS
- `ExportRequest::new` and `everything()` read the local machine, as above.
- Marker version 1 is no longer recognised.
- The destination must be owned by the current user and not writable by group or others.
- File names changed for split documents (`tests-001.md`, `summary-001.md`, and so on). A document that fits keeps its old name.

KNOWN LIMITATIONS
- The group-writable refusal is strict.
  - A directory created with umask 002 (mode 0775) is refused. The message says `chmod go-w`.
  - I checked that umask here is 0022, so this was not hit.
  - Accepting a group-writable directory whose group is the user's own would need a way to tell a private group from a shared one. Directories the export creates are 0700.
- A part can exceed `max_part_bytes` by at most one line, about 32 KiB. A line is never cut.
- index.md and single-file exports are not split. The index is bounded by the missing-data cut of 300 characters times 1000 entries.
- The non-empty exemption trusts the names a valid marker lists. Nothing unverified is ever deleted or overwritten, but a forged listed name does not need `allow_non_empty`. Making it exact would mean verifying digests inside `prepare`.
- Serial redaction inside change paths is special-cased for `drives[...]` only. Other list keys do not carry serials today.
- Within one directory, a TOCTOU swap by a user who can write to it is not defended beyond the owner and mode check. The deletion walk itself is race-free.
- In a debug build the redactor takes up to about 90 ms on a 16 KiB address-dense field. That is the worst case per field; release builds are much faster.

CHANGE REQUESTS FOR OTHER CRATES
- hypsicare-analyze:
  - `inventory::list_key` puts the drive serial into change paths.
  - `InventoryChanges` does not identify the snapshots it compared (only a text label).
  - `diff` works on raw snapshots.
  - A redacted-diff entry point, or a key-aware `Change`, would let consumers redact without re-deriving paths.
- hypsicare-core: expose the redactor's key classification (`classify_json_key`) so report and mcp need not go through `redact_json` to use it.
- hypsicare-mcp and hypsicare-app, when they use this crate:
  - Use `ExportRequest::new` or `for_root`.
  - Do not build `RedactionPolicy::default()` for real exports.