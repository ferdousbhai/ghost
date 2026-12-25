# Getting started

Install Ghost on Omarchy or Apple Silicon macOS (15+) and start talking from `ghost-bar`, `Ghost.app`, or `ghost`.

## 0. Requirements

- **Omarchy** (no generic Arch/Hyprland support promise) or **Apple Silicon macOS (15+)** (see [docs/macos.md](macos.md)).
- At least one conversational backend: run `ghost setup` to sign in with an existing cloud subscription (`agy`, `claude`, `codex`) and/or install the right local model for your machine (GPU `omarchy-local-ai` best, or multimodal Gemma 4 `ghost-agent-e2b` on 7+ GB RAM; see [Ghost Models](https://ferdousbhai.com/ghost-models)). Without one, `ghost-bar` offers your other tailnet ghosts, cloud sign-ins, and 1-click local setup.
- Optional decision model for lane/privacy routing and runtime prompt-injection tool veto (`ghost decide model` / `ghost decide audit`; bulk item triage lives in `for-you decide`): local `ghost-decision-0.8b` (`774 MiB` CPU via `ghost setup --decision local`, delegating to `omarchy-local-ai` or a SHA-256-verified loopback `llama-server` fallback on `:9932`) or cloud Gemini Decision 2 (`ghost setup --decision google`, zero download, `GEMINI_API_KEY`).

## 1. Install the package

### Omarchy Linux

```sh
omarchy pkg add ghost
```

Omarchy's repo lags GitHub releases by several hours. To install the latest release immediately (as your user):

```sh
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v0.30.4/install.sh
echo "b54547ea77927f532ce267ca886a07ba2fc061128b9667f2c43d0174e0fbbc80  install.sh" | sha256sum -c && bash install.sh
```

Installs from Omarchy's repo if current, else builds Omarchy's recipe locally with `makepkg` (so `omarchy update` takes over afterwards), and enables `ghostd.service`. To run from a source checkout instead, see [docs/self-maintenance.md](self-maintenance.md).

### Apple Silicon macOS (15+)

Download and verify `install.sh`, then run it as your user (no `sudo` needed; pass `--user` for `~/Applications` or `--version <x.y.z>` for a specific release):

```sh
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v0.30.4/install.sh
echo "b54547ea77927f532ce267ca886a07ba2fc061128b9667f2c43d0174e0fbbc80  install.sh" | shasum -a 256 -c && bash install.sh
```

Verifies `ghost-macos-arm64.tar.gz` against release `SHA256SUMS`, installs `Ghost.app` atomically into `/Applications/Ghost.app` (or `~/Applications/Ghost.app`), symlinks `ghost`, `ghostd`, and `icloud` into `~/.local/bin`, and installs `~/.agents/skills/macos/SKILL.md`. Then launch `open /Applications/Ghost.app && ghost setup` (details in [docs/macos.md](macos.md)).

## 2. Start `ghostd` (and optional standalone `for-you`)

Start the daemon directly:

```sh
systemctl --user enable --now ghostd.service
ghost status
```

- `ghostd.service` is `PartOf=graphical-session.target` and binds `127.0.0.1:7717`.
- On first start, `ghostd` mints a mode-`0600` bearer token at `~/.local/state/ghost/api-token` (`ghostd api-token` prints it; delete + restart to rotate) and seeds `~/.local/share/ghost/instructions.md`.
- Bind `ghost-bar` in `~/.config/hypr/bindings.lua`, e.g. `o.bind("ALT + G", "Ghost", "ghost-bar")`.

For cross-app **For you** triage (watchers, pollers, bar inbox widget, 1-click reversible actions, Undo ledger) and guided setup, install standalone [for-you](https://github.com/ferdousbhai/for-you) and run `for-you setup` (or `for-you setup --import-ghost` if migrating an existing `~/.config/ghost/config.json`). When `for-youd` is running on loopback, `ghostd` automatically reads curated `<for-you>` context on non-cloud turns and proxies `/api/for-you*` for `summonghost.com`.

## 3. Models and decision engine

- **Guided setup**: run `ghost setup` anytime (interactive wizard, or `--status`, `--plan`, `--yes`, `--local`, `--decision <local|google|none>`, `--remove-local`). Local installs prefer `omarchy-local-ai` when the recipe is in your catalog and fall back cleanly to a SHA-256-verified direct Hugging Face download under `~/.local/share/ghost/models/` served on loopback (`ghost-local-agent.service` `:9931` / `ghost-decision.service` `:9932`). Remove local units and weights anytime with `ghost setup --remove-local`.
- **Conversational turns**: automatic default walks `modelOrder` (default `local -> agy -> claude -> codex`), skipping runtimes exhausted in Omarchy usage state and failing over live on quota rejections. Inspect/pin with `ghost model list`, `ghost model <target>` (`local`, `local/<recipe>`, `llama.cpp/<id>`, `agy`, `claude`, `codex`, `<runtime>/<id>`, or `default`), `ghost model order ...`, or the bar widget right-click menu.
- **Decision model (lane/privacy routing, tool veto, `ghost decide model` / `audit`)**: independent of `model`; never falls back to cloud silently. Bulk/item classification lives in `for-you decide`.
  - Local (default): run `ghost setup --decision local` (or `omarchy models use ghost-decision-0.8b`; both `ghostd` and `for-youd` auto-discover it from `omarchy-local-ai`'s `status.json`, or from `LLAMA_DECISION_BASE_URL` / `127.0.0.1:9932`).
  - Cloud alternative (works anywhere, no `omarchy-local-ai` required): set `GEMINI_API_KEY` (or mode-`0600` `~/.config/ghost/gemini-api-key` / `~/.config/for-you/gemini-api-key`) and run `ghost setup --decision google` (or `ghost decide model google/gemini-decision-2`).
  - List reachable models with `ghost decide model list`.

## 4. Data and notes

- **Shared memory**: XDG Documents (`~/Documents`) holds `Notes/` (plain Markdown, both yours and Ghost's memory) and `Reminders/` (`- [ ]` checklists). Ghost never indexes or injects these; it reads them on demand (`ghost help memory`). Uninstalling Ghost or running `ghost new --yes` leaves Documents untouched.
- **Product skills**: Ghost sees `~/.agents/skills` automatically (`ghost help products`, `ghost help setup`). On first conversation it offers to connect your accounts; sign-in prompts run in a terminal window Ghost does not read.
- **Cross-app watchers and For you**: managed by standalone [for-you](https://github.com/ferdousbhai/for-you) (`~/.config/for-you/config.json`). Ghost still tolerates legacy `events`, `sources`, and `forYou` keys in `~/.config/ghost/config.json` until migrated with `for-you setup --import-ghost`.

## 5. Daily use (bar and CLI)

```sh
ghost say "What should I focus on today?"
ghost say --aside "Quick separate question"   # fresh parallel lane
ghost say --follow-up "Also check flights"    # queues into running lane
ghost say --steer "Skip the hotels"           # into the running turn now (agy, Claude Code, Codex)
ghost show
ghost lane                                    # list working & open threads (`close`, `--no-handoff`)
ghost stop                                    # `--lane <id>` or `--all`
ghost new --yes                               # moves conversation/ to Trash
```

- `ghost say` streams tool output to stderr so stdout stays the answer. `--json` prints raw API JSON / JSONL; `-q` keeps primary output only; `ghost help exit-codes` lists exit codes.
- In `ghost-bar`, `Esc` / click-away mid-turn shrinks to a capsule (never stops the turn); `Ctrl+C` stops; `Shift+Enter` or leading `? ` starts a parallel aside. Full keys in [packages/bar/README.md](../packages/bar/README.md).
- Bar widget: a breathing yellow outline signals active work and a solid red ghost signals attention (unread reply, error, or question — click opens `ghost-bar`). Hover shows all currently working parallel runs (with live status and per-lane **Stop**) and all open threads that have not been closed or expired yet (click jumps to that thread; row hover offers 1-click **✓** to close immediately — `ghost-decision` automatically decides on close and 4h idle expiry whether to flush unsaved durable decisions into Notes/Reminders in the background). Right-click opens settings and model pickers.
- Dictation uses Omarchy's own dictation key; browser automation uses `agent-browser` (`ghost help browser`).

### From another machine

1. On the home machine, expose `ghostd` to your tailnet (HTTPS required): `tailscale serve --bg --https=443 http://127.0.0.1:7717` (`tailscale serve --https=443 off` disables).
2. On a laptop on the same tailnet:
   - With no local model/CLI, summoning `ghost-bar` discovers and offers your tailnet ghosts automatically.
   - Otherwise run `ghost use` (interactive list) or `ghost use <machine>` (Tailscale short name or origin). `ghost use local` reverts; `GHOST_AT=<address|local>` overrides per command.
3. No token is copied: Tailscale Serve identity admits only your own login. Commands, files, and Trash run on the remote machine. Phone access: [docs/mobile.md](mobile.md).

## 6. File locations

| Path | Purpose |
|---|---|
| `~/.local/share/ghost/` | Ghost home: `instructions.md`, `conversation/` (log, attachments, session sidecars, `.lanes.json`) |
| `~/.config/ghost/config.json` | Optional config (`port`, `home`, `remote`, `model`, `modelOrder`, `decisionModel`, `ghost`). Unknown keys or bad JSON error out. |
| `~/.config/ghost/gemini-api-key` | Optional mode-`0600` API key for `google/gemini-decision-2` (falls back to `~/.config/for-you/gemini-api-key`) |
| `~/.local/state/ghost/api-token` | Daemon bearer token (mode `0600`) |
| `~/.local/state/ghost/push.json` | Subscribed Web Push devices and keys |

Env overrides: `GHOST_HOME`, `GHOSTD_CONFIG`, `GHOSTD_API_TOKEN_FILE`, `GHOSTD_PORT` (default `7717`). Pacman owns none of these paths.

## 7. If something is wrong

| Symptom | Check |
|---|---|
| `cannot reach ghostd` (exit 3) | `systemctl --user status ghostd.service`; `journalctl --user -u ghostd -e` |
| `unauthorized` (exit 4) | `ghostd api-token` as owner; verify `~/.local/state/ghost/api-token` (or Tailscale login for remote) |
| Turn fails immediately | `ghost model` (shows active/missing runtimes); `journalctl --user -u ghostd -e` |

After a package upgrade, reload the running daemon:

```sh
systemctl --user restart ghostd.service
```
