# Ghost

Local-first personal AI assistant for [Omarchy](https://omarchy.org) (Arch Linux) and Apple Silicon Mac (macOS 15+). Product page and demos: [ferdousbhai.com/ghost](https://ferdousbhai.com/ghost).

Cloud chatbots cannot see your mail, chats, calendar, reminders, notes, photos, or local files without uploading them to third-party servers. Ghost runs on your own machine as a native Rust daemon (`ghostd`) and terminal CLI (`ghost`). On Linux it ships a GTK4 prompt bar (`ghost-bar`) and Omarchy bar plugin; on macOS it ships native SwiftUI `Ghost.app`; on your phone it connects over Tailscale.

![Ghost bar answering across local files, calendar, and WhatsApp with clickable source cards](docs/preview.webp)

## Why Ghost

- **One key away on desktop, terminal, or phone**: summon `ghost-bar` or `Ghost.app` over any window, run `ghost` in your terminal, or message your computer from your phone at [summonghost.com](https://summonghost.com) over Tailscale. One continuous conversation supports up to 3 parallel lanes so side questions never block an active task.
- **Local LLMs or your existing AI subscriptions**: run on-device with [Ghost Models](https://ferdousbhai.com/ghost-models) (multimodal Gemma 4 `ghost-agent-e2b` via `llama.cpp` or LiteRT-LM on Apple Silicon, plus `ghost-decision-0.8b` on CPU for private routing and prompt-injection tool veto; train custom triage, routing, or 3-tool LoRA/GGUF weights on isolated L4 GPUs at [summonghost.com/#/train](https://summonghost.com/#/train)). It also fails over automatically across your installed CLI subscriptions (`agy` for Gemini, Claude Code, Codex) and multiple accounts per provider when quotas run out, or uses opt-in API keys (`ghost account`) for Anthropic, OpenAI, Gemini, OpenRouter, DeepSeek, Fireworks, and compatible endpoints.
- **Real apps with clickable provenance cards**: connects to your local mail, messaging, calendar, reminders, notes, photos, code repos, GitHub, [For you](https://github.com/ferdousbhai/for-you) triage, [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy), and [Omacloud](https://omacloud.computer) MCP tools. On macOS, one signed `icloud` helper reads Apple Mail, Messages, Calendar, Reminders, and Notes locally without giving bash Full Disk Access. Every item read shows up as a clickable source card.
- **Plain files and clear safety rails**: optional `Notes/` and `Reminders/` stay as plain Markdown in `~/Documents` and are never auto-scanned or uploaded. Ghost asks before sending messages, spending money, or deleting permanently.

## Install

### Omarchy (Arch Linux)

```sh
omarchy pkg add ghost
systemctl --user enable --now ghostd.service
ghost setup
```

`ghost setup` checks your hardware and sets up an existing cloud subscription (Gemini, Claude, ChatGPT), a local model for your RAM/GPU (Gemma 4 `ghost-agent-e2b` or your GPU's best `omarchy-local-ai` model), and `ghost-decision-0.8b`.

### Apple Silicon Mac (macOS 15+)

Follow the SHA-256-verified installer in [docs/macos.md](docs/macos.md#install) (also on [Releases](https://github.com/ferdousbhai/ghost/releases), including Homebrew Cask `ghost.rb`). It installs `Ghost.app`, symlinks `ghost`, `ghostd`, and `icloud` into `~/.local/bin`, and sets up `litert-lm` or `llama.cpp` local models via `ghost setup`.

### Quick start

Ask from `ghost-bar`, `Ghost.app`, or your terminal:

```sh
ghost say "What should I focus on today?"
ghost say --aside "Quick unrelated check"
```

See [docs/getting-started.md](docs/getting-started.md) for the verified release installer, `omarchy models use ghost-decision-0.8b`, `for-you` setup, and remote tailnet access.

## Index

| Path | Owns |
|---|---|
| [AGENTS.md](AGENTS.md) | Working rules, invariants, commands, gate, and safety gotchas |
| [docs/getting-started.md](docs/getting-started.md) | Install, setup, watchers, remote machines, and troubleshooting |
| [docs/status.md](docs/status.md) | Current direction, proven vs unproven areas, compatibility notes |
| [docs/mobile.md](docs/mobile.md) | Phone access and Web Push over Tailscale Serve |
| [docs/macos.md](docs/macos.md) | macOS architecture spec, Apple app mapping, LiteRT Core AI ANE backend, and delivery plan |
| [docs/self-maintenance.md](docs/self-maintenance.md) | Running from a checkout, canary testing, transient-unit restarts, rollback |
| `packages/daemon/` | `ghostd` daemon + `ghost` CLI (HTTP/SSE, lanes, local/agy/claude/codex runtimes, decision engine, `for-youd` bridge) |
| [packages/bar/README.md](packages/bar/README.md) | `ghost-bar` GTK4 layer-shell prompt/capsule (omui) and QA harness |
| [packages/mac/README.md](packages/mac/README.md) | Native SwiftUI `Ghost.app`, unified `icloud` Apple data helper, and arm64 macOS bundle |
| `packages/plugin/` | Omarchy shell bar icon, parallel working runs + open threads hover card (1-click close with decision-gated handoff), settings card, and completion glow |
| [packages/web/README.md](packages/web/README.md) | Direct Tailscale `summonghost.com` phone client + optional Google-auth Cloudflare Worker (sync + GCP L4 training) |
| [packaging/release/README.md](packaging/release/README.md) | Release pipeline and Omarchy package feed |

## Provenance cards (`GHOST_SOURCES`)

Before each pass, `ghostd` sets `GHOST_SOURCES` to a private (`0600`) file path. Any CLI invoked during a turn may append one JSON object per line (max 8,000 B/line, first 400 lines read) so Ghost displays clickable provenance cards at zero prompt cost:

```json
{"app":"cloudmail","id":"msg-123","how":"read","title":"Ferry update","from":"Dana","at":1765000000000,"text":"Leaves at 09:10"}
```

Fields: `app` (`"files"` is reserved for Ghost), `id`, `how` (`"read"` or `"listed"`), `title`, and optional `from`, `at` (unix ms), `text`. Local clients open `cloudmail`, `gmsgcli`, `icloud` (`<subapp>:<id>`), `imsgcli`, `lastbook`, `sigcli`, `tgcli`, and `wacli` via `<app> open <id>`.

## License

Apache-2.0.

## More Omarchy, Linux & macOS apps

All native apps and open-weight models live at [ferdousbhai.com](https://ferdousbhai.com):

- [For you](https://github.com/ferdousbhai/for-you): local AI chief of staff across mail, chats, calendar, and GitHub with 1-click undoable actions and agent wakeups.
- [Ghost Models](https://github.com/ferdousbhai/ghost-models) ([overview](https://ferdousbhai.com/ghost-models)): open-weight `ghost-decision-0.8b` (CPU triage, routing, tool veto) and multimodal Gemma 4 `ghost-agent-e2b` (GGUF and LiteRT-LM).
- [Omacloud](https://omacloud.computer/) ([GitHub](https://github.com/ferdousbhai/omacloud)): encrypted iCloud alternative, backup, sync, and machine migration for Omarchy files, dotfiles, settings, and keys on restic + remote MCP.
- [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy): native Linux apps and CLIs for iCloud Mail, Calendar, Contacts, Notes, Reminders, Photos, Find My, and iCloud Drive.
- [Messages](https://github.com/ferdousbhai/messages-for-omarchy): WhatsApp, Telegram, and Signal in one GTK4 app with a Screener, local plaintext folders, and CLIs.
- [Recall](https://github.com/ferdousbhai/recall-for-omarchy): offline Spotlight and semantic search for photos, screenshots, PDFs, audio, video, and code.
- [Cloudmail](https://github.com/ferdousbhai/cloudmail): private custom-domain email with a Screener, native desktop app, web PWA, and CLI on Cloudflare.
