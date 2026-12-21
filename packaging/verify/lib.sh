#!/bin/sh
# Classifiers used by install-test.sh, kept apart so cargo xtask can test them with stub tools on PATH.
# Each function prints a verdict word (and detail) on stdout.

# version_ge A B: success when version A is the same as or newer than B (dotted numbers, version sort).
version_ge() { [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1)" = "$2" ]; }

# glibc_floor FILE...: the newest GLIBC_x.y symbol version the files reference (empty when none or no objdump).
glibc_floor() {
    for f in "$@"; do objdump -T "$f" 2>/dev/null; done | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -Vu | tail -n 1
}

# image_glibc: the glibc version of this system.
image_glibc() { ldd --version 2>&1 | head -n 1 | grep -o '[0-9][0-9]*\.[0-9][0-9]*$'; }

# glibc_verdict FLOOR IMAGE: ok, too-new or unknown.
glibc_verdict() {
    if [ -z "$1" ] || [ -z "$2" ]; then echo unknown
    elif version_ge "$2" "$1"; then echo ok
    else echo too-new; fi
}

# has_software_vulkan: success when vulkaninfo lists a CPU (llvmpipe/lavapipe) adapter.
has_software_vulkan() {
    command -v vulkaninfo >/dev/null 2>&1 &&
        vulkaninfo --summary 2>/dev/null | grep -qi 'llvmpipe\|lavapipe\|PHYSICAL_DEVICE_TYPE_CPU'
}

# screenshot_verdict RC PNG_OK OUTPUT: PASS, GAP or FAIL for the headless screenshot.
# A failed screenshot is an environment GAP only when this system has no software Vulkan adapter AND the
# failure is the missing adapter. With a software adapter present, any failure is a FAIL.
screenshot_verdict() {
    rc=$1; png_ok=$2; text=$3
    if [ "$rc" = 0 ] && [ "$png_ok" = 1 ]; then echo PASS
    elif has_software_vulkan; then echo FAIL
    elif printf '%s' "$text" | grep -qi 'no software\|no suitable\|adapter'; then echo GAP
    else echo FAIL; fi
}

# ldd_verdict FILE: ok, not-found (a library does not resolve) or ldd-failed (ldd itself failed).
ldd_verdict() {
    out=$(ldd "$1" 2>&1); rc=$?
    if [ "$rc" -ne 0 ]; then echo "ldd-failed:$rc"
    elif printf '%s\n' "$out" | grep -q 'not found'; then echo not-found
    else echo ok; fi
}

# special_bits PATH...: prints files with setuid/setgid/sticky bits; fails (and prints the error) when find fails.
special_bits() {
    out=$(find "$@" -perm /7000 2>&1); rc=$?
    printf '%s' "$out"
    return "$rc"
}

# file_caps PATH...: prints files that carry file capabilities (recursive); fails when getcap fails.
file_caps() {
    out=$(getcap -r "$@" 2>&1); rc=$?
    printf '%s' "$out"
    return "$rc"
}
