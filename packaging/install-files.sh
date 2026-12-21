#!/bin/sh
# Installs the Hypsicare file tree under DESTDIR. The one place that knows the layout, shared by the
# RPM spec, the PKGBUILD and the generic tarball (xtask dist runs it to build the tarball payload).
#
# usage: install-files.sh DESTDIR BINDIR SRCROOT
#   DESTDIR  staging root (the files land in DESTDIR/usr/...)
#   BINDIR   directory holding the built hypsicare, hypsicared, hypsicare-mcp, hypsicare-helper
#   SRCROOT  the source tree (packaging/, assets/, crates/hypsicare-helper/data, LICENSE)
#
# The prefix is always /usr: the GUI and the polkit policy name /usr/libexec/hypsicare/... literally,
# and polkit selects an action from that exact path, so the helper cannot be relocated.
set -eu
[ "$#" -eq 3 ] || { echo "usage: $0 DESTDIR BINDIR SRCROOT" >&2; exit 2; }
D=$1; B=$2; S=$3
P="$S/packaging"

for b in hypsicare hypsicared hypsicare-mcp hypsicare-helper; do
    [ -x "$B/$b" ] || { echo "install-files: missing binary $B/$b" >&2; exit 1; }
done

install -d -m 0755 "$D/usr/bin" "$D/usr/libexec/hypsicare" "$D/usr/share/polkit-1/actions" \
    "$D/usr/share/applications" "$D/usr/share/metainfo" "$D/usr/lib/systemd/user" "$D/usr/share/doc/hypsicare" "$D/usr/share/man/man1"
install -m 0755 "$B/hypsicare" "$B/hypsicared" "$B/hypsicare-mcp" "$D/usr/bin/"

# The helper is installed once and linked (not copied) under one name per polkit action. Mode 0755 root:root:
# it must never be setuid; privilege comes only from pkexec.
install -m 0755 "$B/hypsicare-helper" "$D/usr/libexec/hypsicare/hypsicare-helper"
for n in drive-read drive-selftest dmi-read; do
    ln -f "$D/usr/libexec/hypsicare/hypsicare-helper" "$D/usr/libexec/hypsicare/hypsicare-helper-$n"
done

install -m 0644 "$S/crates/hypsicare-helper/data/org.hypsicare.helper.policy" "$D/usr/share/polkit-1/actions/"
install -m 0644 "$P/org.hypsicare.Hypsicare.desktop" "$D/usr/share/applications/"
install -m 0644 "$P/org.hypsicare.Hypsicare.metainfo.xml" "$D/usr/share/metainfo/"
install -m 0644 "$P/hypsicared.service" "$D/usr/lib/systemd/user/hypsicared.service"
# gzip -n: no name or timestamp in the header, so the output is deterministic. Compressed here because the
# deb, the rpm and the Arch package all ship it compressed (usr/share/man/man1/hypsicared.1.gz).
gzip -9n < "$P/hypsicared.1" > "$D/usr/share/man/man1/hypsicared.1.gz"
chmod 0644 "$D/usr/share/man/man1/hypsicared.1.gz"
for s in 16 24 32 48 64 128 256 512; do
    install -d -m 0755 "$D/usr/share/icons/hicolor/${s}x${s}/apps"
    install -m 0644 "$S/assets/logo/hypsicare-$s.png" "$D/usr/share/icons/hicolor/${s}x${s}/apps/org.hypsicare.Hypsicare.png"
done
install -m 0644 "$S/LICENSE" "$D/usr/share/doc/hypsicare/LICENSE"
if [ -f "$S/THIRD-PARTY-NOTICES.md" ]; then
    install -m 0644 "$S/THIRD-PARTY-NOTICES.md" "$D/usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md"
fi
