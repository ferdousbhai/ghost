#!/usr/bin/env bash
set -euo pipefail

# install-payload.sh on stand-in binaries: it stages the package's tree and
# passes its own checks, and refuses a binary that names the builder's paths.
# Nothing is built or installed, and no daemon runs.
source_root="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)"
work="$(mktemp -d "${TMPDIR:-/tmp}/ghost-payload.XXXXXX")"
trap 'find -P "$work" -depth -delete' EXIT

# The payload's checks only ask the binaries their version.
binaries="$work/release"
mkdir -p "$binaries"
for name in ghostd ghost ghost-bar; do
  printf '#!/bin/sh\necho 0.3.0\n' > "$binaries/$name"
  chmod 755 "$binaries/$name"
done
printf 'export {};\n' > "$binaries/provider.mjs"
stage() {
  HOME="$work/home" CARGO_HOME="$work/cargo" fakeroot bash "$source_root/packaging/release/install-payload.sh" \
    "$source_root" "$binaries" "$1" ghost
}

stage "$work/payload"
[[ -x "$work/payload/usr/bin/ghost-bar" && -f "$work/payload/usr/lib/systemd/user/ghostd.service" && -f "$work/payload/usr/share/ghost/provider.mjs" ]]
# The daily review's units are shipped, and nothing in the package turns the timer on.
[[ -f "$work/payload/usr/lib/systemd/user/ghost-review.service" && -f "$work/payload/usr/lib/systemd/user/ghost-review.timer" ]]
if grep -rn 'ghost-review' "$source_root/packaging/omarchy/pkgbuilds/ghost/ghost.install" "$source_root/packaging/omarchy/bin/omarchy-install-ai-ghost" | grep -v disable; then
  printf 'package enables or references ghost-review unexpectedly\n' >&2
  exit 1
fi

# What a build without the recipe's path remap leaves in a binary.
for leaked in "$work/cargo/registry/src/x/lib.rs" "$work/home/src/ghost/main.rs"; do
  printf '# %s\n' "$leaked" >> "$binaries/ghostd"
  if stage "$work/leaked" 2> "$work/refusal"; then
    printf 'install-payload.sh accepted a binary naming %s\n' "$leaked" >&2
    exit 1
  fi
  grep -Fq "contains the builder's path" "$work/refusal"
  sed -i '$d' "$binaries/ghostd"
  find -P "$work/leaked" -depth -delete
done

# A binary that links a library the check does not name, or needs a newer
# glibc than it is allowed, is refused by name; one within both passes.
links="$source_root/packaging/release/check-links.sh"
printf 'int main(void) { return 0; }\n' > "$work/main.c"
cc -o "$work/plain" "$work/main.c"
cc -o "$work/zlib" "$work/main.c" -Wl,--no-as-needed -lz
bash "$links" 2.39 "$work/plain" "$binaries/ghostd"
if bash "$links" 2.39 "$work/zlib" 2> "$work/refusal"; then
  printf 'check-links.sh accepted a binary linking libz\n' >&2
  exit 1
fi
grep -Fq 'links libz.so.1, which' "$work/refusal"
if bash "$links" 2.1 "$work/plain" 2> "$work/refusal"; then
  printf 'check-links.sh accepted a binary above its glibc\n' >&2
  exit 1
fi
grep -Eq 'needs glibc [0-9.]+, above the 2\.1 ' "$work/refusal"
if bash "$links" 2.39 "$work/does-not-exist" 2> "$work/refusal"; then
  printf 'check-links.sh accepted a nonexistent path\n' >&2
  exit 1
fi
grep -Fq 'is missing or unreadable' "$work/refusal"

printf 'Package payload check passed\n'
