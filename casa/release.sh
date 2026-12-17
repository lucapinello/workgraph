#!/usr/bin/env bash
# Makes what `casa install-wg` downloads: one archive with WG, exactly as its author released it, and
# casa-wg, built from this commit. It publishes nothing.
#
#   casa/release.sh [target] [folder]     otherwise for this computer, into casa/target/dist
#
# SHA256SUMS is what the installer checks an archive against. RELEASE-INFO begins with the commit, so
# that anybody can see whether the published engine lacks something.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
this_computer="$(rustc -vV | sed -n 's/^host: //p')"
target="${1:-$this_computer}"
out="${2:-$here/target/dist}"; mkdir -p "$out"; out="$(cd "$out" && pwd)"
cd "$here"
commit="$(git rev-parse HEAD)"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' ../Cargo.toml | head -1)"
wg="wg-v$version-$target"
name="casa-engine-$version-$target"
wg_home="https://github.com/graphwork/wg"
official="$wg_home/releases/download/v$version"
sums() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

# A release is a commit that others can look up, and that leaves WG's own code alone.
git rev-parse -q --verify "v$version^{commit}" >/dev/null ||
  git fetch -q --no-tags "$wg_home" "refs/tags/v$version:refs/tags/v$version"
loose="$(git status --porcelain -- . && git diff --stat "v$version" HEAD -- .. ':!.' ':!../.github/workflows/casa-engine.yml')"
[ -z "$loose" ] || { printf 'This is not a commit on top of an untouched WG %s:\n%s\n' "$version" "$loose" >&2; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 3 -O --output-dir "$work" "$official/$wg.tar.gz"
curl -fsSL --retry 3 "$official/SHA256SUMS" | grep "  $wg.tar.gz\$" > "$work/official"
(cd "$work" && sums -c official && tar -xzf "$wg.tar.gz")

cargo build --release --locked --target "$target"
mkdir "$work/$name"
cp "$work/$wg/wg" "target/$target/release/casa-wg" ../LICENSE "$work/$name/"
if [ "$target" = "$this_computer" ]; then
  [ "$("$work/$name/wg" --version) $("$work/$name/casa-wg" --version)" = "wg $version casa-wg $version" ]
fi

# Without this a Mac adds files of its own to the archive.
export COPYFILE_DISABLE=1
tar -C "$work" -czf "$out/$name.tar.gz" "$name"
cd "$out"
sums casa-engine-*.tar.gz > SHA256SUMS
echo "$commit casa-engine $version" > RELEASE-INFO
cat SHA256SUMS RELEASE-INFO
