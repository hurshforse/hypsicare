# Hypsicare RPM spec. Builds from the source tarball (git archive of a tagged tree plus this packaging/
# directory). The crates are fetched by cargo; for an offline or distribution build point CARGO_HOME at a
# directory whose config.toml replaces crates-io with a `cargo vendor` tree.
#
#   rpmbuild -ba --define "hyp_version 0.1.0" packaging/hypsicare.spec
#
# Build with a toolchain that is not the distribution's (the crate needs rust >= 1.98): add
# `--without distro_rust` and put that toolchain's bin directory on PATH.
%bcond_without distro_rust

%{!?hyp_version:%global hyp_version 0.1.0}
# The binaries are stripped by the dist profile; there is nothing for debuginfo to extract.
%global debug_package %{nil}
%global __strip /bin/true

Name:           hypsicare
Version:        %{hyp_version}
Release:        1%{?dist}
Summary:        Diagnostics and stability suite for Linux
License:        GPL-3.0-or-later
URL:            https://github.com/hurshforse/hypsicare
Source0:        hypsicare-%{version}.tar.zst

ExclusiveArch:  x86_64 aarch64
BuildRequires:  gcc
BuildRequires:  pkgconf-pkg-config
BuildRequires:  zstd
%if %{with distro_rust}
BuildRequires:  cargo >= 1.98
BuildRequires:  rust >= 1.98
%endif
BuildRequires:  desktop-file-utils
BuildRequires:  libappstream-glib

Requires:       vulkan-loader
Recommends:     mesa-vulkan-drivers
Recommends:     libxkbcommon
Recommends:     libxkbcommon-x11
Recommends:     libwayland-client
Recommends:     libwayland-egl
Recommends:     libglvnd-egl
Recommends:     libX11
Recommends:     libX11-xcb
Recommends:     libXcursor
Recommends:     libXi
Recommends:     polkit
Recommends:     smartmontools
Recommends:     nvme-cli
Recommends:     iw
Recommends:     dmidecode
Suggests:       fwupd

%description
Hypsicare records what a machine is doing, finds out why it misbehaves and tests whether it is stable:
a live monitor, hardware and driver inventory, drive and network health, stress and GPU benchmark tests,
a background recorder (hypsicared), and an MCP server (hypsicare-mcp) for AI assistants. Data that cannot be
read is shown as missing, never as a zero or a pass. Administrator actions go through polkit via
a small helper in /usr/libexec/hypsicare.

%prep
%autosetup -n hypsicare-%{version}

%build
sh packaging/build-release.sh "$PWD"

%install
T=${CARGO_TARGET_DIR:-$PWD/target}
sh packaging/install-files.sh %{buildroot} "$T/dist" "$PWD"

%check
desktop-file-validate %{buildroot}/usr/share/applications/org.hypsicare.Hypsicare.desktop
appstream-util validate-relax --nonet %{buildroot}/usr/share/metainfo/org.hypsicare.Hypsicare.metainfo.xml
%{buildroot}/usr/bin/hypsicare --version

%files
%license /usr/share/doc/hypsicare/LICENSE
# %license, not %doc: container images set tsflags=nodocs, and the notices are a licence obligation.
%license /usr/share/doc/hypsicare/THIRD-PARTY-NOTICES.md
/usr/bin/hypsicare
/usr/bin/hypsicared
/usr/bin/hypsicare-mcp
%dir /usr/libexec/hypsicare
%attr(0755,root,root) /usr/libexec/hypsicare/hypsicare-helper
%attr(0755,root,root) /usr/libexec/hypsicare/hypsicare-helper-drive-read
%attr(0755,root,root) /usr/libexec/hypsicare/hypsicare-helper-drive-selftest
%attr(0755,root,root) /usr/libexec/hypsicare/hypsicare-helper-dmi-read
/usr/share/polkit-1/actions/org.hypsicare.helper.policy
/usr/share/applications/org.hypsicare.Hypsicare.desktop
/usr/share/metainfo/org.hypsicare.Hypsicare.metainfo.xml
/usr/share/icons/hicolor/*/apps/org.hypsicare.Hypsicare.png
/usr/lib/systemd/user/hypsicared.service
/usr/share/man/man1/hypsicared.1.gz
%dir /usr/share/doc/hypsicare

%changelog
* Sun Dec 20 2026 The Hypsicare contributors <noreply@example.invalid> - 0.1.0-1
- Initial package.
