#!/usr/bin/env bash
# Put a folder that packaging/repo.sh made on GitHub, where systems update from:
#
#   packaging/publish.sh DIR
#
# It's one release with a fixed tag, so the address never changes:
# https://github.com/thanthal1/manifest/releases/download/repo
set -euo pipefail
[[ $# == 1 ]] || { echo "usage: packaging/publish.sh DIR" >&2; exit 2; }
here="$(cd "$(dirname "$0")" && pwd)"
repo=thanthal1/manifest tag=repo
cd "$1"
shopt -s nullglob
packages=(*.pkg.tar.zst)
((${#packages[@]})) || { echo "no packages in $1" >&2; exit 1; }

# Everything has to be signed with the key installed systems trust, or their
# updates stop. Checked with only that key, as they will.
home="$(mktemp -d)"
trap 'rm -rf "${home:?}"' EXIT
gpg --homedir "$home" --batch --quiet --import "$here/key.asc"
for f in "${packages[@]}" manifest.db manifest.files; do
    gpg --homedir "$home" --batch --verify "$f.sig" "$f" 2>/dev/null ||
        { echo "$f isn't signed with packaging/key.asc: run packaging/repo.sh again" >&2; exit 1; }
done

gh release view "$tag" --repo "$repo" >/dev/null 2>&1 ||
    gh release create "$tag" --repo "$repo" --latest=false --title "Package repository" \
        --notes "The pacman repository Manifest OS updates its engine from. Its packages are signed with [packaging/key.asc](https://github.com/$repo/blob/main/packaging/key.asc)."
# The list last: until it's there, nobody asks for the new package.
for p in "${packages[@]}"; do
    gh release upload "$tag" --repo "$repo" --clobber "$p" "$p.sig"
done
gh release upload "$tag" --repo "$repo" --clobber manifest.{db,files}{,.sig}
echo "published ${packages[*]}"
