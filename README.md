# Ghost

Always-on local AI daemon (`ghostd`, native Rust, zero Node.js) over your whole computer or remote [Omacloud](https://omacloud.computer): mail, chats, calendar, reminders, files, repos, notes, and GitHub. Built for [Omarchy](https://omarchy.org).

What sets Ghost apart:
- **Pure-Rust decision engine + standalone For you integration**: shares a <1 GB local `ghost-decision-0.8b` CPU model (managed by `omarchy-local-ai` via `omarchy models use ghost-decision-0.8b`, or any `llama-server` via `LLAMA_DECISION_BASE_URL`) or cloud `google/gemini-decision-2` for lane/privacy routing and `ghost decide`, while optionally consuming cross-app **For you** triage from `for-youd` over loopback.
- **Quota-aware multi-runtime turns**: runs a pure-Rust three-tool local agent (`bash`, `edit_file`, `ask_question` via `omarchy-local-ai` / `llama.cpp`) and Omarchy's installed CLIs (`agy` ACP, Claude Code `stream-json`, Codex `app-server`) in configurable `modelOrder` (`local -> agy -> claude -> codex`), skipping exhausted Omarchy quotas and failing over live.
- **One continuous conversation, parallel execution lanes**: reached from the bottom-of-screen GTK4 bar (`ghost-bar`), terminal (`ghost`), or phone ([summonghost.com](https://summonghost.com) over Tailscale Serve); up to 3 lanes run concurrently without manual thread switching.
- **Multi-context, zero hidden memory**: works across whichever context sources are connected (mail, messages, calendar, reminders, files, code repos, `for-you`, or local/remote `omacloud` MCP). Optional plain-Markdown `Notes/` and `Reminders/` live in XDG Documents (`Notes/` is never scanned or auto-injected).

```sh
ghost say "What should I focus on today?"
ghost say --aside "Quick unrelated check"
```

## Index

| Path | Owns |
|---|---|
| [AGENTS.md](AGENTS.md) | Working rules, invariants, commands, gate, and safety gotchas |
| [docs/getting-started.md](docs/getting-started.md) | Install, setup, watchers, remote machines, and troubleshooting |
| [docs/status.md](docs/status.md) | Current direction, proven vs unproven areas, compatibility notes |
| [docs/mobile.md](docs/mobile.md) | Phone access and Web Push over Tailscale Serve |
| [docs/self-maintenance.md](docs/self-maintenance.md) | Running from a checkout, canary testing, transient-unit restarts, rollback |
| `packages/daemon/` | `ghostd` daemon + `ghost` CLI (HTTP/SSE, lanes, local/agy/claude/codex runtimes, decision engine, `for-youd` bridge) |
| [packages/bar/README.md](packages/bar/README.md) | `ghost-bar` GTK4 layer-shell prompt/capsule (omui) and QA harness |
| `packages/plugin/` | Omarchy shell bar icon, parallel working runs + open threads hover card (1-click close with decision-gated handoff), settings card, and completion glow |
| [packages/web/README.md](packages/web/README.md) | Static `summonghost.com` phone client (no backend) |
| [packaging/release/README.md](packaging/release/README.md) | Release pipeline and Omarchy package feed |

## Provenance cards (`GHOST_SOURCES`)

Before each pass, `ghostd` sets `GHOST_SOURCES` to a private (`0600`) file path. Any CLI invoked during a turn may append one JSON object per line (max 8,000 B/line, first 400 lines read) so Ghost displays clickable provenance cards at zero prompt cost:

```json
{"app":"cloudmail","id":"msg-123","how":"read","title":"Ferry update","from":"Dana","at":1765000000000,"text":"Leaves at 09:10"}
```

Fields: `app` (`"files"` is reserved for Ghost), `id`, `how` (`"read"` or `"listed"`), `title`, and optional `from`, `at` (unix ms), `text`. Local clients open `cloudmail`, `icloud` (`<subapp>:<id>`), `lastbook`, `sigcli`, `tgcli`, and `wacli` via `<app> open <id>`.

Install on Omarchy with `omarchy pkg add ghost`, then follow [docs/getting-started.md](docs/getting-started.md).

License: Apache-2.0.
