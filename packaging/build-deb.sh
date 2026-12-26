#!/usr/bin/env bash
# Build the engine's Debian package:
#
#   packaging/build-deb.sh OUTDIR                   the commit that's checked out
#   packaging/build-deb.sh --binary FILE OUTDIR     a program that's built already
#
# Needs only dpkg-deb, which Arch has too. The version is made as build.sh makes
# it, and MANIFEST_REV and MANIFEST_PKGVER mean the same.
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

# The C library it was built with has to be there: the newest function it uses
# says how new. The name of the package that has it is Debian's.
glibc="$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -n1)"

root="$(mktemp -d)"
trap 'rm -rf "${root:?}"' EXIT
chmod 755 "$root"
install -Dm755 "$bin" "$root/usr/bin/manifest"
install -Dm644 -t "$root/etc/apt/apt.conf.d" "$src"/data/apt/*
install -Dm644 -t "$root/usr/share/manifest-os/plugins" "$src"/plugins/*.json
install -Dm644 -t "$root/usr/share/polkit-1/actions" "$src"/data/polkit/*.policy
mkdir "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: manifest
Version: $pkgver-1
Architecture: amd64
Maintainer: thanthal <https://github.com/thanthal1/manifest>
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Depends: libc6 (>= ${glibc#GLIBC_}), libgcc-s1, git, sudo, curl
Suggests: flatpak
Section: admin
Priority: optional
Homepage: https://github.com/thanthal1/manifest
Description: Declare a complete Linux system in one file
 Reads a manifest.json that says what a system is, and makes it so with one
 command: packages, desktop, users, services, settings and files.
CONTROL
# Someone's own changes to it stay.
(cd "$root" && find etc -type f -printf '/%p\n') > "$root/DEBIAN/conffiles"
# What data/alpm-hooks has a hook for: the files it wrote are the new program's.
cat > "$root/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
if [ "$1" = configure ] && [ -n "$2" ]; then
    /usr/bin/manifest __refresh-integration || true
fi
POSTINST
chmod 755 "$root/DEBIAN/postinst"
file="$out/manifest_$pkgver-1_amd64.deb"
dpkg-deb --root-owner-group -Zxz --build "$root" "$file" >&2
echo "$file"
