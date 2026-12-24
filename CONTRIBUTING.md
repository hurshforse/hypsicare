# Contributing to Hypsicare

Thank you for helping. Hypsicare is a diagnostics tool, so accuracy matters more than polish: a message that
overclaims is a bug.

## Build and checks

Use the pinned toolchain (`rust-toolchain.toml`). The full instructions are in [docs/BUILD.md](docs/BUILD.md).

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo xtask check          # the same, plus cargo deny, a packaging-files check and a release build
```

The repository has a `cargo xtask` alias. Set `HYPSICARE_HOME` to a temporary directory when you run tests, never
to your real data. The environment variables and the opt-in hardware tests are in
[docs/TESTING.md](docs/TESTING.md); the code layout and rules are in [docs/DEVELOPER_GUIDE.md](docs/DEVELOPER_GUIDE.md).

## The headless testing rule

Tests never open a window and never take focus. GUI tests run offscreen on a software Vulkan adapter. Routine
tests stay light (at most two worker threads, no full CPU, RAM or disk load). Anything heavy is `#[ignore]`d and
needs an environment variable. Unset `DISPLAY` and `WAYLAND_DISPLAY` when you run tests by hand.

## Review expectations

- Missing data is a state, not zero. A finished test says "No errors detected"; nothing says "pass" or "healthy".
  A stopped recording is never proof of a crash. Results are evidence, not certification.
- Every new setting, command, path and screen is described truthfully in the documentation in the same change.
- A change to the helper, the MCP server or redaction needs tests for the failure and hostile-input paths.
- The MCP server stays read-only. Do not add a tool that starts a test, changes a service or reads a file by path.
- Keep commits focused, with short imperative subjects. Do not commit scratch files.

## Licence

Hypsicare is licensed under GPL-3.0-or-later. By contributing you agree that your contribution is licensed
under GPL-3.0-or-later.

## Artwork

The Hypsicare logo is artwork by the project owner. It is not covered by a contribution and is not to be
replaced or altered without the owner's agreement. The Hypsi Bench artwork is procedural and original to the
project; do not add third-party artwork or assets with an unclear licence.
