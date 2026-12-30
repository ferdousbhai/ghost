# Ghost

Personal desktop AI assistant for [Omarchy](https://omarchy.org), Linux, and Apple Silicon macOS that works across your local mail, chats, calendar, reminders, notes, photos, files, code repos, and GitHub (or remote [Omacloud](https://omacloud.computer)). Built as a native Rust daemon (`ghostd`) with a GTK4 prompt bar (`ghost-bar`) on Linux, native SwiftUI `Ghost.app` with unified `icloud` helper on macOS, terminal CLI (`ghost`), bar widget, and phone client.

![Ghost bar answering across local files, calendar, and WhatsApp with clickable source cards](docs/preview.webp)

- **One key away from any window**: summon `ghost-bar` over whatever you are working on, run `ghost` in a terminal, or message your computer from your phone at [summonghost.com](https://summonghost.com) over Tailscale. One continuous conversation with up to 3 parallel lanes keeps quick side questions from interrupting active tasks.
- **Local-first models with automatic failover**: run locally on your own machine (for example [Ghost Models](https://ferdousbhai.com/ghost-models): multimodal Gemma 4 `ghost-agent-e2b`, or Inkling 2 Mini) or fall back across your installed subscription CLIs (`agy`, Claude Code, Codex) and multiple accounts per provider—skipping exhausted quotas automatically—or switch to opt-in API keys (`ghost account`) for Anthropic, OpenAI, Gemini, OpenRouter, DeepSeek, Fireworks, or any OpenAI/Anthropic-compatible endpoint.
- **Works across your real apps with clickable sources**: connects to whichever mail, messaging, calendar, code, [For you](https://github.com/ferdousbhai/for-you) triage, or [Omacloud](https://github.com/ferdousbhai/omacloud) tools you use, showing clickable source cards for every item read.
- **Plain files and clear safety rails**: optional `Notes/` and `Reminders/` live as plain Markdown in `~/Documents` (never auto-scanned or silently uploaded), and Ghost asks before sending messages, spending money, or deleting permanently.

## Install

On Omarchy:

```sh
omarchy pkg add ghost
systemctl --user enable --now ghostd.service
ghost setup
```

`ghost setup` checks your hardware and walks you through signing in with an existing cloud subscription (Gemini, Claude, ChatGPT), setting up the right local model for your RAM/GPU (Gemma 4 `ghost-agent-e2b`, or your GPU's best `omarchy-local-ai` model; `litert-lm` on macOS), and configuring `ghost-decision-0.8b`.

Then ask from `ghost-bar` or your terminal:

```sh
ghost say "What should I focus on today?"
ghost say --aside "Quick unrelated check"
```

See [docs/getting-started.md](docs/getting-started.md) for the verified latest-release installer (Omarchy and Apple Silicon macOS), [docs/macos.md](docs/macos.md#install) for macOS details, [Ghost Models](https://ferdousbhai.com/ghost-models) (`omarchy models use ghost-decision-0.8b` for CPU triage, routing, and runtime tool-veto), [For you](https://github.com/ferdousbhai/for-you) setup, and Tailscale phone access.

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
| `packages/plugin/` | Omarchy shell bar icon, parallel working runs + open threads hover card (1-click close with decision-gated handoff), settings card, and completion glow |
| [packages/web/README.md](packages/web/README.md) | Direct Tailscale `summonghost.com` phone client + optional Google-auth Cloudflare Worker (sync + GCP L4 training) |
| [packaging/release/README.md](packaging/release/README.md) | Release pipeline and Omarchy package feed |

## Provenance cards (`GHOST_SOURCES`)

Before each pass, `ghostd` sets `GHOST_SOURCES` to a private (`0600`) file path. Any CLI invoked during a turn may append one JSON object per line (max 8,000 B/line, first 400 lines read) so Ghost displays clickable provenance cards at zero prompt cost:

```json
{"app":"cloudmail","id":"msg-123","how":"read","title":"Ferry update","from":"Dana","at":1765000000000,"text":"Leaves at 09:10"}
```

Fields: `app` (`"files"` is reserved for Ghost), `id`, `how` (`"read"` or `"listed"`), `title`, and optional `from`, `at` (unix ms), `text`. Local clients open `cloudmail`, `icloud` (`<subapp>:<id>`), `lastbook`, `sigcli`, `smscli`, `tgcli`, and `wacli` via `<app> open <id>`.

## License

Apache-2.0.

## More Linux & Omarchy apps

All native Linux and Omarchy apps live at [ferdousbhai.com](https://ferdousbhai.com):

- [For you](https://github.com/ferdousbhai/for-you): cross-app attention and decision hub across mail, chats, calendar, GitHub, and reminders.
- [iCloud for Omarchy](https://github.com/ferdousbhai/icloud-for-omarchy): native Linux apps and CLIs for iCloud Mail, Calendar, Contacts, Notes, Reminders, Photos, Find My, and iCloud Drive.
- [Omacloud](https://omacloud.computer/) ([GitHub](https://github.com/ferdousbhai/omacloud)): encrypted iCloud alternative, backup, sync, and machine migration for Omarchy files, dotfiles, settings, and keys.
- [Messages](https://github.com/ferdousbhai/messages-for-omarchy): WhatsApp, Telegram, and Signal in one GTK4 app with a Screener, local plaintext folders, and CLIs.
- [Recall](https://github.com/ferdousbhai/recall-for-omarchy): offline Spotlight and semantic search for photos, screenshots, PDFs, audio, video, and code.
- [Cloudmail](https://github.com/ferdousbhai/cloudmail): private custom-domain email with a Screener, native desktop app, web PWA, and CLI on Cloudflare.
