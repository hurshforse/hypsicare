PACKAGING TRACK: all five distros verified, reproducibility bit-identical, evidence committed. Nothing pushed or published.

COMMITS (this session)
- e1795e9: xtask dist creates target/dist before the tarball temp dir. On a clean slate every distro's build step failed ("temp dir: No such file or directory"). Earlier runs only passed because target/dist already existed.
- c5116fa: deb man page fix. cargo-deb shipped plain troff under a ".gz" name, because the asset destination already ended in .gz. The new install test caught it on Debian and Ubuntu. The destination is now usr/share/man/man1/hypsicared.1 and cargo-deb compresses it. All distros now pass the man-page check.
- c2ae8a1: evidence refresh (docs/evidence/install and docs/evidence/build).
- Earlier engineers' commits 831327a, 490a367, 843e0d2 and a678961 hold the other fixes below.

REVIEW FINDINGS
1. Overall PASS when the test never ran: fixed. group() and overall() treat SKIPPED as SKIPPED, never PASS. A test() error now records a FAIL check instead of being dropped. verify-install exits non-zero on any FAIL or SKIPPED. Unit tests cover it (xtask: 17 pass).
2. Host deb libc6 floor wrong: fixed. dist measures the glibc floor with objdump and writes it into the deb's Depends. It refuses to build if the floor cannot be measured. The host-built files go to target/dist/0.1.0/host-build/ with NOT-FOR-RELEASE.txt. They are not release artefacts.
3. Host rpm differed from the spec rpm: fixed. dist no longer builds a host rpm, and the cargo-generate-rpm metadata is gone. The only rpm is the Fedora container build from packaging/hypsicare.spec, which is install-tested.
4. Snapshot overlay of an uncommitted packaging/: fixed. snapshot::require_clean() refuses a dirty packaging/ or app Cargo.toml (HYPSICARE_ALLOW_DIRTY=1 overrides for experiments). The commit and dirty_paths are recorded in results.json and repro.json.
5. Broad "adapter" GAP classifier: fixed. screenshot_verdict gives GAP only when the container has no software Vulkan adapter (vulkaninfo) AND the failure text names one. If an adapter is present, any failure is a FAIL.
6. Unit pointed at a man page nobody shipped: fixed. packaging/hypsicared.1 now ships in the deb, rpm, Arch package and tarball, and the install test checks it (0644 root:root, valid troff header).
7. X11 libraries missing from Recommends: fixed. The spec, deb and PKGBUILD optdepends now list libxkbcommon-x11, libwayland-egl, libEGL, libX11-xcb, libXcursor and libXi.
8. Stale "CPU-limited" comment: fixed. It now says memory only.
9. xtask writing outside target/: fixed. All temp dirs use tempdir_in(target). dist, repro and verify bail if THIRD-PARTY-NOTICES.md is missing instead of regenerating it. Podman images (localhost/hypsicare-pkg-build-*) still live in the user's podman storage; that is unavoidable and open.
10. Spec %check and install-test weaknesses: fixed. The spec's appstream validation no longer ends in `|| :`. ldd_verdict fails when ldd itself fails. special_bits propagates find errors. A getcap check (no-file-capabilities) was added. `|| true` now remains only in best-effort cache and cleanup lines of install.sh and uninstall.sh.

SPEC GAPS
- Tarball never installed: fixed. Every distro container now installs the tarball with install.sh as root, then checks version, 5 hard links, 0755 root:root, no special bits, polkit paths, MANIFEST, and uninstall.sh leaving nothing behind. All pass.
- Host-built artefacts untested: addressed by separation. They live in host-build/ and are marked not-for-release.
- Ubuntu and CachyOS reuse Debian and Arch container builds: the glibc floor of the binaries is now compared with the target image's glibc (glibc_verdict). It passed.
- Windowed GUI launch: still open. Only the offscreen egui_kittest screenshot is exercised, so the dlopen'd X11 and Wayland libraries are untested. The GUI binary still links egui_kittest.
- OFL-1.1 and Ubuntu-font-1.0 exception for epaint_default_fonts: still open. The "PENDING MAINTAINER DECISION" note in deny.toml needs a human. The notices include the licence texts. I checked licence compatibility with GPL-3.0-or-later; the only dual-licence is self_cell (Apache-2.0 OR GPL-2.0-only), usable as Apache-2.0.
- Unpinned base images: open. Images are :latest or :stable. The digests are recorded in results.md.
- repro.json commit hash: fixed. It now records the commit.
- deb md5sums and Description synopsis: the synopsis is fixed (the suite's, not the crate's). A missing md5sums member is open, and I did not check it.
- Real pkexec/polkit prompt: still open. Nothing exercises it in any container.
- notices licence completeness: unchanged by regeneration (cargo metadata; cargo-about cannot run offline).

HELPER / POLKIT CONSISTENCY: consistent.
- Code builds `pkexec /usr/libexec/hypsicare/hypsicare-helper-{drive-read,drive-selftest,dmi-read}`: hypsicare-health smart/access.rs and selftest.rs, and the app's storage and hardware providers.
- The policy (crates/hypsicare-helper/data/org.hypsicare.helper.policy) has 4 actions, each with an exec.path under /usr/libexec/hypsicare. The extra one is helper-service, which has no GUI caller.
- All four paths exist in every package. The install test reports `polkit-paths` and `tarball-polkit-paths` as PASS on all distros.
- Helpers are 0755 root:root, hard-linked to one helper binary, with no setuid and no file capabilities. The dmi-read name refuses smart-read.
- Action ids are chosen by pkexec from the path, so they are not referenced in code.

FINAL RESULTS TABLE (generated 2026-12-20T17:59Z, commit c5116fa, packaging layer clean, upgrade 0.1.0 to 0.1.1)
| distro | image (digest) | packages built in | build | install | launch | upgrade | removal | overall |
|---|---|---|---|---|---|---|---|---|
| fedora | registry.fedoraproject.org/fedora:latest (60bbdfee13df) | fedora container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| debian | docker.io/library/debian:stable (5712f4963acc) | debian container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| ubuntu | docker.io/library/ubuntu:latest (5460c829cde1) | debian container (reused) | reused | PASS | PASS | PASS | PASS | **PASS** |
| arch | docker.io/archlinux/archlinux:latest (bb27bd49b4aa) | arch container | PASS | PASS | PASS | PASS | PASS | **PASS** |
| cachyos | docker.io/cachyos/cachyos:latest (4d666fb1e755) | arch container (reused) | reused | PASS | PASS with gap | PASS | PASS | **PASS with gaps** |

The only gap is CachyOS gui-screenshot: the image has no usable software Vulkan adapter (lavapipe fails to load libdisplay-info.so.3), so it is recorded as GAP, not PASS. Each distro log has 54 or 55 PASS results and no FAIL.

REPRODUCIBILITY: bit-identical, with a caveat. Two builds of one `git archive` in different directories, same SOURCE_DATE_EPOCH, via packaging/build-release.sh. Both ran on the same host, user and CARGO_HOME, so this is not a cross-machine result. The check ran at commit 5bea4ac.
- hypsicare a1d0d1d085e6104bc9247d3b34c75258fdcd27be8a295f935d2be7357f1ab634
- hypsicared 06fe1a299948568e48b5ee99595f56a52afa29001af22482c806bf6632c3581a
- hypsicare-mcp a6235afcf91ced5218cd0da18d57ad061331cc65068310eeec108a26b3a11607
- hypsicare-helper 4a0e264e99ff579e1f7a4971b6e0e1ec574a1c3747d6853214060094407333ce

PROVENANCE CAVEAT: the colleagues kept committing crate changes during my runs. verify-install ran at c5116fa; repro and dist ran at 5bea4ac. The packaging layer was identical in both. The packages tested are not exactly the ones from the final dist, so a final re-run is needed once the crates are frozen.

ARTEFACTS (absolute prefix <repo>/target/dist/0.1.0/, sizes in bytes; the full list is docs/evidence/build/ARTEFACTS.md)
- hypsicare-0.1.0.tar.zst (source), 4123732, ab1b9186f079f1e63702c1b3bc3547135d5b1dfe62cae3c174aa5b8c9b25b22e
- fedora/hypsicare-0.1.0-1.fc45.x86_64.rpm, 14118401, d923fe8bd96bad410034f7e85e565fa558ddb462b1a5df1fd7c4a371fe0d46dd
- fedora/hypsicare-0.1.0-x86_64-linux.tar.zst, 14096243, db96c2361881da1d9297cae0b755286d20f47ffbf03e916f5c0d26c88aabbfe9
- debian/hypsicare_0.1.0-1_amd64.deb, 13108564, c6e2c684e911df9fe0158c616647ba8755ac264c012b2bf7127d2f49fec48a03
- debian/hypsicare-0.1.0-x86_64-linux.tar.zst, 14119658, 4080f81c69ab0177a958b9906da8fd6d6dc03a7cbf1c17490520ecba4e27df6d
- arch/hypsicare-0.1.0-1-x86_64.pkg.tar.zst, 18568056, a8363433a36b8abd298ccd8f353966ea953075663c591b55289ebfe1c4353422
- arch/hypsicare-0.1.0-x86_64-linux.tar.zst, 14095315, c41852f0d2a6858f8ae263c22c33b6d8f435d912eb65f9bdea180c887bb227aa
- host-build/hypsicare_0.1.0-1_amd64.deb, 13170676, 5d9240b919eb618ca12f54a08ac9f0a9dc0054185d47ea2697c325085dbe7abf (not for release, not install-tested)
- host-build/hypsicare-0.1.0-x86_64-linux.tar.zst, 14192186, 99c98d016761ac23d9c46032d0016c5461c50690e17e36b5e4c965e0554184df (not for release, not install-tested)

EVIDENCE FILES (committed in c2ae8a1)
- docs/evidence/install/: results.json, results.md, one log per distro, raw/ logs; results-run1.md kept as history.
- docs/evidence/build/: SHA256SUMS, repro.json, repro.md, ARTEFACTS.md. The old per-distro SHA256SUMS-* files were removed.

REMAINING GAPS
- No windowed GUI launch is tested.
- No real pkexec/polkit prompt is exercised.
- CachyOS has no GUI screenshot (image issue).
- Base images are unpinned, and the container tests need network.
- Ubuntu and CachyOS packages come from the Debian and Arch builds, so their own toolchains are not tested.
- The epaint font licence (OFL/UFL) decision is pending with the maintainer.
- The deb has no md5sums member (not checked).
- Verification and dist commits differ because of the concurrent crate commits (see caveat above).