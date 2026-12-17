# Getting started

Install Ghost on Omarchy and start talking from `ghost-bar` or `ghost`. Full contracts live in [CONTRACTS.md](../CONTRACTS.md).

## 0. Requirements

- **Omarchy** (no generic Arch/Hyprland support promise).
- At least one conversational backend: a local model (`omarchy models use best text` or `llama.cpp` on `127.0.0.1:9931`) and/or an installed CLI (`agy`, `claude`, or `codex`). Without one, `ghost-bar` offers any ghost running on your other tailnet machines.
- Optional decision model for **For you** triage and lane routing: local `ghost-decision-0.8b` (`774 MiB` CPU, default via `ghost setup`; also enables on-device local/cloud privacy routing) or cloud `google/gemini-decision-1` (`GEMINI_API_KEY`).

## 1. Install the package

```sh
omarchy pkg add ghost
```

Omarchy's repo lags GitHub releases by several hours. To install the latest release immediately (as your user):

```sh
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v0.23.0/install.sh
echo "8be5d6b8da29e9217aacd4fb19c8a857366a056e2e9b855ea41aadd339e01c17  install.sh" | sha256sum -c && bash install.sh
```

Installs from Omarchy's repo if current, else builds Omarchy's recipe locally with `makepkg` (so `omarchy update` takes over afterwards), and enables `ghostd.service`. To run from a source checkout instead, see [docs/self-maintenance.md](self-maintenance.md).

## 2. Guided setup (decision model + For you apps)

`install.sh` (and Omarchy's `Install > AI > Ghost` menu) launches `ghost setup` automatically when run in a terminal, or run it anytime yourself:

```sh
ghost setup
```

Everything in `ghost setup` is optional:

1. **Decision model** (local `ghost-decision-0.8b` is the default — `774 MiB` download, ~1.1 GB RAM on CPU, private; `google/gemini-decision-1` via Google API key is offered as an alternative; or skip completely).
2. **Only the apps you use** (`whatsapp`, `telegram`, `signal`, `icloud`, `gmail`, `hey`, `cloudmail`, `github` — Reminders and Notes in `~/Documents` always work automatically). Missing selected apps install in one batched command; unauthenticated apps walk through sign-in; Ghost writes `events` and `sources` (in safe `"dryRun": true` shadow mode) and verifies a live **For you** refresh.

One-command / agent-friendly options:

```sh
ghost setup --status --json                                       # inspect what is installed and ready
ghost setup --apps whatsapp,icloud,github --decision local --yes  # one-command install & configure
ghost setup --apps gmail,github --decision google --yes           # cloud decision alternative
ghost setup --apps whatsapp,icloud --plan                         # preview exact one-command install
ghost setup --remove-decision                                     # stop & remove local decision model
ghost setup --disconnect whatsapp,hey                             # remove wired watchers/sources
```

If installed via `omarchy pkg add ghost` without running `ghost setup`, start the daemon directly:

```sh
systemctl --user enable --now ghostd.service
ghost status
```

- `ghostd.service` is `PartOf=graphical-session.target` and binds `127.0.0.1:7717`.
- On first start, `ghostd` mints a mode-`0600` bearer token at `~/.local/state/ghost/api-token` (`ghostd api-token` prints it; delete + restart to rotate) and seeds `~/.local/share/ghost/instructions.md`.
- Bind `ghost-bar` in `~/.config/hypr/bindings.lua`, e.g. `o.bind("ALT + G", "Ghost", "ghost-bar")`.

## 3. Models and decision engine

- **Conversational turns**: automatic default walks `modelOrder` (default `local -> agy -> claude -> codex`), skipping runtimes exhausted in Omarchy usage state and failing over live on quota rejections. Inspect/pin with `ghost model list`, `ghost model <target>` (`local`, `local/<recipe>`, `llama.cpp/<id>`, `agy`, `claude`, `codex`, `<runtime>/<id>`, or `default`), `ghost model order ...`, or the bar widget right-click menu.
- **Decision model (For you + lane/privacy routing + `ghost decide`)**: independent of `model`; never falls back to cloud silently.
  - Local (default): `ghost setup --decision local --yes` downloads `ferdous/ghost-decision-0.8b-GGUF` (Apache-2.0) and runs `ghost-decision.service` on `127.0.0.1:9932` (CPU). Undo with `ghost setup --remove-decision`.
  - Cloud alternative: `ghost setup --decision google --yes` (or set `GEMINI_API_KEY` / mode-`0600` `~/.config/ghost/gemini-api-key` and run `ghost decide model google/gemini-decision-1`).
  - List reachable models with `ghost decide model list`.

## 4. Data, notes, and watchers

- **Shared memory**: XDG Documents (`~/Documents`) holds `Notes/` (plain Markdown, both yours and Ghost's memory) and `Reminders/` (`- [ ]` checklists). Ghost never indexes or injects these; it reads them on demand (`ghost help memory`). Uninstalling Ghost or running `ghost new --yes` leaves Documents untouched.
- **Product skills**: Ghost sees `~/.agents/skills` automatically (`ghost help products`, `ghost help setup`). On first conversation it offers to connect your accounts; sign-in prompts run in a terminal window Ghost does not read.
- **Event watchers and snapshot pollers**: configure `events` (live `watch` streams) and `sources` (periodic read-only JSON commands with optional `actions`/`auto`/`dryRun`) in `~/.config/ghost/config.json`; `ghostd` hot-reloads changes without restart.
  - Examples: `"mail": ["cloudmail", "watch"]`, `"whatsapp": ["wacli", "watch"]`, `"hey": ["hey", "watch", "--json", "--events", "new", "--since", "{since}"]`, `"mail": ["icloud", "mail", "watch"]`, `"calendar": ["icloud", "calendar", "watch"]`, `"reminders": ["icloud", "reminders", "watch"]`.
  - **Gotcha**: do not watch both `hey` and a Cloudmail account covering the same HEY mailbox or items duplicate. Nothing is watched by default, and arrivals never start turns on their own.

## 5. Daily use (bar and CLI)

```sh
ghost say "What should I focus on today?"
ghost say --aside "Quick separate question"   # fresh parallel lane
ghost say --follow-up "Also check flights"    # queues into running lane
ghost say --steer "Skip the hotels"           # into the running turn now (agy, Claude Code, Codex)
ghost show
ghost for-you
ghost stop
ghost new --yes                               # moves conversation/ to Trash
```

- `ghost say` streams tool output to stderr so stdout stays the answer. `--json` prints raw API JSON / JSONL; `-q` keeps primary output only; `ghost help exit-codes` lists exit codes.
- In `ghost-bar`, `Esc` / click-away mid-turn shrinks to a capsule (never stops the turn); `Ctrl+C` stops; `Shift+Enter` or leading `? ` starts a parallel aside. Full keys in [packages/bar/README.md](../packages/bar/README.md).
- Bar widget: a solid red ghost signals conversation attention (unread reply, error, or question — click opens `ghost-bar` straight to output + input); a neutral ghost with a top-right red dot signals **For you** items waiting while chat is idle (click pins the **For you** popover, with a **Chat** button); hover previews waiting replies (click jumps to that parallel lane) and **For you** items (with visible hover **Ask Ghost**, Snooze, and Done/Archive/Dismiss icons); right-click opens settings and model pickers.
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
| `~/.local/share/ghost/` | Ghost home: `instructions.md`, `inbox.json`, `for-you.json`, `conversation/` (log, attachments, session sidecars, `.lanes.json`) |
| `~/.local/share/ghost/decision/` | Optional local decision model (`ghost-decision-0.8b-Q8_0.gguf`) and CPU `llama-server` runtime managed by `ghost setup` |
| `~/.config/systemd/user/ghost-decision.service` | Optional local decision model user unit (`127.0.0.1:9932`; removed by `ghost setup --remove-decision`) |
| `~/.config/ghost/config.json` | Optional config (`port`, `home`, `remote`, `model`, `modelOrder`, `decisionModel`, `events`, `sources`, `ghost`). Unknown keys or bad JSON error out. |
| `~/.config/ghost/gemini-api-key` | Optional mode-`0600` API key for `google/gemini-decision-1` |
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
