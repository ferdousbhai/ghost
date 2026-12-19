#!/usr/bin/env bash
# Publishes summonghost.com: static assets (public/) plus the zero-dependency
# ES-module Cloudflare Worker (worker/) handling optional Google OAuth, synced
# machine lists, and Google Cloud training runs. Deployed with `cf` alone via
# Build Output (`cf deploy --prebuilt`) — no wrangler, no node_modules.
# On the owner's go only.
#
#   packages/web/publish.sh             publish HEAD's packages/web
#   packages/web/publish.sh --dry-run   build and check, upload nothing
set -euo pipefail
here="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
root="$(git -C "$here" rev-parse --show-toplevel)"
dry_run=()
case "$#:${1-}" in
  0:) ;;
  1:--dry-run) dry_run=(--dry-run) ;;
  *) printf 'usage: packages/web/publish.sh [--dry-run]\n' >&2; exit 2 ;;
esac

# What is published is a commit, so the page can be traced back to it.
if [[ -n "$(git -C "$root" status --porcelain -- packages/web)" ]]; then
  printf 'publish: packages/web has uncommitted changes\n' >&2
  exit 1
fi
bash "$here/check.sh"

work="$(mktemp -d "${TMPDIR:-/tmp}/ghost-web-publish.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT
worker="$work/.cloudflare/output/v1/workers/default"
mkdir -p -- "$worker/assets" "$worker/bundle"
git -C "$root" archive HEAD:packages/web/public | tar -x -C "$worker/assets"
git -C "$root" archive HEAD:packages/web/worker | tar -x -C "$worker/bundle"
rm -f -- "$worker/bundle/test.mjs"
git -C "$root" show HEAD:packages/web/worker.json > "$worker/worker.config.json"
printf '%s\n' '{"buildContext":{"isPreview":false}}' > "$work/.cloudflare/output/v1/config.json"

cd -- "$work"
cf deploy --prebuilt "${dry_run[@]}" --message "ghost $(git -C "$root" rev-parse --short HEAD)"
