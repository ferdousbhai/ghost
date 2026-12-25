#!/usr/bin/env bash
# Assemble Ghost.app for Apple Silicon macOS, sign it inside-out, and package
# ghost-macos-arm64.tar.gz + SHA256SUMS.
#
# Compatible with macOS Bash 3.2 + BSD tar/shasum as well as Linux GNU tools
# (use --skip-codesign for cross-platform bundle layout tests).
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: bundle-app.sh [options]

Options:
  --version <x.y.z>         Bundle version (default: workspace Cargo.toml version)
  --out-dir <dir>           Output directory (default: <repo>/dist/macos)
  --ghost-app <path>        Path to GhostApp executable
  --ghost-apple <path>      Path to ghost-apple executable
  --ghostd <path>           Path to ghostd executable
  --ghost <path>            Path to ghost CLI executable
  --litert-lib <path>       Optional path to liblitert-lm.dylib (staged into Contents/Frameworks)
  --litert-dispatch <path>  Optional path to libLiteRtDispatch_AppleCoreAI.dylib
  --codesign-identity <id>  Signing identity (default: $CODESIGN_IDENTITY or "-" ad-hoc)
  --skip-codesign           Assemble bundle without invoking codesign (for fixture tests)
  --no-archive              Assemble Ghost.app only (skip tarball and SHA256SUMS)
  -h, --help                Show this help
EOF
}

die() {
  printf 'bundle-app.sh: %s\n' "$1" >&2
  exit 1
}

resolve_dir() {
  (CDPATH='' cd -- "$1" && pwd -P)
}

resolve_file() {
  local target="$1"
  local dir base
  dir="$(dirname -- "$target")"
  base="$(basename -- "$target")"
  printf '%s/%s\n' "$(resolve_dir "$dir")" "$base"
}

read_workspace_version() {
  awk '
    /^\[/ { in_package = ($0 == "[workspace.package]") }
    in_package && /^version[[:space:]]*=/ {
      gsub(/^[^"]*"|"[^"]*$/, "")
      print
      exit
    }
  ' "$1/Cargo.toml"
}

validate_version() {
  local ver="$1"
  local semver_re='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
  if [[ ! "$ver" =~ $semver_re || "$ver" == "0.0.0" ]]; then
    die "invalid release version: \"$ver\""
  fi
}

find_swift_bin() {
  local name="$1"
  if [[ -x "$mac_root/.build/release/$name" ]]; then
    printf '%s\n' "$mac_root/.build/release/$name"
  elif [[ -x "$mac_root/.build/arm64-apple-macosx/release/$name" ]]; then
    printf '%s\n' "$mac_root/.build/arm64-apple-macosx/release/$name"
  else
    printf '%s\n' "$mac_root/.build/release/$name"
  fi
}

sha256_write() {
  local file="$1"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -- "$file"
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "$file"
  else
    die "neither shasum nor sha256sum is available"
  fi
}

sha256_verify() {
  local sums="$1"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -c "$sums"
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "$sums"
  else
    die "neither shasum nor sha256sum is available"
  fi
}

script_dir="$(resolve_dir "$(dirname -- "${BASH_SOURCE[0]}")")"
mac_root="$(resolve_dir "$script_dir/..")"
repo_root="$(resolve_dir "$mac_root/../..")"

version="${GHOST_VERSION:-}"
out_dir="${GHOST_OUT_DIR:-$repo_root/dist/macos}"
ghost_app_bin="${GHOST_APP_BIN:-}"
ghost_apple_bin="${GHOST_APPLE_BIN:-}"
ghostd_bin="${GHOSTD_BIN:-}"
ghost_bin="${GHOST_BIN:-}"
litert_lib_bin="${GHOST_LITERT_LIB:-}"
litert_dispatch_bin="${GHOST_LITERT_DISPATCH_LIB:-}"
codesign_identity="${CODESIGN_IDENTITY:--}"
skip_codesign=0
no_archive=0

while (( $# > 0 )); do
  case "$1" in
    --version)
      (( $# >= 2 )) || die "--version requires an argument"
      version="$2"
      shift 2
      ;;
    --out-dir)
      (( $# >= 2 )) || die "--out-dir requires an argument"
      out_dir="$2"
      shift 2
      ;;
    --ghost-app)
      (( $# >= 2 )) || die "--ghost-app requires an argument"
      ghost_app_bin="$2"
      shift 2
      ;;
    --ghost-apple)
      (( $# >= 2 )) || die "--ghost-apple requires an argument"
      ghost_apple_bin="$2"
      shift 2
      ;;
    --ghostd)
      (( $# >= 2 )) || die "--ghostd requires an argument"
      ghostd_bin="$2"
      shift 2
      ;;
    --ghost)
      (( $# >= 2 )) || die "--ghost requires an argument"
      ghost_bin="$2"
      shift 2
      ;;
    --litert-lib)
      (( $# >= 2 )) || die "--litert-lib requires an argument"
      litert_lib_bin="$2"
      shift 2
      ;;
    --litert-dispatch)
      (( $# >= 2 )) || die "--litert-dispatch requires an argument"
      litert_dispatch_bin="$2"
      shift 2
      ;;
    --codesign-identity)
      (( $# >= 2 )) || die "--codesign-identity requires an argument"
      codesign_identity="$2"
      shift 2
      ;;
    --skip-codesign)
      skip_codesign=1
      shift
      ;;
    --no-archive)
      no_archive=1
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

if [[ -z "$version" ]]; then
  version="$(read_workspace_version "$repo_root")"
fi
validate_version "$version"

if [[ -z "$ghost_app_bin" ]]; then
  ghost_app_bin="$(find_swift_bin GhostApp)"
fi
if [[ -z "$ghost_apple_bin" ]]; then
  ghost_apple_bin="$(find_swift_bin ghost-apple)"
fi
if [[ -z "$ghostd_bin" ]]; then
  ghostd_bin="$repo_root/target/release/ghostd"
fi
if [[ -z "$ghost_bin" ]]; then
  ghostd_dir="$(dirname -- "$ghostd_bin")"
  if [[ -x "$ghostd_dir/ghost" ]]; then
    ghost_bin="$ghostd_dir/ghost"
  else
    ghost_bin="$repo_root/target/release/ghost"
  fi
fi

[[ -x "$ghost_app_bin" ]] || die "GhostApp executable not found or not executable: $ghost_app_bin"
[[ -x "$ghost_apple_bin" ]] || die "ghost-apple executable not found or not executable: $ghost_apple_bin"
[[ -x "$ghostd_bin" ]] || die "ghostd executable not found or not executable: $ghostd_bin"
[[ -x "$ghost_bin" ]] || die "ghost executable not found or not executable: $ghost_bin"

entitlements_src="$mac_root/Resources/GhostApp.entitlements"
litert_config_src="$mac_root/contrib/launchd/litert-lm.config.json"
models_lock_src="$mac_root/Resources/models.lock"
runtime_lock_src="$mac_root/Resources/runtime.lock"
skill_src="$mac_root/skills/macos/SKILL.md"

[[ -f "$entitlements_src" ]] || die "missing entitlements file: $entitlements_src"
[[ -f "$litert_config_src" ]] || die "missing LiteRT-LM config: $litert_config_src"
[[ -f "$models_lock_src" ]] || die "missing models.lock: $models_lock_src"
[[ -f "$runtime_lock_src" ]] || die "missing runtime.lock: $runtime_lock_src"
[[ -f "$skill_src" ]] || die "missing macOS skill: $skill_src"

if [[ -z "$litert_lib_bin" && -f "$mac_root/Resources/Frameworks/liblitert-lm.dylib" ]]; then
  litert_lib_bin="$mac_root/Resources/Frameworks/liblitert-lm.dylib"
fi
if [[ -z "$litert_dispatch_bin" && -f "$mac_root/Resources/Frameworks/libLiteRtDispatch_AppleCoreAI.dylib" ]]; then
  litert_dispatch_bin="$mac_root/Resources/Frameworks/libLiteRtDispatch_AppleCoreAI.dylib"
fi
if [[ -n "$litert_lib_bin" ]]; then
  [[ -f "$litert_lib_bin" ]] || die "litert-lm dylib not found: $litert_lib_bin"
  litert_lib_bin="$(resolve_file "$litert_lib_bin")"
fi
if [[ -n "$litert_dispatch_bin" ]]; then
  [[ -f "$litert_dispatch_bin" ]] || die "Apple Core AI dispatch dylib not found: $litert_dispatch_bin"
  litert_dispatch_bin="$(resolve_file "$litert_dispatch_bin")"
fi

ghost_app_bin="$(resolve_file "$ghost_app_bin")"
ghost_apple_bin="$(resolve_file "$ghost_apple_bin")"
ghostd_bin="$(resolve_file "$ghostd_bin")"
ghost_bin="$(resolve_file "$ghost_bin")"

work="$(mktemp -d "${TMPDIR:-/tmp}/ghost-bundle.XXXXXX")"
cleanup() {
  rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

stage_app="$work/Ghost.app"
contents="$stage_app/Contents"

mkdir -p \
  "$contents/MacOS" \
  "$contents/Helpers" \
  "$contents/Library/LaunchAgents" \
  "$contents/Resources/skills/macos"

printf 'APPL????' > "$contents/PkgInfo"

install -m 755 -- "$ghost_app_bin" "$contents/MacOS/GhostApp"
install -m 755 -- "$ghost_apple_bin" "$contents/Helpers/ghost-apple"
install -m 755 -- "$ghostd_bin" "$contents/Helpers/ghostd"
install -m 755 -- "$ghost_bin" "$contents/Helpers/ghost"

install -m 644 -- "$litert_config_src" "$contents/Resources/litert-lm.config.json"
install -m 644 -- "$models_lock_src" "$contents/Resources/models.lock"
install -m 644 -- "$runtime_lock_src" "$contents/Resources/runtime.lock"
install -m 644 -- "$skill_src" "$contents/Resources/skills/macos/SKILL.md"
install -m 644 -- "$entitlements_src" "$contents/Resources/GhostApp.entitlements"

if [[ -n "$litert_lib_bin" || -n "$litert_dispatch_bin" ]]; then
  mkdir -p "$contents/Frameworks"
  if [[ -n "$litert_lib_bin" ]]; then
    install -m 755 -- "$litert_lib_bin" "$contents/Frameworks/liblitert-lm.dylib"
  fi
  if [[ -n "$litert_dispatch_bin" ]]; then
    install -m 755 -- "$litert_dispatch_bin" "$contents/Frameworks/libLiteRtDispatch_AppleCoreAI.dylib"
  fi
fi

cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>Ghost</string>
	<key>CFBundleExecutable</key>
	<string>GhostApp</string>
	<key>CFBundleIdentifier</key>
	<string>com.ferdousbhai.ghost</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Ghost</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${version}</string>
	<key>CFBundleVersion</key>
	<string>${version}</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.productivity</string>
	<key>LSMinimumSystemVersion</key>
	<string>15.0</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSAppleEventsUsageDescription</key>
	<string>Ghost uses Apple Events through ghost-apple to create unsent Apple Mail drafts, archive or trash messages you approve, send confirmed Apple Messages, and create Apple Notes.</string>
	<key>NSCalendarsFullAccessUsageDescription</key>
	<string>Ghost reads your upcoming events and creates events you confirm via ghost-apple.</string>
	<key>NSCalendarsUsageDescription</key>
	<string>Ghost reads your upcoming events and creates events you confirm via ghost-apple.</string>
	<key>NSContactsUsageDescription</key>
	<string>Ghost looks up people and addresses through ghost-apple before drafting messages you request.</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSMicrophoneUsageDescription</key>
	<string>Ghost uses your microphone for on-device push-to-talk dictation in the floating prompt bar.</string>
	<key>NSPrincipalClass</key>
	<string>NSApplication</string>
	<key>NSRemindersFullAccessUsageDescription</key>
	<string>Ghost reads your Reminders and adds, completes, or uncompletes items you approve via ghost-apple.</string>
	<key>NSRemindersUsageDescription</key>
	<string>Ghost reads your Reminders and adds, completes, or uncompletes items you approve via ghost-apple.</string>
	<key>NSSpeechRecognitionUsageDescription</key>
	<string>Ghost uses on-device speech recognition to transcribe push-to-talk prompts in the floating bar.</string>
	<key>NSSupportsAutomaticTermination</key>
	<false/>
	<key>NSSupportsSuddenTermination</key>
	<false/>
</dict>
</plist>
EOF

# Bundled SMAppService LaunchAgents inside Contents/Library/LaunchAgents/.
# ghostd and ghost-review execute bundled helpers via BundleProgram;
# litert-lm strictly binds loopback 127.0.0.1:9379 and reads ~/.litert-lm/config.json (never --backend).
cat > "$contents/Library/LaunchAgents/com.ferdousbhai.ghostd.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AssociatedBundleIdentifiers</key>
	<array>
		<string>com.ferdousbhai.ghost</string>
	</array>
	<key>BundleProgram</key>
	<string>Contents/Helpers/ghostd</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>LITERT_LM_BASE_URL</key>
		<string>http://127.0.0.1:9379</string>
		<key>PATH</key>
		<string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
	</dict>
	<key>KeepAlive</key>
	<true/>
	<key>Label</key>
	<string>com.ferdousbhai.ghostd</string>
	<key>ProcessType</key>
	<string>Background</string>
	<key>ProgramArguments</key>
	<array>
		<string>ghostd</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>StandardErrorPath</key>
	<string>/tmp/ghostd.err.log</string>
	<key>StandardOutPath</key>
	<string>/tmp/ghostd.out.log</string>
</dict>
</plist>
EOF

cat > "$contents/Library/LaunchAgents/com.ferdousbhai.litert-lm.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AssociatedBundleIdentifiers</key>
	<array>
		<string>com.ferdousbhai.ghost</string>
	</array>
	<key>KeepAlive</key>
	<true/>
	<key>Label</key>
	<string>com.ferdousbhai.litert-lm</string>
	<key>ProcessType</key>
	<string>Background</string>
	<key>ProgramArguments</key>
	<array>
		<string>/opt/homebrew/bin/litert-lm</string>
		<string>serve</string>
		<string>--host</string>
		<string>127.0.0.1</string>
		<string>--port</string>
		<string>9379</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>StandardErrorPath</key>
	<string>/tmp/litert-lm.err.log</string>
	<key>StandardOutPath</key>
	<string>/tmp/litert-lm.out.log</string>
</dict>
</plist>
EOF

cat > "$contents/Library/LaunchAgents/com.ferdousbhai.ghost-review.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AssociatedBundleIdentifiers</key>
	<array>
		<string>com.ferdousbhai.ghost</string>
	</array>
	<key>BundleProgram</key>
	<string>Contents/Helpers/ghost</string>
	<key>KeepAlive</key>
	<false/>
	<key>Label</key>
	<string>com.ferdousbhai.ghost-review</string>
	<key>ProcessType</key>
	<string>Background</string>
	<key>ProgramArguments</key>
	<array>
		<string>ghost</string>
		<string>say</string>
		<string>--aside</string>
		<string>Run daily review (ghost help review)</string>
	</array>
	<key>RunAtLoad</key>
	<false/>
	<key>StandardErrorPath</key>
	<string>/tmp/ghost-review.err.log</string>
	<key>StandardOutPath</key>
	<string>/tmp/ghost-review.out.log</string>
	<key>StartCalendarInterval</key>
	<dict>
		<key>Hour</key>
		<integer>9</integer>
		<key>Minute</key>
		<integer>0</integer>
	</dict>
</dict>
</plist>
EOF

if command -v plutil >/dev/null 2>&1; then
  for plist in \
    "$contents/Info.plist" \
    "$contents/Resources/GhostApp.entitlements" \
    "$contents/Library/LaunchAgents/com.ferdousbhai.ghostd.plist" \
    "$contents/Library/LaunchAgents/com.ferdousbhai.litert-lm.plist" \
    "$contents/Library/LaunchAgents/com.ferdousbhai.ghost-review.plist"; do
    plutil -lint "$plist" >/dev/null
  done
fi

if (( skip_codesign == 0 )); then
  command -v codesign >/dev/null 2>&1 || die "codesign not found (run on macOS or pass --skip-codesign)"

  entitlements_dst="$contents/Resources/GhostApp.entitlements"
  if [[ "$codesign_identity" == "-" ]]; then
    if [[ -d "$contents/Frameworks" ]]; then
      for dylib in "$contents/Frameworks"/*.dylib; do
        if [[ -f "$dylib" ]]; then
          codesign --force --sign - "$dylib"
        fi
      done
    fi
    codesign --force --sign - "$contents/Helpers/ghostd"
    codesign --force --sign - "$contents/Helpers/ghost"
    codesign --force --sign - --entitlements "$entitlements_dst" "$contents/Helpers/ghost-apple"
    codesign --force --sign - --entitlements "$entitlements_dst" "$stage_app"
  else
    sign_flags=(--force --options runtime --sign "$codesign_identity")
    if [[ "$codesign_identity" == Developer\ ID* || "${CODESIGN_TIMESTAMP:-0}" == "1" ]]; then
      sign_flags+=(--timestamp)
    fi
    if [[ -d "$contents/Frameworks" ]]; then
      for dylib in "$contents/Frameworks"/*.dylib; do
        if [[ -f "$dylib" ]]; then
          codesign "${sign_flags[@]}" "$dylib"
        fi
      done
    fi
    codesign "${sign_flags[@]}" "$contents/Helpers/ghostd"
    codesign "${sign_flags[@]}" "$contents/Helpers/ghost"
    codesign "${sign_flags[@]}" --entitlements "$entitlements_dst" "$contents/Helpers/ghost-apple"
    codesign "${sign_flags[@]}" --entitlements "$entitlements_dst" "$stage_app"
  fi
  codesign --verify --deep --strict --verbose=2 "$stage_app"
fi

mkdir -p "$out_dir"
out_dir="$(resolve_dir "$out_dir")"
rm -rf -- "$out_dir/Ghost.app"
mv -- "$stage_app" "$out_dir/Ghost.app"

if (( no_archive == 0 )); then
  archive_name="ghost-macos-arm64.tar.gz"
  tmp_archive="$work/$archive_name"
  COPYFILE_DISABLE=1 tar -czf "$tmp_archive" -C "$out_dir" Ghost.app
  mv -- "$tmp_archive" "$out_dir/$archive_name"
  (
    cd -- "$out_dir"
    sha256_write "$archive_name" > SHA256SUMS
    sha256_verify SHA256SUMS >/dev/null
  )
  printf 'Bundled Ghost.app (%s) -> %s/%s\n' "$version" "$out_dir" "$archive_name"
else
  printf 'Bundled Ghost.app (%s) -> %s/Ghost.app\n' "$version" "$out_dir"
fi
