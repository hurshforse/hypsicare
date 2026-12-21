#!/bin/sh
# Generic installer for the Hypsicare tarball (any glibc x86_64 Linux). Run as root, or set DESTDIR.
# Installs under /usr. The prefix is fixed on purpose: the polkit policy and the GUI name
# /usr/libexec/hypsicare/hypsicare-helper-* literally. Nothing is enabled or started.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
D=${DESTDIR:-}
if [ -z "$D" ] && [ "$(id -u)" -ne 0 ]; then
    echo "install.sh: run as root (sudo ./install.sh) or set DESTDIR=/some/dir" >&2
    exit 1
fi
[ -d "$here/payload/usr" ] || { echo "install.sh: payload/ missing next to this script" >&2; exit 1; }
cd "$here/payload"
# Copy file by file so the helper's hard links survive and the manifest is exactly what was installed.
find . -type d ! -path . | while read -r d; do install -d -m 0755 "$D/${d#./}"; done
find . \( -type f -o -type l \) | while read -r f; do
    f=${f#./}
    mode=$(stat -c %a "$f")
    install -m "$mode" "$f" "$D/$f"
done
for n in drive-read drive-selftest dmi-read; do
    ln -f "$D/usr/libexec/hypsicare/hypsicare-helper" "$D/usr/libexec/hypsicare/hypsicare-helper-$n"
done
mkdir -p "$D/usr/share/hypsicare"
cp "$here/MANIFEST" "$D/usr/share/hypsicare/MANIFEST"
if [ -z "$D" ]; then
    # Best effort: refresh the desktop caches so the launcher and icon show up at once.
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q /usr/share/applications || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
echo "Hypsicare installed under $D/usr. Optional runtime tools: smartmontools nvme-cli iw polkit dmidecode fwupd."
echo "The background recorder is not enabled. To try it: systemctl --user enable --now hypsicared.service"
