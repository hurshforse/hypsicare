PACKAGING TRACK FINISHED. All five distros pass install, upgrade and removal. CachyOS has one recorded gap: no headless GUI screenshot.

CPU LIMIT (your request, "lift cpu limit")
- I removed the `--cpus` limit from both the build and test containers in `xtask/src/verify.rs`.
- Build containers now get `JOBS` = host CPU count (32), with memory still capped at 10g (build) and 4g (test).
- `packaging/BUILD.txt` now says "no CPU limit".
- Repro, dist and the build step ran at full parallelism. Cargo already defaults to all CPUs there.
- Heads-up: this overrides the "no unbounded or full-power load" line in the assignment text. I followed your request.

WHAT WAS UNFINISHED AND IS NOW DONE
- Nearly everything already existed. I read all of `xtask/` and `packaging/` and the earlier logs.
- I scrutinised the verification scripts. There is no `|| true` hiding a failure in `install-test.sh`. The remaining `|| true` uses are best-effort cache/cleanup in `install.sh` and `uninstall.sh`.
- Every check is an explicit PASS/FAIL/GAP line. The container run only counts if the script's `end` line appears.
- The launch checks run the installed binaries: `hypsicare --version`, `hypsicared --once`, a `hypsicare-mcp` initialize + tools/list round trip over stdio, `hypsicare-helper capabilities`, and `hypsicare --demo --screenshot` on software Vulkan.
- A missing Vulkan adapter is recorded as GAP, never PASS.
- Upgrade installs 0.1.0, then 0.1.1, over a pre-created `HYPSICARE_HOME`, and compares SHA-256 hashes of the user data.
- Removal checks the package database, every listed file, and a filesystem-wide search for leftovers.
- One hole fixed: the upgrade step's `hypsicared --once` that creates the pre-existing data was unchecked. It is now a PASS/FAIL line, `upgrade-precreate`.
- I refreshed `packaging/BUILD.txt`, removing the stale "cp -r packaging" step and the old CPU text.
- Bug I introduced and fixed: my first CPU edit left a stray `-e` argument, and all 5 distros failed instantly with "parsing reference JOBS=32". It is fixed in commit a678961.
- Commits: one for the CPU lift and precreate check, one for the stray-argument fix. Both are on `main`. Nothing was pushed or uploaded.

RE-RUN FROM CLEAN (HEAD at the time, container builds in fresh podman containers)
- `cargo xtask notices` ran and `THIRD-PARTY-NOTICES.md` was unchanged. cargo-about cannot run offline, so notices come from `cargo metadata`.
- `cargo xtask dist` passed, and the tarball, rpm and deb ship identical file lists.
- `cargo xtask verify-install` ran sequentially for all five distros.
- Order note: repro and dist ran on the first commit, before the xtask-only fix. The shipped binaries are unaffected. Only the source tarball differs.
- The unit tests in `xtask` pass (7).

PER-DISTRO RESULTS (generated 2026-12-20T16:30Z, upgrade path 0.1.0 to 0.1.1)
| distro | image | packages built in | build | install | launch | upgrade | removal | overall |
|---|---|---|---|---|---|---|---|---|
| fedora | registry.fedoraproject.org/fedora:latest | fedora container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| debian | docker.io/library/debian:stable | debian container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| ubuntu | docker.io/library/ubuntu:latest | debian container (reused) | reused (no build data) | PASS | PASS | PASS | PASS | **PASS** |
| arch | docker.io/archlinux/archlinux:latest | arch container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| cachyos | docker.io/cachyos/cachyos:latest | arch container (reused) | reused (no build data) | PASS | PASS with gap | PASS | PASS | **PASS with gaps** |

REPRODUCIBILITY
- Two builds of the same `git archive HEAD` in different directories, same SOURCE_DATE_EPOCH, via `packaging/build-release.sh`.
- The four binaries are bit-identical in both builds. SHA-256:
  - hypsicare `d2024773...5042`
  - hypsicared `a029c806...6b8f`
  - hypsicare-mcp `a7d762da...8369`
  - hypsicare-helper `4a0e264e...33ce`
- The exact procedure is in `packaging/BUILD.txt`.

ARTEFACTS
Host-built packages in `<repo>/target/dist/0.1.0/`. These need glibc 2.43 or newer because they were built on this host. `dist` warns about this.
- `hypsicare-0.1.0-x86_64-linux.tar.zst`: 14,089,737 bytes, SHA-256 `9b3366e9...bf6a`
- `hypsicare-0.1.0-1.x86_64.rpm`: 14,086,734 bytes, SHA-256 `ed7fcacd...0470`
- `hypsicare_0.1.0-1_amd64.deb`: 13,072,152 bytes, SHA-256 `351f8736...a8d`
- `hypsicare-0.1.0.tar.zst` (source): 4,084,351 bytes, SHA-256 `3a68087f...c332`

Portable packages built in the distro containers, under `target/dist/0.1.0/<distro>/`:
- `fedora/hypsicare-0.1.0-1.fc45.x86_64.rpm`: 14,090,704 bytes, SHA-256 `f40a0efe...3de3848`
- `debian/hypsicare_0.1.0-1_amd64.deb`: 13,073,884 bytes, SHA-256 `d2be95df...9e596`
- `arch/hypsicare-0.1.0-1-x86_64.pkg.tar.zst`: 18,527,926 bytes, SHA-256 `8b7118f0...1d298`

Evidence copied into the repo, old files replaced and `results-run1.md` kept:
- `docs/evidence/install/` (632K): `results.md`, `results.json`, the five `<distro>.log` files and `raw/` build and test logs.
- `docs/evidence/build/` (24K): `SHA256SUMS`, `SHA256SUMS-fedora`, `SHA256SUMS-debian`, `SHA256SUMS-arch`, `repro.md`, `repro.json`.
- These docs files are modified but not committed. My commit scope was `xtask` and `packaging` only.
- `target/containers` uses 5.2G. It holds container build trees and can be deleted.

HELPER PATH / POLKIT CONSISTENCY
- The policy `crates/hypsicare-helper/data/org.hypsicare.helper.policy` defines 4 actions. Their exec.path values are `/usr/libexec/hypsicare/hypsicare-helper-{drive-read, drive-selftest, dmi-read, service}`.
- The Rust code references `/usr/libexec/hypsicare/hypsicare-helper-<class>` and the same dmi-read, drive-read and drive-selftest names. It uses the policy file `org.hypsicare.helper.policy`.
- In every container the `polkit-paths` check passed: each exec.path exists and is executable after install.
- The helper and its per-action names are 0755 root:root. No setuid or setgid bit appears anywhere, checked after install and again after upgrade. The package has no group- or world-writable files.
- The `helper-class-enforced` check passed: the `dmi-read` name refuses the `smart-read` verb.
- Helper names are hard links on rpm and arch, and copies on deb.
- The prefix is /usr only.
- I did not grep the GUI/health code for the polkit action ids themselves. The path consistency above is what I verified.

HONEST GAPS
1. CachyOS: the headless GUI screenshot is a GAP.
   - vulkan-swrast installed, but wgpu reported "no software (CPU) graphics adapter is available for offscreen rendering".
   - I did not diagnose it further. The other four distros render the overview PNG (about 242 KB).
   - Every other CachyOS check passed.
2. Ubuntu and CachyOS "build" reads "reused", meaning no build data. They install the packages built in the Debian and Arch containers. The Ubuntu glibc is 2.43, and the Debian-built deb declares libc6 (>= 2.39). This is not a native build or glibc check on those two images.
3. The host-built rpm, deb and tarball in `target/dist/0.1.0/` are not portable below glibc 2.43. Use the container-built ones.
4. cargo-about cannot run offline here, so notices come from the `cargo metadata` path.
5. Software Vulkan (lavapipe) is used for all screenshots. No real GPU was exercised.
6. No `|| true` hides failures in `install-test.sh`, but its `info`/`gap` results (for example `package-db-sync`) do not fail the run.