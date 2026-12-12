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
for command in bash awk cat cp cut jq mktemp rm sha256sum tar gzip vercmp; do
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

# The install command in the docs runs the installer only after checking it: a
# release's install.sh by its version, with the SHA-256 it must have. No page
# pipes a download into a shell. Each pinned version's SHA-256 must match that
# released tag's install.sh (or this tree's when the tag has not been cut yet),
# so edits to install.sh on master do not break the live install command ahead
# of a release. publish.sh refuses a release whose docs do not pin its install.sh.
pkg_version="$(bash packaging/release/verify-release-version.sh .)"
has_git=0
shallow=0
if command -v git >/dev/null 2>&1 && [[ "$(git rev-parse --show-toplevel 2>/dev/null || true)" == "$PWD" ]]; then
  has_git=1
  [[ "$(git rev-parse --is-shallow-repository)" != true ]] || shallow=1
fi
pinned=0
for page in README.md CONTRACTS.md docs/*.md packaging/release/README.md packages/*/README.md; do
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
      grep -qF "echo \"$expected_sha  install.sh\" | sha256sum -c && bash install.sh" "$page" \
        || { echo "$page downloads v$version's install.sh without checking it against $expected_src SHA-256" >&2; exit 1; }
    else
      grep -Eq '^echo "[0-9a-f]{64}  install\.sh" \| sha256sum -c && bash install\.sh$' "$page" \
        || { echo "$page downloads v$version's install.sh without checking its SHA-256" >&2; exit 1; }
    fi
    pinned=$((pinned + 1))
  done < <(sed -n 's|^curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v\([0-9.]*\)/install.sh$|\1|p' "$page")
done
(( pinned >= 1 )) || { echo "No page has a checked install command" >&2; exit 1; }

echo "install.sh test passed"
