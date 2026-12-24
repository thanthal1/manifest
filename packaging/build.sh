#!/usr/bin/env bash
# Build the engine's pacman package.
#
#   packaging/build.sh OUTDIR                   the commit that's checked out
#   packaging/build.sh --binary FILE OUTDIR     a program that's built already
#
# Its version is the crate's plus how many commits led here, so a later commit
# is always an update. MANIFEST_REV names another commit to take it from, for a
# program built from that one; MANIFEST_PKGVER sets it outright.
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

# makepkg refuses root, and git doesn't trust someone else's folder.
as_owner() {
    if [[ $EUID == 0 ]]; then runuser -u "$(stat -c %U "$src")" -- "$@"; else "$@"; fi
}

if [[ -z $bin ]]; then
    if [[ -n "$(as_owner git -C "$src" status --porcelain)" ]]; then
        echo "there are uncommitted changes: a package is always of a commit" >&2
        exit 1
    fi
    (cd "$src" && as_owner cargo build --release --locked)
    bin="$(cd "$src" && as_owner cargo metadata --no-deps --format-version 1 | grep -o '"target_directory":"[^"]*' | cut -d'"' -f4)/release/manifest"
fi
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -n1)"
pkgver="${MANIFEST_PKGVER:-$version.r$(as_owner git -C "$src" rev-list --count "$rev").g$(as_owner git -C "$src" rev-parse --short=7 "$rev")}"

work="$(as_owner mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT
as_owner cp "$src/packaging/PKGBUILD" "$work/"
# The loader for Secure Boot, so that an install doesn't need to download it. The
# engine knows which files, and checks them. Kept for the next build.
shim="${XDG_CACHE_HOME:-$(as_owner sh -c 'echo ~')/.cache}/manifest-shim"
as_owner "$bin" secure-boot fetch "$shim" >&2
# PACMAN=true: makepkg asks it what's installed, to list all of this computer's
# packages in the one it makes, which is for anyone to download.
(cd "$work" && as_owner env PACMAN=true MANIFEST_SRC="$src" MANIFEST_BIN="$bin" MANIFEST_SHIM="$shim" MANIFEST_PKGVER="$pkgver" PKGEXT=.pkg.tar.zst \
    PKGDEST="$work" SRCDEST="$work" BUILDDIR="$work" makepkg --nodeps --force) >&2
install -m644 -t "$out" "$work"/*.pkg.tar.zst
echo "$out/manifest-$pkgver-1-x86_64.pkg.tar.zst"
