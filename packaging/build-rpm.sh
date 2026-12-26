#!/usr/bin/env bash
# Build the engine's package for Fedora and openSUSE:
#
#   packaging/build-rpm.sh OUTDIR                   the commit that's checked out
#   packaging/build-rpm.sh --binary FILE OUTDIR     a program that's built already
#
# Needs only rpmbuild, which Arch has too (rpm-tools). The version is made as
# build.sh makes it, and MANIFEST_REV and MANIFEST_PKGVER mean the same.
set -euo pipefail
src="$(cd "$(dirname "$0")/.." && pwd)"
rev="${MANIFEST_REV:-HEAD}"
bin=
if [[ ${1:-} == --binary ]]; then
    bin="$(realpath "$2")"
    shift 2
fi
[[ $# == 1 ]] || { sed -n '4,5p' "$0" | sed 's/^# *//' >&2; exit 2; }
mkdir -p "$1"
out="$(cd "$1" && pwd)"

as_owner() {
    if [[ $EUID == 0 ]]; then runuser -u "$(stat -c %U "$src")" -- "$@"; else "$@"; fi
}

if [[ -z $bin ]]; then
    if [[ -n "$(as_owner git -C "$src" status --porcelain)" ]]; then
        echo "there are uncommitted changes: a package is always of a commit" >&2
        exit 1
    fi
    (cd "$src" && as_owner cargo build --release --locked) >&2
    bin="$(cd "$src" && as_owner cargo metadata --no-deps --format-version 1 | grep -o '"target_directory":"[^"]*' | cut -d'"' -f4)/release/manifest"
fi
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -n1)"
pkgver="${MANIFEST_PKGVER:-$version.r$(as_owner git -C "$src" rev-list --count "$rev").g$(as_owner git -C "$src" rev-parse --short=7 "$rev")}"
# The newest function of the C library it uses says how new that has to be.
glibc="$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -n1)"

top="$(mktemp -d)"
trap 'rm -rf "${top:?}"' EXIT
root="$top/files"
install -Dm755 "$bin" "$root/usr/bin/manifest"
install -Dm644 -t "$root/etc/dnf/libdnf5-plugins/actions.d" "$src"/data/dnf/*
install -Dm644 -t "$root/usr/share/manifest-os/plugins" "$src"/plugins/*.json
install -Dm644 -t "$root/usr/share/polkit-1/actions" "$src"/data/polkit/*.policy
cat > "$top/manifest.spec" <<SPEC
Name: manifest
Version: $pkgver
Release: 1
Summary: Declare a complete Linux system in one file
License: MIT
URL: https://github.com/thanthal1/manifest
AutoReqProv: no
Requires: libc.so.6($glibc)(64bit), libgcc_s.so.1()(64bit), git-core, sudo, curl, (libdnf5-plugin-actions if dnf5)

%description
Reads a manifest.json that says what a system is, and makes it so with one
command: packages, desktop, users, services, settings and files.

%install
cp -a "$root/." "%{buildroot}/"

# What data/alpm-hooks has a hook for: the files it wrote are the new program's.
%post
[ "\$1" -lt 2 ] || /usr/bin/manifest __refresh-integration || :

%files
%defattr(-,root,root)
/usr/bin/manifest
%config(noreplace) /etc/dnf/libdnf5-plugins/actions.d/*
/usr/share/manifest-os
/usr/share/polkit-1/actions/*
SPEC
rpmbuild -bb --target x86_64 --define "_topdir $top/build" --define "_rpmdir $top/out" --define "_build_id_links none" \
    --define "debug_package %{nil}" --define "__strip /bin/true" --define "_binary_payload w3.zstdio" "$top/manifest.spec" >&2
file="$(basename "$top"/out/x86_64/manifest-*.rpm)"
mv "$top/out/x86_64/$file" "$out/$file"
echo "$out/$file"
