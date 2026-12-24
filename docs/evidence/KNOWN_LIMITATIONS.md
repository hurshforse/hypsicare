# Known limitations and deferred findings

Compiled from every report under `docs/evidence/reviews/` (waves 1 to 3, the release-gate reports, the four
re-verification rounds and the engineers' fix reports), de-duplicated and grouped by area. Latest status wins: an
item that a later commit fixed is not listed. Items marked (checked) were verified against the source at the final
commit; the others are quoted from the newest report that mentions them. "Effect" is what a user can see.

## Verification gaps (not limitations of the code, but of what was tested)

1. **Windows were tested in one setup.** The GUI ran in windows on private KWin (Wayland) virtual desktops on
   one machine with one NVIDIA card. Other compositors, X11, a real monitor, the clipboard and other graphics
   cards are untested. Most other GUI testing was offscreen with a software renderer. Effect: a problem that
   appears only elsewhere (a compositor quirk) would not have been seen.
2. **The polkit prompt was never exercised.** Hardware Unlock needs the packaged helper and `pkexec`; no container
   or CI run shows a real authentication dialog. The helper's refusal paths are unit-tested.
3. **No live Claude or ChatGPT client was connected to the MCP server.** Tests drive the server through its stdio
   and HTTP framing with a scripted client, and `docs/evidence/host/` reads it back over stdio. Effect: client-specific
   quirks (tool-name handling, schema strictness, timeouts) are untested.
4. **Full-power stress tests were not run on hardware.** The CPU, RAM, storage, GPU and network engines were run
   bounded (seconds, small budgets) and at full size only in tests with fakes or the software adapter. Effect:
   thermal behaviour, throttling and failure detection under sustained maximum load are unproven on real parts.
5. **Hypsi Bench.** The feathered scene was run on a software Vulkan adapter and on one RTX 3080 Ti (frame
   timings of all four presets; full-length runs of 1080p, 1440p and 4K). The previous moose scene used different
   geometry and shaders. Its scores and hardware results do not transfer. A full-length 720p run and the Extreme
   density were not run on hardware. The Stress mode's thermal stop was exercised with a fake sensor.
6. **Reproducibility was checked on one machine only** (two builds from one `git archive` in two directories). A
   different toolchain, glibc or path could produce different bytes.
7. i915, xe and amdgpu collectors are verified against fixtures only; live evidence is this NVIDIA machine. EDAC rank
   layout, NVMe multipath resolution, SMART self-tests of SCSI/SAS drives and the real enx/wlx interfaces, hwmon chips
   with identifier-like names and mounted FAT volumes (identifier redaction) were exercised by tests, not hardware.
8. Hard power loss durability (the `fdatasync` plus checkpoint cadence) cannot be tested on this host; the last
   seconds after the newest checkpoint may be lost.
9. The systemd user unit text was never loaded into systemd in testing (no host service was started).
10. Base images of the install tests are not pinned by digest (the digests are recorded in the results).

## Crash and previous-run analysis

11. Within-boot windows (evidence lookback and lookahead, "survived" margins) use wall-clock time, not the boot
    monotonic clock. Effect: after a wall-clock step inside one boot, windows near the step can be wrong. A
    clock-step note is listed under *missing*, and "last saved" times follow write order.
12. Previous-run analysis sees the system journal only through the app's journal adapter. MCP and the Markdown
    export read the recorded store, so without a recorded journal the ending stays Uncertain at best. Effect: MCP
    and export may say "not queried" where the GUI shows a journal-based verdict.
13. Crash recognisers trust the collector's source attribution. A log line that cannot be attributed to the kernel
    never counts, and on syslog-only systems (for example Alpine) most kernel classes do not fire.
14. Only `Kernel panic - not syncing`, its trailer, a reset watchdog, a fatal machine check and a pstore Panic or
    Emergency dump are fatal evidence. An oops, a general protection fault and a lockup are at most Suspected, by
    design. Effect: a crash that logged only an oops and then lost power reads "Possible crash, not established".
15. A fatal report is the end of the boot only when at most 30 s of the boot's log follows it. A kernel that logs on
    after a panic (kdump, netconsole) is read as survived.
16. After a store that stops saving and is then killed, how many records were lost is unknown unless a gap was
    recorded; the note says so.
17. Earlier-boot metric comparison reads only the last 2 h of up to 4 boots and needs at least 3 boots with the
    metric. Network analysis covers link carrier metrics and LinkDown events only, not throughput or error rates.
18. Baseline marks are plain annotation text (`baseline:<label>`). Under a view grant the end-of-recording state is
    withheld, so previous-run output says "no end record".
19. Optical and removable devices are not excluded from the storage I/O error rule (a routine-finding rule stops a
    drive that errors in every boot from driving the headline).
20. Analysis keeps up to 32 KiB of any one log message (cost bound). Consumers redact first and cut afterwards;
    beyond 32 KiB the text is cut before redaction (documented in the MCP server and the export).
21. A fresh pstore Panic record seen after an orderly Shutdown end record reads "the previous kernel left a crash
    dump in pstore" (Verified) without saying that the panic came after the recorder's orderly stop. Effect: the
    reason line is less specific than the facts; the verdict is right.
22. A pstore record is recognised as "the same as before" by (locator, text, file time), and a record stamped before
    the analysed boot began is never evidence about it. A record whose file time cannot be read is skipped with a
    note. Effect: a crash dump the filesystem will not date is not used. A Panic dump stamped inside the analysed
    boot is read as that boot's own crash (Verified); this is wrong only if the machine's clock was skewed when the
    dump was written.

## Redaction (privacy)

23. Redaction is heuristic. A secret in an unseen format with no marker word and no known literal (a random token in
    free prose) is not caught.
24. Account-name rules cover sudo, polkit, su, login (including shadow-utils `FAILED LOGIN` forms), PAM key forms,
    sshd (authenticating, disconnect, session, publickey and keyboard-interactive lines), logind, cron `(user) CMD`,
    chage, usermod, userdel, groupadd, gpasswd, passwd, newgrp, accounts-daemon (every message that quotes `user 'X'`,
    and the new name, real name or e-mail of a change), OpenDoas, proftpd (`USER X: Login`, `USER X (Login failed)`;
    the syslog priority of proftpd's login lines was not checked), dovecot, postfix `sasl_username`, cupsd, systemd-homed, auditd `AUID`, pkexec and `new name=`. The
    94-line corpus test (`auth_corpus.rs`) pins them. Forms **still caught only after the name was learned** from
    another line or from Settings > Privacy: systemd-logind `Failed to start session scope: user X`, `Created slice
    User Slice of X`, account names inside sudo COMMAND arguments (`--user=X`, `sudo -u X`; the arguments are free
    text), and any daemon that prints a bare account name outside the forms above.
25. Volume names under removable-media mounts (`/run/media/<account>/<name>`, `/media/<account>/<name>`) are
    redacted as part of the path. A volume label with a space keeps the part after the first space
    (`/run/media/<account>/My Passport` leaves ` Passport`). A volume at another mount point (`/mnt/data`, a
    custom automount) keeps its label in metric labels and log lines unless the label is a known literal.
26. User-named network interfaces and renamed devices that are not in the redaction context stay visible in labels,
    finding titles and summaries (`Network link dropped (corpvpnzq9x7)`): the ids are opaque, the text is not
    rewritten. Interface names that embed a MAC (`enx<mac>`, `wlx<mac>`) are redacted through the MAC rule.
27. Settings > Privacy names are not read into the MCP server (it may not read files outside grants, audit and
    token). Names reach MCP through inventories and learning from log patterns. The GUI redactor has no live Wi-Fi
    name from the network crate; it relies on saved NetworkManager profiles, the inventory and learning.
28. Late hostnames in MCP use MCP-side literals, so placeholder numbers can skip; they stay stable and distinct. One
    drive serial keeps one placeholder across spellings; two different serials that share their last six-character
    token would share a placeholder.
29. The MCP server redacts every dotted four-number string as an IP address, so some firmware and Vulkan versions
    appear as `<ip4-N>`. Over-redaction, never a leak. Serial redaction inside inventory change paths is
    special-cased for `drives[...]`.
30. Metric ids are opaque (`fs.m<hash>`, `disk.d<hash>`, `net.if<hash>`, `hwmon.h<hash>`); the hash is an unsalted
    32-bit FNV-1a, pinned as part of the recording format. Someone who already guesses a mount point
    (`/home/<user>`) can confirm the guess against an id; the id alone reveals nothing.
31. `label_segment` (hwmon and similar labels) is a heuristic: it hides tokens that look like identifiers (hex runs,
    long digit runs, long letter-digit mixes, MAC-like pairs, over 40 characters). A short identifying word used as a
    sensor label stays. A hwmon id with a MAC glued between underscores in a spelling the pattern misses
    (`hid_a4:c1:...:ef_battery` written with colons) is not redacted by the id layer.
32. Ids recorded before the opaque-id change (commit 0dbb692) are rewritten for the `fs`, `net`, `disk`, `hwmon`
    and `cpu.hwmon` families (also inside finding ids); a legacy id whose leaf is outside these lists, or with more than six dotted segments, is left to
    the text rules and the context literals (the analysis side still rewrites ids it builds finding ids from). Folded addresses inside such ids are covered only for addresses and
    names the context knows or that keep a recognisable shape.
33. In a debug build the redactor takes about 90 ms on a 16 KiB address-dense field; release builds are faster.
34. The Overview card and analysis name an interface with an opaque id (`if<hash>`) by its label; the Disk card's
    "Busiest device" shows `d<hash>` for a device that is not a kernel name (by-id alias, user alias). Effect: a
    hash where a name would be friendlier. Rare.

## MCP server and AI access

35. Streamable HTTP has no SSE stream: `GET /mcp` answers 405, clients cannot open a stream.
36. Several CurrentView grants merge only where one view can express the union; otherwise they stay separate and the
    unmerged grant ids are listed. "Current view" grants mean the export selection; single events cannot be granted.
37. The remote token and tunnel flow is print-only and untested against a real tunnel.
38. No audit retention by age and no stdio rate limit. The audit trail cannot say what was disclosed, only the
    number of rows, bytes and redactions. Requests the HTTP layer refuses before a tool runs are written as aggregate
    lines (the first at once, then at most one per interval), not one line each.
39. Revocation and expiry are enforced before and after a call (a call that used a revoked grant returns nothing),
    not in the middle of a long read.
40. The consistency test between MCP and export compares counts only.
41. A result that is still too large after the strings are cut to 120 characters answers `TooLarge` with a request to
    narrow it (very many rows, not long text).

## Recorder and store

42. `max_total_bytes`, `min_free_bytes` and a raised session cap apply from the next session (no runtime setter in
    the store). A lowered session cap and the checkpoint cadence apply live; `ConfigReport.deferred` lists them.
43. After a cap-hit sweep the writer re-reads other sessions' sizes every 10 s, so recording can resume up to 10 s
    after room exists. Starting the daemon scans every session (about 0.5 s in a debug build with 10 MB of killed
    sessions).
44. A kmsg ring overrun before the first baseline sample cannot be detected.
45. A `sample()` already running cannot be interrupted; shutdown is bounded and the stuck thread is detached.
46. Recorder cost: about 2 % of one core at 1 s sampling, 5 % at 0.25 s; the GPU collector (up to 60 ms) dominates at
    short intervals.

## Collectors, inventory, health, network

47. NVIDIA data uses the `nvidia-smi` CLI and NVML through `dlopen`; Vulkan identity uses `vulkaninfo`; fwupd is
    queried by CLI and only when running. Memory timings exist only for DDR4. Intel/xe firmware data stays
    root-only through debugfs.
48. CPU package power needs a readable RAPL package counter. When it is not readable the Overview says why; a
    sub-domain is never shown as CPU power (checked). Package numbering of `k10temp` and `zenpower` on multi-socket
    machines is a heuristic.
49. Holder matching covers `holders/` names, not `/dev/mapper` aliases.
50. Per-process network bandwidth is `Unsupported` (needs eBPF or packet capture). One probe destination cannot
    separate ISP, transit and destination faults; IPv6 gateway MAC changes are not observable without netlink.
51. User-manager unit failures do not classify as UnitFailed (forgeable identifiers). A crash loop faster than 5 s
    merges into one incident. Boot timing uses `busctl`; blame has no D-Bus path.
52. The VRAM test's "GPU copy bandwidth", in a run with a single allocated chunk, is the texture round trip (fill,
    copy, verify), not a buffer-to-buffer copy; the buffer copy phase is skipped and says so.

## Test engines

53. SHA-256, CRC, IntMix and FP-matrix kernels have no compiled-in known answers; a fault shared by all reference
    cores yields "reference is suspect", not the faulty core. FFT digests depend on libm and compare only on the same
    machine.
54. A buffered storage verify is a device read only where pages can be dropped from the cache (not tmpfs, not
    unsynced btrfs data); otherwise the run is Unsupported and says use O_DIRECT. An O_DIRECT read of a freshly
    written, unsynced btrfs file counted far fewer device bytes than compared; not established as a false verify.
55. Two identical reads prove consistency, not correctness (the result says so). Reading a block device needs
    privileges and is Unsupported, never escalated.
56. In the quick preset on very large RAM a full pass may not fit in 5 minutes; that is reported as Interrupted.
57. Per-core mode with fewer workers than cores cycles only the first N allowed cores (noted in the result). With
    one worker per allowed CPU the workers are pinned even when `pin` is false; the result notes it (checked).
58. A chatty engine blocks on a full event queue until the consumer drains it (back-pressure).
59. GPU parameters: `BenchConfig` is not strict about unknown keys (the app serialises it); the GPU test params are.

## GUI

60. Overview ranges beyond about 50 min show 1-minute averages from memory (at most 24 h), not recordings. There is
    no live timeline without a recording.
61. Devices "Apply" is disabled on a real machine (no helper verb); only the demo simulates it.
62. Hypsi Bench shows a labelled still in headless and screenshot runs; CI has no live GPU render check.
63. The global top-bar search works in Processes, Events, Services, Devices and Results; other views have their own filters and the box is disabled there. Export has no native folder dialog, only the in-app chooser.
64. Rail badges for Devices and OS stability refresh at most every 5 minutes, Services every minute, and only when
    the view is not open; nothing runs while the app is closed. The note dialog posts to the recorder only.
65. Staleness uses one rule for every metric (`max(3 x interval, 3 s)`); a slower collector shows "waiting".
66. The rail scrolls at 720 px height. Glyphs no bundled font has (CJK) render as a boxed placeholder. Dense layouts
    at the minimum window size (Devices table, Hypsi Bench) truncate text; the automated layout check
    (`layout_sizes.rs`) looks for controls cut off sideways or covering each other, not for shortened text.
67. Stop all and the stability confirm dialog were verified by unit tests and code reading, not in a window.

## Helper and privilege boundary

68. Supplementary groups are dropped best effort and untested; capabilities are not dropped. A tool that detaches
    with `setsid` escapes the kill (reported `internal` after 2 s). The device path is re-verified just before the
    spawn, not passed as an fd, leaving a window only root could use.

## Packaging and licensing

69. OFL-1.1 and Ubuntu-font-1.0 for the embedded `epaint_default_fonts`: `deny.toml` carries a "pending maintainer
    decision" exception. The packaging maintainer address is still a placeholder (`noreply@example.invalid`); the repository URL was set to the GitHub repository after the install checks ran.
70. A deb or tarball built on the host (`cargo xtask dist` host-build) is tied to the host's glibc and is not a
    release artefact; the release artefacts are the source tarball and the packages built in the distribution
    containers. The deb has no `md5sums` member. Podman images of the build live in the user's podman storage.
71. The GUI binary still links `egui_kittest` for the offscreen renderer. `cargo-about` cannot run offline; notices
    come from `cargo metadata`. The xtask tests use the system temp directory for scratch files.

## Test suite

72. The 3-minute and 10-minute soaks (`soak.rs`, `e2e_05`), the hardware-gated engine tests, the screenshot writers
    two child-process entry points and one doc example are `#[ignore]`d (18 at the last full run; `SUMMARY.md` lists, with reasons, the 15 there were at the release). Many test
    binaries are large (about 700 MB each with debug info); use `CARGO_PROFILE_DEV_DEBUG=0` for routine runs on small
    volumes.

## Count by area

Verification gaps 10, crash and previous-run 12, redaction 12, MCP and AI access 7, recorder and store 5,
collectors and network 6, test engines 7, GUI 8, helper 1, packaging 3, test suite 1 (72 entries).
