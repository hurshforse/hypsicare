#!/bin/sh
# Runs INSIDE a clean container of the target distribution (started by `cargo xtask verify-install`).
# Installs the package with the native package manager, exercises it, upgrades it in place and removes it.
# Every check prints `RESULT|<name>|PASS|FAIL|GAP|INFO|<detail>`; the exit code is 0 when the script ran to the
# end (the verdict is in the RESULT lines).
#
# usage: install-test.sh FAMILY OLD_VERSION NEW_VERSION      mounts: /pkgs (ro) with <version>/ subdirectories
set -u
family=$1; old=$2; new=$3
export HYPSICARE_HOME=/root/hyp-data
unset DISPLAY WAYLAND_DISPLAY
export LP_NUM_THREADS=2

. "$(dirname "$0")/lib.sh"

res() { printf 'RESULT|%s|%s|%s\n' "$1" "$2" "$3"; }
pass() { res "$1" PASS "${2:-}"; }
fail() { res "$1" FAIL "${2:-}"; }
gap() { res "$1" GAP "${2:-}"; }
info() { res "$1" INFO "${2:-}"; }
one_line() { tr '\n' ' ' | cut -c1-300; }

case $family in
rpm)
    pkgfile() { ls /pkgs/"$1"/hypsicare-"$1"-*.rpm | head -1; }
    # The image sets tsflags=nodocs, and rpm treats man pages as documentation: lift it so the man page is installed.
    pm_install() { dnf install -y --setopt=tsflags= "$@" >/tmp/pm.log 2>&1; }
    pm_extras() { dnf install -y mesa-vulkan-drivers vulkan-tools desktop-file-utils appstream binutils file libcap tar zstd >/tmp/pm-extras.log 2>&1; }
    pm_files() { rpm -ql hypsicare; }
    pm_version() { rpm -q --qf '%{VERSION}' hypsicare; }
    pm_remove() { dnf remove -y hypsicare >/tmp/pm.log 2>&1; }
    pm_installed() { rpm -q hypsicare >/dev/null 2>&1; }
    pm_prepare() { :; }
    ;;
deb)
    pkgfile() { ls /pkgs/"$1"/hypsicare_"$1"-1_*.deb | head -1; }
    export DEBIAN_FRONTEND=noninteractive
    pm_install() { apt-get install -y "$@" >/tmp/pm.log 2>&1; }
    pm_extras() { apt-get install -y mesa-vulkan-drivers vulkan-tools desktop-file-utils appstream binutils file libcap2-bin tar zstd >/tmp/pm-extras.log 2>&1; }
    pm_files() { dpkg -L hypsicare; }
    pm_version() { dpkg-query -W -f='${Version}' hypsicare; }
    pm_remove() { apt-get purge -y hypsicare >/tmp/pm.log 2>&1; }
    pm_installed() { dpkg-query -W -f='${Status}' hypsicare 2>/dev/null | grep -q 'install ok installed'; }
    # Container images (Ubuntu's in particular) tell dpkg to skip /usr/share/doc; lift that so the licence and
    # notices files the package ships can be checked like on a normal install.
    pm_prepare() { rm -f /etc/dpkg/dpkg.cfg.d/excludes /etc/dpkg/dpkg.cfg.d/docker-excludes; apt-get update -qq >/tmp/apt-update.log 2>&1; }
    ;;
arch)
    pkgfile() { ls /pkgs/"$1"/hypsicare-"$1"-1-*.pkg.tar.zst | head -1; }
    pm_install() { pacman -U --noconfirm "$@" >/tmp/pm.log 2>&1; }
    pm_extras() { pacman -S --noconfirm --needed vulkan-swrast vulkan-tools desktop-file-utils appstream binutils file libcap tar zstd >/tmp/pm-extras.log 2>&1; }
    pm_files() { pacman -Ql hypsicare | cut -d' ' -f2; }
    pm_version() { pacman -Q hypsicare | cut -d' ' -f2 | sed 's/-[0-9]*$//'; }
    pm_remove() { pacman -Rns --noconfirm hypsicare >/tmp/pm.log 2>&1; }
    pm_installed() { pacman -Q hypsicare >/dev/null 2>&1; }
    # The container image tells pacman not to extract documentation (NoExtract); lift that so the licence
    # and notices files the package ships can be checked.
    pm_prepare() { sed -i '/^NoExtract/d' /etc/pacman.conf; pacman -Sy --noconfirm >/tmp/pm-sync.log 2>&1; }
    ;;
*) echo "unknown family $family" >&2; exit 2 ;;
esac

. /etc/os-release
info environment "$PRETTY_NAME, kernel $(uname -r), $(ldd --version 2>&1 | head -1)"
pm_prepare || info package-db-sync "sync step returned non-zero (continuing)"

# ---- 0. the image is clean --------------------------------------------------------------------------------
left=$(find / -xdev \( -name '*hypsicare*' -o -name 'org.hypsicare*' \) -not -path '/pkgs/*' -not -path '/verify/*' 2>/dev/null)
[ -z "$left" ] && pass clean-image "no hypsicare file before the install" || fail clean-image "$left"

# ---- 1. install the old version ---------------------------------------------------------------------------
pkg_old=$(pkgfile "$old")
if pm_install "$pkg_old"; then pass install "$(basename "$pkg_old") installed with the native package manager"; else
    fail install "$(tail -5 /tmp/pm.log | one_line)"; res abort FAIL "cannot continue without the package"; exit 0; fi
pm_files | sort > /tmp/files-old.txt
info file-count "$(grep -vc '/$' /tmp/files-old.txt) paths in the package database"

# ---- 2. layout, ownership, modes ----------------------------------------------------------------------------
bad=""
for f in /usr/bin/hypsicare /usr/bin/hypsicared /usr/bin/hypsicare-mcp \
    /usr/libexec/hypsicare/hypsicare-helper /usr/libexec/hypsicare/hypsicare-helper-drive-read \
    /usr/libexec/hypsicare/hypsicare-helper-drive-selftest /usr/libexec/hypsicare/hypsicare-helper-dmi-read; do
    [ -f "$f" ] && [ -x "$f" ] || { bad="$bad missing:$f"; continue; }
    st=$(stat -c '%a %U:%G' "$f")
    [ "$st" = "755 root:root" ] || bad="$bad $f=$st"
done
[ -z "$bad" ] && pass binaries-modes "4 binaries and 5 helper names are 0755 root:root" || fail binaries-modes "$bad"
sug=$(special_bits /usr/bin/hypsicare* /usr/libexec/hypsicare) && [ -z "$sug" ] && pass helper-not-setuid "no setuid/setgid/sticky bit anywhere in the package" || fail helper-not-setuid "$sug"
wr=$(find /usr/bin/hypsicare* /usr/libexec/hypsicare /usr/share/polkit-1/actions/org.hypsicare.helper.policy -perm /022 2>/dev/null)
[ -z "$wr" ] && pass not-writable-by-others "no group/world-writable file" || fail not-writable-by-others "$wr"
h=$(stat -c %h /usr/libexec/hypsicare/hypsicare-helper)
info helper-links "hypsicare-helper has $h link(s) (hard links on rpm/arch, copies on deb)"
for f in /usr/share/polkit-1/actions/org.hypsicare.helper.policy /usr/share/applications/org.hypsicare.Hypsicare.desktop \
    /usr/share/metainfo/org.hypsicare.Hypsicare.metainfo.xml /usr/lib/systemd/user/hypsicared.service; do
    st=$(stat -c '%a %U:%G' "$f" 2>/dev/null) || { fail "file:$(basename "$f")" "missing"; continue; }
    [ "$st" = "644 root:root" ] && pass "file:$(basename "$f")" "$st" || fail "file:$(basename "$f")" "$st"
done
miss=""
for s in 16 24 32 48 64 128 256 512; do
    [ -f /usr/share/icons/hicolor/${s}x${s}/apps/org.hypsicare.Hypsicare.png ] || miss="$miss $s"
done
[ -z "$miss" ] && pass icons "hicolor 16..512 installed" || fail icons "missing sizes:$miss"
ls /usr/share/doc/hypsicare/LICENSE >/dev/null 2>&1 || ls /usr/share/doc/hypsicare/copyright >/dev/null 2>&1 \
    && pass licence-doc "licence text in /usr/share/doc/hypsicare" || fail licence-doc "no licence file"
man=/usr/share/man/man1/hypsicared.1.gz
if [ "$(stat -c '%a %U:%G' "$man" 2>/dev/null)" = "644 root:root" ] && zcat "$man" 2>/dev/null | head -n 1 | grep -q '^\.TH HYPSICARED 1'; then
    pass man-page "$man is a 0644 root:root man page for hypsicared(1), the unit's Documentation= target"; else fail man-page "missing or malformed: $man"; fi
[ -f /usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md ] && pass notices-doc "THIRD-PARTY-NOTICES.md installed" || fail notices-doc "missing"
# polkit action paths must name files that exist and are the helper: this is the GUI/policy/package consistency check.
paths=$(grep -o 'exec.path">[^<]*' /usr/share/polkit-1/actions/org.hypsicare.helper.policy | cut -d'>' -f2)
bad=""; for p in $paths; do [ -x "$p" ] || bad="$bad $p"; done
[ -n "$paths" ] && [ -z "$bad" ] && pass polkit-paths "every exec.path in the policy exists ($(echo "$paths" | wc -w) actions)" || fail polkit-paths "missing:$bad"
unit_exec=$(grep '^ExecStart=' /usr/lib/systemd/user/hypsicared.service | cut -d= -f2 | cut -d' ' -f1)
[ -x "$unit_exec" ] && pass unit-exec "ExecStart $unit_exec exists" || fail unit-exec "ExecStart $unit_exec"
if [ -e /usr/lib/systemd/user/default.target.wants/hypsicared.service ] || [ -e /etc/systemd/user/default.target.wants/hypsicared.service ]; then
    fail unit-not-enabled "the user unit is enabled by the package"; else pass unit-not-enabled "no enablement link shipped"; fi

# ---- 3. dependencies -----------------------------------------------------------------------------------------
nf=""; for b in /usr/bin/hypsicare /usr/bin/hypsicared /usr/bin/hypsicare-mcp /usr/libexec/hypsicare/hypsicare-helper; do
    v=$(ldd_verdict "$b"); [ "$v" = ok ] || nf="$nf $b($v)"; done
[ -z "$nf" ] && pass ldd "all linked libraries resolve" || fail ldd "unresolved in:$nf"

# ---- 4. run -------------------------------------------------------------------------------------------------
pm_extras && pass test-tools "installed desktop-file-validate, appstream, software Vulkan" || gap test-tools "could not install extras: $(tail -3 /tmp/pm-extras.log | one_line)"
bins="/usr/bin/hypsicare /usr/bin/hypsicared /usr/bin/hypsicare-mcp /usr/libexec/hypsicare/hypsicare-helper"
floor=$(glibc_floor $bins); have=$(image_glibc)
case $(glibc_verdict "$floor" "$have") in
ok) pass glibc-vs-image "binaries need glibc $floor or newer; this image has $have" ;;
too-new) fail glibc-vs-image "binaries need glibc $floor but this image has only $have" ;;
*) gap glibc-vs-image "could not determine the binaries' glibc floor ('$floor') or the image's ('$have')" ;;
esac
if command -v getcap >/dev/null 2>&1; then
    caps=$(file_caps /usr/bin/hypsicare* /usr/libexec/hypsicare) && [ -z "$caps" ] && pass no-file-capabilities "no file capability on any installed binary" || fail no-file-capabilities "$caps"
else gap no-file-capabilities "getcap not available"; fi
v=$(hypsicare --version 2>&1); [ "$v" = "hypsicare $old" ] && pass gui-version "$v" || fail gui-version "$v"
v=$(hypsicared --version 2>&1); [ "$v" = "hypsicared $old" ] && pass daemon-version "$v" || fail daemon-version "$v"
v=$(hypsicare-mcp --version 2>&1); case $v in "hypsicare-mcp $old "*) pass mcp-version "$v" ;; *) fail mcp-version "$v" ;; esac
v=$(/usr/libexec/hypsicare/hypsicare-helper --version 2>&1); case $v in *"$old"*) pass helper-version "$v" ;; *) fail helper-version "$v" ;; esac

if command -v desktop-file-validate >/dev/null; then
    o=$(desktop-file-validate /usr/share/applications/org.hypsicare.Hypsicare.desktop 2>&1) && pass desktop-file-validate "valid" || fail desktop-file-validate "$o"
else gap desktop-file-validate "tool not available"; fi
if command -v appstreamcli >/dev/null; then
    o=$(appstreamcli validate --no-net /usr/share/metainfo/org.hypsicare.Hypsicare.metainfo.xml 2>&1) && pass appstream-validate "$(echo "$o" | tail -1)" || fail appstream-validate "$(echo "$o" | one_line)"
else gap appstream-validate "appstreamcli not available"; fi

rm -rf "$HYPSICARE_HOME"; mkdir -p "$HYPSICARE_HOME"
out=$(timeout 120 hypsicared --once 2>/tmp/once.err); rc=$?
if [ $rc -eq 0 ]; then
    total=$(echo "$out" | grep -o '"metrics": *[0-9]*' | head -1 | grep -o '[0-9]*$')
    withv=$(echo "$out" | grep -o '"metrics_with_value": *[0-9]*' | head -1 | grep -o '[0-9]*$')
    clean=$(echo "$out" | grep -c '"clean_end": *true')
    [ "$clean" = 1 ] && [ "${total:-0}" -gt 0 ] && pass daemon-once "exit 0, $total metrics declared, $withv with a value, session ended cleanly" || fail daemon-once "exit 0 but output: $(echo "$out" | one_line)"
    if [ "${withv:-0}" -lt "${total:-0}" ]; then pass daemon-unavailable-states "$((total - withv)) metrics reported as unavailable instead of a value"; else
        info daemon-unavailable-states "every declared metric had a value in this container"; fi
else fail daemon-once "exit $rc: $(tail -3 /tmp/once.err | one_line)"; fi

mcp_in='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"verify","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
mo=$(printf '%s\n' "$mcp_in" | timeout 30 hypsicare-mcp stdio 2>/tmp/mcp.err); rc=$?
if [ $rc -eq 0 ] && echo "$mo" | grep -q '"id":1' && echo "$mo" | grep -q '"protocolVersion"' && echo "$mo" | grep -q '"tools":\[' && echo "$mo" | grep -q 'get_sharing_scope'; then
    n=$(echo "$mo" | grep -o '"readOnlyHint"' | wc -l)
    pass mcp-roundtrip "initialize + tools/list over stdio, $n tools with annotations"
else fail mcp-roundtrip "exit $rc: $(echo "$mo" | one_line) $(tail -2 /tmp/mcp.err | one_line)"; fi

co=$(/usr/libexec/hypsicare/hypsicare-helper capabilities 2>&1); rc=$?
if [ $rc -eq 0 ] && echo "$co" | grep -q '"ok":true'; then pass helper-capabilities "exit 0, ok:true"; else fail helper-capabilities "exit $rc: $(echo "$co" | one_line)"; fi
co=$(/usr/libexec/hypsicare/hypsicare-helper-dmi-read capabilities 2>&1)
echo "$co" | grep -q '"installation":"dmi' && pass helper-class-name "hypsicare-helper-dmi-read reports its class" || info helper-class-name "$(echo "$co" | cut -c1-160)"
co=$(/usr/libexec/hypsicare/hypsicare-helper-dmi-read smart-read sda 2>&1); rc=$?
[ $rc -ne 0 ] && pass helper-class-enforced "dmi-read name refuses smart-read (exit $rc)" || fail helper-class-enforced "smart-read ran through the dmi-read name: $(echo "$co" | one_line)"

# GUI headless: needs a software Vulkan adapter; without one this is a gap, never a pass.
shot=/tmp/overview.png; rm -f "$shot"
go=$(timeout 180 hypsicare --demo --home /root/gui-home --screenshot overview "$shot" 1280x720 2>&1); rc=$?
magic=$(head -c 8 "$shot" 2>/dev/null | od -An -tx1 | tr -d ' \n')
png_ok=0; [ "$magic" = 89504e470d0a1a0a ] && png_ok=1
case $(screenshot_verdict "$rc" "$png_ok" "$go") in
PASS) pass gui-screenshot "overview rendered headless, $(wc -c < "$shot") bytes" ;;
GAP) gap gui-screenshot "no software Vulkan adapter in this container: $(echo "$go" | one_line)" ;;
*) fail gui-screenshot "exit $rc (software adapter present: $(has_software_vulkan && echo yes || echo no)): $(echo "$go" | one_line)" ;;
esac

# ---- 5. upgrade ----------------------------------------------------------------------------------------------
rm -rf "$HYPSICARE_HOME"; mkdir -p "$HYPSICARE_HOME"
timeout 120 hypsicared --once >/dev/null 2>/tmp/precreate.err && pass upgrade-precreate "session written under the old version" || fail upgrade-precreate "hypsicared --once failed: $(tail -2 /tmp/precreate.err | one_line)"
echo "user data written under an old install" > "$HYPSICARE_HOME/precreated-note.txt"
snap() { ( cd "$HYPSICARE_HOME" && find . -type f ! -path './runtime/*' | sort | xargs sha256sum | sort ); }
snap > /tmp/data-before.txt
nfiles=$(wc -l < /tmp/data-before.txt)
pkg_new=$(pkgfile "$new")
if pm_install "$pkg_new"; then pass upgrade-install "$(basename "$pkg_new") installed over $old"; else fail upgrade-install "$(tail -5 /tmp/pm.log | one_line)"; fi
v=$(hypsicare --version 2>&1); [ "$v" = "hypsicare $new" ] && pass upgrade-gui-version "$v" || fail upgrade-gui-version "$v"
v=$(hypsicared --version 2>&1); [ "$v" = "hypsicared $new" ] && pass upgrade-daemon-version "$v" || fail upgrade-daemon-version "$v"
v=$(hypsicare-mcp --version 2>&1); case $v in "hypsicare-mcp $new "*) pass upgrade-mcp-version "$v" ;; *) fail upgrade-mcp-version "$v" ;; esac
pv=$(pm_version); case $pv in "$new"*) pass upgrade-db-version "package database says $pv" ;; *) fail upgrade-db-version "package database says $pv" ;; esac
snap > /tmp/data-after.txt
if [ "$(sha256sum < /tmp/data-before.txt)" = "$(sha256sum < /tmp/data-after.txt)" ]; then pass upgrade-user-data "$nfiles data files (runtime/ lock files excluded) byte-identical after the upgrade"; else
    fail upgrade-user-data "$(comm -3 /tmp/data-before.txt /tmp/data-after.txt | head -3 | one_line)"; fi
out=$(timeout 120 hypsicared --once 2>&1); rc=$?
[ $rc -eq 0 ] && pass upgrade-data-readable "new version writes a session next to the old data (exit 0)" || fail upgrade-data-readable "exit $rc: $(echo "$out" | one_line)"
snap > /tmp/data-after2.txt
# every file that existed before must still be there unchanged (new files may be added)
lost=$(comm -23 /tmp/data-before.txt /tmp/data-after2.txt | head -3 | one_line)
[ -z "$lost" ] && pass upgrade-data-preserved "all pre-existing files still present and unchanged after the new version ran" || fail upgrade-data-preserved "$lost"
pm_files | sort > /tmp/files-new.txt
stale=$(comm -23 /tmp/files-old.txt /tmp/files-new.txt | grep -v '/$' | while read -r f; do [ -e "$f" ] && echo "$f"; done)
[ -z "$stale" ] && pass upgrade-no-stale-files "files dropped by the new version are gone" || fail upgrade-no-stale-files "$stale"
sug=$(special_bits /usr/bin/hypsicare* /usr/libexec/hypsicare) && [ -z "$sug" ] && pass upgrade-not-setuid "still no setuid bit" || fail upgrade-not-setuid "$sug"

# ---- 6. removal ----------------------------------------------------------------------------------------------
if pm_remove; then pass remove "package removed"; else fail remove "$(tail -5 /tmp/pm.log | one_line)"; fi
pm_installed && fail remove-db "package still registered" || pass remove-db "package no longer registered"
rem=""; while read -r f; do [ -n "$f" ] && [ "$f" != / ] && { [ -f "$f" ] || [ -L "$f" ]; } && rem="$rem $f"; done < /tmp/files-new.txt
[ -z "$rem" ] && pass remove-files "no file of the package remains" || fail remove-files "$rem"
left=$(find / -xdev \( -name '*hypsicare*' -o -name 'org.hypsicare*' \) -not -path '/pkgs/*' -not -path '/verify/*' -not -path "$HYPSICARE_HOME*" -not -path '/root/gui-home*' -not -path '/tmp/*' 2>/dev/null)
[ -z "$left" ] && pass remove-leftovers "no path named hypsicare remains outside user data" || fail remove-leftovers "$(echo "$left" | one_line)"
snap > /tmp/data-final.txt
lost=$(comm -23 /tmp/data-before.txt /tmp/data-final.txt | head -3 | one_line)
[ -z "$lost" ] && pass remove-user-data "user data under HYPSICARE_HOME survived the removal" || fail remove-user-data "$lost"

# ---- 7. generic tarball ----------------------------------------------------------------------------------------
# Built from the same binaries as the package; installed as root with install.sh, exercised, removed with uninstall.sh.
tb=$(ls /pkgs/"$old"/hypsicare-"$old"-x86_64-linux.tar.zst 2>/dev/null | head -n 1)
if [ -z "$tb" ]; then fail tarball-install "no generic tarball was built for $old"; else
    rm -rf /tmp/tb; mkdir -p /tmp/tb
    if zstd -dc "$tb" | tar -x -C /tmp/tb && sh /tmp/tb/hypsicare-"$old"-x86_64-linux/install.sh >/tmp/tb-install.log 2>&1; then
        pass tarball-install "$(basename "$tb") installed with install.sh as root"
        v=$(hypsicare --version 2>&1); [ "$v" = "hypsicare $old" ] && pass tarball-gui-version "$v" || fail tarball-gui-version "$v"
        h=$(stat -c %h /usr/libexec/hypsicare/hypsicare-helper)
        [ "$h" = 4 ] && pass tarball-helper-links "the helper and its 3 action names are one inode (4 links)" || fail tarball-helper-links "$h link(s)"
        bad=""; for f in /usr/bin/hypsicare /usr/bin/hypsicared /usr/bin/hypsicare-mcp /usr/libexec/hypsicare/hypsicare-helper \
            /usr/libexec/hypsicare/hypsicare-helper-drive-read /usr/libexec/hypsicare/hypsicare-helper-drive-selftest \
            /usr/libexec/hypsicare/hypsicare-helper-dmi-read; do
            [ "$(stat -c '%a %U:%G' "$f" 2>/dev/null)" = "755 root:root" ] || bad="$bad $f"; done
        sug=$(special_bits /usr/bin/hypsicare* /usr/libexec/hypsicare)
        [ -z "$bad" ] && [ -z "$sug" ] && pass tarball-modes "0755 root:root, no special bits" || fail tarball-modes "$bad $sug"
        paths=$(grep -o 'exec.path">[^<]*' /usr/share/polkit-1/actions/org.hypsicare.helper.policy | cut -d'>' -f2)
        bad=""; for p in $paths; do [ -x "$p" ] || bad="$bad $p"; done
        [ -n "$paths" ] && [ -z "$bad" ] && pass tarball-polkit-paths "every exec.path in the policy exists" || fail tarball-polkit-paths "missing:$bad"
        missing=""; while read -r f; do [ -f "/$f" ] || missing="$missing $f"; done < /usr/share/hypsicare/MANIFEST
        [ -z "$missing" ] && pass tarball-manifest "every MANIFEST entry is installed" || fail tarball-manifest "$missing"
        if sh /tmp/tb/hypsicare-"$old"-x86_64-linux/uninstall.sh >/tmp/tb-uninstall.log 2>&1; then
            rem=""; while read -r f; do [ -e "/$f" ] && rem="$rem $f"; done < /tmp/tb/hypsicare-"$old"-x86_64-linux/MANIFEST
            left=$(find / -xdev \( -name '*hypsicare*' -o -name 'org.hypsicare*' \) -not -path '/pkgs/*' -not -path '/verify/*' -not -path "$HYPSICARE_HOME*" -not -path '/root/gui-home*' -not -path '/tmp/*' 2>/dev/null)
            [ -z "$rem" ] && [ -z "$left" ] && pass tarball-uninstall "uninstall.sh removed every file and directory it installed" || fail tarball-uninstall "$rem $(echo "$left" | one_line)"
        else fail tarball-uninstall "$(tail -3 /tmp/tb-uninstall.log | one_line)"; fi
    else fail tarball-install "$(tail -3 /tmp/tb-install.log | one_line)"; fi
fi
echo "RESULT|end|INFO|complete"
