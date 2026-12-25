# Ghost for macOS (`packages/mac`)

Self-contained native Swift Package providing the macOS desktop shell (`GhostApp`), TCC-isolated Apple bridge (`ghost-apple`), and shared client/store library (`GhostCore`) using Apple system frameworks only (zero third-party Swift dependencies).

## Targets

- **`GhostCore`**: `ghostd` (`127.0.0.1:7717`) and `for-youd` (`127.0.0.1:7719`) async HTTP/SSE client, strict `0600` bearer-token & XDG config resolver, `GHOST_SOURCES` JSONL writer + native macOS deep links, strictly read-only SQLite readers for Apple Mail (`Envelope Index` + `.emlx`), Apple Messages (`chat.db` + `attributedBody` `NSKeyedArchiver`/`typedstream` decoder), and Apple Notes (`NoteStore.sqlite` + RFC 1952 gzip/protobuf decoder), commit-pinned `models.lock` resumable SHA-256 downloader, pure-Foundation `dlopen` LiteRT-LM + Core AI loader with persistent `litert-cache/` and `runtime.lock`, app-name dictation vocabulary scanner, and LaunchAgent plist generator/validator.
- **`ghost-apple`**: Signed CLI bridge isolating Full Disk Access (Mail, Messages, Notes), EventKit (Calendar, Reminders), Contacts, and bounded `osascript` Automation away from Ghost's `bash` tool — zero unofficial third-party Mac CLI wrappers.
- **`GhostApp`**: Native SwiftUI + AppKit desktop shell with a non-activating floating `NSPanel` (`Option+Space`, Liquid Glass on macOS 26+ with `.ultraThinMaterial` fallback on macOS 15), inline push-to-talk dictation (`SpeechAnalyzer` on macOS 26+ with `SFSpeechRecognizer` fallback), `MenuBarExtra` showing active lanes + ranked **For you** inbox with 1-click reversible actions and Undo, `AppIntents` (`AskGhostIntent`, `OpenGhostBarIntent`, `RunDailyReviewIntent`), `UNUserNotificationCenter` interactive actions, and `SMAppService` LaunchAgent controls.

## Build & test

Requires macOS 15+ (Apple Silicon recommended) with Xcode 16+ / Swift 6+.

```sh
cd packages/mac
swift build
swift test
```

Run release builds and assemble `Ghost.app` + `ghost-macos-arm64.tar.gz`:

```sh
cargo build -p ghostd --release --locked
(cd packages/mac && swift build -c release)
bash packages/mac/scripts/bundle-app.sh --out-dir dist/macos
dist/macos/Ghost.app/Contents/Helpers/ghost-apple doctor --json
```

## App bundle & release archive (`scripts/bundle-app.sh`)

`packages/mac/scripts/bundle-app.sh` assembles a self-contained `Ghost.app` bundle, signs executables inside-out, verifies the signature (`codesign --verify --deep --strict`), and writes `ghost-macos-arm64.tar.gz` + `SHA256SUMS`:

- `Contents/Info.plist` — `CFBundleIdentifier=com.ferdousbhai.ghost`, `LSUIElement=true`, `LSMinimumSystemVersion=15.0`, and TCC usage strings for Speech, Microphone, Calendar, Reminders, Contacts, and AppleEvents.
- `Contents/MacOS/GhostApp` — SwiftUI/AppKit prompt bar and menu bar agent.
- `Contents/Helpers/{ghost-apple,ghostd,ghost}` — TCC-isolated Apple bridge, loopback daemon, and `ghost` CLI.
- `Contents/Library/LaunchAgents/{com.ferdousbhai.ghostd,com.ferdousbhai.litert-lm,com.ferdousbhai.ghost-review}.plist` — `SMAppService`-managed agents (`ghostd` and `ghost-review` use `BundleProgram`; `litert-lm` strictly binds `127.0.0.1:9379` with no `--backend` flag).
- `Contents/Resources/GhostApp.entitlements` — checked-in Hardened Runtime entitlements (`Resources/GhostApp.entitlements`: non-sandboxed, audio input, Calendar, Contacts, AppleEvents; zero JIT/dyld/library-validation relaxations).
- `Contents/Resources/litert-lm.config.json`, `Contents/Resources/models.lock`, `Contents/Resources/runtime.lock`, and `Contents/Resources/skills/macos/SKILL.md` (plus optional staged `Contents/Frameworks/liblitert-lm.dylib` and `libLiteRtDispatch_AppleCoreAI.dylib`).

### Signing & TCC setup

Isolate Full Disk Access away from `ghostd` and interactive shells:

1. Default CI/dev bundling signs ad-hoc (`CODESIGN_IDENTITY=-`). For production Developer ID or local Apple Development signing (with Hardened Runtime `--options runtime` and `--timestamp` on Developer ID):
   ```sh
   CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
     bash packages/mac/scripts/bundle-app.sh --out-dir dist/macos
   ```
2. Grant **Full Disk Access** only to the signed `ghost-apple` binary (`Ghost.app/Contents/Helpers/ghost-apple` in System Settings > Privacy & Security > Full Disk Access) if you want read-only Apple Mail (`Envelope Index`), Apple Messages (`chat.db`), and Apple Notes (`NoteStore.sqlite`) queries.
3. Calendar (`EventKit`), Reminders (`EventKit`), and Contacts (`Contacts.framework`) prompt cleanly on first use without Full Disk Access.
4. Verify readiness:
   ```sh
   /Applications/Ghost.app/Contents/Helpers/ghost-apple doctor --json
   ```

## Installing from a GitHub Release or Homebrew Cask

Download `ghost-macos-arm64.tar.gz` and `SHA256SUMS` from GitHub Releases, verify the SHA-256 digest before extracting, then copy `Ghost.app` to `/Applications`:

```sh
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/latest/download/ghost-macos-arm64.tar.gz
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/latest/download/SHA256SUMS
grep '  ghost-macos-arm64\.tar\.gz$' SHA256SUMS > ghost-macos-arm64.sha256
shasum -a 256 -c ghost-macos-arm64.sha256
tar -xzf ghost-macos-arm64.tar.gz
cp -R Ghost.app /Applications/Ghost.app
```

A ready-to-publish Homebrew Cask template ships at `contrib/homebrew/ghost.rb` (pointing at the GitHub release `ghost-macos-arm64.tar.gz` tarball with explicit SHA-256 pinning and linking `ghost`, `ghostd`, and `ghost-apple` from `Ghost.app/Contents/Helpers/`).

## LaunchAgents (`contrib/launchd/`)

Three ready-to-install LaunchAgent templates ship in `contrib/launchd/`:

- `com.ferdousbhai.ghostd.plist` — runs `ghostd` on `127.0.0.1:7717` with `LITERT_LM_BASE_URL=http://127.0.0.1:9379`.
- `com.ferdousbhai.litert-lm.plist` — runs `litert-lm serve --host 127.0.0.1 --port 9379` (strictly loopback-bound, reading `~/.litert-lm/config.json` from `contrib/launchd/litert-lm.config.json` for backend selection such as `"backend": "npu"`).
- `com.ferdousbhai.ghost-review.plist` — runs daily review at `09:00` local time.

Install into `~/Library/LaunchAgents/`:

```sh
mkdir -p ~/Library/LaunchAgents ~/.litert-lm
cp contrib/launchd/litert-lm.config.json ~/.litert-lm/config.json
cp contrib/launchd/com.ferdousbhai.ghostd.plist ~/Library/LaunchAgents/
cp contrib/launchd/com.ferdousbhai.litert-lm.plist ~/Library/LaunchAgents/
cp contrib/launchd/com.ferdousbhai.ghost-review.plist ~/Library/LaunchAgents/
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.ferdousbhai.ghostd.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.ferdousbhai.litert-lm.plist
```

## Progressive-disclosure skill

Install the macOS skill into `~/.agents/skills/macos/` so Ghost's 3-tool contract discovers `ghost-apple`, built-in macOS CLIs (`mdfind`, `mdls`, `shortcuts`, `/usr/bin/trash`, `open`), and official optional CLIs (`gwscli`, `gh`, `hey`) on demand without adding extra model tools or unofficial third-party wrappers:

```sh
mkdir -p ~/.agents/skills/macos
cp skills/macos/SKILL.md ~/.agents/skills/macos/SKILL.md
```
