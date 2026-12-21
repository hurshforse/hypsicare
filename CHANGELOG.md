# Changelog

All notable changes to Hypsicare are listed here. The format follows Keep a Changelog.

## 0.1.0 - first release

This is the first release. It is evidence, not certification: parts of it were verified only with fixtures,
scripted commands or synthetic data. See [docs/evidence/KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md)
and the Known limitations section of the [README](README.md) before you rely on it.

### Recording and data

- Background recorder (`hypsicared`) with a crash-tolerant local store: per-session and total size caps,
  retention, torn-tail recovery and a visible gap when the disk is low.
- Every finished test is saved to a results store, with or without a recording.
- Missing data is a state (not present, unsupported, permission denied, not sampled), never zero.
- Hardware inventory snapshots and snapshot comparison.

### Desktop window

- Views for Overview, Processes, Hardware, Stability, Moose Bench, Results, Storage, Board, Devices, Services,
  Events, OS stability, Network, Timeline, Previous run, Incident, AI access, Export and Settings.
- Stability tests for CPU, RAM, storage, GPU compute and VRAM, with presets, confirmation dialogs, a
  temperature limit (on by default, 90 C) and a Stop all control.
- Moose Bench: a GPU benchmark with four presets (Calf, Yearling, Bull, Monarch), a benchmark and a stress
  mode, and a result card. Its artwork is procedural.
- Previous-run and incident views that state what the evidence shows and do not claim a crash that cannot be
  established.
- Network tests, a responsiveness probe, read-only process table and a service view with confirmations.
- Light and dark themes, keyboard shortcuts, and demo and screenshot modes that run without a display.

### Sharing and AI access

- `hypsicare-mcp`: a read-only MCP server with 13 tools, over stdio or loopback HTTP with a bearer token.
  Access needs a grant made in the window; every call is audited.
- Markdown export with a preview and identifier redaction on by default.
- Best-effort redaction at the output boundary, with opaque metric ids. Review the preview before you share.

### Privileged helper

- `hypsicare-helper`, started through `pkexec`, with four fixed verbs (smart-read, smart-selftest, nvme-log,
  dmi-read), strict argument validation and one polkit action per class.

### Packaging

- RPM, deb, Arch and generic tarball packaging, a reproducible release build, and an install check recorded in
  Fedora, Debian, Ubuntu, Arch and CachyOS containers. Packages install under `/usr` and enable nothing.

### Known limitations

See [docs/evidence/KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md). Notable ones: no windowed launch of
the GUI was tested; no live AI client was connected to the MCP server; the polkit prompt was not exercised;
AMD and Intel GPU paths were tested with fixtures only; redaction does not handle some account-name forms in
INFO-level log lines.
