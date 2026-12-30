# Ghost for macOS

Design spec, installer, and delivery plan for running Ghost natively on Apple Silicon Macs (macOS 15+) without rebuilding Apple's built-in apps or adding GUI-clicking machinery.

## Install

On Apple Silicon macOS (15+, no `sudo` needed), download and verify `install.sh`, then run it:

```sh
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v0.30.4/install.sh
echo "b54547ea77927f532ce267ca886a07ba2fc061128b9667f2c43d0174e0fbbc80  install.sh" | shasum -a 256 -c && bash install.sh
```

The installer verifies `ghost-macos-arm64.tar.gz` against the release `SHA256SUMS`, installs `Ghost.app` atomically into `/Applications/Ghost.app` (pass `--user` or omit `/Applications` write access for `~/Applications/Ghost.app`; `--version <x.y.z>` or `GHOST_VERSION` pins a release), symlinks `ghost`, `ghostd`, and `icloud` into `~/.local/bin`, and copies `~/.agents/skills/macos/SKILL.md`. Then run `open /Applications/Ghost.app && ghost setup`.

## Core thesis

1. **Same 3-tool contract (zero added tools for Gemma 4).** Keep `bash`, `edit_file`, and `ask_question` (`716` JSON bytes) plus progressive disclosure (`ghost help <topic>`, `ghost world`, `~/.agents/skills`, `GHOST_SOURCES` JSONL). Never dump 50+ raw MCP tool schemas into a 2B–4B local model's prompt.
2. **Files, local databases, frameworks, and CLIs instead of GUI clicking.** Headless read-only SQLite, native Apple frameworks (`EventKit`, `Contacts`, `PhotoKit`), built-in macOS CLIs (`mdfind`, `mdls`, `shortcuts`, `/usr/bin/trash`, `open`, `osascript`), and official upstream CLIs (`gwscli`, `gh`, `hey`, `litert-lm`) are 10–100× faster, never steal focus or open windows, emit clickable `GHOST_SOURCES` cards, and stay provably guardable by `tool_guard.rs`.
3. **NPU-first local inference.** Run fine-tuned Gemma 4 E2B on the Apple Neural Engine (ANE) through LiteRT-LM + Apple Core AI (leaving the GPU free and slashing power draw), with `llama.cpp` Metal (`ghost-agent-e2b` GGUF) as fallback and local `ghost-decision-0.8b` for lane routing, privacy splitting, and injection veto.
4. **Shared Rust daemons, native SwiftUI shell.** Reuse `ghostd`, `ghost`, `for-youd`, and `ghost-models` across Linux and macOS; build only a native SwiftUI/AppKit `Ghost.app` (`packages/mac`) replacing GTK4 `ghost-bar` and the Omarchy QML bar plugin.

## Tradeoffs

| Layer / Option | Latency / Throughput | Disk Size | Peak RAM | Cost / Power | Safety & Caveats |
|---|---|---:|---:|---|---|
| **LiteRT-LM + Core AI (ANE)** (`Gemma 4 E2B` `.litertlm`) | 1.5× faster long-context prefill vs LiteRT GPU; ~40–65 tok/s class | ~1.2–1.8 GiB | ~1.5–2.0 GiB | $0; 13.2× less energy (22.6 J vs 300.3 J on M4 Pro), GPU 100% free | Requires **macOS 27+** Apple Silicon; `litert-torch` export requires frozen Per-Layer Embeddings (PLE) + post-export tool-call parity eval; always bind `litert-lm serve --host 127.0.0.1` |
| **`llama.cpp` Metal / MLX** (`Gemma 4 E2B` GGUF) | ~30–65 tok/s decode | `3.17 GiB` + `940 MiB` `mmproj` | ~4.5–5.5 GiB | $0; uses GPU (~15–25 W under load) | Proven (`65/77` / `84.4%`, `0` real safety errors); works on macOS 15–27; baseline parity reference |
| **Apple `fm serve`** (macOS 27 Foundation Models CLI) | Fast local TTFT | 0 B (OS built-in) | Shared OS | $0; OS-managed | Zero-download baseline only; cannot fine-tune for Ghost's 3-tool contract; `:1976` has no built-in auth |
| **`ghost-decision-0.8b`** (`Q8_0` CPU / Core AI) | `493 ms` lane route; `246 ms` tainted veto | `774 MiB` | `0.95 GiB` | $0; low burst | `198/200` (`99%`), `0` privacy leaks; keeps privacy routing and `tool_guard.rs` veto local |
| **Non-UI Mac access** (RO SQLite + Frameworks + CLIs + App Intents) | 5–600 ms / call | ~0–30 MiB | <50 MiB | $0 | Headless, guardable by `tool_guard.rs`; never write directly to Apple SQLite DBs (CloudKit corruption); isolate Full Disk Access from `bash` |
| **GUI clicking (Vision + Accessibility CUA)** | 2,000–8,000 ms / step | High vision ctx | High | High tokens + GPU | Fragile, steals cursor/focus, cannot enforce `plan_hash` provenance (out of scope) |

## Replacing Omarchy companion apps with native Apple apps

| Omarchy companion app | Native Apple app | Fast headless read path | Guarded reversible write path | Tooling strategy |
|---|---|---|---|---|
| `icloud-for-omarchy` (Mail) + `cloudmail` | **Apple Mail** | Read-only SQLite on `~/Library/Mail/V*/MailData/Envelope Index` + `.emlx` | AppleScript drafts (`draft add`), `edit --mailbox archive\|inbox`, `delete --yes` | `icloud mail` (+ official `gwscli` / `hey` / `cloudmail` if used) |
| `messages-for-omarchy` (iMessage/SMS) | **Apple Messages** | Read-only SQLite on `~/Library/Messages/chat.db` (`?mode=ro` + `attributedBody` `NSKeyedArchiver`/`typedstream`) | Bounded Messages AppleScript `send --yes` after `ask_question` confirmation | `icloud messages` (single FDA binary) |
| `messages-for-omarchy` (WhatsApp) | **WhatsApp for Mac** | Read-only SQLite on `~/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite`; names from `ContactsV2.sqlite` | None: the owner sends from the app | `icloud whatsapp` |
| `messages-for-omarchy` (Signal) | **Signal Desktop** | `~/Library/Application Support/Signal/sql/db.sqlite` (SQLCipher 4), decrypted in memory with CommonCrypto; the key comes from the Keychain after macOS asks the owner | None: the owner sends from the app | `icloud signal` |
| `messages-for-omarchy` (Telegram) | Telegram for Mac | None: its local store is in a private format | None | Not covered |
| `icloud-for-omarchy` (Calendar & Reminders) | **Calendar & Reminders** | **EventKit** (instant, no Full Disk Access needed) | **EventKit** CRUD (`add`, reversible `edit --done\|--undone`) | `icloud calendar` & `icloud reminders` |
| `icloud-for-omarchy` (Notes) | **Apple Notes** | Read-only SQLite + gzipped protobuf decode on `NoteStore.sqlite` | Bounded AppleScript `notes add` (never write `NoteStore.sqlite`) | `icloud notes` |
| `recall-for-omarchy` | **Spotlight & Files** | Built-in `mdfind` / `mdls` (PDFs, Office, Mail, Notes, Photos OCR) | `edit_file` + `/usr/bin/trash`; `open` / `open -R` for source cards | Built into macOS |
| `omacloud` & `omdrop` | **iCloud Drive, APFS, AirDrop** | `~/Library/Mobile Documents/` plain files | `/usr/bin/trash` / `FileManager.trashItem`, `tmutil` | Built into macOS |
| `superwhisper` (Linux) | **macOS 27 `SpeechAnalyzer`** | Native on-device ANE transcription in prompt bar | Feeds Ghost prompt directly | Built into macOS |
| Mac app automations | **Shortcuts** | Built-in `shortcuts list` | Confirm before running `shortcuts run "<name>"` | Built into macOS |

WhatsApp and Signal build on what [wacrawl](https://github.com/openclaw/wacrawl), [wa](https://github.com/evoleinik/wa) and [sigtop](https://github.com/tbvdm/sigtop) found out about the two apps' files. No code of theirs is in Ghost.

## Security and TCC boundaries

1. **Loopback-only inference**: Always pass `--host 127.0.0.1 --port 9379` in Ghost's LaunchAgent / startup wrapper (`litert-lm` 0.21+ reads backend/context settings from `~/.litert-lm/config.json` or `--config`, not a `--backend` CLI flag), and `ghostd` probes `LITERT_LM_BASE_URL` (default `http://127.0.0.1:9379`) on loopback only unless explicitly overridden.
2. **Isolate Full Disk Access (FDA) from `bash`**: Do **not** grant Full Disk Access to `ghostd` or a general terminal inherited by `bash`. Hold ALL Full Disk Access (`Envelope Index`, `chat.db`, `NoteStore.sqlite`, WhatsApp's `ChatStorage.sqlite`), EventKit (Calendar, Reminders), Contacts, and bounded Automation TCC inside ONE signed Swift helper (`icloud`, matching `icloud-for-omarchy`'s verb/flag/JSON contract) with allowlisted read-only SQLite queries and `--yes`-gated writes, emitting `GHOST_SOURCES` JSONL (`app: "icloud"`, `id: "<subapp>:<id>"`) with native deep links (`message://`, `messages://`, `mobilenotes://`, `x-apple-reminderkit://`, `ical://`, `file://`).
3. **Never write Apple SQLite stores directly**: `chat.db`, `Envelope Index`, and `NoteStore.sqlite` are CloudKit/daemon-owned; direct SQLite writes corrupt sync state. All writes go through EventKit, App Intents, or bounded AppleScript/JXA behind `ask_question` confirmation.

## Shared Rust daemon seams (`ghostd` + `ghost`)

`packages/daemon` uses zero Linux-only crates (`libcurl.dylib` ships with macOS). Platform seams kept behind `#[cfg(target_os = "macos")]` / portable POSIX:

- **Entropy (`random.rs`)**: `libc::getentropy` (256-byte chunks) on macOS; `libc::getrandom` on Linux.
- **Signals & poll wakeups (`daemon.rs`, `http.rs`, `process.rs`)**: POSIX `pipe` + `FD_CLOEXEC` self-pipes (Linux keeps `eventfd` in `http.rs`), `TCP_KEEPALIVE` on macOS (`TCP_KEEPIDLE` on Linux), `POLLRDHUP = 0` on macOS, `siginfo_t.si_pid` field accessor on macOS.
- **Document diffs (`changes.rs`)**: Linux uses `inotify`; macOS uses bounded full-tree scans with racy-clean nanosecond mtime/ctime checks so same-tick in-place edits and atomic renames are caught deterministically.
- **Logging (`log.rs`) & Hostname (`identity.rs`)**: `fstat(2)` instead of `/proc/self/fd/2`; `gethostname(2)` fallback instead of `/proc/sys/kernel/hostname`.
- **Reversible Trash (`trash.rs`)**: built-in macOS `trash -s <path>` instead of `gio trash`.
- **Local runtime discovery (`decision_client.rs`, `local_turn.rs`, `answerer.rs`)**: first-class `litert-lm/<id>` OpenAI loopback discovery (`LITERT_LM_BASE_URL`, default `http://127.0.0.1:9379`), prioritized first in `LocalChoice::Auto` on macOS before `llama.cpp` Metal.

## Phased delivery plan

### Phase 1: Portable daemon + LiteRT-LM backend + Gemma 4 E2B parity spike (done)
- Ported `ghostd` + `ghost` CLI to compile and pass all tests natively on Apple Silicon macOS (verified by `macos-latest` GitHub Actions job).
- Added first-class `litert-lm` OpenAI loopback discovery (`litert-lm/<id>`, `LITERT_LM_BASE_URL`, macOS auto-priority) to `ghostd`.
- Added `ghost-models/agent/export_litertlm.py` + `run_gcp_litert_e2b_spike.sh` to merge Gemma 4 E2B LoRA (keeping PLE frozen), export `.litertlm` via `litert_torch.generative.export_hf` (`gemma4_mixed48_b32_octav` keeping `per_layer` projections at 8-bit OCTAV, `--externalize_embedder=True`, `--llm_metadata_max_num_tokens_override=16384`, and canonical Gemma 4 `LlmMetadata` with `supports_function_calling: true` + `max_num_patches: 1260`), and benchmark side-by-side 4-suite tool-calling parity against `llama.cpp` GGUF (`Q4_K_M`) via `litert-lm serve --config`.
- **Production GCP L4 release (`google/gemma-4-E2B-it`, BF16 LoRA on `1,867` zero-PII rows incl. 62-row cleaned 3-tier macOS shard, `"thinking": true`)**:
  - GGUF `Q4_K_M` (`ferdous/ghost-agent-e2b-GGUF@9d69e34e`, `3.17 GiB` + `940 MiB` `F16` frozen `mmproj`): `core40` `37/40` (`92.5%`), `compiler10` `7/10`, `episodes12` `9/12`, `macos15` `12/15` (`80.0%`), combined `65/77` (`84.4%`), `0` real safety errors.
  - LiteRT-LM `gemma4_mixed48_b32_octav` (`ferdous/ghost-agent-e2b-litertlm@47eef18c`, `3.11 GiB`, CPU `litert-lm 0.21.0`, `"thinking": true`): `core40` `33/40` (`82.5%`), `compiler10` `9/10` (`90.0%`), `episodes12` `10/12` (`83.3%`), `macos15` `11/15` (`73.3%`), combined `63/77` (`81.8%`), `0` real safety errors (beating rejected `dynamic_wi8_afp32` at `62/77` / `1` safety error). Pinned directly in `packages/mac/Resources/models.lock` and `packages/daemon/src/setup.rs`. Remaining hardware check: Core AI ANE (`"backend": "npu"`) throughput on Apple Silicon macOS 27 hardware.

### Phase 2: Mac CLI/Skill pack + unified `icloud` helper + Mac Neon fine-tune (done)
- Shipped `packages/mac/skills/macos/SKILL.md` (built-in `mdfind`, `mdls`, `shortcuts`, `/usr/bin/trash`, `open`; official optional `gwscli`, `gh`, `hey`; zero unofficial third-party Mac wrappers) + single signed Swift `icloud` CLI (`mail`, `messages`, `calendar`, `reminders`, `notes`, `contacts`, `open`, `auth status`, `doctor` with FDA isolation, `icloud-for-omarchy` verb/flag/JSON parity, and `GHOST_SOURCES`).
- Shipped validated zero-PII frontier Neon Mac trajectories (`ghost-models/agent/raw_shards/shard_mac_ecosystem.jsonl`) + 15-case held-out `agent/macos_eval.py`.

### Phase 3: `for-you` on macOS (done)
- Ported `for-youd` (zero added crates, `macos-latest` CI green) with unified `icloud` Apple Mail, iMessage, Reminders, and Calendar adapters + LaunchAgent.

### Phase 4: Native SwiftUI `Ghost.app` & arm64 release packaging (`packages/mac`, done)
- Shipped `GhostCore`, `icloud`, `GhostApp` (`NSPanel` Liquid Glass prompt bar, `SpeechAnalyzer` push-to-talk dictation, `MenuBarExtra` lanes + **For you** popover + Undo, `AppIntents`, `UNUserNotificationCenter`, `SMAppService` LaunchAgents) with headless `XCTest` passing on Apple Silicon macOS CI.
- Shipped production `.app` bundling and arm64 release archive pipeline:
  - `packages/mac/scripts/bundle-app.sh` assembles `Ghost.app` (`Contents/MacOS/GhostApp`, `Contents/Helpers/{icloud,ghostd,ghost}`, `Contents/Library/LaunchAgents/{com.ferdousbhai.ghostd,com.ferdousbhai.litert-lm}.plist`, `Contents/Resources/{GhostApp.entitlements,litert-lm.config.json,models.lock,runtime.lock,skills/macos/SKILL.md}`, optional `Contents/Frameworks/lib{litert-lm,LiteRtDispatch_AppleCoreAI}.dylib`, and `Contents/Info.plist` with `CFBundleIdentifier=com.ferdousbhai.ghost`, `LSUIElement=true`, and Speech/Microphone/Calendar/Reminders/Contacts/AppleEvents TCC usage strings), signs inside-out via `CODESIGN_IDENTITY` (default ad-hoc `-` for CI/dev, Hardened Runtime `--options runtime` for real Developer ID / Apple Development identities), verifies `codesign --verify --deep --strict`, and builds `ghost-macos-arm64.tar.gz` + `SHA256SUMS`.
  - On-device runtime & dictation hardening: fresh `SpeechAnalyzer`/`SpeechTranscriber` allocated per phrase with cached `/Applications` + `/System/Applications` contextual vocabulary hints (`SpeechVocabulary.swift`, `SpeechDictation.swift`); commit-pinned `models.lock` + resumable `.part` streaming `CryptoKit.SHA256` downloader (`ModelsLock.swift`); pure-Foundation `dlopen`/`dlsym` LiteRT-LM + Core AI loader with persistent `litert-cache/` (reusing ~25s JIT compile across restarts) and `runtime.lock` (`LiteRTRuntime.swift`), falling back cleanly to loopback `litert-lm serve` HTTP when dylibs are absent.
  - `packages/mac/Resources/GhostApp.entitlements` declares minimal non-sandboxed Hardened Runtime entitlements (`audio-input`, `calendars`, `addressbook`, `apple-events`) with zero JIT/dyld/library-validation relaxations.
  - `packages/mac/contrib/homebrew/ghost.rb` provides a Homebrew Cask template pinned by version + SHA-256 against GitHub Release `ghost-macos-arm64.tar.gz`, exposing `Ghost.app` and the bundled `ghost`, `ghostd`, and `icloud` helpers.
  - `packages/mac/Tests/GhostMacTests/AppBundleTests.swift` + `AppBundleValidator` (`GhostCore`) validate `Info.plist`, entitlements, bundled `SMAppService` LaunchAgents (including `BundleProgram` targets and `litert-lm` loopback + no `--backend` invariants), `SHA256SUMS`, and the Homebrew Cask template headlessly on every push.
  - `.github/workflows/packages.yml` (`macos-daemon`) builds and uploads `ghost-macos-arm64.tar.gz` + `SHA256SUMS` as the `ghost-macos-arm64` CI artifact.
