GATE RECHECK 3 CLOSED. fmt --check clean; clippy --workspace --all-targets -D warnings clean; HYPSICARE_HOME=$(mktemp -d) cargo test --workspace --no-fail-fast (DISPLAY/WAYLAND unset, CARGO_BUILD_JOBS=24): 2479 passed, 0 failed, 15 ignored (the hardware-gated/soak tests that are #[ignore]d on purpose). Commits: 0dbb692 (A), 0a29864 (B), ab89167 (C), edb3b92 (D+E), 11f3bde (docs, more account forms, clippy fix), f7073da (placeholder guard + report goldens). Tree clean, zz_probe.rs deleted.

PER FINDING (root cause / fix / regression test)

A. BLOCKER, fs metric ids carried the mount point.
- Root cause: collectors built ids by sanitising the mount point / device / interface / label (fs.run_media_<account>_<uuid>.used_pct); the sanitised, lowercased, underscore-folded form is no spelling any text rule knows, and ids were not redacted as ids.
- Fix at source (crates/hypsicare-core/src/metrics.rs): ids never derive from identifying strings. New MetricId::fs_segment (root | m<8hex>), block_segment (plain kernel name else d<hash>), net_segment (allow-listed kernel names else if<hash>), label_segment (kept only if it does not look like an identifier, else h<hash>), short_hash (FNV-1a64 folded to 32 bits, pinned by test vectors because it is part of the recording format). Readable names stay in MetricDesc.label, which is redacted at the boundary. Defence layer for old recordings: MetricId::rewrite_legacy (leaf allow-lists FS/NET/DISK so sysctl names like fs.inotify.max_user_watches are untouched), Redactor::redact runs it as a pre-pass, Redactor::redact_id forces it; folded/sanitised/systemd-escaped literal sets (folded_regex, FOLD_SEP, Edge::Alnum) per context category; UUID and MAC rules accept '_' separators. Wired into MCP (resolve_shown/shield stay consistent so a shown id is accepted back), report export (content, file names, anchors), GUI clipboard (machine redactor). GUI and analyze work for old and new ids (app network cards/tables use net_segment; nothing in app/analyze matched fs.* ids).
- Tests: hypsicare-core/tests/identifier_redaction.rs (10 tests incl. pinned hash vectors, idempotence, ordinary ids untouched); hypsicare-mcp/tests/gate_ids.rs (7 legacy ids through list_metrics, get_metric_series, incident report, timeline, compare_runs; shown id accepted back); hypsicare-report/tests/gate_ids.rs (both layouts content + file names, clipboard snippet); collector tests in disk/net/hwmon, health smart_corpus, net monitor. Mutation-checked: MCP gate_ids fails with the legacy rewrite disabled.

B. MAJOR, shadow-utils FAILED LOGIN form.
- Root cause: no rule for `FAILED LOGIN (N) on '<tty>' FOR '<name>'` and relatives.
- Fix (redact.rs): rules for FAILED LOGIN (N) on/from FOR 'x', TOO MANY LOGIN TRIES, FAILED LOGIN SESSION FROM, su for X by Y, the `+ pts/3 a:b` su trace, sshd authenticating user / Disconnected from|Disconnecting|Connection closed by user X, User X from ip not allowed, Authentication failure for X, Postponed .. for X, for user (X), user X (uid) tally, cron (X) CMD|CMDOUT|RELOAD, chage/usermod/userdel/groupadd, /var/spool/cron/X, /var/mail/X, and (this round) dovecot user=<X> (skips placeholders and system accounts), pkexec `X: Executing command`, groupmod `new name=X`.
- Test: hypsicare-core/tests/auth_corpus.rs, a corpus of 60+ real-format auth lines asserting the planted names/IPs are gone and the structural words survive (plus a no-over-redaction test).

C. MAJOR, stale pstore Panic# record made boot b a Verified crash.
- Root cause: next-boot pstore records were taken as evidence even when the same record (locator, message) was already in the analysed boot's own recording, i.e. a leftover from an earlier crash.
- Fix (analyze/previous_run/mod.rs): NextBootLogs.already_present + own_pstore_records; a pstore record the analysed boot already shows is skipped.
- Test: crash_truth.rs a_stale_pstore_panic_record_seen_in_the_boots_own_recording_is_not_evidence_about_that_boot (fails without the fix).

D. MINORS.
- device_of rewrote an arbitrary token after `dev ` into finding id/title before redaction. Fix: only plain kernel block names (is_kernel_block_name) are accepted. Test: rules.rs unit test (Wi-Fi name, IPv6, username, alice-backup, IPv4 all rejected) and the sweep.
- GPU driver events cut to 240 chars at collection (an identifier straddling the cut survived as an unrecognisable prefix). Fix: MAX_EVENT_TEXT 32 KiB, errors 4096. Test: hypsicare-inventory/tests/gpu_driver.rs.
- get_previous_run answered TooLarge for bursts of long lines. Fix (mcp/server.rs package()): redact first, then retry with bound_strings caps 600/300/120 before TooLarge. Test: gate_sweep.rs get_previous_run_answers_for_bursts_of_thousand_character_lines (60/120/300 lines; fails with the fix reverted).

E. OWN SWEEP, early cuts and rewrites. Gate test: hypsicare-mcp/tests/gate_sweep.rs, a table of 9 plant kinds (hostname, username, public IPv4, public IPv6, MAC, drive serial, filesystem UUID, SSID, token) x sites (service-unit instance names around 64 chars, `dev <plant>` storage events, panic and ordinary kernel lines straddling the 120/160/240 cuts, test mismatch detail straddling 2000 chars, compare_runs inventory, folded fs and net metric ids), over 8 tools plus get_test_result and every shown metric id; no prefix of 4+ chars or folded form may reach any answer. Report side: report/tests/gate_ids.rs.
- Fixed sites: net correlate 140 -> MAX_EVENT_TEXT 8192 (test bound updated, new straddle test); inventory error cut 200 -> 4096; sysmgmt error cut 200 -> 4096; systemd stderr 200 and 2000 -> 8192/4096; wifi stderr 120 -> 4096; dnsconf 64 -> 253; GPU 240; device_of; MCP size shrink now after redaction.
- Judged safe: annotation 8 KiB cap, sysmgmt cap_message 64 KiB, trust::keep 32 KiB, report Scrub, GUI clipboard paths (use the machine redactor), raw local copies of message/locator (explicitly local, never exported).

ID-CONSTRUCTION SITES AUDITED (what each emits now)
- fs.* (collect disk): root or m<hash> (mount point hashed raw so /a-b and /a_b stay apart).
- disk.* (collect disk, health): plain kernel block name, else d<hash>; /dev/ and by-id paths stripped/hashed.
- net.* (collect net, NetMonitor, app lookups): allow-listed kernel interface names, else if<hash> (enx/wlx MACs, veth, br-<hex>, user-named VPNs hidden).
- hwmon.* (collect, health board) and cpu.hwmon.*: chip/label via label_segment (identifier-like tokens -> h<hash>).
- smart disk.<dev>.smart.* (health): block_segment; no production caller found.
- gpu.*: index. memory, psi, edac, proc, rapl, sampler.<collector>: fixed or kernel names. Recorder rdesc ids: fixed.
- net.throughput.* finding ids: from check names (fixed set). fan.* / voltage ids in analyze derive from stored hwmon ids, covered by the Redactor identifier layer (and are opaque for new recordings).

NOT FIXED / FOR KNOWN_LIMITATIONS (already written: item 12 extended, new items 70-72, count line now 72 entries, redaction 11)
- Item 12: account names still caught only after being learned elsewhere: systemd-logind `Failed to start session scope: user X`, `Created slice User Slice of X`, and names inside sudo COMMAND args (--user=X, sudo -u X; accepted trade-off, free text). The vsftpd bracket form is already covered by other rules.
- Item 70: short hash is unsalted 32-bit FNV-1a; someone who already guesses a path like /home/<user> can confirm it against an id (the id alone reveals nothing). Hash is pinned as part of the recording format.
- Item 71: label_segment is heuristic (a short identifying word used as a sensor label stays); legacy ids with a leaf outside the FS/NET/DISK allow-lists are left to text rules and context literals.
- Item 72: folded IPv4/IPv6 inside legacy ids outside fs/net/disk are covered only when the context knows them or the shape stays recognisable.

NOTES
- Pre-existing, not caused by this work: hypsicare-report goldens small_single.md / small_dir.txt were stale since the round-2 change that turns a failed unit into an `unit-failed.<hash>` finding (the export golden test already failed at c670430, before this work). Regenerated in f7073da; the only differences are that finding and its suggested test.
- Found by the golden run: the new dovecot `user=<X>` rule re-matched an existing placeholder (`user=<user-1>` -> `user=<<user-2>>`); fixed with an is_placeholder guard.
- Files: <repo>/docs/evidence/KNOWN_LIMITATIONS.md, crates/hypsicare-core/src/{metrics,redact}.rs, crates/hypsicare-core/tests/{identifier_redaction,auth_corpus}.rs, crates/hypsicare-mcp/tests/{gate_ids,gate_sweep}.rs, crates/hypsicare-report/tests/gate_ids.rs, crates/hypsicare-analyze/src/previous_run/mod.rs.