#!/usr/bin/env bash
# The page's checks (check.html), run in headless Chromium: the page has no
# build step and no other JavaScript engine is needed to work on it.
set -euo pipefail
here="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"

# Whichever browser of Chromium's family the owner has: Omarchy lets them
# choose, and one of them is not Chromium itself.
chromium="${CHROMIUM:-$(command -v chromium google-chrome-stable brave | head -n 1 || true)}"
[[ -n "$chromium" ]] || { printf 'web check: no chromium, google-chrome-stable or brave is installed\n' >&2; exit 1; }

scripts="$(cd "$here/public/js" && printf '%s,' *.js)"
profile="$(mktemp -d "${TMPDIR:-/tmp}/ghost-web-check.XXXXXX")"
trap 'rm -rf -- "$profile"' EXIT

# Percent-encode reserved URL characters in $here so paths with `#`, `?`, or `%` work.
encoded_here="${here//%/%25}"
encoded_here="${encoded_here//#/%23}"
encoded_here="${encoded_here//\?/%3F}"

# --allow-file-access-from-files lets the page load its modules from disk.
# The empty XDG_CONFIG_HOME keeps the owner's flags file (chromium-flags.conf or chrome-flags.conf: their
# profile, extensions and debugging port) out of this run.
dom="$(XDG_CONFIG_HOME="$profile" timeout 60 "$chromium" --headless --disable-gpu --no-sandbox \
  --disable-extensions --disable-sync --no-first-run --disable-background-networking --disable-component-update \
  --user-data-dir="$profile/data" --allow-file-access-from-files \
  --dump-dom "file://$encoded_here/check.html?scripts=${scripts%,}" 2>/dev/null || true)"

if [[ "$dom" == *'data-check="passed"'* ]]; then
  printf 'Web check passed\n'
else
  found="$(sed -n 's|.*data-failures="\([^"]*\)".*|\1|p' <<<"$dom")"
  printf 'Web check failed: %s\n' "${found:-Chromium did not run the checks}" >&2
  exit 1
fi

if [[ -f "$here/worker/test.mjs" ]]; then
  if command -v node >/dev/null 2>&1; then
    node --test "$here/worker/test.mjs"
  else
    printf 'Web worker check skipped (node not installed)\n' >&2
  fi
fi
