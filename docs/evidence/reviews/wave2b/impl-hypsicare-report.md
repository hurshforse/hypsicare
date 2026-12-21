hypsicare-report: implemented and verified. Not committed. Only crates/hypsicare-report/ was edited, apart from the unavoidable root Cargo.lock change.

CHECKS (CARGO_TARGET_DIR=target/agents/hypsicare-report, -p hypsicare-report only)
- `cargo fmt -p hypsicare-report --check`: clean.
- `cargo clippy -p hypsicare-report --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-report -- --test-threads=2`: green on 2 consecutive full runs. 46 tests per run:
  - 25 unit tests in src (text, scrub, fsio, parts, md, ...).
  - 10 in tests/export.rs.
  - 5 in tests/inject.rs.
  - 6 in tests/safety.rs.
  - 0 doc-tests.
- Each test finishes in about 1 s or less, state lives under a tempdir `Store::at`, and there is no network.
- `cargo run -p hypsicare-report --example sample_report <dir> [--directory]` was run again. Output is in <repo>/target/sample-report/single/hypsicare-export.md and target/sample-report/dir/ (index.md + sessions/<id>/...).

PUBLIC API (src/lib.rs re-exports)
- `preview(&Store, &ExportRequest) -> Result<ExportPreview>`: pure, writes nothing, same pipeline as export (counting sink).
- `preview_with(store, request, &CancelToken, progress)`: preview with cancel and progress.
- `export(&Store, &ExportRequest, dest_dir, &CancelToken, &mut dyn FnMut(&Progress)) -> Result<ExportResult>`: staged atomic write, returns the file list.
- `ExportRequest { scope: ExportScope, redaction: RedactionPolicy, options: ExportOptions }`, with `ExportRequest::everything()` and `::new(scope)`.
- `ExportScope::{Everything, Selected { scope: hypsicare_analyze::Scope, selection: Option<Selection> }}`, with `ExportScope::of(scope)`.
- `Selection { events: Option<Vec<EventOrigin>>, metrics: Option<Vec<MetricId>>, tests: Option<Vec<TestRunId>> }`.
- `RedactionPolicy { enabled, context: RedactionContext, ip_policy, learn_hostnames_from_recordings }`.
- `ExportOptions { series_buckets, max_rows_per_file, max_part_bytes, single_file_max_bytes, layout, generated_at_ms, .. }`.
- `Layout::{Auto, SingleFile, Directory}` and `LayoutUsed::{SingleFile, Directory}`.
- `ExportPreview` and `ExportResult`:
  - They carry `files: Vec<ExportFile{path, bytes, rows, kind}>`, `counts: ExportCounts`, `redactions: RedactionCounts`, `missing: Vec<MissingItem{kind: MissingKind, ..}>`, `warnings`, `sessions: Vec<SessionCoverage>`, `layout`, `scope_summary`.
  - Byte totals are `estimated_bytes` on `ExportPreview` and `total_bytes` on `ExportResult`.
- Also exported: `SectionKind`, `Phase::{Preparing, Rendering, Writing}`, `Progress{phase, session, section, files_done, bytes_done}`, `ReportError`, `Result`, `format_number`, `MARKER_FILE`.
- `ReportError` variants: `Analyze`, `Io`, `Cancelled`, `InvalidRequest`, `UnsafeDestination`, `DestinationNotEmpty`, `WouldOverwrite`, `TooLargeForSingleFile`.
- `snippet` module (clipboard): `incident_to_markdown`, `finding_to_markdown`, `test_result_to_markdown`, `test_entry_to_markdown`. Each takes `Option<&Redactor>`.
- `text` module: `strip_ansi`, `neutralise`, `single_line`, `truncate`, `truncate_with_extra`, `escape_inline`, `code_span`, `fenced_block`, `longest_backtick_run`, `slug`.
- `scrub` module: `Scrub`, the neutralise, redact, single_line, truncate, escape pipeline, with cell/plain/code/block/json helpers.
- `error` module: `ReportError`.
- Internal modules: model, fmt, md, parts (assembler and link resolution), fsio (staged writes), analysis, pipeline.

FULLY IMPLEMENTED
- Single file or indexed directory.
  - Directory layout: index.md plus sessions/<id>/{summary, events-NNN, metrics-NNN, tests, inventory, incident, previous-run}.md.
  - Auto picks by size (`single_file_max_bytes`).
  - Parts split by rows and bytes, with deterministic names and order.
  - Every link resolves, in file paths or in-page anchors. The test walks every link in a 1500-event split export.
- Output is deterministic for the same input (byte-identical across destinations and repeated runs). No wall-clock text appears unless `generated_at_ms` is given.
- Metric series are bucketed tables with explicit state cells: value, "no samples", "gap (recorded gap, no samples)", "unavailable: <reason>". Missing never becomes 0. A sensor with no value prints "Stats: none ...". The numbers equal the analyze query layer's exactly.
- Verdict wording comes from analyze's `headline`, which the test checks equals `Verdict::headline()` for recorded verdicts. Unfinished runs read "Interrupted — recording ended while test was running". The legend forbids "pass" and "hardware OK".
- Findings carry a confidence label and evidence links. The incident report is rendered as the four questions, and there is a previous-run analysis.
- Untrusted text is made inert: ANSI and control characters are stripped, text is escaped or placed in a code span with a delimiter longer than any backtick run, and there is no raw HTML. Output is verified with a real Markdown parser (pulldown-cmark): structure is exactly the generated structure. The hostile corpus has at least 40 cases (the test asserts `>= 40`). It is checked in both layouts, with and without redaction, plus a table-cell round trip.
- Mutation checks: removing `|` or `<`/`>` from the escape set makes the tests fail.
- Redaction runs before writing. It uses stable placeholders across files and sessions (one host is always `<host-1>`). Planted hostname, username, MAC, public IP, serial and token never appear in any written byte or file name, in either layout. The leak scan strips backslash escapes first, so escaped `ghp\_...` cannot hide. Turning redaction off is stated in the index and in the preview warnings.
- Writes are atomic and private.
  - Files are staged in a 0700 hidden dir inside dest and committed via a marker file.
  - Files are created 0600 and directories 0700.
  - A symlinked destination, a symlinked inner directory, a file as destination, and a non-empty foreign directory are all refused, and nothing is written through them.
  - A previous export is replaced cleanly with no stale files, and foreign files are never overwritten.
  - Cancellation (before start and at every progress callback) leaves no export files.
  - There is no network access.
- Preview equals export: files, counts, redactions, missing items, warnings, sessions and byte totals are all equal, and a preview writes nothing.
- Selected scope (view range, severity filter, metric ids) contains exactly the selected entries. A hand-picked event/metric/test selection narrows further, and unmatched selections are reported.
- Every, single-session and empty-store scopes work.
- Tables carry UTC time and boot-relative time where the data has it: events, gaps, service changes, metric buckets, mismatches, and (added in this final pass) the tests table and the inventory snapshot list. Events also show source, origin locator, and store position.
- Golden tests (tests/golden/small_single.md and small_dir.txt) with store positions masked as `POS`.

NOT / PARTIALLY IMPLEMENTED (honest list)
- Under a hand-picked `Selection` (events, metrics or tests narrowed), analyses are omitted: incident reports, findings and previous-run analysis. They read the whole scope, so they would contradict the narrowed data. Counts show 0 incident reports and the preview warns.
- The tests-table verdict check compares each cell to the analyze `TestEntry.headline` (recorded verdicts are also compared to `Verdict::headline()`). I did not feed unknown future verdict variants.
- The finding-snippet test checks the confidence label, an "evidence" mention, and that the token is absent. It does not check each evidence link target.
- Golden files need `POS` masking, because the store writer stamps Checkpoint records with the real clock.
- Preview and export use only analyze queries, so anything analyze does not expose (raw record bytes beyond its decoded entries) is not exported.
- The size and time limits for tests were checked with synthetic stores of at most about 1500 events and 400 samples. I did not test multi-GB scopes. Peak memory for very large exports is therefore unmeasured. Output is streamed per part, but analysis structures for a whole session are held in memory.
- Not measured: Windows or non-Unix behaviour. The crate uses Unix permissions and O_NOFOLLOW (via libc).

CHANGE REQUESTS FOR OTHER CRATES
- hypsicare-store: add an injectable clock for Checkpoint stamps, so positions are stable and goldens need no `POS` masking.
- hypsicare-analyze: none required. Optionally expose the test spec name in `TestEntry` display. The report currently shows run id and kind, and the name appears only in details when present.
- Workspace: Cargo.lock gained pulldown-cmark 0.13.4 (dev-dependency of this crate) and a small unrelated entry (httparse, from hypsicare-mcp work in the same tree). No other crate was edited by me.

DEPENDENCIES
- Runtime, all workspace-pinned: hypsicare-core, hypsicare-store, hypsicare-analyze (GPL-3.0-or-later, in-repo), serde and serde_json (MIT OR Apache-2.0), thiserror (MIT OR Apache-2.0), tracing (MIT), libc (MIT OR Apache-2.0, used only for the O_NOFOLLOW constant, no unsafe code).
- Dev-only: tempfile (MIT OR Apache-2.0), proptest (MIT OR Apache-2.0), pulldown-cmark 0.13.4 with default features off (MIT, confirmed from its registry Cargo.toml).