# Ghost

Always-on local AI daemon (`ghostd`, native Rust, zero Node.js) over your own local-first data: mail, chats, calendar, reminders, notes, and GitHub. Built for [Omarchy](https://omarchy.org).

What sets Ghost apart:
- **Pure-Rust decision engine and For you hub**: a <1 GB local `ghost-decision-0.8b` CPU model (default via `ghost setup`) or `google/gemini-decision-1` scores incoming items once into a bar badge, grouped triage card, 1-click reversible actions, and Undo ledger without stuffing raw inboxes into an LLM prompt.
- **Quota-aware multi-runtime turns**: runs a pure-Rust five-tool local agent (`omarchy-local-ai` / `llama.cpp`) and Omarchy's installed CLIs (`agy` ACP, Claude Code `stream-json`, Codex `app-server`) in configurable `modelOrder` (`local -> agy -> claude -> codex`), skipping exhausted Omarchy quotas and failing over live.
- **One continuous conversation, parallel execution lanes**: reached from the bottom-of-screen GTK4 bar (`ghost-bar`), terminal (`ghost`), or phone ([summonghost.com](https://summonghost.com) over Tailscale Serve); up to 3 lanes run concurrently without manual thread switching.
- **Plain Markdown memory**: `Notes/` and `Reminders/` live in XDG Documents, owned by you and never indexed or injected into prompts.

```sh
ghost setup
ghost for-you
ghost say "What should I focus on today?"
ghost say --aside "Quick unrelated check"
```

## Index

| Path | Owns |
|---|---|
| [CONTRACTS.md](CONTRACTS.md) | Stable wire, home layout, lane, runtime, decision-model, and lifecycle contracts |
| [AGENTS.md](AGENTS.md) | Working rules, commands, gate, and safety gotchas |
| [docs/getting-started.md](docs/getting-started.md) | Install, setup, watchers, remote machines, and troubleshooting |
| [docs/status.md](docs/status.md) | Current direction, proven vs unproven areas, compatibility notes |
| [docs/mobile.md](docs/mobile.md) | Phone access and Web Push over Tailscale Serve |
| [docs/self-maintenance.md](docs/self-maintenance.md) | Running from a checkout, canary testing, transient-unit restarts, rollback |
| `packages/daemon/` | `ghostd` daemon + `ghost` CLI (HTTP/SSE, lanes, local/agy/claude/codex runtimes, decision engine, For you) |
| [packages/bar/README.md](packages/bar/README.md) | `ghost-bar` GTK4 layer-shell prompt/capsule (omui) and QA harness |
| `packages/plugin/` | Omarchy shell bar icon, For you hover card, settings card, and completion glow |
| [packages/web/README.md](packages/web/README.md) | Static `summonghost.com` phone client (no backend) |
| [packaging/release/README.md](packaging/release/README.md) | Release pipeline and Omarchy package feed |

Install on Omarchy with `omarchy pkg add ghost`, then follow [docs/getting-started.md](docs/getting-started.md).

License: Apache-2.0.
