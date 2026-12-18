#!/usr/bin/env bash
set -euo pipefail

# check-links.sh <glibc> <file>...
#
# Refuses a binary that would not load wherever the package is installed.
# Omarchy builds a package once, with the newest libraries, and installs that
# build on machines whose libraries are older: a library whose name changes
# between the two (OpenSSL 3 and 4, in 0.14.2), or a glibc version newer than
# <glibc>, loads where it was built and nowhere else.
#
# A library may be linked only if it is named here, which is a decision: its
# name must be the same on every ring. glibc, GTK with what it is made of,
# libcurl (libcurl.so.4 whichever OpenSSL it was itself built with), and
# libsqlite3 (libsqlite3.so.0 for the rebuildable archive FTS5 index).
allowed='libc.so.6 libm.so.6 libgcc_s.so.1 libcurl.so.4 libsqlite3.so.0
libglib-2.0.so.0 libgobject-2.0.so.0 libgio-2.0.so.0
libgtk-4.so.1 libgtk4-layer-shell.so.0 libpango-1.0.so.0 libpangocairo-1.0.so.0
libcairo.so.2 libcairo-gobject.so.2 libgdk_pixbuf-2.0.so.0 libgraphene-1.0.so.0 libharfbuzz.so.0'

(($# >= 2)) || {
  printf 'usage: check-links.sh <glibc> <file>...\n' >&2
  exit 2
}
command -v readelf >/dev/null || {
  printf 'check-links.sh: readelf is required\n' >&2
  exit 1
}
ceiling="$1"
shift
allowed_lines="$(tr ' ' '\n' <<< "$allowed")"

failed=0
for file in "$@"; do
  if [[ ! -r "$file" ]]; then
    printf '%s is missing or unreadable\n' "$file" >&2
    failed=1
    continue
  fi
  # A script has no links.
  [[ "$(head -c 4 -- "$file" | od -An -c | tr -d ' ')" == '177ELF' ]] || continue
  needed="$(LC_ALL=C readelf -d -- "$file" | sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p')"
  while IFS= read -r library; do
    [[ -n "$library" ]] || continue
    case "$library" in ld-linux-*) continue ;; esac
    if ! grep -qxF -- "$library" <<< "$allowed_lines"; then
      printf '%s links %s, which packaging/release/check-links.sh does not allow\n' "$file" "$library" >&2
      failed=1
    fi
  done <<< "$needed"
  needs="$({ LC_ALL=C readelf -V -- "$file" | grep -oE 'Name: GLIBC_[0-9.]+' || true; } | sed 's/.*GLIBC_//' | LC_ALL=C sort -Vu | tail -n 1)"
  if [[ -n "$needs" && "$(printf '%s\n%s\n' "$needs" "$ceiling" | LC_ALL=C sort -V | tail -n 1)" != "$ceiling" ]]; then
    printf '%s needs glibc %s, above the %s this package may need\n' "$file" "$needs" "$ceiling" >&2
    failed=1
  fi
done
exit "$failed"
