#!/usr/bin/env bash
# Tries what `release.sh` made, on the kind of computer it is for: the layer's own tests, and whole
# made-up houses on the two programs out of the archive. It changes and publishes nothing.
#
#   casa/try-archive.sh [folder]     where release.sh wrote; otherwise casa/target/dist
#
# A Mac builds for both kinds of Mac and runs only its own. So the archive for the other kind is tried
# where it runs, and the last line here is that archive's SHA-256: may-publish.sh asks for it when no
# machine of GitHub's has tried the archive.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
this_computer="$(rustc -vV | sed -n 's/^host: //p')"
in="$(cd "${1:-$here/target/dist}" && pwd)"
cd "$here"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' ../Cargo.toml | head -1)"
archive="$in/casa-engine-$version-$this_computer.tar.gz"
sums() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

[ -f "$archive" ] || { echo "There is no archive for this computer ($this_computer) in $in." >&2; exit 1; }
# The tests are those of the commit that the archive was built from, or they say nothing about it.
commit="$(git rev-parse HEAD)"
built_from="$(cut -d' ' -f1 "$in/RELEASE-INFO")"
loose="$(git status --porcelain -- .)"
[ "$built_from" = "$commit" ] && [ -z "$loose" ] ||
  { printf 'The archive is of %s. This folder is at %s%s.\n' "$built_from" "$commit" "${loose:+, with changes}" >&2; exit 1; }

cargo test --locked

work="$(mktemp -d)"
trap 'rm -f "$work/wg" "$work/casa-wg" "$work/LICENSE"; rmdir "$work"' EXIT
tar -xzf "$archive" -C "$work" --strip-components 1
[ "$("$work/wg" --version) $("$work/casa-wg" --version)" = "wg $version casa-wg $version" ]
PATH="$work:$PATH" CASA_WG_BIN="$work/casa-wg" python3 -m unittest discover e2e -v

echo "Tried on $this_computer, and it holds: $(basename "$archive"), of $commit, with the SHA-256"
sums "$archive" | cut -d' ' -f1
