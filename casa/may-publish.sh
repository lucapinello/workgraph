#!/usr/bin/env bash
# Says whether what one run of the workflow `casa-engine` built may go where the houses download it:
# the four archives, of the commit this folder is at, each tried on its own kind of computer. It writes
# the SHA256SUMS of the four into the folder, and publishes nothing.
#
#   casa/may-publish.sh <run> <folder> [tried]
#
# <folder> holds what that run kept. Three kinds of computer build their own archive and keep it only
# after try-archive.sh held on it. The one for a Mac with Apple silicon is built on a Mac with Intel,
# which cannot run it. GitHub tries it when it has such a Mac. When it has none, [tried] is the last
# line that try-archive.sh said on one of ours.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
run="${1:-}"
in="$(cd "${2:?the folder with what that run built}" && pwd)"
tried="${3:-}"
commit="$(git -C "$here" rev-parse HEAD)"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -1)"
kinds="aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu"
no() { echo "::error::$*"; exit 1; }
sums() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

[[ "$run" =~ ^[0-9]+$ ]] || no "A run has a number. Start one with nothing filled in, and name it here."
of="$(gh api "repos/{owner}/{repo}/actions/runs/$run" --jq '"\(.path) \(.head_sha)"')"
[ "$of" = ".github/workflows/casa-engine.yml $commit" ] ||
  no "Run $run did not build this commit ($commit) with this workflow."

cd "$in"
[ "$(cut -d' ' -f1 RELEASE-INFO)" = "$commit" ] || no "RELEASE-INFO names another commit than $commit."
for kind in $kinds; do
  [ -f "casa-engine-$version-$kind.tar.gz" ] ||
    no "Run $run kept no archive for $kind: it did not build it, or it did not hold there."
done
sums casa-engine-*.tar.gz > SHA256SUMS
cat SHA256SUMS RELEASE-INFO
[ "$(wc -l < SHA256SUMS)" -eq 4 ] || no "Four archives belong together, and here are more."

mac="casa-engine-$version-aarch64-apple-darwin.tar.gz"
print="$(sums "$mac" | cut -d' ' -f1)"
[ -z "$tried" ] || [ "$tried" = "$print" ] ||
  no "What was tried on a Mac of ours is another archive. $mac has the SHA-256 $print."
there="$(gh api "repos/{owner}/{repo}/actions/runs/$run/jobs?per_page=100" \
  --jq '.jobs[] | select(.name == "on-apple-silicon") | "\(.status) \(.conclusion)"')"
case "$there" in
  "completed success") by="GitHub, on a Mac of its own" ;;
  "completed failure") no "$mac did not hold on GitHub's Mac with Apple silicon. Run $run says where." ;;
  "completed "*)
    [ -n "$tried" ] || no "GitHub had no Mac with Apple silicon for run $run, so nobody has tried $mac." \
      "On such a Mac: gh run download $run -n aarch64-apple-darwin -D <folder>, then" \
      "casa/try-archive.sh <folder>, and start this again with its last line as 'tried'."
    by="us, on a Mac of ours" ;;
  *) no "GitHub's Mac with Apple silicon has not ended its try of run $run. Wait for it." ;;
esac
echo "May be published: the four archives of $commit. The one for Apple silicon was tried by $by."
