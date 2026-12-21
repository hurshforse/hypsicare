#!/bin/sh
# Removes what install.sh installed (the list is MANIFEST). User data (~/.local/share/hypsicare and the
# settings under ~/.config/hypsicare) is never touched.
set -eu
D=${DESTDIR:-}
if [ -z "$D" ] && [ "$(id -u)" -ne 0 ]; then
    echo "uninstall.sh: run as root or set DESTDIR" >&2
    exit 1
fi
m="$D/usr/share/hypsicare/MANIFEST"
[ -f "$m" ] || { echo "uninstall.sh: $m not found; nothing to remove" >&2; exit 1; }
while read -r f; do
    rm -f "$D/$f"
done < "$m"
rm -f "$m"
# Remove now-empty directories this package owned, deepest first.
for d in usr/share/hypsicare usr/share/doc/hypsicare usr/libexec/hypsicare usr/share/man/man1; do
    rmdir "$D/$d" 2>/dev/null || true
done
for s in 16 24 32 48 64 128 256 512; do
    rmdir "$D/usr/share/icons/hicolor/${s}x${s}/apps" "$D/usr/share/icons/hicolor/${s}x${s}" 2>/dev/null || true
done
echo "Hypsicare removed. Your recordings and settings were left in place."
