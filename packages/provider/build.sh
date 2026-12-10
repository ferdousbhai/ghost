#!/usr/bin/env bash
set -euo pipefail

# Bundles packages/provider/src/index.mjs and @earendil-works/pi-ai into a
# single self-contained ESM file runnable by system node with no node_modules.
here="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
mkdir -p "$here/dist"

esbuild="$here/node_modules/.bin/esbuild"
if [[ ! -x "$esbuild" ]]; then
  esbuild="$(command -v esbuild 2>/dev/null || true)"
fi
[[ -n "$esbuild" ]] || {
  echo "provider build: esbuild not found; run \`npm --prefix packages/provider ci\` first." >&2
  exit 1
}

"$esbuild" "$here/src/index.mjs" \
  --bundle \
  --platform=node \
  --format=esm \
  --target=node22 \
  --minify \
  --banner:js='import { createRequire as __ghostCreateRequire } from "node:module"; const require = __ghostCreateRequire(import.meta.url);' \
  --outfile="$here/dist/provider.mjs"
