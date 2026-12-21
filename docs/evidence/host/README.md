# Host smoke evidence (this workstation, read-only, bounded)

Collected on 2026-12-21 with the release binaries built from the code of the commit that precedes this file
(`f5b4195`, the last code change; later commits change one test file, documents and evidence files, and no crate source, packaging file or manifest). `DISPLAY` and `WAYLAND_DISPLAY`
were unset, every state directory was a tempdir (`HYPSICARE_HOME`). No stress load, no window, no root, no network
beyond loopback, nothing written outside tempdirs and the repository.

## What was run

| Step | Command | Files |
| --- | --- | --- |
| One sample and an inventory | `hypsicared --once` | `once-summary.json` |
| Read back over MCP (stdio, one `All` grant in `config/sharing.json`, mode 0600, one hour) | `hypsicare-mcp stdio`: `initialize`, `tools/list` (13 tools), `get_sharing_scope`, `list_sessions`, `get_inventory` (outline and the `gpus` section), `list_metrics` (gpu., hwmon., cpu., fs., disk., net.), `get_metric_series`, `get_previous_run` | `once-mcp.json` |
| 20 s recording | `hypsicared --interval 1s` in the foreground, `hypsicared status --json` at 7 s, `hypsicared stop` at 20 s | `daemon.log`, `daemon-status-midrun.json` |
| Same MCP read-back over the recording, and every inventory section | as above, plus `get_inventory` for all 13 sections | `daemon-mcp.json`, `daemon-inventory-sections.json` |
| Report export of the recording | `cargo run --release -p hypsicare-report --example export_session -- <dest> <session>` (no report binary exists; the example uses `ExportRequest::new`, so this machine's host and user name are removed on top of the pattern rules) | `report-export.log`, `report-export/` (index, summary, events, incident, inventory; the four metric tables, 760 kB, are left out; the log lists every file) |
| Live screenshot, no `--demo` | `hypsicare --screenshot overview overview-live.png 1280x720` (software renderer, first settled frame, so the graphs are a few seconds old) | `overview-live.png` |
| Real GPU, bounded | `hardware_smoke` example of `hypsicare-gpu`: Moose Bench Calf preset, 300 frames offscreen with the integrity pass, a 64 MiB VRAM test, about 2 s of GPU compute | `gpu-smoke.json`, `gpu-smoke.stderr` |

## Identifier check

The user name, host name, every MAC address, every drive serial, WWN and WWID, every filesystem and partition UUID
and label (`lsblk`, `/dev/disk/by-*`, `/run/media/<account>`), the machine id, the boot id, and mount points under
`/run/media`, `/media`, `/mnt` and `/home` were collected from this machine and searched for, case-insensitively, as
fixed strings in every file of this directory in each of these spellings: as is, lower and upper case, with `-`,
`:`, `.` and spaces replaced by `_` or `-` or removed (a MAC without separators, an underscored UUID), with `\x2d`
escapes, and as every token of six or more characters with a digit inside a by-id name. Matches:

* the **kernel boot id** (`27073ffd...`), which `list_sessions`, `get_previous_run` and the recorder status show
  deliberately because queries by boot need it. It is a random value that changes at every boot and names no
  person or machine;
* the **drive model** `CT1000MX500SSD1` (a product name; the serial that follows it in the by-id name is not
  present in any spelling);
* the generic mount point `/home`.

No account name, host name, MAC address, drive serial, WWN, filesystem UUID or label appears. The mount of a data
volume under `/run/media/<account>/<label>` is shown as `<home-1>` in metric labels. The screenshot was looked at: it
renders no host name, account or label (the Network card below the fold was not inspected). The first release of
this evidence found drive WWIDs leaking; the round-3 and round-4 verification found mount points in metric ids and
volume names in labels. All are fixed, with tests (see `docs/evidence/reviews/wave3/`).

## What the files show

* `--once`: collectors cpu, memory, hwmon, disk, net and gpu, none unavailable; 311 metrics, 299 with a value (the
  others carry a reason); inventory taken; clean end.
* The 20 s recording: 1 s sampling, state `Recording`, writer mode `Normal`, 2 checkpoints by 7 s, no dropped or
  buffered records, no gaps; the session ended `CleanStop` with no problems, and the log holds only the start and
  stop lines.
* MCP: the metric ids of this machine are all opaque or kernel names (`fs.m<hash>`, `fs.root`, `disk.nvme0n1`,
  `net.enp4s0`, `hwmon.k10temp...`); readable names stay in the labels, redacted (`<home-1> used`). In
  `get_previous_run` the recorded boot reads "The recorder was stopped; nothing indicates a failure of the system"
  (a stop record exists), Suspected only.
* GPU in the inventory: GA102 [GeForce RTX 3080 Ti], driver `nvidia` 615.78.08, 12 GiB VRAM. GPU sensors have real
  values in `daemon-mcp.json` (temperature 30-33 C over the recording).
* `overview-live.png`: the Overview of the real machine (no `--demo`): CPU 13.9 %, GPU 4 %, memory 7.7 GiB, driver
  package and update state.

## Real GPU smoke (`gpu-smoke.json`, about 6 s)

* Adapter: NVIDIA GeForce RTX 3080 Ti, driver NVIDIA 615.78.08, Vulkan (discrete GPU).
* **Not comparable**: the file says "SHORTENED RUNS, NOT COMPARABLE: Moose Bench 300 frames instead of 1800".
* Moose Bench, Calf preset, 300 frames, 1280x720, 150000 strands, offscreen: average 949.2 FPS, 1 % low 667.0 FPS,
  0.1 % low 666.3 FPS, average frame time 1.05 ms, worst 1.5 ms. **Integrity pass matched**: two 480x270 renders
  bit-identical (hash `af11f1bed1f15ab7`, 0 mismatching pixels). Verdict `CompletedNoErrors`.
* VRAM test, 64 MiB: 0 mismatches, every allocated byte written and verified; pattern write+verify 221.7 GiB/s, GPU
  copy 21.6 GiB/s (a single chunk: this is the texture round trip, the buffer copy phase is skipped and says so),
  upload 8.8 GiB/s, download 5.4 GiB/s. Verdict `CompletedNoErrors`.
* GPU compute, sustained about 2 s: 8187 verified executions, 69.4 Gop/s integer, 0 mismatches, GPU busy fraction
  0.41. Verdict `CompletedNoErrors`.
* Monarch and Extreme presets were not rendered, and no full-power load was run (see `KNOWN_LIMITATIONS.md`).

## Known limits of this evidence

* The MCP server redacts every dotted four-number string as an IP address, so the Vulkan conformance version and the
  VBIOS version appear as `<ip4-N>` placeholders in `*-mcp.json`: over-redaction, never a leak.
* No windowed launch, no stress tests, no storage or network probes were run on the host.
* This host has one wired interface (`enp4s0`) and no removable media, so interface names of the `enx` / `wlx`
  kind, hwmon chips with identifier-like names and mounted FAT volumes were exercised by tests only.
