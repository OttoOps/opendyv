#!/usr/bin/env bash
set -euo pipefail

binary=$(realpath "${BIN:?}")
version=${VERSION:?}
native_version=${version%%+*}
native_version=${native_version/-/\~}
native_version=${native_version//-/.}
mkdir -p dist
dist=$(realpath dist)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
install -Dm755 "$binary" "$work/stage/usr/bin/opendyv"
install -Dm644 LICENSE "$work/stage/usr/share/doc/opendyv/copyright"
install -m644 NOTICE "$work/stage/usr/share/doc/opendyv/"

build_deb() (
  set -euo pipefail
  local dir="$work/deb"
  mkdir -p "$dir/debian" "$dir/root/DEBIAN"
  cp -a "$work/stage/usr" "$dir/root/"
  cd "$dir"
  cat > debian/control <<CONTROL
Source: opendyv
Maintainer: OttoOps <OttoOps@users.noreply.github.com>

Package: opendyv
Architecture: amd64
Description: Native desktop client for OpenAI Skydive
CONTROL
  local depends
  depends=$(dpkg-shlibdeps -O root/usr/bin/opendyv)
  cat > root/DEBIAN/control <<CONTROL
Package: opendyv
Version: $native_version-1
Architecture: amd64
Maintainer: OttoOps <OttoOps@users.noreply.github.com>
Homepage: https://github.com/OttoOps/opendyv
Depends: ${depends#shlibs:Depends=}
Description: Native desktop client for OpenAI Skydive
CONTROL
  local deb="$dist/opendyv_${version}-1_amd64.deb"
  dpkg-deb --root-owner-group --build root "$deb"
  dpkg-deb -x "$deb" deb-check
  cmp "$binary" deb-check/usr/bin/opendyv
  test "$(deb-check/usr/bin/opendyv --version)" = "opendyv $version"
  dpkg-deb -f "$deb" Depends | grep -w libc6
)

build_rpm() (
  set -euo pipefail
  local dir="$work/rpm"
  mkdir -p "$dir"
  cd "$dir"
  cat > opendyv.spec <<SPEC
%global __os_install_post %{nil}
%global _build_id_links none
%define _binary_payload w2T0.xzdio
Name: opendyv
Version: $native_version
Release: 1
Summary: Native desktop client for OpenAI Skydive
License: Apache-2.0
URL: https://github.com/OttoOps/opendyv

%description
Native desktop client for OpenAI Skydive on Wayland and X11.

%install
mkdir -p "%{buildroot}"
cp -a "$work/stage/usr" "%{buildroot}/"

%files
/usr/bin/opendyv
%license /usr/share/doc/opendyv/copyright
%doc /usr/share/doc/opendyv/NOTICE
SPEC
  rpmbuild --define "_topdir $dir" -bb opendyv.spec
  local rpm="$dist/opendyv-$version-1.x86_64.rpm"
  cp "RPMS/x86_64/opendyv-$native_version-1.x86_64.rpm" "$rpm"
  mkdir rpm-check
  cd rpm-check
  rpm2cpio "$rpm" | cpio -id
  cmp "$binary" usr/bin/opendyv
  rpm -qpR "$rpm" | grep -F 'libc.so.6()(64bit)'
)

build_deb &
deb_pid=$!
build_rpm &
rpm_pid=$!

status=0
wait "$deb_pid" || status=1
wait "$rpm_pid" || status=1
exit "$status"
