# Ghost for macOS (`packages/mac`)

Self-contained native Swift Package providing the macOS desktop shell (`GhostApp`), TCC-isolated Apple bridge (`ghost-apple`), and shared client/store library (`GhostCore`) using Apple system frameworks only (zero third-party Swift dependencies).

## Targets

- **`GhostCore`**: `ghostd` (`127.0.0.1:7717`) and `for-youd` (`127.0.0.1:7719`) async HTTP/SSE client, strict `0600` bearer-token & XDG config resolver, `GHOST_SOURCES` JSONL writer + native macOS deep links, strictly read-only SQLite readers for Apple Mail (`Envelope Index` + `.emlx`) and Apple Notes (`NoteStore.sqlite` + RFC 1952 gzip/protobuf decoder), and LaunchAgent plist generator/validator.
- **`ghost-apple`**: Signed CLI bridge isolating Full Disk Access (Mail/Notes), EventKit (Calendar), Contacts, and bounded `osascript` Automation away from Ghost's `bash` tool.
- **`GhostApp`**: Native SwiftUI + AppKit desktop shell with a non-activating floating `NSPanel` (`Option+Space`, Liquid Glass on macOS 26+ with `.ultraThinMaterial` fallback on macOS 15), inline push-to-talk dictation (`SpeechAnalyzer` on macOS 26+ with `SFSpeechRecognizer` fallback), `MenuBarExtra` showing active lanes + ranked **For you** inbox with 1-click reversible actions and Undo, `AppIntents` (`AskGhostIntent`, `OpenGhostBarIntent`, `RunDailyReviewIntent`), `UNUserNotificationCenter` interactive actions, and `SMAppService` LaunchAgent controls.

## Build & test

Requires macOS 15+ (Apple Silicon recommended) with Xcode 16+ / Swift 6+.

```sh
cd packages/mac
swift build
swift test
```

Run release builds:

```sh
cd packages/mac
swift build -c release
.build/release/ghost-apple doctor --json
```

## Signing & TCC setup

Isolate Full Disk Access away from `ghostd` and interactive shells:

1. Sign `ghost-apple` and `Ghost.app` with your Developer ID or local Apple Development certificate so macOS preserves TCC grants across rebuilds:
   ```sh
   codesign --force --options runtime --sign "Apple Development" .build/release/ghost-apple
   ```
2. Grant **Full Disk Access** only to the signed `ghost-apple` binary (System Settings > Privacy & Security > Full Disk Access) if you want read-only Apple Mail `Envelope Index` and Apple Notes `NoteStore.sqlite` queries.
3. Calendar (`EventKit`) and Contacts (`Contacts.framework`) prompt cleanly on first use without Full Disk Access.
4. Verify readiness:
   ```sh
   ghost-apple doctor --json
   ```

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

Install the macOS skill into `~/.agents/skills/macos/` so Ghost's 3-tool contract discovers `ghost-apple`, `imsg`, `remindctl`, `memo`, `mdfind`, `shortcuts`, and `intents-mcp` on demand without adding extra model tools:

```sh
mkdir -p ~/.agents/skills/macos
cp skills/macos/SKILL.md ~/.agents/skills/macos/SKILL.md
```
