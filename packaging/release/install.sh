#!/usr/bin/env bash
# Install Ghost's latest release on Omarchy Linux or Apple Silicon macOS (15+):
# Download this script from a release, check its SHA-256 against the release
# notes, then run `bash install.sh` (see docs/getting-started.md or docs/macos.md).
#
# On Omarchy Linux:
#   Omarchy's package repository is Ghost's install path; this is the same
#   install, ahead of it. When the repository already has the latest release,
#   it installs from there. Otherwise it builds Omarchy's own recipe for that
#   release (pkgbuilds/ghost, attached to the release as ghost-recipe.tar.gz)
#   with makepkg: the same `ghost` package, so `omarchy update` takes over from
#   there once the repository catches up. Then it runs the Install menu's own
#   steps (omarchy-install-ai-ghost, from the same release): start ghostd for
#   this login. Run it as yourself; it asks for your password where pacman
#   needs it.
#
# On Apple Silicon macOS (15+):
#   Downloads ghost-macos-arm64.tar.gz and SHA256SUMS, verifies the exact
#   SHA-256 digest before extracting, installs Ghost.app atomically into
#   /Applications/Ghost.app (or ~/Applications/Ghost.app with --user or when
#   /Applications is not writable), symlinks ghost, ghostd, and icloud into
#   ~/.local/bin, and installs ~/.agents/skills/macos/SKILL.md. No sudo needed.
set -euo pipefail

repository=ferdousbhai/ghost
user_install=0
version_override=""
work=""
staged_app=""

die() {
  printf 'ghost install: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Usage: bash install.sh [options]

Options (macOS):
  --user               Install Ghost.app into ~/Applications instead of /Applications
  --version <x.y.z>    Install a specific release version (or set GHOST_VERSION)
  -h, --help           Show this help
EOF
}

while (( $# > 0 )); do
  case "$1" in
    --user)
      user_install=1
      shift
      ;;
    --version)
      (( $# >= 2 )) || die "--version requires a version argument."
      version_override="$2"
      shift 2
      ;;
    --version=*)
      version_override="${1#--version=}"
      [[ -n "$version_override" ]] || die "--version requires a version argument."
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1"
      ;;
  esac
done

# shellcheck disable=SC2329
cleanup_macos() {
  [[ -z "${staged_app:-}" ]] || rm -rf -- "$staged_app"
  [[ -z "${work:-}" ]] || rm -rf -- "$work"
}

install_macos() {
  (( EUID != 0 )) || die "run this as yourself, not root (no sudo needed on macOS)."

  local arch
  arch="$(uname -m)"
  if [[ "$arch" != arm64 ]]; then
    die "Ghost for macOS requires Apple Silicon (arm64) on macOS 15+; detected $arch."
  fi

  if command -v sw_vers >/dev/null 2>&1; then
    local macos_ver macos_major digits_re
    macos_ver="$(sw_vers -productVersion 2>/dev/null || true)"
    macos_major="${macos_ver%%.*}"
    digits_re='^[0-9]+$'
    if [[ "$macos_major" =~ $digits_re ]] && (( macos_major < 15 )); then
      die "Ghost for macOS requires macOS 15 or newer (Apple Silicon); detected macOS $macos_ver."
    fi
  fi

  local tool
  for tool in curl tar awk mktemp; do
    command -v "$tool" >/dev/null || die "$tool is missing."
  done
  if ! command -v shasum >/dev/null 2>&1 && ! command -v sha256sum >/dev/null 2>&1; then
    die "shasum or sha256sum is required for SHA-256 verification."
  fi

  local req_version="${version_override:-${GHOST_VERSION:-}}"
  local ver_re='^v[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$'
  local tag=""
  if [[ -n "$req_version" ]]; then
    tag="v${req_version#v}"
    [[ "$tag" =~ $ver_re ]] || die "invalid release version: $req_version"
  else
    local release_json=""
    release_json="$(curl -fsSL "https://api.github.com/repos/$repository/releases/latest" 2>/dev/null || true)"
    if [[ -n "$release_json" ]]; then
      if command -v jq >/dev/null 2>&1; then
        tag="$(printf '%s\n' "$release_json" | jq -r '.tag_name // empty' 2>/dev/null || true)"
      else
        tag="$(printf '%s\n' "$release_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
      fi
    fi
    if [[ ! "$tag" =~ $ver_re ]]; then
      local latest_url=""
      latest_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$repository/releases/latest" 2>/dev/null || true)"
      case "$latest_url" in
        */releases/tag/v*)
          tag="${latest_url##*/releases/tag/}"
          tag="${tag%%[?#]*}"
          ;;
      esac
    fi
    [[ "$tag" =~ $ver_re ]] || die "could not find Ghost's latest release."
  fi

  local version="${tag#v}"
  local assets="https://github.com/$repository/releases/download/$tag"
  local archive="ghost-macos-arm64.tar.gz"
  local tmp_base="${TMPDIR:-/tmp}"
  tmp_base="${tmp_base%/}"

  work="$(mktemp -d "${tmp_base}/ghost-install.XXXXXX")"
  trap cleanup_macos EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  curl -fsSL -o "$work/SHA256SUMS" "$assets/SHA256SUMS" \
    || die "could not download release SHA256SUMS for $tag."
  curl -fsSL -o "$work/$archive" "$assets/$archive" \
    || die "could not download $archive for $tag."

  local line hex hex_re
  line="$(awk -v target="$archive" '$2 == target || $2 == "*" target { print $1 "  " target; exit }' "$work/SHA256SUMS")"
  [[ -n "$line" ]] || die "release SHA256SUMS has no entry for $archive."
  hex="${line%% *}"
  hex_re='^[0-9a-fA-F]{64}$'
  [[ "$hex" =~ $hex_re ]] || die "invalid SHA-256 entry for $archive."
  printf '%s\n' "$line" > "$work/$archive.sha256"
  if command -v shasum >/dev/null 2>&1; then
    (cd -- "$work" && shasum -a 256 -c "$archive.sha256" >/dev/null 2>&1) \
      || die "SHA-256 verification failed for $archive."
  else
    (cd -- "$work" && sha256sum -c --status "$archive.sha256") \
      || die "SHA-256 verification failed for $archive."
  fi

  mkdir -p "$work/extract"
  tar -xzf "$work/$archive" -C "$work/extract"
  [[ ! -L "$work/extract/Ghost.app" && -d "$work/extract/Ghost.app/Contents/Helpers" ]] \
    || die "release archive $archive does not contain Ghost.app."

  local helper
  for helper in ghost ghostd icloud; do
    [[ -x "$work/extract/Ghost.app/Contents/Helpers/$helper" ]] \
      || die "Ghost.app is missing executable helper: $helper."
  done
  [[ -f "$work/extract/Ghost.app/Contents/Resources/skills/macos/SKILL.md" ]] \
    || die "Ghost.app is missing bundled macOS skill."

  local default_app_dir="${GHOST_APP_DIR:-/Applications}"
  local app_dir=""
  if (( user_install )) || [[ ! -d "$default_app_dir" || ! -w "$default_app_dir" ]]; then
    app_dir="$HOME/Applications"
  else
    app_dir="$default_app_dir"
  fi
  mkdir -p "$app_dir"

  local target_app="$app_dir/Ghost.app"
  local backup_app="$app_dir/.Ghost.app.prev.$$"
  staged_app="$app_dir/.Ghost.app.new.$$"
  rm -rf -- "$staged_app" "$backup_app"
  cp -Rp -- "$work/extract/Ghost.app" "$staged_app"
  if [[ -e "$target_app" || -L "$target_app" ]]; then
    mv -- "$target_app" "$backup_app"
    if ! mv -- "$staged_app" "$target_app"; then
      mv -- "$backup_app" "$target_app" || true
      die "failed to install Ghost.app into $app_dir."
    fi
    staged_app=""
    rm -rf -- "$backup_app"
  else
    mv -- "$staged_app" "$target_app"
    staged_app=""
  fi

  local bin_dir="$HOME/.local/bin"
  mkdir -p "$bin_dir"
  for helper in ghost ghostd icloud; do
    ln -sfn -- "$target_app/Contents/Helpers/$helper" "$bin_dir/$helper"
  done

  local skill_dir="$HOME/.agents/skills/macos"
  mkdir -p "$skill_dir"
  cp -f -- "$target_app/Contents/Resources/skills/macos/SKILL.md" "$skill_dir/SKILL.md"

  local in_path=0
  case ":${PATH:-}:" in
    *":$bin_dir:"*|*":$bin_dir/:"*) in_path=1 ;;
  esac

  local open_arg="$target_app"
  case "$open_arg" in
    *' '*) open_arg="\"$open_arg\"" ;;
  esac

  printf 'Installed Ghost.app (%s) to %s\n' "$version" "$target_app"
  if (( in_path )); then
    printf 'Linked ghost, ghostd, icloud -> %s (installed macOS skill)\n' "$bin_dir"
  else
    printf 'Linked ghost, ghostd, icloud -> %s (add %s to PATH; installed macOS skill)\n' "$bin_dir" "$bin_dir"
  fi
  printf 'Next: open %s && ghost setup\n' "$open_arg"
}

if [[ "$(uname -s)" == Darwin ]]; then
  install_macos
  exit 0
fi

(( ! user_install )) || die "--user is only supported on macOS."
[[ -z "$version_override" ]] || die "--version is only supported on macOS."

(( EUID != 0 )) || die "run this as yourself, not root: makepkg refuses root, and sudo is asked for where needed."
command -v omarchy-pkg-add >/dev/null || die "Ghost is an Omarchy app, and this machine is not running Omarchy."
for tool in curl jq makepkg sha256sum vercmp; do
  command -v "$tool" >/dev/null || die "$tool is missing."
done

tag="$(curl -fsSL "https://api.github.com/repos/$repository/releases/latest" | jq -r '.tag_name // empty')"
[[ $tag == v* ]] || die "could not find Ghost's latest release."
version="${tag#v}"
assets="https://github.com/$repository/releases/download/$tag"

installed="$(pacman -Q ghost 2>/dev/null | awk '{print $2}' || true)"
available="$(LC_ALL=C pacman -Si ghost 2>/dev/null | awk '/^Version/{print $3; exit}' || true)"

work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

curl -fsSL -o "$work/SHA256SUMS" "$assets/SHA256SUMS"
verify_asset() {
  local name=$1
  local line
  line="$(awk -v target="$name" '$2 == target || $2 == "*" target { print $1 "  " target; exit }' "$work/SHA256SUMS")"
  [[ -n $line ]] || die "release SHA256SUMS has no entry for $name."
  (cd -- "$work" && printf '%s\n' "$line" | sha256sum -c --status -) \
    || die "SHA-256 verification failed for $name."
}

if [[ -n $installed ]] && (( $(vercmp "${installed%-*}" "$version") >= 0 )); then
  echo "Ghost $installed is already the latest release."
elif [[ -n $available ]] && (( $(vercmp "${available%-*}" "$version") >= 0 )); then
  echo "Installing Ghost $available from Omarchy's package repository..."
  sudo pacman -S --needed --noconfirm ghost
else
  echo "Omarchy's package repository has ${available:-no} Ghost; building $version from its release..."
  curl -fsSL -o "$work/ghost-recipe.tar.gz" "$assets/ghost-recipe.tar.gz"
  verify_asset "ghost-recipe.tar.gz"
  tar -xzf "$work/ghost-recipe.tar.gz" -C "$work"
  # The recipe checks the release archive against its published SHA-256.
  # --nocheck: the release ran these checks when it was published.
  # A cargo that is not pacman's (rustup's, say) builds it as well, and
  # pacman's Rust is not installed beside it.
  [[ ! -x $HOME/.cargo/bin/cargo ]] || PATH="$HOME/.cargo/bin:$PATH"
  cargo="$(command -v cargo || true)"
  if [[ -n $cargo ]] && ! pacman -Qo "$cargo" >/dev/null 2>&1; then
    echo "Building with $cargo."
    mapfile -t needed < <(cd -- "$work/ghost" && makepkg --printsrcinfo \
      | awk '$1 ~ /^(make)?depends$/ && $3 != "cargo" { print $3 }')
    (( ${#needed[@]} )) || die "could not read what Ghost needs from its recipe."
    # Only what is missing, so nothing already installed changes its reason.
    mapfile -t missing < <(pacman -T "${needed[@]}" || true)
    (( ! ${#missing[@]} )) || sudo pacman -S --asdeps --noconfirm "${missing[@]}"
    (cd -- "$work/ghost" && makepkg --nodeps --install --noconfirm --needed --nocheck)
  else
    # --rmdeps: what was installed only to build it goes again afterwards.
    (cd -- "$work/ghost" && makepkg --syncdeps --rmdeps --install --noconfirm --needed --nocheck)
  fi
fi

menu="$work/omarchy-install-ai-ghost"
curl -fsSL -o "$menu" "$assets/omarchy-install-ai-ghost"
verify_asset "omarchy-install-ai-ghost"
bash "$menu"
