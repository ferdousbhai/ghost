#!/usr/bin/env bash
# Add the macOS app to a published Ghost release: ghost-macos-arm64.tar.gz, as
# the Native packages workflow built it from the release's own commit, the
# Homebrew cask that pins it, and SHA256SUMS naming both. Until this has run,
# install.sh finds no Mac app in the release. publish.sh runs it last.
#
#   packaging/release/attach-macos.sh <version>
set -euo pipefail

version="${1:?usage: attach-macos.sh <version>}"
root="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)"
repository=ferdousbhai/ghost
tag="v$version"
archive=ghost-macos-arm64.tar.gz
commit="$(git -C "$root" rev-parse "$tag^{commit}")"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

run=""
for _ in {1..24}; do
  run="$(gh run list --repo "$repository" --workflow packages.yml --commit "$commit" --event push --json databaseId --jq '.[0].databaseId // empty')"
  [[ -z $run ]] || break
  sleep 5
done
[[ -n $run ]] || { printf 'no Native packages run for %s\n' "$commit" >&2; exit 1; }
printf 'waiting for the macOS build of %s (run %s)\n' "$tag" "$run"
gh run watch "$run" --repo "$repository" --exit-status --interval 20 >/dev/null

gh run download "$run" --repo "$repository" --name ghost-macos-arm64 --dir "$work/built"
(cd -- "$work/built" && sha256sum --check --strict SHA256SUMS)
mac_sha="$(sha256sum "$work/built/$archive" | cut -d' ' -f1)"

git -C "$root" show "$tag:packages/mac/contrib/homebrew/ghost.rb" \
  | sed -E "s/^  version \"[^\"]*\"$/  version \"$version\"/; s/^  sha256 \"[^\"]*\"$/  sha256 \"$mac_sha\"/" > "$work/ghost.rb"
if ! grep -qF "version \"$version\"" "$work/ghost.rb" || ! grep -qF "sha256 \"$mac_sha\"" "$work/ghost.rb"; then
  printf 'could not fill in the Homebrew cask\n' >&2
  exit 1
fi

gh release download "$tag" --repo "$repository" --pattern SHA256SUMS --dir "$work"
cp -- "$work/built/$archive" "$work/"
grep -vE "  ($archive|ghost\.rb)$" "$work/SHA256SUMS" > "$work/sums"
(cd -- "$work" && sha256sum -- "$archive" ghost.rb >> sums && mv sums SHA256SUMS)

# The checksums go last: they never name a file that is not there yet.
gh release upload "$tag" --repo "$repository" --clobber -- "$work/$archive" "$work/ghost.rb"
gh release upload "$tag" --repo "$repository" --clobber -- "$work/SHA256SUMS"
printf 'attached the macOS app to %s\n' "$tag"
