#!/usr/bin/env bash
# Called only inside arch-run's disposable native root: formats and lints the
# workspace, then builds the recipe from this commit's source archive. The
# recipe's check() runs the tests and the packaging checks, once.
set -euo pipefail
[[ ${GHOST_ARCH_ROOT:-} == 1 && $EUID == 0 ]] || { echo 'Use packaging/arch/arch-run.sh.' >&2; exit 1; }
# Install base-devel, git, and the recipe's depends/makedepends in one transaction.
mapfile -t source_constraints < <(bash -c 'source /source/packaging/omarchy/pkgbuilds/ghost/PKGBUILD.in; printf "%s\n" "${depends[@]}" "${makedepends[@]}"' | sort -u)
pacman -S --needed --noconfirm base-devel git "${source_constraints[@]%%[<>=]*}"
git config --global --add safe.directory /source
git config --global --add safe.directory /source/.git
git clone --no-hardlinks /source /build
commit=$(git -C /source rev-parse HEAD)
[[ $(git -C /build rev-parse HEAD) == "$commit" ]]
# Verify (and if /source had uncommitted PKGBUILD.in edits, satisfy) HEAD's exact constraints.
mapfile -t constraints < <(bash -c 'source /build/packaging/omarchy/pkgbuilds/ghost/PKGBUILD.in; printf "%s\n" "${depends[@]}" "${makedepends[@]}"' | sort -u)
pacman -T "${constraints[@]}" >/dev/null 2>&1 || pacman -S --needed --noconfirm "${constraints[@]%%[<>=]*}"
pacman -T "${constraints[@]}"
cargo --version
# Arch installs rustc under /usr, so sccache hashes all of /usr/lib/*.so and invalidates
# the Rust cache on any unrelated library update. Isolate rustc's sysroot to rust/LLVM libs.
if [[ -n ${SCCACHE_BIN:-} && -x $SCCACHE_BIN && $(rustc --print=sysroot) == /usr ]]; then
  rm -rf /tmp/rust-sysroot
  mkdir -p /tmp/rust-sysroot/bin /tmp/rust-sysroot/lib
  ln -s /usr/lib/rustlib /tmp/rust-sysroot/lib/rustlib
  for so in /usr/lib/librustc_driver-*.so /usr/lib/libstd-*.so /usr/lib/libLLVM*.so; do
    [[ -e $so ]] && ln -s "$so" /tmp/rust-sysroot/lib/
  done
  printf '%s\n' '#!/bin/sh' \
    'for a in "$@"; do case "$a" in --sysroot|--sysroot=*) exec /usr/bin/rustc "$@" ;; esac; done' \
    'exec /usr/bin/rustc --sysroot /tmp/rust-sysroot "$@"' \
    > /tmp/rust-sysroot/bin/rustc
  chmod +x /tmp/rust-sysroot/bin/rustc
fi
chown -R builder:builder /build
# shellcheck disable=SC2016
su builder -c 'set -euo pipefail
export CARGO_HOME=/cache/cargo
export CARGO_TARGET_DIR=/cache/target
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0
if [[ -n ${SCCACHE_BIN:-} && -x $SCCACHE_BIN ]]; then
  [[ ! -x /tmp/rust-sysroot/bin/rustc ]] || export RUSTC=/tmp/rust-sysroot/bin/rustc
  "$SCCACHE_BIN" --start-server || true
  unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
  export RUSTC_WRAPPER="$SCCACHE_BIN" SCCACHE_IGNORE_SERVER_IO_ERROR=1
  cleanup_sccache() { "$SCCACHE_BIN" --show-stats || true; "$SCCACHE_BIN" --stop-server >/dev/null 2>&1 || true; }
  trap cleanup_sccache EXIT
fi
if command -v ld.lld >/dev/null 2>&1; then
  export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi
# Drop cached target artifacts when the Arch rustc version changes so stale builds do not accumulate.
rustc_version=$(rustc -V)
if [[ ! -f /cache/target/.rustc-version || "$(cat /cache/target/.rustc-version)" != "$rustc_version" ]]; then
  find /cache/target -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
  printf "%s\n" "$rustc_version" > /cache/target/.rustc-version
fi
cd /build
bash packaging/check-deps.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
version=$(bash packaging/release/verify-release-version.sh .)
# Fixed recipe path so PKGBUILD --remap-path-prefix=$srcdir=/build stays identical across runs and hits /cache/target.
rm -rf /tmp/ghost-recipe
mkdir -p /tmp/ghost-recipe
recipe=/tmp/ghost-recipe/ghost
bash packaging/release/make-source-archive.sh . "$recipe.tar.gz" "$version" HEAD
bash packaging/release/render-arch-package.sh "$recipe" "$version" "$(sha256sum "$recipe.tar.gz" | cut -d" " -f1)"
mv "$recipe.tar.gz" "$recipe/ghost-$version.tar.gz"
cd "$recipe"
PKGDEST=/output PKGEXT=.pkg.tar.zst makepkg --force
# Keep compiled third-party dependencies in /cache/target; drop workspace binaries and test executables before caching.
rm -rf /cache/target/release/ghostd /cache/target/release/ghost /cache/target/release/ghost-bar \
  /cache/target/release/ghostd.d /cache/target/release/ghost.d /cache/target/release/ghost-bar.d \
  /cache/target/release/deps/libghostd* /cache/target/release/deps/ghostd-* \
  /cache/target/release/deps/ghost-* /cache/target/release/deps/ghost_bar-* \
  /cache/target/release/deps/daemon-* \
  /cache/target/debug/deps/libghostd* /cache/target/debug/deps/ghostd-* \
  /cache/target/debug/deps/ghost-* /cache/target/debug/deps/ghost_bar-* \
  /cache/target/debug/deps/daemon-* \
  /cache/target/*/incremental /cache/target/tmp
'
# Prune superseded package versions from the cached pacman directory while keeping every installed version.
pacman -Sc --noconfirm
