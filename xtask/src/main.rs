//! `cargo run -p xtask -- <command>`: release checks, packaging and evidence collection.
//!
//! Commands (run with no argument for the list): `check`, `evidence`, `dist`, `notices`, `shots`,
//! `sample-report`, `verify-install`, `repro`, `unit`, `deny`, `gpu-adapters`.
//! The repository has no `.cargo/config.toml` alias, so spell it `cargo run -p xtask -- <command>`
//! (or add `[alias] xtask = "run -p xtask --"` to make `cargo xtask <command>` work).

mod check;
mod dist;
mod evidence;
mod notices;
mod repro;
mod snapshot;
mod util;
mod verify;

use anyhow::{Result, bail};

const USAGE: &str = "usage: cargo run -p xtask -- <command> [args]

  check                 fmt --check, clippy -D warnings, tests (HYPSICARE_HOME tempdir, no display), cargo deny, release build
  evidence              check + versions, GPU adapters, per-crate test counts, EVIDENCE lines, screenshots
                        -> target/evidence/evidence.json and SUMMARY.md
  dist [--no-deb]       reproducible release build on this machine; source tarball in target/dist/<version>, the
                        host-glibc tarball and deb (not portable, not release artefacts) in target/dist/<version>/host-build
                        (HYPSICARE_PKG_VERSION=0.1.1 builds a version-bumped snapshot without touching Cargo.toml)
  notices               write packaging/THIRD-PARTY-NOTICES.md
  shots [--all-themes]  one PNG per view with `hypsicare --demo --screenshot` -> target/evidence/shots
  sample-report         redacted sample report into docs/samples
  verify-install [fedora|debian|ubuntu|arch|cachyos ...]
                        build, install, run, upgrade and remove in podman containers
  repro                 build the release binaries twice from one git archive in two directories and compare
  unit [--check]        write (or verify) packaging/hypsicared.service from the recorder's unit text
  deny                  cargo deny check licenses bans
  gpu-adapters          (needs --features gpu) print Vulkan adapters as JSON";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            println!("xtask {}\n\n{USAGE}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("check") => check::run_command(),
        Some("deny") => check::deny(),
        Some("evidence") => evidence::run(),
        Some("shots") => evidence::shots_command(rest),
        Some("sample-report") => evidence::sample_report(),
        Some("dist") => dist::run(rest),
        Some("notices") => notices::run(),
        Some("verify-install") => verify::run(rest),
        Some("repro") => repro::run(),
        Some("unit") => check::unit_command(rest),
        Some("gpu-adapters") => evidence::gpu_adapters(),
        Some(other) => bail!("unknown xtask command `{other}`\n\n{USAGE}"),
    }
}
