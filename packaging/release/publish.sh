#!/usr/bin/env bash
# Cut a Ghost release from this machine: build the source archive,
# verify it, tag the commit, and publish a GitHub release on
# ferdousbhai/ghost. Omarchy's
# package repository builds the `ghost` package from that release: its
# sync-upstream workflow follows the tags and rewrites the recipe's pkgver and
# checksums on its own.
#
#   packaging/release/publish.sh <version> [--dry-run]
#
# If the root Cargo.toml does not say <version> yet, it bumps it, commits
# `release: <version>` and pushes (the pre-push hook runs the gate).
#
# --dry-run bumps the version if needed, then builds, verifies and builds the
# packages from the committed tree and stops before the push, tag and release.
set -euo pipefail

usage='publish.sh <version> [--dry-run]'
version="${1:?usage: $usage}"
dry_run=0
# Anything but exactly --dry-run is refused: a typo must not publish.
case "$#:${2-}" in
  1:) ;;
  2:--dry-run) dry_run=1 ;;
  *) printf 'usage: %s\n' "$usage" >&2; exit 1 ;;
esac

script_root="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
source_root="$(realpath -e -- "$script_root/../..")"
repository=ferdousbhai/ghost
out="$script_root/out"
tag="v$version"

cd -- "$source_root"
[[ "$(git rev-parse --abbrev-ref HEAD)" == main ]] || {
  printf 'release from main, not %s\n' "$(git rev-parse --abbrev-ref HEAD)" >&2
  exit 1
}
[[ -z "$(git status --porcelain)" ]] || {
  printf 'the tree is dirty; commit or drop the changes first\n' >&2
  exit 1
}
if (( ! dry_run )) && git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  printf 'tag %s already exists\n' "$tag" >&2
  exit 1
fi
# Before anything is committed or pushed: a release ends in `gh release`, and
# docs/getting-started.md must pin a release whose install.sh matches this tree's.
(( dry_run )) || gh auth status >/dev/null
pinned=$(sed -n 's|^curl -fsSLO https://github.com/.*/releases/download/v\([0-9.]*\)/install.sh$|\1|p' "$source_root/docs/getting-started.md" | sort -u)
installer_sha=$(sha256sum "$source_root/packaging/release/install.sh" | cut -d' ' -f1)
if [[ $pinned != "$version" ]]; then
  if [[ ! $pinned =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
    || ! git -C "$source_root" show "v$pinned:packaging/release/install.sh" 2>/dev/null | cmp -s - "$source_root/packaging/release/install.sh"; then
    echo "docs/getting-started.md installs from v${pinned:-?}, whose install.sh is not this release's. Point it at v$version (and its SHA-256) first." >&2
    exit 1
  fi
fi
grep -qF "echo \"$installer_sha  install.sh\" | sha256sum -c && bash install.sh" "$source_root/docs/getting-started.md" \
  || { echo "docs/getting-started.md does not check install.sh against this release's SHA-256 ($installer_sha)." >&2; exit 1; }
current="$(bash "$script_root/verify-release-version.sh" "$source_root")"
if [[ "$current" != "$version" ]]; then
  # Refused before any manifest is touched, so a typo leaves a clean tree.
  bash "$script_root/verify-release-version.sh" --valid "$version"
  escaped_current="${current//./\\.}"
  sed -i "/^\[workspace.package\]$/,/^\[/ s/^version = \"$escaped_current\"$/version = \"$version\"/" "$source_root/Cargo.toml"
  [[ "$(bash "$script_root/verify-release-version.sh" "$source_root")" == "$version" ]] || {
    printf 'failed to update version in Cargo.toml\n' >&2
    exit 1
  }
  # The lockfile names both crates' version too.
  cargo update --workspace --offline --quiet
  git commit -q -am "release: $version"
  printf 'bumped %s -> %s\n' "$current" "$version"
fi
if (( ! dry_run )); then
  git fetch -q origin main
  if [[ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]]; then
    git merge-base --is-ancestor origin/main HEAD || {
      printf 'HEAD has diverged from origin/main; pull first\n' >&2
      exit 1
    }
    git push origin main # the pre-push hook runs the gate
  fi
fi
commit="$(git rev-parse 'HEAD^{commit}')"
work="$script_root/work"
trap 'rm -rf -- "$work"' EXIT
rm -rf -- "$out" "$work"
mkdir -p -- "$out"

bash "$script_root/make-source-archive.sh" \
  "$source_root" "$out/ghost-$version.tar.gz" "$version" HEAD
(cd -- "$out" && sha256sum -- "ghost-$version.tar.gz" > SHA256SUMS)

source_sha="$(sed -n 1p "$out/SHA256SUMS" | cut -d' ' -f1)"
# Omarchy's recipe is the one rendered here (pkgbuilds/ghost in
# omacom/omarchy-pkgs); building it from the archive beside it, rather than
# the release URL that does not exist yet, proves the release builds there.
mkdir -p -- "$work"
build="$(mktemp -d "$work/package-build.XXXXXX")"
bash "$script_root/render-arch-package.sh" "$build/ghost" "$version" "$source_sha"
# The recipe built below is the one the release carries: what
# ferdousbhai.com/ghost/install.sh builds for an owner ahead of Omarchy's sync.
tar -czf "$out/ghost-recipe.tar.gz" -C "$build" --owner=0 --group=0 --sort=name ghost
cp -- "$out/ghost-$version.tar.gz" "$build/ghost/"
(
  cd -- "$build/ghost"
  # --nodeps: pacman's check of the dependency list is the Native packages
  # workflow's, in clean roots. Here it would refuse a machine whose cargo is
  # rustup's rather than pacman's; the build and check() still need the real
  # tools.
  LC_ALL=C PKGDEST="$build/pkg" PKGEXT=.pkg.tar.zst makepkg --force --nodeps
)
rm -rf -- "$work"

# The installer itself, and the Install menu's steps it ends with.
install -m 755 -- "$source_root/packaging/release/install.sh" "$out/install.sh"
installer_sha=$(sha256sum "$out/install.sh" | cut -d' ' -f1)
install -m 755 -- "$source_root/packaging/omarchy/bin/omarchy-install-ai-ghost" "$out/omarchy-install-ai-ghost"
# Publish SHA-256 checksums for every release asset install.sh downloads and runs.
(cd -- "$out" && sha256sum -- "ghost-$version.tar.gz" "ghost-recipe.tar.gz" "omarchy-install-ai-ghost" > SHA256SUMS)

printf '\nrelease inputs for %s %s (%s):\n' "$repository" "$tag" "$commit"
cat -- "$out/SHA256SUMS"
if (( dry_run )); then
  printf '\ndry run: no tag, no release. Release inputs: %s\n' "$out"
  exit 0
fi

git tag -a "$tag" -m "ghost $version" "$commit"
git push origin "$tag"
gh release create "$tag" \
  --repo "$repository" \
  --title "ghost $version" \
  --notes "Install on Omarchy: \`omarchy pkg add ghost\`, from Omarchy's package repository. Ahead of it, download this release's install.sh, check it (\`echo \"$installer_sha  install.sh\" | sha256sum -c\`) and run \`bash install.sh\`: it builds Omarchy's own recipe for this release. On Apple Silicon macOS (15+): verify install.sh with \`shasum -a 256 -c\` and run \`bash install.sh\` to install Ghost.app, CLI symlinks, and the macOS skill. The source archive is what Omarchy builds the package from." \
  -- \
  "$out/ghost-$version.tar.gz" \
  "$out/SHA256SUMS" \
  "$out/ghost-recipe.tar.gz" \
  "$out/install.sh" \
  "$out/omarchy-install-ai-ghost"

printf '\npublished https://github.com/%s/releases/tag/%s\n' "$repository" "$tag"
# The Mac app is built on GitHub from the commit just pushed (about 15 minutes).
bash "$script_root/attach-macos.sh" "$version"
printf "Omarchy's sync-upstream bumps pkgbuilds/ghost within six hours; owners get it from omarchy update once Omarchy builds and promotes it. Recipe changes need an omarchy-pkgs PR.\n"
printf 'next: "After publishing" in packaging/release/README.md\n'
