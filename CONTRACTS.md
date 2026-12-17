# Contracts

Authoritative boundaries shared across Ghost's packages, clients, and owner config. Update this file in the same commit as any contract change. Internal implementation details belong in code and package READMEs.

## Product boundary

One owner, one machine, one ghost on Omarchy.
- Prefer installed CLIs, `~/.agents/skills`, and Omarchy facilities over new Ghost tools, routes, settings, or daemons. Delete superseded code rather than keeping parallel paths.
- Ghost owns `ghostd`, persona, unified conversation/lanes, and pure-Rust **For you** triage. Owner data stays in its owning apps; Ghost reaches it via CLIs and surfaces provenance cards ([Sources](#sources)).
- Conversational turns run on the local agent or installed CLIs (`agy`, `claude`, `codex`) walking `modelOrder` with Omarchy quota failover ([What answers](#what-answers)). Ghost never bundles CLIs or scrapes credentials.
- Decision classification (`POST /api/decide`, `ghost decide`, For you, lane routing; privacy-split routing requires a local model) runs in pure Rust over `libcurl` against local `llama.cpp` `/v1/systemone` or opt-in `google/gemini-decision-1` ([Decision model](#decision-model)).
- `ghostd` binds `127.0.0.1` only and serves no HTML. Remote access uses Tailscale Serve to `summonghost.com` (static site; `remote.apps: []` blocks web origins) and remote `ghost` / `ghost-bar` ([A ghost on another machine](#a-ghost-on-another-machine)).
- Three durable state scopes:
  1. **Ghost-private**: Ghost home (`instructions.md`, `conversation/`, `archive/`, `inbox.json`, `for-you.json`, optional `decision/`).
  2. **Owner-shared**: `Notes/` and `Reminders/` under XDG Documents (`XDG_DOCUMENTS_DIR` -> `user-dirs.dirs` -> `~/Documents`, never hardcoded). Ghost never scans, indexes, or auto-injects `Notes/`; Recall hits are derived candidates and source files stay authoritative. Removing Ghost or resetting the conversation leaves Documents untouched.
  3. **External**: browser downloads/screenshots and CLI agent auth/sessions stay with their owning tools.

### Mobile links and Push alerts

- `summonghost.com` URL format: `<origin>/#/<hostname>` (URI-encoded). `#add=<hostname>` requires explicit owner confirmation (showing the full hostname and warning on another tailnet) before adding the machine or syncing push keys; `sw.js` accepts only `/` or `/#/<tailnet-host>` notification URLs.
- Transcripts carry monotonic server-side `readThrough` (`PUT /api/conversation/read`, optional `lane`). Clients mark read only when visible and focused.
- When a turn or `!command` settles (including failure; cancelled turns stay quiet), `ghostd` sends fire-and-forget RFC 8291/8292 Web Push via `libcurl` to subscribed HTTPS Google/Apple/Mozilla/Microsoft endpoints stored in `$XDG_STATE_HOME/ghost/push.json` (`0600`, max 20 devices). Payload: `{ title: "Ghost on <machine>", body, url }`; `404`/`410` prunes the subscription.

## Ghost home

Default `$XDG_DATA_HOME/ghost` (`~/.local/share/ghost`; override via config `home`, `GHOST_HOME`, or `--home`):

```text
~/.local/share/ghost/
  instructions.md   # plain Markdown persona (no frontmatter; seeded on start; capped in home.rs)
  inbox.json        # mode 0600 event-watcher queue
  for-you.json      # mode 0600 triage state, caches, action ledger, and audit log
  conversation/     # live log, attachments/, .read.json, session sidecars, .lanes.json
  archive/          # immutable raw .jsonl snapshots copied before each reset
  decision/         # optional local ghost-decision.service binary + GGUF model (ghost setup)
```

- Identity is derived from owner login + hostname (no custom name). A seeded or blank `instructions.md` enables the first-meeting policy (`ghost help setup`, `ghost help style`).
- `GET /api/status` `source.root` exposes the git checkout built from (`null` in packaged builds). Checkout-local rules/skills/MCP never enter turns.

### Inbox

- `events` in `~/.config/ghost/config.json` maps `[a-z0-9-]+` names to `watch` argv arrays (JSONL stdout; `--since <unix ms>` or `{since}` RFC 3339; `wacli`/`tgcli`/`sigcli watch` receive `--include-mine`). None enabled by default; hot-reloaded on config edits and restarted with backoff on exit.
- Outbound `from_me: true` chat replies reconcile waiting thread items and feed outbound completion checks; deletes/edits/read transitions reconcile in place; items vanishing from a polled snapshot prune stale inbox copies.
- Stored in `inbox.json` (`0600`, max 200 items, overflow in `dropped`). Arrivals never start turns. At owner turn start (never follow-ups or open-question answers), up to 20 oldest items pop, log under `role: "inbox"`, and inject as `<inbox>...</inbox>` (with closing tags escaped) when `<for-you>` is not active.

### For you

Decision-filtered feed (`for-you.json`, mode `0600`) across 4 sources (never `Notes/*.md`):
1. **Inbox items**: live `events` arrivals (chat messages grouped per thread).
2. **Polled sources (`sources` in `config.json`)**: `{ command, every?, on?, app?, openUrl?, actions?, auto?, dryRun? }` (`every` `30s`-`24h`, default `5m`; hot-reloaded; woken by linked `events` or mutating CLI calls). Authoritative snapshots replace prior state and outrank duplicate `events` items.
3. **Reminders**: open `- [ ]` tasks from `Reminders/*.md` (inotify-watched; ambient feed shows overdue + due within 2 days; outranks duplicate watcher/polled reminder copies; `- [x]` suppresses stale copies).
4. **Posted items**: `POST /api/for-you` / `ghost for-you add`.

Contracts:
- Candidates are fingerprinted so new/changed items are scored once by the decision model (treating item text strictly as untrusted data); without a decision model, items surface unscored.
- **Declarative actions & auto-triage**: `actions` maps `archive`/`spam`/`trash`/`block` (and `undo_*`) to direct argv templates (`{id}`/`{from}` single-pass substitution, never `argv[0]`, never a shell); `auto` sets thresholds (`0.50`-`1.00`); `dryRun` defaults to `true`. The action ledger retains up to 200 entries (`GET /api/for-you/actions`; `GET /api/for-you` includes the latest 12 in `recentActions`). Undo runs `undo_<action>`, refreshes the source, and protects that sender from future auto-actions.
- **Item operations**: `done` ticks `- [ ]` <-> `- [x]` atomically in `Reminders/<List>.md` (refusing symlinks) or clears non-reminders by fingerprint without mutating external apps, logging an undoable `"done"` entry; `dismiss` hides until content changes or `undo: true`; `snooze` hides `1`-`720` h (default `24` h) until expiry or `undo: true`. Local-only `open` (`ghost for-you open` / local bar) opens `app`/`url`/`file` targets.
- **Turn-time context & auto-review**: at owner turn start (never follow-ups, skipped on privacy-split `cloud` turns), a bounded decision pass injects `<for-you>...</for-you>` (`role: "inbox"`), falling back silently to `<inbox>` on timeout/failure or when unconfigured. Optional `forYou: { autoReviewAt?: 1..100, autoReviewCooldownHours?: 1..168 }` (off by default) launches an aside `ghost help review` turn when waiting items reach the threshold; the optional disabled-by-default `ghost-review.timer` triggers the same recipe daily.

### The widget

Omarchy bar plugin (`packages/plugin`, id `ferdousbhai.ghost`) + `Glow.qml`:
- `ghostd` atomically writes `$XDG_RUNTIME_DIR/ghost/state.json` (dir `0700`, file `0600`) on state changes and every 30 s, removing it on exit. The widget watches this file only (zero polling; age > 120 s = daemon away; no message prose).
- Schema: `{ at, model, modelOrder, runtimes, decisionModel, running, runningCount, doing, question, unread, unreadCount, failed, inbox, forYou, restartNeeded }`.
- `Glow.qml` fires when a turn settles unread/failed or opens a mid-turn `ask_question`. All plugin mutations invoke `ghost` / `ghost-bar` / `systemctl --user restart ghostd.service` as direct argv arrays (never via shell).

### Sources

Zero-prompt-cost provenance cards:
- Before each pass, `ghostd` prepares a `0600` per-lane file inside `conversation/` passed via `GHOST_SOURCES`. Apps append JSONL: `{"app":"cloudmail","id":"...","how":"read"|"listed","title":"...","from?":"...","at?":<unix_ms>,"text?":"..."}` (max 8,000 B/line, first 400 lines; invalid lines skipped). When empty, `ghostd` falls back to generic JSON/JSONL stdout extraction.
- Non-hidden owner Documents named by commands or read via `read_file` become `app: "files"` (`read`) unless already emitted as document changes; external lines cannot emit `app: "files"`.
- Emitted as `{ type: "sources", cited, also }` (up to 6 `cited`, 12 `also`; never sent back to the model). Local `ghost-bar` / CLI open `files`/`recall` via default handler or `<app> open <id>` (rejecting ids starting with `-`) for `cloudmail`, `icloud` (`<subapp>:<id>`), `lastbook`, `sigcli`, `tgcli`, `wacli`. Remote clients display cards read-only.

### Document changes

Non-hidden `.md` files under XDG Documents are snapshotted before a pass and after commands. Changes caused by the pass stream as a Markdown diff block with `file://` link (`text_start` carries `change: true`, logged with `change: { path, added, removed }`; never sent back to the model). Local `ghost-bar` opens links; `summonghost.com` shows them unlinked.

### Notes and reminders

`Notes/` (plain Markdown) and `Reminders/<List>.md` (`- [ ] text 📅 YYYY-MM-DD`, indented note lines, `- [x]` done) in XDG Documents match `icloud notes` and `icloud reminders` so enabling iCloud later syncs seamlessly. `ghost new --yes` never touches Documents.

### The conversation

One continuous conversation on every surface, backed by `conversation/`:
- `.conversation.jsonl`: append-only JSONL owned solely by `ghostd` (roles `user`, `assistant`, `command`, `inbox`; optional `"lane"` string; torn trailing lines and unknown shapes skipped; pre-1.0 format may change).
- `attachments/`: uploaded images (`POST /api/conversation/attachments`, max 20 MiB PNG/JPEG/GIF/WebP).
- Sidecars: `.read.json` (monotonic global + per-lane read marks), `.lanes.json`, and per-lane CLI session files (`"main"` uses root `.agy-session`/`.claude-session`/`.codex-session`; side lanes use `.lanes/<id>.*-session`).
- **Execution lanes**: up to **3** concurrent running lanes and **6** recent routable lanes (4 h idle expiry). With a decision model active, incoming prompts classify into a recent lane or `"new"` (`viewingLane` biased); explicit `lane` pins directly and skips lane classification; `Shift+Enter`, leading `? `, `aside: true`, or `ghost say --aside` always starts a new lane. Each lane isolates its CLI session, replay history, and `GHOST_SOURCES`, and receives brief `<recent-asides>` breadcrumbs (**privacy invariant**: `local`-routed lane summaries never enter any non-`local` turn, and `<for-you>`/`<inbox>` are skipped on privacy-split `cloud` turns).
- **Privacy-split routing**: in automatic default mode with a **local** decision model (`!cloud`) and both `local` and non-exhausted cloud runtimes available, the same routing call routes personal/confidential prompts to `local` (failing closed; sticky on `local` lanes, never escalating to `cloud`) and coding/reasoning/general prompts to cloud in `modelOrder`. Cloud decision models (`google/gemini-decision-1`) never perform privacy-split routing.
- **Interactive questions & reset**: live `ask_question` elicitations live in daemon memory per active lane (`POST /api/conversation/answer` resolves by `id` or foreground; stopping cancels them). `DELETE /api/conversation` (`ghost new --yes`) copies `.conversation.jsonl` to an immutable file in `archive/` and moves `conversation/` to recoverable Trash.

## Runtime contract

- System prompt = `instructions.md` + compact `## Ghost` section (`prompt_policy.rs`, exact byte ceiling enforced by test; appends active decision-model line only when configured and `## First meeting` while unedited; `local` also appends the `~/.agents/skills` / `omarchy` hint). Ghost adds no skills/MCP and writes no instruction file into `conversation/`.
- Turns run in `conversation/` with `GHOSTD_PORT`, `GHOSTD_CONFIG`, `GHOST_HOME`, `GHOST_SOURCES`, and `GHOST_AT=local`. Owner `!command` runs in `$HOME`, logs, and feeds output to the next pass; `!!command` streams without logging. `![image](...)` starts a prompt, not a command.
- Turns outlive dropped SSE clients. Stopping cancels open questions and interrupts the runtime with a 5 s watchdog killing only the exact spawned process group.

## Daemon HTTP API

Every `/api/*` route requires either the mode-`0600` bearer token or verified Tailscale Serve owner identity (`Tailscale-User-Login` accepted only when `tailscale serve status --json` confirms Serve proxies this port, or `remote.owner` in tests); non-`/api` paths return `404`.
- **Origin/CORS**: local callers send no `Origin`, must not send `Sec-Fetch-Site: cross-site` (`403 forbidden_origin`), and get `Cross-Origin-Resource-Policy: same-origin`. Web origins must match `remote.apps` (default `["https://summonghost.com"]`; `[]` blocks all), use tailnet identity only (`Authorization` + web `Origin` -> `403 app_token_refused`), and receive CORS + `Access-Control-Allow-Private-Network: true`.
- **Errors**: `{ "error": { "code", "message" } }`. Request bodies and control files are size-bounded before allocation.

| Route | Contract |
|---|---|
| `GET /api/status` | `{ version, source: { commit, root }, startedAt, restartNeeded }` |
| `GET /api/ghost` | `{ owner, machine, model, modelOrder, runtimes, decisionModel, notes: { path }, usage }` (`model`/`decisionModel` is `false` or object) |
| `PUT /api/ghost/model` | `{ model }` -> `{ model }` (persists before applying; `"default"` clears; `500 config_unwritable`) |
| `PUT /api/ghost/model-order` | `{ order: [...] \| "default" \| null }` -> `{ modelOrder, model, runtimes }` (persisted first) |
| `PUT /api/ghost/decision-model` | `{ model }` -> `{ decisionModel }` (`"local"`, `"llama.cpp/<model>"`, or `"google/gemini-decision-1"`; persisted first) |
| `GET\|PUT /api/instructions` | Read (even if oversize) or atomically replace `instructions.md` (enforces size cap) |
| `POST /api/decide` | `{ state, images?, questions }` or `{ items, questions }` (<=4 MiB; `409 no_decision_model`, `502 decision_failed`) |
| `GET\|DELETE /api/decide/audit` | Read (`{ total, entries }`) or clear (`{ ok, cleared }`) the 500-entry local decision-audit ring buffer |
| `POST /api/messages` | `{ prompt, aside?, lane?, viewingLane?, queueIfBusy?, screen? }` -> routes to lane (max 3 concurrent) and streams Turn wire (`queued` if `queueIfBusy` on busy lane, else `409 conversation_busy`) |
| `GET /api/inbox` | `{ watching, items, dropped }` |
| `GET\|POST /api/for-you` | Feed snapshot (`?refresh=1` forces rescore; includes up to 12 `recentActions`) or post item (`201 { item }`) |
| `POST /api/for-you/refresh` | Parallel poll + rescore -> snapshot |
| `POST /api/for-you/done` | `{ id, undo? }` -> tick `Reminders/` or clear by fingerprint with undoable `"done"` entry (`404` if not open) |
| `POST /api/for-you/act` | `{ id, action }` -> run configured source action template (`404`/`409`/`502`) |
| `POST /api/for-you/undo` | `{ id }` -> undo ledger entry, refresh source, protect sender on source actions (`404`/`409`/`502`) |
| `GET /api/for-you/actions` | `{ actions }` (up to 200 ledger entries) |
| `POST /api/for-you/dismiss` | `{ id, undo? }` -> `{ ok, dismissed }` |
| `POST /api/for-you/snooze` | `{ id, hours?, undo? }` (`1`-`720`, default `24`) -> `{ ok, id, snoozed, until, changed }` |
| `GET /api/events` | SSE `{ type: "conversation-updated", updatedAt }`; slow readers dropped |
| `GET /api/conversation` | `{ preview, updatedAt, messageCount, unread, failed, unreadLanes, running, runningCount, activeLanes, question }` (`activeLanes` carries chronological `parts` and scoped `questionSaid` — always present when `question` is open) |
| `POST /api/conversation/answer` | `{ id?, answers?, text?, cancel? }` -> resolve/cancel active `ask_question` (`409 no_open_question`, `400 invalid_request`) |
| `PUT /api/conversation/read` | `{ readThrough?, lane? }` -> `{ ok, readAt }` (monotonic; `404` if no conversation) |
| `PUT\|DELETE /api/push/subscription` | Subscribe (`{ endpoint, p256dh, auth, vapidKey }`) or remove (`{ endpoint }`) |
| `POST /api/push/test` | `{ endpoint }` -> `{ ok, delivered, reason? }` |
| `GET /api/conversation/transcript` | Paged transcript (`?limit=`, `?offset=`, `?session=`), timeline buckets (`?index=1`), or search/filter (`?q=`, `?lane=`, `?role=`, `?since=`, `?until=`, `?all=1`) |
| `GET\|DELETE /api/conversation/sessions` | List live + archived sessions or permanently wipe all archived sessions (`{ ok, deleted }`) |
| `DELETE /api/conversation/sessions/:id` | Permanently wipe one archived session (`404` if absent) |
| `POST\|GET /api/conversation/attachments[/:file]` | Store (`201 { path }`, <=20 MiB PNG/JPEG/GIF/WebP) or serve attachment |
| `POST /api/conversation/stop` | `{ lane?, all? }` -> abort target/all/foreground lane (`409 conversation_not_streaming`) |
| `GET\|POST /api/conversation/queue` | Inspect (`?lane=`) or enqueue `{ text, lane? }` into a running lane (`409` if idle or during `!command`) |
| `POST /api/conversation/steer` | Steer queued `{ text, lane? }` into a running pass (`404 not_queued`, `409 cannot_steer` on `local` or when unavailable) |
| `DELETE /api/conversation` | Archive `.conversation.jsonl` to `archive/` and move `conversation/` to Trash (`409 conversation_busy`, `404` if absent) |
| `GET /api/remote/whoami` | `{ role: "owner" }` |
| `GET /api/remote` | `{ state: "on"\|"off"\|"unavailable", hostname, owner, app, command, problem }` (read-only) |
| `GET /api/remote/machines` | `{ machines: [{ hostname, online }] }` (same owner, excludes tagged nodes; `503 tailscale_unavailable`) |

### Turn wire

SSE event union; clients MUST ignore unknown event types:
- `start` (`lane`, `runningCount`) or single `queued` (`lane`, `followUp`), followed by ordered `pass`, `text_*` (document-change `text_start` sets `change: true`), `thinking`, `tool_execution_start`/`update`/`end`, `notice`, `draft`, `question` (includes `questionSaid` and staged `draft`/`drafts`), `question_answered`, `queue` (includes `steering` when active), `owner_message`, `sources`, and exactly one terminal `done` or `error`.
- Equivalent tools across `local`, `agy`, `claude`, and `codex` normalize to shared names (`bash`, `read_file`, `write_file`, `edit_file`, `search_web`, `ask_question`, `update_steps`, subagent/task/schedule/workflow/swarm/MCP tools).
- Slow SSE readers (>8 MiB backlog or 30 s stall) are dropped while the turn finishes into the log. The stream closes only after the lane releases so immediate re-posts never race `409`. Failed turns also send `omarchy-notification-send`.

### A ghost on another machine

- Configured by top-level `"ghost": "<host|origin>"` in `~/.config/ghost/config.json` (`ghost use` or `ghost-bar` no-agent offer) or overridden with `GHOST_AT=<address|local>` (`GHOST_AT` wins; `ghostd` ignores both).
- `ghost use <machine>` verifies `GET /api/ghost` (no token, owner admitted, `model != false`) before atomically saving (`0600`), exiting `3` (unreachable), `4` (refused), or `1` (other); `ghost use local` removes the key.
- When set, clients never touch local port/token/home, send no `Authorization`/`Origin`, and verify TLS via system `libcurl`. All commands, files, and Trash run on the remote host.

### `ghost` CLI

Verbs (`packages/daemon/src/cli/mod.rs`): `say`, `answer`, `show`, `archive`, `stop`, `new`, `instructions`, `inbox`, `for-you`, `model`, `decide`, `setup`, `use`, `status`, `help`. Never mutates the ghost home directly (`ghost use` and `ghost setup` edit `config.json`; `ghost setup` also manages `decision/` and `ghost-decision.service`). `-q` prints primary output only; changes confirm in one sentence ending with a period. `ghost help <topic>` works offline.

## Credentials and limits

- `agy`, `claude`, and `codex` own their own auth and Omarchy usage files.
- `google/gemini-decision-1` key resolution: `GEMINI_API_KEY` -> `GOOGLE_API_KEY` -> `~/.config/ghost/gemini-api-key` (`0600`). Local `llama.cpp` uses optional `LLAMA_API_KEY` / `LLAMA_DECISION_API_KEY`. Secrets never enter logs or API responses.
- Ghost imposes no turn, spend, or concurrency cap beyond the 3-lane pool.

## Package boundaries

Single Arch package `ghost` (`ghostd`, `ghost`, `ghost-bar`, user unit, docs, desktop entry/icons; zero `nodejs`/`npm`). Removal preserves all user data.
- `packages/daemon`: `ghostd` + `ghost` CLI.
- `packages/bar` ([README](packages/bar/README.md)): `ghost-bar` (`io.github.ferdousbhai.Ghost`), GTK4 layer-shell + omui; release builds omit `qa`.
- `packages/plugin`: QML bar widget (`/usr/share/ghost/omarchy-plugin`).
- `packages/web` ([README](packages/web/README.md)): static `summonghost.com` (not packaged; published via `publish.sh`).
- `packaging/` ([README](packaging/release/README.md)): Arch recipe, `check.sh`, and release scripts.
- Browser automation belongs to `agent-browser` (`owner` session over loopback CDP under an owner-wide `flock`; `ghost help browser`).

### What answers

Selected from `model` and `modelOrder` (bare `"cloud"` is rejected):
1. **Automatic default (`model` absent or `"default"`)**: walks `modelOrder` (default `["local", "agy", "claude", "codex"]`). `local` uses `omarchy-local-ai` or standalone `llama.cpp` (default `127.0.0.1:9931`, excluding decision-only models); CLI runtimes check binary + Omarchy usage (`$XDG_STATE_HOME/omarchy/agents/usage/{agy,claude,codex}.json`, < `0.995` ignoring expired `resetsAt`) + cooldowns. Pre-output quota errors fail over and refresh Omarchy usage. Switching to a CLI without an existing session prepends a bounded `<prior-conversation>` slice. An unclassified parallel lane while `local` is busy overflows to the next available runtime in `modelOrder`.
2. **Pinned (`"local"`, `"local/<recipe>"`, `"llama.cpp/<id>"`, or `"agy"`/`"claude"`/`"codex"`/`<runtime>/<id>`)**: strictly that runtime; never falls back.
3. **Steering**: queued follow-ups can be steered mid-pass into `claude`, `codex`, or `agy` (`POST /api/conversation/steer`); taken messages emit `queue` then `owner_message` and split the log (`origin: "follow_up"`). `local` returns `409 cannot_steer`; refused messages stay queued and run after the pass.

### Decision model

Independent pure-Rust classifier answering typed `choice`/`bool`/`score` questions via `decisionModel`:
1. **`google/gemini-decision-1`**: `https://generativelanguage.googleapis.com/v1beta/decisions` (`GOOGLE_DECISIONS_BASE_URL` in tests), opt-in only, never a silent fallback, and never used for privacy-split local/cloud routing.
2. **`llama.cpp/<model>`**: probes `LLAMA_DECISION_BASE_URL` -> `LLAMA_BASE_URL` -> `127.0.0.1:9932` & `127.0.0.1:9931`; requires `"decisions"` in `/v1/models` `output_modalities` (chat models never qualify) and posts to `/v1/systemone` (multimodal `images`). `ghost setup` installs SHA-256-verified `ferdous/ghost-decision-0.8b-GGUF` + CPU `llama-server` as `ghost-decision.service` on `127.0.0.1:9932` (reversible via `ghost setup --remove-decision`).
3. **Automatic local (absent or `"local"`)**: probes local `llama.cpp` endpoints; returns `409 no_decision_model` if none reachable.

## Lifecycle invariants

- One daemon owns the conversation (up to 3 concurrent lanes; follow-ups queued per busy lane).
- Control files are capped at 1 MiB, strictly validated (unknown config keys refused), and atomically replaced by rename (`for-you.json` and `inbox.json` are daemon-owned stores without the 1 MiB cap); symlinks are followed except for the bearer token file.
- Process teardown tracks exact spawned PIDs/process groups (never kills by pattern) and leaves normal detached background jobs alone.
- Logs redact secrets/private payloads and emit JSON fields in journal `MESSAGE`.
- Destructive actions are reversible by default (Trash, archive, Undo, disable); package removal preserves ghost home, XDG config/state, and Documents.
- Self-restart is always a transient systemd unit handoff (`docs/self-maintenance.md#restarting-yourself`), never in-process.
