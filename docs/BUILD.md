# Building, packaging and installing Hypsicare

This document describes how to build Hypsicare from source, how to produce the release packages, how to check
that the build is reproducible, and how to install, upgrade, remove and verify a package. Every command here is
taken from files in this repository: `packaging/BUILD.txt`, `packaging/build-release.sh`, `xtask/src/*.rs`,
`packaging/hypsicare.spec`, `packaging/PKGBUILD`, `packaging/install.sh`, `packaging/uninstall.sh`,
`packaging/install-files.sh` and `packaging/verify/*`. The recorded results are in `docs/evidence/build/` and
`docs/evidence/install/`.

Hypsicare is licensed under GPL-3.0-or-later (see `LICENSE`).

Where this document says "not verified", the repository does not contain evidence for the statement.

## Contents

1. [What is built](#1-what-is-built)
2. [Prerequisites](#2-prerequisites)
3. [Building from source](#3-building-from-source)
4. [The xtask commands](#4-the-xtask-commands)
5. [Reproducible release build](#5-reproducible-release-build)
6. [Building the packages](#6-building-the-packages)
7. [Installing, upgrading and removing](#7-installing-upgrading-and-removing)
8. [What gets installed where](#8-what-gets-installed-where)
9. [Optional runtime tools](#9-optional-runtime-tools)
10. [Verifying an installation](#10-verifying-an-installation)
11. [Recorded results](#11-recorded-results)
12. [Known gaps](#12-known-gaps)

## 1. What is built

The workspace (`Cargo.toml`, edition 2024, `rust-version = "1.98"`) produces four binaries. Each is declared in
the `[[bin]]` table of its crate:

| Binary | Crate | Purpose |
|---|---|---|
| `hypsicare` | `crates/hypsicare-app` | the graphical application (also the command-line entry point, for example `hypsicare --version`) |
| `hypsicared` | `crates/hypsicare-recorder` | the background recorder daemon |
| `hypsicare-mcp` | `crates/hypsicare-mcp` | the MCP server for AI assistants (`hypsicare-mcp stdio`) |
| `hypsicare-helper` | `crates/hypsicare-helper` | the privileged helper, run through polkit |

These four are the binaries that every package ships. The packaging scripts build exactly these four with
`-p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper`.

## 2. Prerequisites

### 2.1 Common to every build

- Rust 1.98 or newer. The workspace sets `rust-version = "1.98"`. `rust-toolchain.toml` selects the `stable`
  channel with the `rustfmt` and `clippy` components.
- A C linker (`gcc`), `git`, `tar`, `zstd`.
- `sh` (the packaging scripts are POSIX shell).

### 2.2 Build packages per distribution family

The package names below are the ones written in the RPM spec, the PKGBUILD and the container build step of
`xtask/src/verify.rs` (`builder_image`). Those are the packages the recorded builds used.

**Fedora** (the recorded build used a `fedora:latest` image, Fedora 45):

```sh
sudo dnf install gcc make pkgconf-pkg-config rpm-build zstd desktop-file-utils libappstream-glib binutils git file
```

- The spec's `BuildRequires` are `gcc`, `pkgconf-pkg-config`, `zstd`, `desktop-file-utils` and `libappstream-glib`.
  `rpm-build` provides `rpmbuild`.
- Rust: the recorded RPM was built with `rpmbuild --without distro_rust`, so the toolchain came from rustup on
  the host, not from Fedora. The spec can also build with the distribution's Rust (`BuildRequires: cargo >= 1.98`,
  `rust >= 1.98`). Building with the distribution's Rust was not verified.

**Debian and Ubuntu** (the recorded build used a `debian:stable` image, Debian 13):

```sh
sudo apt-get install gcc libc6-dev make pkg-config ca-certificates zstd binutils git file
```

- Rust: the recorded builds used the host's rustup toolchain, mounted into the container. Building with a
  Debian or Ubuntu Rust package was not verified.
- The `.deb` is assembled by `cargo deb` (cargo-deb), which runs on the host (see 2.3).

**Arch Linux and CachyOS** (the recorded build used `archlinux:latest`):

```sh
sudo pacman -S --needed base-devel git zstd binutils pkgconf file
```

- The PKGBUILD declares `makedepends=(rust gcc pkgconf zstd)`. The recorded build used `makepkg -d`, which skips
  the dependency check, and took Rust from the host toolchain. Building with the Arch `rust` package was not
  verified.

### 2.3 Host tools used by the xtask commands

The xtask commands call these tools. The repository does not contain install commands or version pins for the
`cargo-*` tools or for podman, so none are given here.

| Tool | Needed for |
|---|---|
| `cargo`, `rustc` | every build |
| `cargo-deb` (`cargo deb`) | `dist` (the `.deb`) |
| `ar`, `objdump` (binutils), `tar`, `zstd`, `gzip`, `sh` | `dist`, the package checks |
| `git` | `dist`, `repro`, `verify-install`, `evidence` (they read `git archive HEAD`) |
| `cargo-deny` | `deny` and the `deny` step of `check` (skipped with a note when missing) |
| `cargo-about` | `notices`; optional, the command falls back to `cargo metadata` and the licence files (see `xtask/src/notices.rs`) |
| `desktop-file-validate`, `appstreamcli` | the packaging-file step of `check` |
| `podman` (rootless) | `verify-install` |
| `rpmbuild` | the RPM (`packaging/hypsicare.spec`) |
| `makepkg` | the Arch package (`packaging/PKGBUILD`) |

Nothing in the build needs root, a display or a network connection except the container steps, which download
base images and distribution packages.

## 3. Building from source

### 3.1 The cargo aliases

`.cargo/config.toml` is tracked in git and defines:

```toml
[alias]
xtask = "run --quiet -p xtask --"
```

So from a clone, `cargo xtask <command>` works. Without the alias, the same command is
`cargo run -p xtask -- <command>`. The examples below use `cargo xtask`.

Note: the header comment of `xtask/src/main.rs` and the text of `packaging/BUILD.txt` still say that no alias
exists. That text predates the alias.

### 3.2 Debug build

```sh
cargo build -p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper
```

The binaries are written to `target/debug/hypsicare`, `target/debug/hypsicared`, `target/debug/hypsicare-mcp`
and `target/debug/hypsicare-helper`. The default `target/` directory can be moved with `CARGO_TARGET_DIR`.

### 3.3 Release build with Cargo

```sh
cargo build --release --locked -p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper
```

This writes to `target/release/`. It is an ordinary release build. It is not the build used for the release
packages, and it does not apply the reproducibility settings of section 5. The release packages are built with
`packaging/build-release.sh`, which uses a separate profile.

### 3.4 Run the tests

`cargo xtask check` (section 4) runs the tests with the settings the project uses. To run them directly:

```sh
cargo test --workspace --locked
```

Some tests read `HYPSICARE_HOME`. `check` sets it to a temporary directory, runs with `RUST_TEST_THREADS=2`,
and removes `DISPLAY` and `WAYLAND_DISPLAY` from the environment. Run the tests the same way if you want the same
results. The test-related details are in `docs/TESTING.md`.

## 4. The xtask commands

`cargo xtask` (or `cargo run -p xtask --`) with no argument prints the list below. The text is the `USAGE`
string in `xtask/src/main.rs`.

| Command | What it does |
|---|---|
| `check` | Runs `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked --no-fail-fast` (with `HYPSICARE_HOME` set to a temporary directory and no display), `cargo deny`, the packaging-file checks (unit drift against the recorder's unit text, desktop file, metainfo, `install-files.sh` and `build-release.sh` syntax) and a release build. It does not stop at the first failure; it reports every step. |
| `evidence` | `check`, plus the tool versions, GPU adapters, per-crate test counts and screenshots. Writes `target/evidence/evidence.json` and `SUMMARY.md`. |
| `dist [--no-deb]` | Reproducible release build on this machine, then the source tarball and the host-built tarball and `.deb`. Details in section 6. `--no-deb` skips the `.deb`. |
| `notices` | Writes `packaging/THIRD-PARTY-NOTICES.md`. The file is tracked in git; the other commands only read it. |
| `shots [--all-themes]` | One PNG per view, produced with `hypsicare --demo --screenshot`, in `target/evidence/shots`. Needs a software Vulkan adapter. |
| `sample-report` | Writes a redacted sample report into `docs/samples`. |
| `verify-install [fedora\|debian\|ubuntu\|arch\|cachyos ...]` | Builds the packages, then installs, launches, upgrades and removes them in podman containers. With no argument it runs all five distributions in turn. Details in section 6.3. |
| `repro` | Builds the release binaries twice from one `git archive` export in two directories and compares SHA-256 values. Details in section 5. |
| `unit [--check]` | Writes `packaging/hypsicared.service` from the recorder's unit text. With `--check` it only verifies the file. |
| `deny` | Runs `cargo deny check licenses bans`. |
| `gpu-adapters` | Prints the Vulkan adapters as JSON. Needs the feature: `cargo run -p xtask --features gpu -- gpu-adapters`. |

`dist`, `repro` and `verify-install` build from `git archive HEAD` plus the packaging layer. They refuse to run
while `packaging/` or `crates/hypsicare-app/Cargo.toml` differ from HEAD, including modified, staged or untracked
files. Commit first. `HYPSICARE_ALLOW_DIRTY=1` overrides this for experiments; the dirty paths are then recorded
in `results.json` and `repro.json`.

Environment variables used by the xtask commands:

| Variable | Effect |
|---|---|
| `HYPSICARE_PKG_VERSION` | Builds a version-bumped snapshot (for example `0.1.1`) for `dist`, without editing `Cargo.toml`. |
| `HYPSICARE_ALLOW_DIRTY` | Allows `dist`, `repro` and `verify-install` on a dirty tree (see above). |
| `HYPSICARE_UPGRADE_VERSION` | Overrides the bumped version used by `verify-install` for the upgrade test. |
| `SOURCE_DATE_EPOCH` | Build timestamp. Default: the commit time of HEAD. |
| `CARGO`, `CARGO_TARGET_DIR` | The cargo binary and target directory used by the build script. |

## 5. Reproducible release build

### 5.1 The build command

Every release binary is built by `packaging/build-release.sh`. The RPM spec, the PKGBUILD, the container builds
and `xtask` all call this one script. It is run from the root of an exported source tree:

```sh
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
CARGO_TARGET_DIR=/some/target \
sh packaging/build-release.sh /path/to/exported/source
```

What the script does:

- Runs `cargo build --locked --profile dist -p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper`.
- The `dist` profile is defined on the command line, not in `Cargo.toml` (the root `Cargo.toml` has no profile
  section for it). It inherits `release` and sets `codegen-units = 1`, `lto = "thin"`, `strip = "symbols"` and
  `debug = false`.
- Sets `CARGO_ENCODED_RUSTFLAGS` with `--remap-path-prefix` so that absolute paths do not appear in the binaries:
  the source directory becomes `/usr/src/hypsicare`, the target directory `/usr/src/hypsicare-target`, and
  `CARGO_HOME` becomes `/usr/src/cargo-home`. `HYPSICARE_REMAP_EXTRA` adds more prefixes, for vendor directories.
- Sets `TZ=UTC`, `LC_ALL=C` and `CARGO_INCREMENTAL=0`.
- Output: `$CARGO_TARGET_DIR/dist/hypsicare`, `hypsicared`, `hypsicare-mcp` and `hypsicare-helper`.
- `HYPSICARE_CARGO_ARGS` passes extra arguments to cargo (the container builds use `--offline`).
  `HYPSICARE_UNLOCKED` removes `--locked`, which is used only for a version-bumped test snapshot.

Build from committed sources, not from a dirty working tree:

```sh
rm -rf /tmp/h && mkdir /tmp/h && git archive HEAD | tar -x -C /tmp/h
cd /tmp/h && SOURCE_DATE_EPOCH=$(git -C <repo> log -1 --format=%ct) sh packaging/build-release.sh
```

`/tmp` is used here as an example. Any empty directory will do.

### 5.2 The reproducibility check

```sh
cargo xtask repro
```

`repro` builds the release binaries twice from one `git archive HEAD` export, in two different directories with
the same `SOURCE_DATE_EPOCH`, compares the SHA-256 of each binary, and writes `target/evidence/repro.md` and
`repro.json`.

Scope of the check: both builds ran on the same host, as the same user, with the same `CARGO_HOME`. The check
therefore shows that the output does not depend on the checkout path. It does not show that another machine
produces the same bytes. The command's own text says the same thing.

### 5.3 Recorded result

The recorded result is in `docs/evidence/build/repro.md` and `repro.json`.

- Commit: `b668aca7c2773d363288f89e46063f43d4024ac3`. Later commits are not covered by this result.
- Result: bit-identical. Every binary had the same SHA-256 in both builds.
- `source_date_epoch`: `1797841815`. `dirty_paths`: none.

| binary | SHA-256 (build 1 and build 2) |
|---|---|
| `hypsicare` | `8838dc03640901c13a8c6bc779e24cdf50a2a7f21a424d27e727de49ecadd83b` |
| `hypsicared` | `49435a9f6c6ebee1176e8e0c8d60dfc07cff8d24853d112549f05b9d9c3128d6` |
| `hypsicare-mcp` | `3233a0d7ec5bc85e06e62d2bf8d71c7e2a70e9e5596b73cf2e8446e53b69fdb2` |
| `hypsicare-helper` | `2983237c5fdf27765b3348a46c64d9110ba6853f2c6a947270df45a66ed8598f` |

`docs/evidence/build/ARTEFACTS.md` states that later commits changed one test file
(`crates/hypsicare-app/tests/view_export.rs`), documents and evidence files. It says no crate source, packaging
file or manifest changed after `b668aca`, so the binaries and packages are the same. The source tarball differs
because it carries the tests. This statement is the author's note in the evidence file. It was not re-checked by
a build for this document.

Cross-machine reproducibility was not verified.

## 6. Building the packages

### 6.1 Generic tarball and host-built `.deb`

```sh
cargo xtask dist
cargo xtask dist --no-deb              # tarball only
HYPSICARE_PKG_VERSION=0.1.1 cargo xtask dist   # a bumped version, snapshot only
```

`dist` exports HEAD, lays the `packaging/` directory, the notices file and the package metadata of
`crates/hypsicare-app/Cargo.toml` on top of the export, runs `build-release.sh`, and writes:

- `target/dist/<version>/hypsicare-<version>.tar.zst`: the source tarball. The RPM spec and the PKGBUILD build
  from this file, and every container build starts from it.
- `target/dist/<version>/host-build/hypsicare-<version>-x86_64-linux.tar.zst`: the generic tarball, with
  `payload/`, `MANIFEST`, `install.sh` and `uninstall.sh`.
- `target/dist/<version>/host-build/hypsicare_<version>-1_amd64.deb`: built with `cargo deb` from the binaries of
  this machine.

These two packages need this machine's glibc. They are not install-tested and are not release artefacts. The
`host-build/` directory contains a `NOT-FOR-RELEASE.txt` file that says so. The `.deb`'s
`Depends: libc6 (>= N.M)` is written from the newest `GLIBC_` symbol version the binaries need, measured with
`objdump -T`. The command fails if that cannot be measured.

`dist` also checks that the tarball and the `.deb` contain the same files. It fails when the file lists differ.

There is no host-built RPM. The RPM is built with `rpmbuild` from the spec (section 6.2).

### 6.2 RPM (Fedora and other rpm distributions)

First produce the source tarball with `cargo xtask dist`, then:

```sh
mkdir -p ~/rpmbuild/SOURCES
cp target/dist/<version>/hypsicare-<version>.tar.zst ~/rpmbuild/SOURCES/
rpmbuild -ba --define "hyp_version <version>" packaging/hypsicare.spec
```

- The spec's `Source0` is `hypsicare-%{version}.tar.zst`, so the tarball must be in the rpm `SOURCES` directory.
  The copy step above is the step the recorded build used. `BUILD.txt` does not mention it.
- The spec's `%build` runs `packaging/build-release.sh`. Its `%install` runs `packaging/install-files.sh`. Its
  `%check` runs `desktop-file-validate`, `appstream-util validate-relax --nonet` and `hypsicare --version`.
- The recorded RPM was built with `rpmbuild -bb --without distro_rust`, which builds only the binary package.
  Add `--without distro_rust` when the toolchain comes from rustup instead of the distribution.
- The spec sets `ExclusiveArch: x86_64 aarch64`. Only x86_64 was built and tested.

### 6.3 Arch Linux package

```sh
cd <directory with the PKGBUILD and the source tarball>
HYP_VERSION=<version> makepkg -f
```

- Run as a normal user. `makepkg` refuses to run as root.
- The PKGBUILD expects `hypsicare-<version>.tar.zst` in the same directory (its `source=`). The checksum is
  `SKIP`.
- The recorded build used `makepkg -f -d --noconfirm`. `-d` skips the dependency check. `CARGO_HOME` and
  `CARGO_TARGET_DIR` were set so that the build could use the host's registry and target directory.
- `arch=(x86_64 aarch64)`. Only x86_64 was built and tested.

### 6.4 Install-test in containers

```sh
cargo xtask verify-install                  # fedora, debian, ubuntu, arch, cachyos in turn
cargo xtask verify-install fedora           # one distribution
```

What it does, for each distribution:

1. Builds the packages in a build container of that image, for version `0.1.0` and a version-bumped `0.1.1`. The
   bumped version exists only in the exported snapshot. `HYPSICARE_UPGRADE_VERSION` overrides it. The host's
   Rust toolchain is mounted read-only, the host cargo registry is a throw-away overlay, and the container has
   10 GB of memory and no CPU limit.
2. Assembles the generic tarball on the host around the binaries the container built. For Debian (and Ubuntu),
   it also assembles the `.deb` with `cargo deb`.
3. Starts a clean container of the same image, installs the package with the native package manager, and runs
   `packaging/verify/install-test.sh`. Section 10 lists the checks.

Package manager and build packages per image, from `xtask/src/verify.rs`:

| Distribution | Image | Packages built in | Package manager used for install and upgrade |
|---|---|---|---|
| Fedora | `registry.fedoraproject.org/fedora:latest` | the Fedora image | `dnf install -y --setopt=tsflags=` |
| Debian | `docker.io/library/debian:stable` | the Debian image | `apt-get install -y` |
| Ubuntu | `docker.io/library/ubuntu:latest` | the Debian container (reused) | `apt-get install -y` |
| Arch Linux | `docker.io/archlinux/archlinux:latest` | the Arch image | `pacman -U --noconfirm` |
| CachyOS | `docker.io/cachyos/cachyos:latest` | the Arch container (reused) | `pacman -U --noconfirm` |

Ubuntu installs the `.deb` built in the Debian container. CachyOS installs the Arch package built in the Arch
container. The reused packages are the same package format, and their glibc is not newer than the target
image's.

The test checks the packages with these commands (from `install-test.sh`): `dnf remove -y hypsicare`,
`apt-get purge -y hypsicare` and `pacman -Rns --noconfirm hypsicare` for removal. The generic tarball is tested
with `install.sh` and `uninstall.sh` as root.

The packages that the install test installs are written to `target/dist/<version>/<distro>/`, with
`SHA256SUMS`. Logs go to `target/evidence/install/<distro>.log`. Results are in `results.json` and `results.md`.

A distribution whose test did not run to its end is reported as SKIPPED or FAIL, never reported as completed, and the command
exits with a non-zero status.

Note on the install-test host-side packages: the test installs its own tools (desktop-file-validate, appstream,
vulkan tools, software Vulkan, binutils, file, libcap) with the distribution's package manager. Their names are
in `install-test.sh` and `xtask/src/verify.rs`.

### 6.5 Screenshots and sample report

```sh
cargo xtask shots [--all-themes]     # target/evidence/shots/<view>-<theme>.png, software Vulkan only
cargo xtask sample-report            # docs/samples/report-export and report-directory (redacted)
```

## 7. Installing, upgrading and removing

Use the package for your distribution. Each command below is the one the install test ran. Replace the file
names with the ones you built or downloaded. The RPM file name carries the distribution tag (the recorded
Fedora file is `hypsicare-0.1.0-1.fc45.x86_64.rpm`).

### 7.1 Fedora (RPM)

```sh
sudo dnf install ./hypsicare-<version>-1.<dist>.x86_64.rpm   # install
sudo dnf install ./hypsicare-<newer>-1.<dist>.x86_64.rpm     # upgrade over the old version
sudo dnf remove hypsicare                                     # remove
```

### 7.2 Debian and Ubuntu (deb)

```sh
sudo apt-get install ./hypsicare_<version>-1_amd64.deb       # install, or upgrade with a newer file
sudo apt-get purge hypsicare                                  # remove
```

The test ran `apt-get install` with the path of the package file. `purge` is the removal command the test used.

### 7.3 Arch Linux and CachyOS (pacman)

```sh
sudo pacman -U ./hypsicare-<version>-1-x86_64.pkg.tar.zst    # install, or upgrade with a newer file
sudo pacman -Rns hypsicare                                    # remove
```

### 7.4 Generic tarball (any x86_64 glibc Linux)

The tarball is `hypsicare-<version>-x86_64-linux.tar.zst`. Extract it, then run the scripts as root from the
extracted directory:

```sh
zstd -dc hypsicare-<version>-x86_64-linux.tar.zst | tar -x
cd hypsicare-<version>-x86_64-linux
sudo sh install.sh                    # or: DESTDIR=/some/dir sh install.sh
sudo sh uninstall.sh                  # or: DESTDIR=/some/dir sh uninstall.sh
```

- `install.sh` installs under `/usr` and does not accept another prefix. `DESTDIR` only moves the staging root.
  It copies each file with its recorded mode and creates the helper's hard links itself. It writes `/usr/share/hypsicare/MANIFEST`
  and refreshes the desktop and icon caches when those tools exist. It enables and starts nothing.
- `uninstall.sh` removes every file listed in `MANIFEST`, then the directories the package owned.
- The install test ran install and uninstall on the tarball. A tarball-based upgrade was not tested.

### 7.5 Upgrades

Upgrades were tested only from `0.1.0` to `0.1.1`, in containers, with the native package managers: `dnf`, `apt-get`
and `pacman -U`. The tests showed that user data under `HYPSICARE_HOME` was byte-identical after the upgrade, and
that files the newer version dropped were removed. The generic tarball was not tested for upgrades.

### 7.6 Removal and user data

Removing the package removes the installed files. It does not remove user data:

- Data: `~/.local/share/hypsicare/` (sessions, snapshots, results)
- Config: `~/.config/hypsicare/` (`config.toml`, `sharing.json`)
- State: `~/.local/state/hypsicare/` (`mcp-audit.jsonl`, `app.log`)
- Runtime: `$XDG_RUNTIME_DIR/hypsicare/` (socket and lock files)

These paths are defined in `crates/hypsicare-core/src/paths.rs`. Setting `HYPSICARE_HOME=<dir>` (or starting with
`--home <dir>`) moves data, config, runtime and state under `<dir>` (`data/`, `config/`, `runtime/`, `state/`).
Directories are created with mode 0700.

The install test removed each package and confirmed that only the user data under `HYPSICARE_HOME` remained.

## 8. What gets installed where

Every package format installs the same layout. The layout is defined in `packaging/install-files.sh`, which the
RPM spec, the PKGBUILD and the generic tarball all use. The prefix is always `/usr`. Polkit selects a privileged
action by the exact helper path, and the GUI calls `/usr/libexec/hypsicare/hypsicare-helper-<class>` literally,
so the helper cannot be installed elsewhere.

| Path | Content | Notes |
|---|---|---|
| `/usr/bin/hypsicare` | GUI and CLI | |
| `/usr/bin/hypsicared` | background recorder | |
| `/usr/bin/hypsicare-mcp` | MCP server | |
| `/usr/libexec/hypsicare/hypsicare-helper` | privileged helper | mode 0755 root:root, never setuid |
| `/usr/libexec/hypsicare/hypsicare-helper-drive-read` | helper name for the `drive-read` polkit action | same file as the helper: a hard link on rpm, Arch and the tarball, a copy in the deb |
| `/usr/libexec/hypsicare/hypsicare-helper-drive-selftest` | helper name for the `drive-selftest` polkit action | as above |
| `/usr/libexec/hypsicare/hypsicare-helper-dmi-read` | helper name for the `dmi-read` polkit action | as above |
| `/usr/share/polkit-1/actions/org.hypsicare.helper.policy` | polkit policy with three actions (`org.hypsicare.helper.drive-read`, `org.hypsicare.helper.drive-selftest`, `org.hypsicare.helper.dmi-read`) | each action's `exec.path` is one of the helper names above |
| `/usr/share/applications/org.hypsicare.Hypsicare.desktop` | desktop entry (`Exec=hypsicare`, `Categories=System;Monitor;`) | |
| `/usr/share/metainfo/org.hypsicare.Hypsicare.metainfo.xml` | AppStream metainfo | |
| `/usr/share/icons/hicolor/<N>x<N>/apps/org.hypsicare.Hypsicare.png` | application icon | N = 16, 24, 32, 48, 64, 128, 256, 512 |
| `/usr/lib/systemd/user/hypsicared.service` | systemd user unit | `ExecStart=/usr/bin/hypsicared run`; not enabled by any package |
| `/usr/share/man/man1/hypsicared.1.gz` | man page for `hypsicared(1)` | gzip, mode 0644 |
| `/usr/share/doc/hypsicare/LICENSE` | GPL-3.0-or-later licence text | |
| `/usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md` | third-party notices | |
| `/usr/share/hypsicare/MANIFEST` | list of installed paths | tarball only |

Format-specific notes:

- The RPM marks the two licence files as `%license`, not `%doc`, because container images set `tsflags=nodocs`.
- The `.deb` ships copies of the helper names, not links.
- The helper is `0755 root:root` and has no setuid, setgid or sticky bit. Privilege comes only from `pkexec` through
  polkit. The install test checked that no file has file capabilities.
- The systemd unit is never enabled. To try the recorder, run `systemctl --user enable --now hypsicared.service`
  (the text printed by `install.sh`). This command was not run as part of the verification.

## 9. Optional runtime tools

The packages do not require these tools. Without them, the matching data is shown as unavailable, not as zero.
The package names are the ones declared in each format.

| Purpose | Fedora (RPM `Recommends`/`Suggests`) | Debian and Ubuntu (deb `recommends`/`suggests`) | Arch Linux (`optdepends`) |
|---|---|---|---|
| drive SMART health | `smartmontools` | `smartmontools` | `smartmontools` |
| NVMe health | `nvme-cli` | `nvme-cli` | `nvme-cli` |
| Wi-Fi details | `iw` | `iw` | `iw` |
| memory module details | `dmidecode` | `dmidecode` | `dmidecode` |
| privileged reads through pkexec | `polkit` | `policykit-1 \| polkitd` | `polkit` |
| firmware update status | `fwupd` (`Suggests`) | `fwupd` (`suggests`) | `fwupd` |
| software Vulkan (headless screenshots) | not declared | not declared | `vulkan-swrast` |
| Vulkan drivers | `mesa-vulkan-drivers` | `mesa-vulkan-drivers` | not declared |
| keyboard input | `libxkbcommon`, `libxkbcommon-x11` | `libxkbcommon0`, `libxkbcommon-x11-0` | `libxkbcommon`, `libxkbcommon-x11` |
| Wayland | `libwayland-client`, `libwayland-egl`, `libglvnd-egl` | `libwayland-client0`, `libwayland-egl1`, `libegl1` | `wayland`, `libglvnd` |
| X11 | `libX11`, `libX11-xcb`, `libXcursor`, `libXi` | `libx11-6`, `libx11-xcb1`, `libxcursor1`, `libxi6` | `libx11`, `libxcursor`, `libxi` |

Required runtime dependencies, by format:

- RPM: `Requires: vulkan-loader`.
- deb: `Depends: libc6 (>= 2.39), libgcc-s1, libvulkan1` (the `libc6` floor is recorded from the Debian build; a
  package built on another machine writes its own floor).
- Arch Linux: `depends=(glibc gcc-libs vulkan-icd-loader)`.

The `install.sh` script prints the same list of optional tools after installing.

## 10. Verifying an installation

These checks come from `packaging/verify/install-test.sh` and from the spec's `%check`. Run them after an install.

Versions and binaries:

```sh
hypsicare --version
hypsicared --version
hypsicare-mcp --version
/usr/libexec/hypsicare/hypsicare-helper --version
stat -c '%a %U:%G %h %n' /usr/libexec/hypsicare/hypsicare-helper   # mode 0755, root:root, link count 4 on rpm, Arch and tarball
```

The helper's link count is 4 (the helper and its three names) on rpm, Arch and the tarball. The deb has copies,
so each file's link count is 1. The recorded Fedora run reported 4 links and the recorded Debian run reported 1.

Recorder, once, in a scratch data directory (the install test sets `HYPSICARE_HOME` so that the real home is not
touched):

```sh
HYPSICARE_HOME="$(mktemp -d)" hypsicared --once
```

The install test expected exit status 0 and a session that ends cleanly. On the recorded Fedora run it reported
314 declared metrics, 280 with a value and 34 reported as unavailable.

MCP server, over stdio:

```sh
printf '%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"verify","version":"1"}}}' \
 '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
 '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
 | hypsicare-mcp stdio
```

The install test expected an `initialize` answer and a `tools/list` answer. On the recorded Fedora run it listed
13 tools with annotations.

Privileged helper:

```sh
/usr/libexec/hypsicare/hypsicare-helper capabilities    # expect exit 0 and "ok":true
```

The helper refuses an action that does not match the name it was started under. The install test ran
`hypsicare-helper-dmi-read smart-read sda` and expected a refusal (exit status 9).

Desktop file and metainfo (from the spec's `%check`):

```sh
desktop-file-validate /usr/share/applications/org.hypsicare.Hypsicare.desktop
appstream-util validate-relax --nonet /usr/share/metainfo/org.hypsicare.Hypsicare.metainfo.xml
```

Polkit paths: every `exec.path` in the policy must exist. The install test checked this.

GUI, headless: the install test ran

```sh
hypsicare --demo --home <scratch dir> --screenshot overview <file>.png 1280x720
```

This needs a software Vulkan adapter. The test reports this check as a gap, not as success, when the image has none.

## 11. Recorded results

### 11.1 Install verification

From `docs/evidence/install/results.md`, generated 2026-12-21, built from commit `b668aca`
(`0.1.0` installed, upgraded to `0.1.1`). Every check in the table below completed without failure (the install tool labels such a check PASS; no certification is implied).

| distro | image (digest) | packages built in | build | install | launch | upgrade | removal | overall |
|---|---|---|---|---|---|---|---|---|
| fedora | `registry.fedoraproject.org/fedora:latest` (60bbdfee13df) | fedora container | PASS | PASS | PASS | PASS | PASS | PASS |
| debian | `docker.io/library/debian:stable` (5712f4963acc) | debian container | PASS | PASS | PASS | PASS | PASS | PASS |
| ubuntu | `docker.io/library/ubuntu:latest` (5460c829cde1) | debian container (reused) | reused | PASS | PASS | PASS | PASS | PASS |
| arch | `docker.io/archlinux/archlinux:latest` (bb27bd49b4aa) | arch container | PASS | PASS | PASS | PASS | PASS | PASS |
| cachyos | `docker.io/cachyos/cachyos:latest` (4d666fb1e755) | arch container (reused) | reused | PASS | PASS | PASS | PASS | PASS |

The recorded failures and gaps section says "None". The per-check log is in `results.md`, and the raw logs are in
`docs/evidence/install/`.

Binary glibc floors recorded by the install test:

| build container | glibc the binaries need | glibc of the test image |
|---|---|---|
| Fedora | 2.44 | 2.44 |
| Debian | 2.39 | 2.41 |
| Ubuntu (Debian-built packages) | 2.39 | 2.43 |
| Arch Linux | 2.44 | 2.44 |

The toolchain used in every recorded build was `rustc 1.98.1`, taken from the host.

The Fedora image in the recorded run is Fedora 45. The host that ran the tests reported kernel
`7.3.8-201.nobara.fc44.x86_64`.

### 11.2 Package checksums

The recorded release candidates, their sizes and SHA-256 values are in `docs/evidence/build/ARTEFACTS.md`
(`target/dist/0.1.0`). The matching `SHA256SUMS` is `docs/evidence/build/SHA256SUMS`. The host-built packages
listed there are not release artefacts.

### 11.3 Reproducibility

See section 5.3.

## 12. Known gaps

- Reproducibility was checked only on one machine, as one user, with one `CARGO_HOME`, at commit `b668aca`.
- Building with the distribution's Rust (`cargo`/`rust` packages) was not verified. All recorded builds used
  the host's rustup toolchain.
- Only x86_64 packages were built and tested. The spec and PKGBUILD also list aarch64.
- Upgrades were tested only from `0.1.0` to `0.1.1`, and not for the generic tarball.
- The generic tarball was tested with `install.sh` and `uninstall.sh` only on the containers in section 6.4.
- The GUI screenshot check depends on a software Vulkan adapter. Where the image has none, the result is a gap.
- The maintainer address (`noreply@example.invalid`) is a placeholder and must be replaced before a public release.
  The upstream URL is `https://github.com/hurshforse/hypsicare`.
- The install commands for `cargo-deb`, `cargo-deny`, `cargo-about` and `podman` are not in the repository.
- `packaging/BUILD.txt` and the `xtask/src/main.rs` header still say that no `cargo xtask` alias exists. The
  alias is defined in `.cargo/config.toml` (tracked since commit `bcf4710`).
