#!/usr/bin/env bash
# Make a signed pacman repository, called [manifest], out of the packages in a
# folder:
#
#   packaging/repo.sh KEY DIR
#
# KEY is the signing key's fingerprint, in this computer's gpg (or GNUPGHOME).
# pacman checks every package against its public half, so whoever serves the
# files can't change them. The private half never leaves gpg.
set -euo pipefail
[[ $# == 2 ]] || { echo "usage: packaging/repo.sh KEY DIR" >&2; exit 2; }
key="$1"
cd "$2"
gpg --list-secret-keys "$key" >/dev/null 2>&1 || { echo "this computer doesn't have the private key $key" >&2; exit 1; }
shopt -s nullglob
packages=(*.pkg.tar.zst)
((${#packages[@]})) || { echo "no packages in $2" >&2; exit 1; }
for p in "${packages[@]}"; do
    [[ -f $p.sig ]] && gpg --verify "$p.sig" "$p" 2>/dev/null && continue
    gpg --batch --yes --local-user "$key" --output "$p.sig" --detach-sign "$p"
done
# Systems set up before 0.1.0.r316 check the list's signature. Leaving it out
# wouldn't help them: pacman keeps the last one, and refuses every later list.
repo-add --quiet --sign --key "$key" manifest.db.tar.gz "${packages[@]}"
# Files where repo-add makes links: a GitHub release has no links.
for f in db files; do
    for sig in "" .sig; do
        cp --remove-destination "$(readlink -f "manifest.$f$sig")" "manifest.$f$sig"
    done
done
echo "ready in $PWD"
