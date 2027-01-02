#!/usr/bin/env bash
# ferdousbhai.com/ghost/install.sh: installs the latest release from Omarchy's
# repository when it has it, else builds Omarchy's recipe for it, and always
# ends with the Install menu's own steps. Exercised with stub commands; nothing
# here touches pacman, the network, or the owner's session.
set -euo pipefail
script_dir="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
cd -- "$(realpath -e -- "$script_dir/../..")"

installer=packaging/release/install.sh
bash -n "$installer"

work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/bin" "$work/home" "$work/recipe/ghost"
printf 'pkgname=ghost\n' > "$work/recipe/ghost/PKGBUILD"
tar -czf "$work/ghost-recipe.tar.gz" -C "$work/recipe" ghost

# curl serves the release API, the recipe, and the menu script by URL.
cat > "$work/bin/curl" <<'STUB'
#!/usr/bin/env bash
out=""; url=""
while (( $# )); do
  case "$1" in -o) out="$2"; shift 2 ;; -*) shift ;; *) url="$1"; shift ;; esac
done
case "$url" in
  */releases/latest) body='{"tag_name":"v0.10.0"}' ;;
  */download/v0.10.0/SHA256SUMS)
    recipe_sha="$(sha256sum "$TEST_STATE/ghost-recipe.tar.gz" | cut -d' ' -f1)"
    menu_file="$TEST_STATE/menu-src"
    case "${TEST_MENU_MODE:-ok}" in
      ok|tamper-menu) printf 'echo menu >> "%s/actions"\n' "$TEST_STATE" > "$menu_file" ;;
      run-fail) printf 'exit 1\n' > "$menu_file" ;;
      term) printf 'kill -TERM "$PPID"\nexit 0\n' > "$menu_file" ;;
      *) printf '' > "$menu_file" ;;
    esac
    menu_sha="$(sha256sum "$menu_file" | cut -d' ' -f1)"
    [[ ${TEST_MENU_MODE:-ok} != tamper-recipe ]] || recipe_sha="0000000000000000000000000000000000000000000000000000000000000000"
    printf '%s  ghost-recipe.tar.gz\n%s  omarchy-install-ai-ghost\n' "$recipe_sha" "$menu_sha" > "$out"
    exit 0 ;;
  */download/v0.10.0/ghost-recipe.tar.gz) cp "$TEST_STATE/ghost-recipe.tar.gz" "$out"; exit 0 ;;
  */download/v0.10.0/omarchy-install-ai-ghost)
    case "${TEST_MENU_MODE:-ok}" in
      ok) printf 'echo menu >> "%s/actions"\n' "$TEST_STATE" > "$out" ;;
      tamper-menu) printf 'echo TAMPERED >> "%s/actions"\n' "$TEST_STATE" > "$out" ;;
      curl-fail) exit 22 ;;
      run-fail) printf 'exit 1\n' > "$out" ;;
      term) printf 'kill -TERM "$PPID"\nexit 0\n' > "$out" ;;
      tamper-recipe) printf 'echo menu >> "%s/actions"\n' "$TEST_STATE" > "$out" ;;
    esac
    exit 0 ;;
  *) exit 22 ;;
esac
if [[ -n $out ]]; then printf '%s' "$body" > "$out"; else printf '%s' "$body"; fi
STUB
# pacman answers from the case's state: what is installed, what the repository has.
cat > "$work/bin/pacman" <<'STUB'
#!/usr/bin/env bash
case "$1" in
  -T) shift; for dep in "$@"; do [[ $dep == gtk4* ]] || echo "$dep"; done; exit 127 ;;
  -Qo) [[ $2 == "$TEST_STATE/bin/cargo" && -n $TEST_PACMAN_CARGO ]] || exit 1 ;;
  -Q)
    shift
    for pkg in "$@"; do
      [[ $pkg == ghost && -n $TEST_INSTALLED ]] && { echo "ghost $TEST_INSTALLED"; exit 0; }
    done
    exit 1 ;;
  -Si)
    [[ -n $TEST_REPO ]] || exit 1
    if [[ ${LC_ALL:-} == C ]]; then
      printf 'Name            : ghost\nVersion         : %s\n' "$TEST_REPO"
    else
      printf 'Nombre          : ghost\nVersión         : %s\n' "$TEST_REPO"
    fi ;;
  -S) echo "pacman $*" >> "$TEST_STATE/actions" ;;
esac
STUB
printf '#!/usr/bin/env bash\n"$@"\n' > "$work/bin/sudo"
cat > "$work/bin/makepkg" <<'STUB'
#!/usr/bin/env bash
if [[ $1 == --printsrcinfo ]]; then
  printf '\tdepends = gtk4>=4.14\n\tmakedepends = cargo\n\tmakedepends = desktop-file-utils\n\toptdepends = chromium: browser\n'
else
  echo "makepkg $*" >> "$TEST_STATE/actions"
fi
STUB
printf '#!/usr/bin/env bash\nexit 0\n' > "$work/bin/omarchy-pkg-add"
chmod +x "$work/bin/"*
for command in bash awk cat cp cut jq mktemp rm sha256sum tar gzip uname vercmp; do
  ln -s "$(command -v "$command")" "$work/bin/$command"
done

run() {
  : > "$work/actions"
  rm -rf "$work/tmp"
  mkdir -p "$work/tmp"
  result=0
  # The third argument is the machine's cargo: none, pacman's, or its own.
  rm -f "$work/bin/cargo"
  [[ -z ${3:-} ]] || ln -s "$(type -P true)" "$work/bin/cargo"
  {
    LC_ALL="" TMPDIR="$work/tmp" PATH="$work/bin" HOME="$work/home" \
      TEST_STATE="$work" TEST_INSTALLED="$1" TEST_REPO="$2" \
      TEST_PACMAN_CARGO="$([[ ${3:-} != pacman ]] || echo 1)" \
      TEST_MENU_MODE="${4:-ok}" \
      bash "$installer" > "$work/output" 2>&1
  } 2>/dev/null || result=$?
  # Nothing temporary may be left behind, whether the run succeeded, failed, or was interrupted.
  [[ -z "$(find "$work/tmp" -mindepth 1 -print -quit)" ]] || {
    echo "install.sh left temporary files behind: $(find "$work/tmp" -mindepth 1)" >&2
    exit 1
  }
}

# Omarchy's repository has the latest: install from it, build nothing.
run "" "0.10.0-1"
[[ $result == 0 ]]
grep -Fxq 'pacman -S --needed --noconfirm ghost' "$work/actions"
! grep -q '^makepkg' "$work/actions" || exit 1
grep -Fxq menu "$work/actions"

# The repository is behind: build Omarchy's recipe for the release.
run "0.8.1-1" "0.8.1-1"
[[ $result == 0 ]]
grep -Fxq 'makepkg --syncdeps --rmdeps --install --noconfirm --needed --nocheck' "$work/actions"
! grep -q '^pacman' "$work/actions" || exit 1
grep -Fxq menu "$work/actions"
grep -Fq 'building 0.10.0 from its release' "$work/output"

# The same with pacman's own cargo already installed.
run "" "0.8.1-1" pacman
[[ $result == 0 ]]
grep -Fxq 'makepkg --syncdeps --rmdeps --install --noconfirm --needed --nocheck' "$work/actions"
! grep -q '^pacman' "$work/actions" || exit 1

# A cargo that is not pacman's builds it: pacman installs everything the
# recipe needs and the machine lacks, except cargo, and makepkg does not
# look for it.
run "" "0.8.1-1" own
[[ $result == 0 ]]
grep -Fxq 'pacman -S --asdeps --noconfirm desktop-file-utils' "$work/actions"
grep -Fxq 'makepkg --nodeps --install --noconfirm --needed --nocheck' "$work/actions"
grep -Fxq menu "$work/actions"

# Already the latest: install nothing, still finish the menu's steps.
run "0.10.0-1" "0.8.1-1"
[[ $result == 0 ]]
! grep -qE '^(pacman|makepkg)' "$work/actions" || exit 1
grep -Fxq menu "$work/actions"

# Errors and interrupts while fetching or running the menu script leave no
# temporary files behind (whether or not a recipe build also ran).
run "" "0.10.0-1" "" curl-fail
[[ $result != 0 ]]

run "" "0.10.0-1" "" run-fail
[[ $result != 0 ]]

run "0.8.1-1" "0.8.1-1" "" run-fail
[[ $result != 0 ]]

run "" "0.10.0-1" "" term
[[ $result == 143 ]]

# Tampered release assets fail SHA-256 verification and are never extracted or run.
run "" "0.10.0-1" "" tamper-menu
[[ $result != 0 ]]
! grep -q TAMPERED "$work/actions" || exit 1

run "0.8.1-1" "0.8.1-1" "" tamper-recipe
[[ $result != 0 ]]
! grep -q '^makepkg' "$work/actions" || exit 1

# omarchy-install-ai-ghost detects an installed/active for-you instead of asking to install it again.
menu_bin="packaging/omarchy/bin/omarchy-install-ai-ghost"
bash -n "$menu_bin"
menu_work="$work/menu"
mkdir -p "$menu_work/bin" "$menu_work/home" "$menu_work/config" "$menu_work/runtime"
printf '#!/usr/bin/env bash\nexit 0\n' > "$menu_work/bin/omarchy-pkg-add"
printf '#!/usr/bin/env bash\nif [[ "$*" == "--user is-active --quiet for-youd.service" ]]; then [[ "${TEST_FOR_YOU_ACTIVE:-0}" == 1 ]]; exit $?; fi\nexit 0\n' > "$menu_work/bin/systemctl"
printf '#!/usr/bin/env bash\nexit 1\n' > "$menu_work/bin/pgrep"
printf '#!/usr/bin/env bash\nexit 0\n' > "$menu_work/bin/ghost"
chmod +x "$menu_work/bin/"*
for command in bash cat dirname grep ln mkdir rm; do
  ln -s "$(command -v "$command")" "$menu_work/bin/$command"
done
run_menu() {
  PATH="$menu_work/bin" HOME="$menu_work/home" XDG_CONFIG_HOME="$menu_work/config" XDG_RUNTIME_DIR="$menu_work/runtime" \
    GHOST_SKIP_SETUP=1 TEST_FOR_YOU_ACTIVE="${1:-0}" bash "$menu_bin" > "$menu_work/out"
}

run_menu 0
grep -Fq 'Optional: install for-you' "$menu_work/out"

mkdir -p "$menu_work/home/.local/bin"
printf '#!/usr/bin/env bash\nexit 0\n' > "$menu_work/home/.local/bin/for-you"
chmod +x "$menu_work/home/.local/bin/for-you"
run_menu 0
! grep -Fq 'Optional: install for-you' "$menu_work/out" || exit 1
grep -Fq 'Cross-app For you triage:  for-you setup' "$menu_work/out"

mkdir -p "$menu_work/config/for-you"
printf '{}\n' > "$menu_work/config/for-you/config.json"
run_menu 0
! grep -Fq 'for-you setup' "$menu_work/out" || exit 1
! grep -Fq 'Optional: install for-you' "$menu_work/out" || exit 1

rm -rf "$menu_work/config/for-you" "$menu_work/home/.local/bin/for-you"
printf '#!/usr/bin/env bash\nexit 0\n' > "$menu_work/bin/for-you"
chmod +x "$menu_work/bin/for-you"
run_menu 1
! grep -Fq 'for-you setup' "$menu_work/out" || exit 1
! grep -Fq 'Optional: install for-you' "$menu_work/out" || exit 1

# --- Apple Silicon macOS (Darwin arm64 / x86_64) installer tests ---
mac_work="$(mktemp -d)"
trap 'chmod -R u+w "$mac_work" 2>/dev/null || true; rm -rf -- "$work" "$mac_work"' EXIT
mkdir -p \
  "$mac_work/bin" \
  "$mac_work/bin-sha256sum" \
  "$mac_work/stage/Ghost.app/Contents/MacOS" \
  "$mac_work/stage/Ghost.app/Contents/Helpers" \
  "$mac_work/stage/Ghost.app/Contents/Resources/skills/macos"

printf '#!/bin/sh\nexit 0\n' > "$mac_work/stage/Ghost.app/Contents/MacOS/GhostApp"
for helper in ghost ghostd icloud; do
  printf '#!/bin/sh\necho %s-ok\n' "$helper" > "$mac_work/stage/Ghost.app/Contents/Helpers/$helper"
  chmod +x "$mac_work/stage/Ghost.app/Contents/Helpers/$helper"
done
chmod +x "$mac_work/stage/Ghost.app/Contents/MacOS/GhostApp"
printf '# macOS skill fixture\n' > "$mac_work/stage/Ghost.app/Contents/Resources/skills/macos/SKILL.md"
tar -czf "$mac_work/ghost-macos-arm64.tar.gz" -C "$mac_work/stage" Ghost.app
mac_tar_sha="$(sha256sum "$mac_work/ghost-macos-arm64.tar.gz" | cut -d' ' -f1)"

cat > "$mac_work/bin/uname" <<'STUB'
#!/usr/bin/env bash
case "${1:--s}" in
  -s) printf '%s\n' "${TEST_UNAME_S:-Darwin}" ;;
  -m) printf '%s\n' "${TEST_UNAME_M:-arm64}" ;;
  *) printf '%s\n' "${TEST_UNAME_S:-Darwin}" ;;
esac
STUB

cat > "$mac_work/bin/sw_vers" <<'STUB'
#!/usr/bin/env bash
[[ "${1:-}" == -productVersion ]] && printf '%s\n' "${TEST_MAC_SW_VERS:-15.3}"
STUB

cat > "$mac_work/bin/shasum" <<'STUB'
#!/usr/bin/env bash
# Stub macOS `shasum -a 256 -c <file>` backed by real sha256sum.
if [[ "${1:-}" == -a && "${2:-}" == 256 && "${3:-}" == -c && -n "${4:-}" ]]; then
  exec "$TEST_REAL_SHA256SUM" -c "$4"
fi
exit 2
STUB

cat > "$mac_work/bin/curl" <<'STUB'
#!/usr/bin/env bash
out=""; url=""; write_fmt=""
while (( $# )); do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w) write_fmt="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
printf '%s\n' "$url" >> "$TEST_MAC_STATE/curl-log"
case "$url" in
  */repos/ferdousbhai/ghost/releases/latest)
    if [[ "${TEST_MAC_MODE:-ok}" == api-fail-redirect || "${TEST_MAC_MODE:-ok}" == no-api ]]; then
      exit 22
    fi
    body="{\"tag_name\":\"${TEST_MAC_TAG:-v0.30.4}\"}"
    ;;
  https://github.com/ferdousbhai/ghost/releases/latest)
    if [[ "${TEST_MAC_MODE:-ok}" == api-fail-redirect && "$write_fmt" == '%{url_effective}' ]]; then
      printf 'https://github.com/ferdousbhai/ghost/releases/tag/%s' "${TEST_MAC_TAG:-v0.30.4}"
      exit 0
    fi
    exit 22
    ;;
  */download/*/SHA256SUMS)
    case "${TEST_MAC_MODE:-ok}" in
      bad-sha)
        printf '0000000000000000000000000000000000000000000000000000000000000000  ghost-macos-arm64.tar.gz\n' > "$out"
        ;;
      missing-sha)
        printf '%s  ghost-0.30.4.tar.gz\n' "$TEST_MAC_TAR_SHA" > "$out"
        ;;
      *)
        printf '%s  ghost-macos-arm64.tar.gz\n' "$TEST_MAC_TAR_SHA" > "$out"
        ;;
    esac
    exit 0
    ;;
  */download/*/ghost-macos-arm64.tar.gz)
    cp "$TEST_MAC_STATE/ghost-macos-arm64.tar.gz" "$out"
    exit 0
    ;;
  *)
    exit 22
    ;;
esac
if [[ -n $out ]]; then printf '%s' "$body" > "$out"; else printf '%s' "$body"; fi
STUB

chmod +x "$mac_work/bin/"*
for command in bash awk cat cp cut head ln mkdir mktemp mv rm sed tar gzip; do
  ln -s "$(command -v "$command")" "$mac_work/bin/$command"
done
# Second PATH without shasum (with sha256sum) to test sha256sum fallback.
for item in "$mac_work/bin/"*; do
  base="$(basename "$item")"
  [[ "$base" == shasum ]] || ln -s "$item" "$mac_work/bin-sha256sum/$base"
done
real_sha256sum="$(command -v sha256sum)"
ln -s "$real_sha256sum" "$mac_work/bin-sha256sum/sha256sum"

run_mac() {
  local case_dir="$mac_work/case"
  chmod -R u+w "$case_dir" 2>/dev/null || true
  rm -rf "$case_dir" "$mac_work/tmp" "$mac_work/curl-log"
  mkdir -p "$case_dir/home" "$case_dir/Applications" "$mac_work/tmp"
  : > "$mac_work/curl-log"
  local use_path="${TEST_MAC_PATH:-$mac_work/bin}"
  local app_dir="${TEST_MAC_APP_DIR:-$case_dir/Applications}"
  if [[ -n "${TEST_MAC_PRE_APP:-}" ]]; then
    mkdir -p "$app_dir/Ghost.app/Contents"
    printf 'stale\n' > "$app_dir/Ghost.app/Contents/OLD_MARKER"
  fi
  if [[ "${TEST_MAC_RO_APP_DIR:-0}" == 1 ]]; then
    chmod 555 "$app_dir"
  fi
  result=0
  {
    TMPDIR="$mac_work/tmp" PATH="$use_path" HOME="$case_dir/home" \
      GHOST_APP_DIR="$app_dir" \
      GHOST_VERSION="${TEST_MAC_ENV_VERSION:-}" \
      TEST_UNAME_S="Darwin" TEST_UNAME_M="${TEST_MAC_ARCH:-arm64}" \
      TEST_MAC_SW_VERS="${TEST_MAC_SW_VERS:-15.3}" \
      TEST_MAC_STATE="$mac_work" TEST_MAC_TAR_SHA="$mac_tar_sha" \
      TEST_MAC_MODE="${TEST_MAC_MODE:-ok}" TEST_MAC_TAG="${TEST_MAC_TAG:-v0.30.4}" \
      TEST_REAL_SHA256SUM="$real_sha256sum" \
      bash "$installer" "$@" > "$mac_work/output" 2>&1
  } 2>/dev/null || result=$?
  chmod -R u+w "$app_dir" 2>/dev/null || true
  [[ -z "$(find "$mac_work/tmp" -mindepth 1 -print -quit)" ]] || {
    echo "macOS install.sh left temporary files behind: $(find "$mac_work/tmp" -mindepth 1)" >&2
    exit 1
  }
}

# 1. Happy path: Darwin/arm64, shasum-only (no jq, no sha256sum), writable /Applications.
run_mac
[[ $result == 0 ]]
[[ -x "$mac_work/case/Applications/Ghost.app/Contents/Helpers/ghost" ]]
[[ -x "$mac_work/case/Applications/Ghost.app/Contents/Helpers/ghostd" ]]
[[ -x "$mac_work/case/Applications/Ghost.app/Contents/Helpers/icloud" ]]
for helper in ghost ghostd icloud; do
  [[ -L "$mac_work/case/home/.local/bin/$helper" ]]
  [[ "$(readlink "$mac_work/case/home/.local/bin/$helper")" == "$mac_work/case/Applications/Ghost.app/Contents/Helpers/$helper" ]]
done
cmp -s "$mac_work/stage/Ghost.app/Contents/Resources/skills/macos/SKILL.md" \
  "$mac_work/case/home/.agents/skills/macos/SKILL.md"
[[ "$(wc -l < "$mac_work/output")" -eq 3 ]]
grep -Fq "Installed Ghost.app (0.30.4) to $mac_work/case/Applications/Ghost.app" "$mac_work/output"
grep -Fq "add $mac_work/case/home/.local/bin to PATH" "$mac_work/output"
grep -Fq "Next: open $mac_work/case/Applications/Ghost.app && ghost setup" "$mac_work/output"

# 2. Atomic upgrade replacement + ~/.local/bin already in PATH (no stale files or nesting).
TEST_MAC_PRE_APP=1 TEST_MAC_PATH="$mac_work/case/home/.local/bin:$mac_work/bin" run_mac
[[ $result == 0 ]]
[[ ! -e "$mac_work/case/Applications/Ghost.app/Contents/OLD_MARKER" ]]
[[ ! -e "$mac_work/case/Applications/Ghost.app/Ghost.app" ]]
[[ -z "$(find "$mac_work/case/Applications" -maxdepth 1 -name '.Ghost.app.*' -print -quit)" ]]
! grep -Fq "to PATH" "$mac_work/output" || exit 1

# 3. Version override via --version and GHOST_VERSION (never calls /releases/latest API).
TEST_MAC_MODE=no-api run_mac --version 0.30.4
[[ $result == 0 ]]
grep -Fq "/releases/download/v0.30.4/ghost-macos-arm64.tar.gz" "$mac_work/curl-log"
! grep -Fq "/releases/latest" "$mac_work/curl-log" || exit 1

TEST_MAC_MODE=no-api TEST_MAC_ENV_VERSION=v0.30.4 run_mac
[[ $result == 0 ]]
grep -Fq "/releases/download/v0.30.4/ghost-macos-arm64.tar.gz" "$mac_work/curl-log"

# 4. Bad checksum fails closed BEFORE extracting or installing anything.
TEST_MAC_MODE=bad-sha run_mac
[[ $result != 0 ]]
grep -Fq "SHA-256 verification failed" "$mac_work/output"
[[ ! -e "$mac_work/case/Applications/Ghost.app" ]]
[[ ! -e "$mac_work/case/home/.local/bin/ghost" ]]
[[ ! -e "$mac_work/case/home/.agents/skills/macos/SKILL.md" ]]

# 5. Missing checksum entry fails closed BEFORE extracting.
TEST_MAC_MODE=missing-sha run_mac
[[ $result != 0 ]]
grep -Fq "no entry for ghost-macos-arm64.tar.gz" "$mac_work/output"
[[ ! -e "$mac_work/case/Applications/Ghost.app" ]]

# 6. Intel Mac (x86_64) and pre-Sequoia macOS (< 15) refused cleanly with zero network calls.
TEST_MAC_ARCH=x86_64 run_mac
[[ $result != 0 ]]
grep -Fq "Apple Silicon" "$mac_work/output"
grep -Fq "macOS 15+" "$mac_work/output"
[[ ! -s "$mac_work/curl-log" ]]

TEST_MAC_SW_VERS=14.7 run_mac
[[ $result != 0 ]]
grep -Fq "macOS 15 or newer" "$mac_work/output"
[[ ! -s "$mac_work/curl-log" ]]

# 7. --user installs into ~/Applications even when /Applications is writable.
run_mac --user
[[ $result == 0 ]]
[[ ! -e "$mac_work/case/Applications/Ghost.app" ]]
[[ -x "$mac_work/case/home/Applications/Ghost.app/Contents/Helpers/ghost" ]]
[[ "$(readlink "$mac_work/case/home/.local/bin/ghost")" == "$mac_work/case/home/Applications/Ghost.app/Contents/Helpers/ghost" ]]
grep -Fq "Next: open $mac_work/case/home/Applications/Ghost.app && ghost setup" "$mac_work/output"

# 8. Non-writable /Applications automatically falls back to ~/Applications without --user.
TEST_MAC_RO_APP_DIR=1 run_mac
[[ $result == 0 ]]
[[ -x "$mac_work/case/home/Applications/Ghost.app/Contents/Helpers/ghost" ]]
[[ "$(readlink "$mac_work/case/home/.local/bin/icloud")" == "$mac_work/case/home/Applications/Ghost.app/Contents/Helpers/icloud" ]]

# 9. sha256sum fallback (no shasum) + releases/latest redirect fallback when GitHub API fails.
TEST_MAC_MODE=api-fail-redirect TEST_MAC_PATH="$mac_work/bin-sha256sum" run_mac
[[ $result == 0 ]]
[[ -x "$mac_work/case/Applications/Ghost.app/Contents/Helpers/ghostd" ]]

# 10. Piped stdin invocation (`bash -s -- --user < install.sh`) + macOS trailing-slash TMPDIR.
rm -rf "$mac_work/case" "$mac_work/tmp"
mkdir -p "$mac_work/case/home" "$mac_work/case/Applications" "$mac_work/tmp"
TMPDIR="$mac_work/tmp/" PATH="$mac_work/bin" HOME="$mac_work/case/home" \
  GHOST_APP_DIR="$mac_work/case/Applications" \
  TEST_UNAME_S="Darwin" TEST_UNAME_M="arm64" TEST_MAC_SW_VERS="15.3" \
  TEST_MAC_STATE="$mac_work" TEST_MAC_TAR_SHA="$mac_tar_sha" \
  TEST_MAC_MODE="ok" TEST_MAC_TAG="v0.30.4" \
  TEST_REAL_SHA256SUM="$real_sha256sum" \
  bash -s -- --user < "$installer" > "$mac_work/output" 2>&1
[[ -x "$mac_work/case/home/Applications/Ghost.app/Contents/Helpers/ghost" ]]
[[ -z "$(find "$mac_work/tmp" -mindepth 1 -print -quit)" ]]

# The install command in the docs runs the installer only after checking it: a
# release's install.sh by its version, with the SHA-256 it must have. No page
# pipes a download into a shell. Each pinned version's SHA-256 must match that
# released tag's install.sh (or this tree's when the tag has not been cut yet),
# so edits to install.sh on main do not break the live install command ahead
# of a release. publish.sh refuses a release whose docs do not pin its install.sh.
pkg_version="$(bash packaging/release/verify-release-version.sh .)"
has_git=0
shallow=0
if command -v git >/dev/null 2>&1 && [[ "$(git rev-parse --show-toplevel 2>/dev/null || true)" == "$PWD" ]]; then
  has_git=1
  [[ "$(git rev-parse --is-shallow-repository)" != true ]] || shallow=1
fi
pinned=0
for page in README.md docs/*.md packaging/release/README.md packages/*/README.md; do
  ! grep -nE '\|[[:space:]]+(sudo[[:space:]]+)?(ba|z)?sh([[:space:]]|`|$)' "$page" \
    || { echo "$page pipes into a shell: download install.sh, check its SHA-256, then run it" >&2; exit 1; }
  while read -r version; do
    expected_sha=""
    expected_src=""
    if (( has_git )) && git rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
      expected_sha="$(git show "v$version:$installer" | sha256sum | cut -d' ' -f1)"
      expected_src="v$version's"
    elif (( has_git && ! shallow )); then
      (( $(vercmp "$version" "$pkg_version") >= 0 )) \
        || { echo "$page downloads unknown release v$version's install.sh" >&2; exit 1; }
      expected_sha="$(sha256sum "$installer" | cut -d' ' -f1)"
      expected_src="this tree's"
    elif (( $(vercmp "$version" "$pkg_version") > 0 )); then
      expected_sha="$(sha256sum "$installer" | cut -d' ' -f1)"
      expected_src="this tree's"
    fi
    if [[ -n $expected_sha ]]; then
      grep -qE "^echo \"$expected_sha  install\\.sh\" \\| (sha256sum|shasum -a 256) -c && bash install\\.sh$" "$page" \
        || { echo "$page downloads v$version's install.sh without checking it against $expected_src SHA-256" >&2; exit 1; }
      while read -r found_sha; do
        [[ "$found_sha" == "$expected_sha" ]] \
          || { echo "$page has mismatched install.sh SHA-256 ($found_sha != $expected_sha)" >&2; exit 1; }
      done < <(sed -n 's#^echo "\([0-9a-f]\{64\}\)  install\.sh" | .*#\1#p' "$page")
    else
      grep -Eq '^echo "[0-9a-f]{64}  install\.sh" \| (sha256sum|shasum -a 256) -c && bash install\.sh$' "$page" \
        || { echo "$page downloads v$version's install.sh without checking its SHA-256" >&2; exit 1; }
    fi
    pinned=$((pinned + 1))
  done < <(sed -n 's|^curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v\([0-9.]*\)/install.sh$|\1|p' "$page")
done
(( pinned >= 1 )) || { echo "No page has a checked install command" >&2; exit 1; }

echo "install.sh test passed"
