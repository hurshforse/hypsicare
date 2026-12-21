#!/bin/sh
# Runs INSIDE a build container (started by `cargo xtask verify-install`). Builds the packages of one family
# for each requested version from the source tarballs in /srctar.
#
# usage: build-in-container.sh FAMILY VERSION...        FAMILY is rpm, deb or arch
# mounts: /srctar (ro) hypsicare-<version>.tar.zst   /toolchain (ro) a rustup toolchain   /cargo-reg (overlay) the host
#         cargo registry   /target (rw) cargo target dir   /out (rw) results: /out/<version>/...
# environment: SOURCE_DATE_EPOCH, JOBS
set -eu
family=$1; shift
: "${SOURCE_DATE_EPOCH:?}" "${JOBS:=8}"
export SOURCE_DATE_EPOCH PATH="/toolchain/bin:$PATH" CARGO_TARGET_DIR=/target CARGO_BUILD_JOBS=$JOBS
export HYPSICARE_CARGO_ARGS=--offline RUSTUP_TOOLCHAIN=
unset RUSTUP_TOOLCHAIN
echo "BUILD|toolchain|$(rustc --version)|$(. /etc/os-release; echo "$PRETTY_NAME")|glibc $(ldd --version 2>&1 | head -1)"

if [ "$family" = arch ]; then
    id builder >/dev/null 2>&1 || useradd -m builder
    chown -R builder /target
    trap 'chown -R 0:0 /target /out 2>/dev/null || true' EXIT
    home=/home/builder
else
    home=/root
fi
export CARGO_HOME=$home/cargo-home
mkdir -p "$CARGO_HOME"
ln -sfn /cargo-reg "$CARGO_HOME/registry"
[ "$family" != arch ] || chown -R builder "$CARGO_HOME"

for v in "$@"; do
    src=/build/hypsicare-$v
    rm -rf /build/hypsicare-"$v"; mkdir -p /build /out/"$v"
    tar -C /build -xf /srctar/hypsicare-"$v".tar.zst
    case $family in
    rpm)
        mkdir -p "$home/rpmbuild/SOURCES"
        cp /srctar/hypsicare-"$v".tar.zst "$home/rpmbuild/SOURCES/"
        rpmbuild -bb --without distro_rust --define "hyp_version $v" "$src/packaging/hypsicare.spec"
        cp "$home"/rpmbuild/RPMS/*/hypsicare-"$v"-*.rpm /out/"$v"/
        bins=/target/dist
        ;;
    deb)
        sh "$src/packaging/build-release.sh" "$src"
        mkdir -p /out/"$v"/dist
        cp /target/dist/hypsicare /target/dist/hypsicared /target/dist/hypsicare-mcp /target/dist/hypsicare-helper /out/"$v"/dist/
        bins=/out/$v/dist
        ;;
    arch)
        pk=/home/builder/pkg-$v
        rm -rf "$pk"; mkdir -p "$pk" "$pk/out"
        cp "$src/packaging/PKGBUILD" "$pk/PKGBUILD"
        cp /srctar/hypsicare-"$v".tar.zst "$pk/"
        chown -R builder "$pk" /build
        # makepkg refuses to run as root; -d: build dependencies come from the mounted toolchain.
        runuser -u builder -- env HOME=/home/builder PATH="$PATH" CARGO_HOME="$CARGO_HOME" CARGO_TARGET_DIR=/target \
            CARGO_BUILD_JOBS="$JOBS" HYPSICARE_CARGO_ARGS=--offline SOURCE_DATE_EPOCH="$SOURCE_DATE_EPOCH" HYP_VERSION="$v" \
            PKGDEST="$pk/out" sh -c "cd $pk && makepkg -f -d --noconfirm"
        cp "$pk"/out/hypsicare-"$v"-1-*.pkg.tar.zst /out/"$v"/
        bins=/target/dist
        ;;
    *) echo "unknown family $family" >&2; exit 2 ;;
    esac
    # The binaries of every family are kept next to the packages: the host assembles the generic tarball (and,
    # for deb, the deb) around them, so those are portable and install-tested like the native packages.
    if [ "$bins" != "/out/$v/dist" ]; then
        mkdir -p /out/"$v"/dist
        cp "$bins"/hypsicare "$bins"/hypsicared "$bins"/hypsicare-mcp "$bins"/hypsicare-helper /out/"$v"/dist/
        bins=/out/$v/dist
    fi
    # The oldest glibc each binary needs, so the deb's `libc6 (>= N)` can be checked against reality.
    if command -v objdump >/dev/null 2>&1; then
        for b in hypsicare hypsicared hypsicare-mcp hypsicare-helper; do
            g=$(objdump -T "$bins/$b" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1)
            echo "BUILD|glibc-floor|$v|$b|${g:-none}"
        done
    fi
    echo "BUILD|done|$v"
done
