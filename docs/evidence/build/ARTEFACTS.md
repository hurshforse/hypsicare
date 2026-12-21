# Artefacts (target/dist/0.1.0), sizes in bytes

| file | bytes | sha256 |
|---|---|---|
| hypsicare-0.1.0.tar.zst | 4461161 | `cf07d484c1c91f13ca3f33103539f649a3064c542b8003902d69a8cdc961594d` |
| fedora/hypsicare-0.1.0-1.fc45.x86_64.rpm | 14366208 | `2b9c5e366b5ed5a3fd26ebb4547f12566b06573beee3c6131e27dce57492f8de` |
| fedora/hypsicare-0.1.0-x86_64-linux.tar.zst | 14340337 | `ce6761c3ad1854c19d674aa84d4cda542070144ef8da591b4f5365307ce101a5` |
| debian/hypsicare-0.1.0-x86_64-linux.tar.zst | 14365594 | `057f3d8a09dad62f16df01d8b0f21170e17c9c8dbc3aaa07a5a5058aa760fd47` |
| debian/hypsicare_0.1.0-1_amd64.deb | 13332192 | `2c14a27453eae30329d581e97583c781c8b71f397b6182c31045fbdcbe559106` |
| arch/hypsicare-0.1.0-1-x86_64.pkg.tar.zst | 18864579 | `6484d8390740279dadcf2bbb1168607b43cfc98b997f673e622d5ddc32655f8d` |
| arch/hypsicare-0.1.0-x86_64-linux.tar.zst | 14338781 | `71ba73cc5abb86bd08d3337e2bef9d4c4b661bc42ef068d7757e1404b395a15a` |
| host-build/hypsicare-0.1.0-x86_64-linux.tar.zst | 14365482 | `600a2f824fe8d4670c4b2a3f716656bf260bd981718b9b1da96eec4c94bd638c` |
| host-build/hypsicare_0.1.0-1_amd64.deb | 13340444 | `d02feaaf614ede5e588ed9bc6a18ca8bfa5424d22ed3193a0a5c193af416a37d` |

Release candidates are the per-distro packages built and install-tested in containers (fedora/, debian/, arch/). host-build/ is built on the developer machine (glibc 2.43+), is NOT install-tested and is not for release; its deb declares the measured libc6 floor. Install verification built from commit b668aca; the reproducibility check and `dist` ran at the same commit. Later commits change one test file (`crates/hypsicare-app/tests/view_export.rs`), documents and evidence files; no crate source, packaging file or manifest changed, so the binaries and packages are the same (the source tarball, which carries the tests, differs).
