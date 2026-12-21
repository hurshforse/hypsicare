#!/bin/sh
# Builds the four release binaries with the reproducible "dist" profile. The single source of the build
# command: xtask dist/repro, the container verification, the RPM spec and the PKGBUILD all run this script.
#
# usage: build-release.sh [SRCDIR]            (default: the repository this script lives in)
# environment:
#   CARGO_TARGET_DIR    where to build (default: SRCDIR/target)
#   SOURCE_DATE_EPOCH   build timestamp (default: the time of the last git commit; required without git)
#   CARGO               cargo to use (default: cargo)
#   HYPSICARE_CARGO_ARGS extra arguments for cargo build, e.g. "--offline"
#   HYPSICARE_REMAP_EXTRA extra "FROM=TO" path prefixes to remap, space separated (vendor directories)
#   HYPSICARE_UNLOCKED  set to build without --locked (used only for a version-bumped test snapshot)
# Output: $CARGO_TARGET_DIR/dist/{hypsicare,hypsicared,hypsicare-mcp,hypsicare-helper}
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
src=$(cd "${1:-$here}" && pwd)
cd "$src"
: "${CARGO_TARGET_DIR:=$src/target}"
export CARGO_TARGET_DIR
CARGO=${CARGO:-cargo}
if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then
    SOURCE_DATE_EPOCH=$(git -C "$src" log -1 --format=%ct 2>/dev/null) || {
        echo "build-release: set SOURCE_DATE_EPOCH (no git history here)" >&2; exit 1; }
fi
export SOURCE_DATE_EPOCH TZ=UTC LC_ALL=C CARGO_INCREMENTAL=0

# Every absolute path that could end up in a binary (panic locations, debug strings) is mapped to a fixed
# name, so two builds in different directories produce the same bytes.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
sep=$(printf '\037')
flags="--remap-path-prefix=$src=/usr/src/hypsicare"
flags="$flags${sep}--remap-path-prefix=$CARGO_TARGET_DIR=/usr/src/hypsicare-target"
flags="$flags${sep}--remap-path-prefix=$cargo_home=/usr/src/cargo-home"
for m in ${HYPSICARE_REMAP_EXTRA:-}; do
    flags="$flags${sep}--remap-path-prefix=$m"
done
export CARGO_ENCODED_RUSTFLAGS="$flags"

locked=--locked
[ -z "${HYPSICARE_UNLOCKED:-}" ] || locked=

# shellcheck disable=SC2086
exec "$CARGO" build $locked ${HYPSICARE_CARGO_ARGS:-} --profile dist \
    --config 'profile.dist.inherits="release"' \
    --config 'profile.dist.codegen-units=1' \
    --config 'profile.dist.lto="thin"' \
    --config 'profile.dist.strip="symbols"' \
    --config 'profile.dist.debug=false' \
    -p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper
