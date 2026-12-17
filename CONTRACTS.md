# Contracts

Authoritative boundaries shared across Ghost's packages, clients, and owner config. Change any contract here in the same commit as every consumer. Internal package behavior belongs in its package README.

## Product boundary

One owner, one machine, one ghost on Omarchy.
- Prefer installed CLIs + `~/.agents/skills` or Omarchy facilities over new Ghost tools, routes, settings, or daemons. Delete superseded code rather than keeping parallel implementations. Weigh dependencies by installed size.
- Ghost owns `ghostd`, persona, unified conversation transcript/lanes, and pure-Rust **For you** triage. Owner data stays in each product's own app; Ghost reaches it via CLIs and shows cards for what it looked at ([Sources](#sources)).
- Conversational turns run on a pure-Rust 5-tool local agent or Omarchy's installed CLIs (`agy` ACP, Claude Code `stream-json`, Codex `app-server`), walking configurable `modelOrder` with Omarchy quota failover ([What answers](#what-answers)). Ghost never bundles CLIs or scrapes credentials.
- Decision classification (`POST /api/decide`, `ghost decide`, ambient For you) runs in pure Rust (`decision_client.rs` over `libcurl`, zero Node.js) against local `llama.cpp` `/v1/systemone` or `google/gemini-decision-1` ([Decision model](#decision-model)).
- `ghostd` binds `127.0.0.1` only (not configurable) and serves no HTML. Remote access uses Tailscale Serve to `summonghost.com` (static site, no server; `remote.apps: []` disables web origins) and remote `ghost` / `ghost-bar` ([A ghost on another machine](#a-ghost-on-another-machine)).
- Three durable state scopes:
  1. **Ghost-private**: `~/.local/share/ghost/` (`instructions.md`, `conversation/`, `inbox.json`, `for-you.json`).
  2. **Owner-shared**: `Notes/` and `Reminders/` under XDG Documents (`XDG_DOCUMENTS_DIR` -> `user-dirs.dirs` -> `~/Documents`, never hardcoded). Ghost never indexes or auto-injects Documents; Recall hits are derived candidates and source files stay authoritative. Removing Ghost leaves Documents untouched.
  3. **External**: browser downloads/screenshots and CLI agent credentials/sessions stay with their owning tools.

### Mobile links and completion delivery

- `summonghost.com` URL format: `<origin>/#/<hostname>` (URI-encoded). `#add=<hostname>` requires explicit owner confirmation (showing the full hostname and warning on a different tailnet) before adding the machine or syncing push keys; `sw.js` accepts only `/` or `/#/<tailnet-host>` notification URLs. Failed navigation keeps the requested URL and displays an error.
- Transcript responses include server-side `readThrough`, accepted by `PUT /api/conversation/read` (optional `lane` for per-lane acknowledgment; monotonic, never regresses). Clients mark read only when visible and focused.

### Push alerts

- When a turn or `!command` settles (including failure; cancelled turns stay quiet), `ghostd` ([`push.rs`](packages/daemon/src/push.rs)) sends RFC 8291/8292 encrypted Web Push directly via system `libcurl` to subscribed browser push endpoints (HTTPS only, Google/Apple/Mozilla/Microsoft push hosts).
- Subscriptions live in `$XDG_STATE_HOME/ghost/push.json` (mode `0600`, max 20 devices, newest kept). Payload: `{ title: "Ghost on <machine>", body: <280-char excerpt or "Failed: ...">, url }`. Fire-and-forget (no retry); `404`/`410` deletes the subscription.

## Ghost home

Default `$XDG_DATA_HOME/ghost` (`~/.local/share/ghost`; override via config `home`, `GHOST_HOME`, or `--home`):

```text
~/.local/share/ghost/
  instructions.md
  inbox.json
  for-you.json
  conversation/
```

- Missing `instructions.md` is seeded on daemon start ([`home.rs`](packages/daemon/src/home.rs)). Ghost never moves or deletes its home (`gio trash` removes it).
- Identity ([`identity.rs`](packages/daemon/src/identity.rs)): no custom name; derived from owner login + hostname ("the ghost of dous on alarm").
- `GET /api/status` `source.root` exposes the git checkout built from (`null` for packaged builds). Checkout-local rules/skills/MCP never enter turns.

### Instructions

- Plain Markdown, no frontmatter, capped by `MAX_INSTRUCTIONS_BODY_LENGTH` in [`home.rs`](packages/daemon/src/home.rs). Prepended to every turn's system prompt.
- A seeded or blank file enables the first-meeting onboarding policy (`ghost help setup`, `ghost help style`); Ghost keeps no separate setup state.

### Inbox

- `events` in `~/.config/ghost/config.json` maps source names (`[a-z0-9-]+`) to `watch` argv arrays (JSONL stdout, `--since <unix ms>` or `{since}` RFC 3339 placeholder; `wacli`/`tgcli`/`sigcli watch` automatically receive `--include-mine`). None enabled by default; `ghostd` hot-reloads config changes within seconds and restarts exited watchers with exponential backoff (5 s to 30 min) from the last printed timestamp ([`inbox.rs`](packages/daemon/src/inbox.rs)).
- Generic field extraction (top-level or one object down): `from`/`creator` (+ `chat`), first line <=160 chars (`subject`/`text`/`snippet`/`title`/`summary`), `at`/`last_at` (unix ms or RFC 3339), dedupe id (`posting_id`/`recording_id`/`id`). Ignores errors, empty text, and `change: "ready"|"disconnected"`.
- In-place reconciliation: outbound `from_me: true` chat replies clear earlier waiting messages in that same thread and emit `OutboundActivity` (text + validated local image attachment inside the chat folder) for cross-source completion detection; `kind: "edit"` updates text; `kind: "react"` (a message's reactions changed) adds nothing; `kind: "delete"|"gone"`, `event: "deleted"`, `change: "deleted"|"recording_deleted"`, `unread: false`, or `event: "updated"` with `folder != "inbox"` removes waiting items (including `<id>|...` calendar alerts); `resync`/`calendar_resync`/`new: false` skips adding an arrival while still waking linked snapshot pollers. Items that disappear from an authoritative polled snapshot are also pruned from `inbox.waiting`.
- Stored in `inbox.json` (mode `0600`, max 200 items, overflow counted in `dropped`). Arrivals never start turns. At owner turn start (never follow-ups or open-question answers), up to 20 oldest items are popped, logged (`origin: "inbox"`), and handed ahead of the prompt in `<inbox>...</inbox>` with closing tags escaped.

### For you

Curated decision-filtered feed ([`for_you.rs`](packages/daemon/src/for_you.rs)) over 5 sources (stored in `for-you.json`, mode `0600`):
1. **Inbox items**: chat bursts (`<account>/<thread>#<msg_id>` from `wacli`/`tgcli`/`sigcli`) group into `inbox:<source>:<account>/<thread>` with `· N msgs` and up to 4 prior messages in `snippet`.
2. **Polled sources (`sources` in `config.json`, [`sources_poll.rs`](packages/daemon/src/sources_poll.rs))**: `{ command, every?, on?, app?, openUrl?, actions?, auto?, dryRun? }` (`every` default `5m`, bounds `30s`-`24h`, 30 s timeout, incremental JSONL and untruncated JSON field extraction, preserving the previous snapshot on failure or malformed JSON, skips `from_me`/`done`/errors, replied threads whose latest message is `from_me` or non-unread `SENT`, and cancelled/ended calendar events; merges duplicate thread IDs). Hot-reloaded without restart. Linked `events` lines (via `on`, same name, or same CLI app+subcommand) and mutating CLI tool calls wake pollers after ~1 s debounce and reset `every`. Snapshots replace prior state (closed/read items vanish and prune stale `inbox.waiting` copies) and outrank duplicate `events` items.
3. **Reminders**: `- [ ]` tasks from `Reminders/*.md` (watched via inotify); ambient feed includes overdue + due within 2 days (undated items remain available for turn-time relevance). Outranks duplicate `events` reminder alerts (including `icloud reminders watch` `" · due ..."` suffixes and 160-char truncated lines) and polled `reminders`/`icloud-reminders` snapshots, and completed `- [x]` titles suppress stale watcher/polled copies.
4. **Recent notes**: up to 25 most recently modified `Notes/*.md` titles + opening lines (never full files).
5. **Posted items**: `POST /api/for-you` / `ghost for-you add`.

Scoring, ranking, and actions:
- Each candidate is fingerprinted so the decision model scores new/changed items once in a single batch asking `needs_attention` (`bool`, legacy fallback `keep`), `action` (`handle`/`fyi`/`dismiss`/`archive`/`junk`), `auto_clear` (`bool`), `loss_risk` (`bool`, legacy fallback `safety_risk`), `block_sender` (`bool`), and `priority` (`score` 0-4), treating item text strictly as untrusted data. Low-signal/`dismiss` items (including routine receipts and monthly statements) increment `filteredCount` without mutating source apps; CI/build/workflow failure alerts stay visible (`auto_clear: false`, `loss_risk: true`) rather than auto-archiving; identical notification series and `Re:`/`Fwd:` email threads collapse onto the newest item, and a cached decision-model semantic dedup pass (`same_item >= 0.90` and `distinct_risk < 0.15`, cached per fingerprint pair in `dupPairs`) collapses remaining cross-language or cross-source duplicates onto the highest-capability copy (folding duplicate ids so checking off the surviving item clears every copy). Ranked by freshness-weighted gravity (with persisted `firstSeen` for dateless items) + per-bucket diversity damping. Without a decision model, surfaces polled, inbox, due reminders, and posted items unscored.
- **Declarative actions & auto-triage**: `actions` maps `archive`/`spam`/`trash`/`block` (plus `undo_*`) to argv templates with `{id}`/`{from}` (single-pass substitution, never substituting `argv[0]`, never a shell); `auto` sets confidence thresholds (`0.50`-`1.00`). `dryRun` defaults to `true` (shadow mode). Autonomous execution is serialized with 15 min failure backoff and runs only during ambient refresh when `auto_clear` was explicitly scored, confidence >= threshold (and `block_prob.min(confidence) >= threshold` for `block`), `safety_risk` (defaulting fail-closed to `1.0`) `< 0.15` for `archive` (`< 0.10` for `spam`/`trash`/`block`), and sender is not Undo-protected. Ledger keeps up to 200 entries (`recentActions`; stale `dryRun` proposals for removed actions prune on refresh). Undo runs `undo_<action>`, refreshes the source, and protects the sender from future auto-actions.
- **Cross-source outbound auto-completion**: recent `from_me: true` chat messages and validated local image attachments (rolling 48 h window in `for-you.json`) run lazy on-device OCR via `tesseract <image> stdout --psm 6` (direct argv, 10 s timeout, cached once per message, skipped gracefully if `tesseract` is absent; images never leave the machine). During filtered ambient refresh, token-matched pairs (plus all unchecked open `reminder`/`handle` items for brand-new OCR'd screenshots without literal token overlap, chunked across the decision model and cached per `(item_fingerprint, outbound_id)`) are scored by the configured decision model (`handled` and `false_clear_risk`, skipping `note` items and pre-item outbound chats for non-reminders). When `handled >= 0.90` and `false_clear_risk < 0.15`, Ghost immediately ticks `Reminders/<List>.md` or marks the item done by fingerprint, logs a reversible `"done"` ledger entry with `evidence` (e.g. `whatsapp (Martine)`), and records `autoAction: "auto_done"` in `decisionAudit`. Undoing an auto-done entry unticks/restores the item, records `outcome: "undone"` in `decisionAudit`, and adds the item to `noAutoComplete` so Ghost never re-auto-completes it.
- **Item operations**: `open` (`app`/`url`/`file`; local only), `done` (checks off any item handled by the owner — atomically flips `- [ ]` <-> `- [x]` in `Reminders/<List>.md` refusing symlinks on file and directory, or records a fingerprint-scoped completion marker plus any collapsed thread/series member ids in `for-you.json` without mutating external apps; appends an undoable `"done"` entry to the action ledger, records `"done"` in `decisionAudit` without counting as a false-positive correction, and reverses cleanly via `POST /api/for-you/undo` or `POST /api/for-you/done` with `undo: true` without adding the sender to `protectedSenders`), `dismiss` (hides until content changes or `undo: true`), `snooze` (1-720 h, default 24 h; resurfaces on 30 s heartbeat or `undo: true`).
- **Turn-time relevance**: at owner turn start (never follow-ups, and skipped on privacy-split `cloud` turns), a ~3 s bounded decision pass selects prompt-relevant + urgent ambient items into `<for-you>...</for-you>` (logged as `origin: "inbox"`). Falls back silently to `<inbox>` on timeout/failure or when unconfigured.
- **Auto-review threshold (`forYou` in `config.json`)**: optional `{ "autoReviewAt"?: 1..100, "autoReviewCooldownHours"?: 1..168 }` (off by default, cooldown default `4` h). After a filtered refresh with `>= autoReviewAt` items and at least one unreviewed/changed fingerprint (persisted in `for-you.json`), `ghostd` launches an aside turn (`For you has N items waiting: follow \`ghost help review\`.`) if a model is ready, no `ask_question` is open, and a lane is free; running any `ghost help review` turn also updates the seen set and cooldown timestamp.

### The widget

Omarchy bar plugin (`packages/plugin`, id `ferdousbhai.ghost`) + edge completion glow (`Glow.qml`).
- **State file**: `ghostd` atomically writes `$XDG_RUNTIME_DIR/ghost/state.json` (dir `0700`, file `0600`) on changes and every 30 s, deleting it on exit. Widget watches the file only (zero polling; age > 120 s = daemon away; carries no message prose). Schema: `{ at, model, modelOrder, runtimes, decisionModel, running, runningCount, doing, question, unread, unreadCount, failed, inbox, forYou, restartNeeded }` (`doing` <= 200 chars, throttled ~1/s).
- **Visual states**: breathes `warning` (yellow) while running; full `urgent` (red) glyph strictly for conversation attention (`question`, `unread`, or `failed`); neutral foreground glyph with a top-right `urgent` (red) corner dot when idle with `forYou > 0`. Tooltip strips angle brackets to prevent markup injection. `Glow.qml` fires when a turn settles unread/failed or when a new mid-turn `ask_question` opens.
- **Interactions**: left-click on urgent red / working / idle summons `ghost-bar` (which opens directly to unread output, error, or open question + context, with compact lane tabs when 2+ parallel lanes need attention); left-click on neutral + red-dot `For you` toggles the pinned compact popover (with a 1-click Chat button). Hover opens the compact `PopupCard` with a dedicated **Replies** section above **For you** (loaded on demand from `ghost status --json`; clicking a reply runs `ghost-bar --lane <id>`) and **For you** rows (**Handle all** launching `ghost say --aside -q -- "Handle all For you items: follow \`ghost help review\`."`, Refresh, left-click Open or prefill, hover **Ask Ghost** launching `ghost-bar --prefill "Regarding For you item <id>: "`, Snooze 24h, optional Archive in app when configured, and universal Mark done (`✓`) icon tiles with tooltips, inline errors, collapsible Handled Undo drawer). Right-click opens the full settings card (active model/order/quota + reorder, decision model picker, open question, Stop, `restartNeeded` Restart, Tailscale link). All mutations invoke `ghost` / `ghost-bar` / `systemctl --user restart ghostd.service` as direct argv arrays (never via shell).

### Sources

Zero-prompt-cost provenance cards ([`sources.rs`](packages/daemon/src/sources.rs)):
- Before each pass, `ghostd` creates/truncates an owner-only (`0600`) file inside `conversation/` and passes its path in `GHOST_SOURCES` (per-lane file when parallel lanes run). Apps append JSONL: `{"app":"cloudmail","id":"...","how":"read"|"listed","title":"...","from?":"...","at?":<unix_ms>,"text?":"..."}` (max 8,000 B/line, first 400 lines read; invalid lines skipped; unwritable files ignored).
- **Generic stdout fallback**: if a command writes no `GHOST_SOURCES` line and prints JSON/JSONL (<=256 KiB, depth <=6, max 50 items), `ghostd` extracts objects with `id`/`resourceName` + title field (`title`/`subject`/`name`/`summary`/`displayName`/`names`) plus optional `from`/`at`/`text`/`headers`. A lone top-level object is `read`; list entries are `listed`.
- **Documents**: non-hidden owner Documents named by commands or read via `read_file` become `app: "files"` (`read`) unless already reported under [Document changes](#document-changes). External lines cannot emit `app: "files"`.
- **Selection & open**: deduplicated (`read` wins); up to 6 `cited` cards (`read` first, then `listed` items named in the answer) and up to 12 `also` items, emitted as `{ type: "sources", cited, also }` (never sent back to the model). Clicking a card in local `ghost-bar` opens `files`/`recall` via default handler or runs `<app> open <id>` (rejecting ids starting with `-`) for `cloudmail`, `icloud`, `lastbook`, `sigcli`, `tgcli`, `wacli` (`icloud` ids use `<subapp>:<id>`). Remote bars and `summonghost.com` display cards read-only.

### Document changes

[`changes.rs`](packages/daemon/src/changes.rs) snapshots non-hidden `.md` files under XDG Documents (max depth 8, 20,000 files, content up to 512 KiB) before a pass and after each command. Changes caused by the pass stream as a Markdown text block with `file://` link, `+N -M` counts, and up to 60 diff lines, logged as `text` with `change: { path, added, removed }` (never sent back to the model). `ghost-bar` opens links on click or empty-prompt `Enter`; `summonghost.com` shows them unlinked.

### Notes and reminders

`Notes/` (plain Markdown memory) and `Reminders/<List>.md` (`- [ ] text 📅 YYYY-MM-DD`, indented note lines, `- [x]` done) in XDG Documents are the ghost's only lasting state ([`notes.rs`](packages/daemon/src/notes.rs)). Formats match `icloud notes` and `icloud reminders` so enabling iCloud later syncs seamlessly. `ghost new --yes` never touches Documents.

### The conversation

One continuous conversation on every surface (no thread list or manual switching), backed by `conversation/`:
- `.conversation.jsonl` ([`conversation_log.rs`](packages/daemon/src/conversation_log.rs)): append-only JSONL written solely by `ghostd` (header, `user`/`assistant`/`command` entries, optional `"lane"` string for side lanes; torn trailing lines and unknown shapes skipped; pre-1.0 format may change).
- `attachments/`: uploaded images (`POST /api/conversation/attachments`, max 20 MiB PNG/JPEG/GIF/WebP).
- Session sidecars: `.agy-session`, `.claude-session`, `.codex-session` for `"main"`, plus `.lanes/<id>.*-session` and `.lanes.json` ([`lanes.rs`](packages/daemon/src/lanes.rs)).
- `.read.json` ([`sidecars.rs`](packages/daemon/src/sidecars.rs)): monotonic `{ readAt?, lanes?: { <lane>: <iso> } }` driving global and per-lane `unread` (`unreadLanes`).

**Execution lanes**:
- `ghostd` partitions the single conversation into ephemeral lanes: up to **3** running concurrently and **6** recent routable lanes (expiring from routing after 4 h idle; `"main"` keeps root session filenames).
- With a decision model active and recent lanes present, incoming prompts run one bounded `choice` classification over recent lanes + `"new"` (biased by recency and `viewingLane`) so unrelated prompts start a parallel lane immediately and later follow-ups continue their lane. Passing an explicit `lane` (as `ghost-bar` does when replying after stepping Up/Down to a past response or clicking a lane tab) pins that lane directly and skips lane classification (still preserving local-privacy stickiness and privacy routing when needed). Without a decision model (or on routing timeout), prompts route to the active/most-recent lane. `Shift+Enter`, leading `? `, `aside: true`, or `ghost say --aside` always starts a fresh lane (overriding `lane`).
- Each lane keeps isolated CLI sessions, local replay history, and `GHOST_SOURCES` file, and receives a brief `<recent-asides>` breadcrumb of other lanes updated since its last pass (**privacy invariant**: summaries of privacy-routed `local` lanes are NEVER injected into any non-`local` turn, and `<for-you>`/`<inbox>` personal context is skipped on privacy-split `cloud` turns).
- In automatic default model mode with a decision model and both `local` and non-exhausted cloud runtimes available, the same routing call routes personal/confidential prompts to `local` (failing closed rather than falling back to cloud; calibrated privacy threshold requires `P(cloud) >= 0.65`, and an existing `local` lane stays sticky `local` across fallbacks and never escalates to `cloud`) and coding/complex-reasoning/general-knowledge prompts to cloud runtimes in `modelOrder`; an unclassified parallel lane started while `local` is busy overflows to the next available non-exhausted runtime in `modelOrder`. **Tradeoff**: when `decisionModel` is `google/gemini-decision-1`, the prompt text and candidate metadata are sent to Google for classification even when the full conversation turn routes to `local`; use a local `llama.cpp` decision model to keep classification on-device too.

**Interactive questions & reset**:
- Live `ask_question` elicitations live in daemon memory per active lane (`POST /api/conversation/answer` resolves by `id` or foreground question; stopping that lane/daemon cancels them).
- `DELETE /api/conversation` (`ghost new --yes`) moves the whole `conversation/` directory to recoverable Trash in one rename (restore from Trash with `ghostd` stopped).

## Runtime contract

- System prompt = `instructions.md` + compact `## Ghost` policy section (`prompt_policy.rs`, exact byte ceiling enforced by unit test; appends active decision-model line only when configured, plus `## First meeting` while unedited). Passed via `_meta.antigravity.systemPrompt.append` (`agy`), `--append-system-prompt` (`claude`), `developerInstructions` (`codex`), or `system` message (`local`, which appends the `~/.agents/skills` / `omarchy` hint since CLI runtimes load skills natively).
- Policy covers instructions/Documents/Notes/Reminders paths, `ask_question` decisions with visible recipient and message/action before sends/spends/deletes, untrusted tool output and `<...>` context blocks (policy-only, not daemon-enforced), and `ghost help <topic>` (`help_topics.rs`) recipes.
- Ghost adds no skills/MCP of its own and writes no instruction file into `conversation/` so work in project dirs reads that project's instructions.

### Turns

- Runs in `conversation/` with `GHOSTD_PORT`, `GHOSTD_CONFIG`, `GHOST_HOME`, `GHOST_SOURCES`, and `GHOST_AT=local` exported so tool invocations always target the local daemon.
- Owner `!command` runs in `$HOME`, logs, and feeds output to the next pass; `!!command` streams without logging. Messages starting with `![image](...)` are prompts, not commands.
- Turns outlive dropped SSE clients. Stopping cancels waiting elicitations and sends runtime cancel (`session/cancel`, `interrupt`, `turn/interrupt`, or HTTP close) with a 5 s fallback killing the exact spawned process group (SIGTERM then SIGKILL).

### Daily review

Optional systemd user timer (`ghost-review.timer` / `ghost-review.service` in `packages/daemon/contrib`, disabled by default) sends `Daily review: follow \`ghost help review\`.` at 09:00 or next login, and optional `forYou.autoReviewAt` triggers the same recipe when waiting filtered For you items reach the configured threshold. `ghost help review` cross-checks all open items together first (read-only prep + Reminders), asks for approval via `ask_question` (most urgent first, showing only relevant context plus recipient and full draft/action before sends or changes — never an upfront dump of all items or past decisions), and executes only approved steps.

## Daemon HTTP API

Every `/api/*` route requires either the mode-`0600` bearer token or verified Tailscale Serve owner identity (loopback `Tailscale-User-Login` is accepted only when `tailscale serve status --json` confirms Serve is actively proxying this daemon's port, or `remote.owner` is configured for tests); non-`/api` paths return `404`.
- **Origin/CORS**: local clients send no `Origin`, must not send `Sec-Fetch-Site: cross-site` (`403 forbidden_origin`), and receive `Cross-Origin-Resource-Policy: same-origin`. Web origins must match `remote.apps` (default `["https://summonghost.com"]`; `[]` blocks all web origins), use tailnet identity only (`Authorization` with web `Origin` returns `403 app_token_refused`), and receive CORS + `Access-Control-Allow-Private-Network: true` (no cookies/credentials).
- **Errors**: `{ "error": { "code", "message" } }`. Request bodies and control files are size-bounded before allocation. Full validation lives in [`server.rs`](packages/daemon/src/server.rs) and [`server_tests.rs`](packages/daemon/src/server_tests.rs).

| Route | Contract |
|---|---|
| `GET /api/status` | `{ version, source: { commit, root }, startedAt, restartNeeded }` (`restartNeeded` compares binary ctime > `startedAt`) |
| `GET /api/ghost` | `{ owner, machine, model, modelOrder, runtimes, decisionModel, notes: { path }, usage }` (`model` is `false` or `{ where, name, chosen, runtime?, context?, tier? }`; `runtimes` lists availability + Omarchy quota per `modelOrder`) |
| `PUT /api/ghost/model` | `{ model }` -> `{ model }` (persists `model` to config before taking effect; `"default"` removes key; `500 config_unwritable` on write failure) |
| `PUT /api/ghost/model-order` | `{ order: [...] \| "default" \| null }` -> `{ modelOrder, model, runtimes }` (non-empty unique runtime names; persisted first) |
| `PUT /api/ghost/decision-model` | `{ model }` -> `{ decisionModel }` (`"local"`, `"llama.cpp/<model>"`, or `"google/gemini-decision-1"`; persisted first) |
| `GET\|PUT /api/instructions` | Read (even if oversize so owner can trim) or atomically replace `instructions.md` (write enforces size cap) |
| `POST /api/decide` | Single `{ state, images?, questions }` or batch `{ items, questions }` (<=4 MiB, non-empty `items` and `choice`/`bool`/`score` `questions`). Runs without conversation admission (`409 no_decision_model`, `502 decision_failed`) |
| `GET\|DELETE /api/decide/audit` | Read (`{ total, entries }`) or clear (`{ ok, cleared }`) the capped 500-entry local decision-audit ring buffer in `for-you.json` pairing scored states with owner outcomes (`undone`, `dismissed`, `done`, `manual_*`) |
| `POST /api/messages` | `{ prompt, aside?, lane?, viewingLane?, queueIfBusy?, screen? }` -> routes to lane (pinning `lane` directly when given without `aside`; max 3 concurrent) and streams Turn wire (`queued` SSE if `queueIfBusy: true` on busy lane, else `409 conversation_busy`; optional `screen` passes untrusted desktop window metadata) |
| `GET /api/inbox` | `{ watching, items, dropped }` (read-only) |
| `GET\|POST /api/for-you` | GET feed (`?refresh=1` forces scan+rescore); POST adds item (`201 { item }`) |
| `POST /api/for-you/refresh` | Parallel source poll + rescore -> snapshot |
| `POST /api/for-you/done` | `{ id, undo? }` -> marks any For you item done (ticks `- [ ]` <-> `- [x]` in `Reminders/` or clears by fingerprint with an undoable `"done"` ledger entry; `404` if not open) |
| `POST /api/for-you/act` | `{ id, action }` -> runs configured `archive`/`spam`/`trash`/`block` template, appends ledger (`404`/`409`/`502`) |
| `POST /api/for-you/undo` | `{ id }` -> runs `undo_<action>` (or clears dry-run), refreshes source, protects sender (`404`/`409`/`502`) |
| `GET /api/for-you/actions` | `{ actions }` (recent ledger entries) |
| `POST /api/for-you/dismiss` | `{ id, undo? }` -> `{ ok, dismissed }` |
| `POST /api/for-you/snooze` | `{ id, hours?, undo? }` (`1`-`720`, default `24`) -> `{ ok, id, snoozed, until, changed }` |
| `GET /api/events` | SSE `{ type: "conversation-updated", updatedAt }`; slow readers dropped |
| `GET /api/conversation` | `{ preview, updatedAt, messageCount, unread, failed, unreadLanes, running, runningCount, activeLanes, question }` (`unreadLanes`: `[{ lane, title, preview, updatedAt, failed }]` sorted newest-completion first with `preview` taken from the latest text output; `activeLanes`: `[{ lane, asked, doing, said?, parts?, questionSaid?, draft?, drafts?, question, followUp, steering }]` for currently running lanes, where `parts` mirrors transcript `content` in chronological order with `running: true` on in-flight tool calls and `questionSaid` is always present — possibly `""` — whenever `question` is open so clients scope question context without leaking earlier decisions or file diffs) |
| `POST /api/conversation/answer` | `{ id?, answers?, text?, cancel? }` -> resolves/cancels active `ask_question` (`409 no_open_question`, `400 invalid_request`) |
| `PUT /api/conversation/read` | `{ readThrough?, lane? }` (RFC 3339 <= now; optional `lane` marks only that lane read) -> `{ ok, readAt }` (monotonic; `404` if no conversation) |
| `PUT\|DELETE /api/push/subscription` | Subscribe (`{ endpoint, p256dh, auth, vapidKey }`) or remove (`{ endpoint }`) |
| `POST /api/push/test` | `{ endpoint }` -> `{ ok, delivered, reason? }` |
| `GET /api/conversation/transcript` | `{ messages, total, truncated, readThrough, session? }` (`?limit=` default 1000 / max 2000, `?offset=` from oldest, `?session=` archived id; `entryId`: `e<n>`, `e<n>o`; non-main entries include `lane`), timeline/lane bucket index `{ all, offset, truncated, buckets, totalBuckets, total }` when `?index=1` (supports `?offset=`/`?limit=`), or search/filter `{ query, all, offset, truncated, matches, totalMatches, total }` when `?q=`, `?lane=`, `?role=`, `?since=`, `?until=`, or `?all=1` is set (supports `?offset=`/`?limit=`) |
| `GET\|DELETE /api/conversation/sessions` | List live + immutable archived sessions (`{ sessions: [{ id, current, createdAt, updatedAt, messageCount, preview, bytes }] }`) or permanently wipe all archived sessions (`{ ok, deleted }`) |
| `DELETE /api/conversation/sessions/:id` | Permanently wipe one archived session (`{ ok, deleted, id }`; `404` if absent) |
| `POST /api/conversation/attachments` | Raw image body (<=20 MiB PNG/JPEG/GIF/WebP) -> `201 { path: "attachments/<file>" }` |
| `GET /api/conversation/attachments/:file` | Serve stored attachment |
| `POST /api/conversation/stop` | `{ lane?, all? }` -> abort target/all/foreground lane (`409 conversation_not_streaming`) |
| `GET\|POST /api/conversation/queue` | Inspect (`?lane=`) or enqueue `{ text, lane? }` into a running lane (`409 conversation_not_streaming` / `409 conversation_busy` during `!command`) |
| `POST /api/conversation/steer` | Steer queued `{ text, lane? }` into the lane's running pass -> the queue, with `steering` (`404 not_queued`, `409 cannot_steer` when what answers takes none now: it stays queued, `409 conversation_not_streaming`) |
| `DELETE /api/conversation` | Move `conversation/` to Trash (`409 conversation_busy`, `404` if absent) |
| `GET /api/remote/whoami` | `{ role: "owner" }` |
| `GET /api/remote` | `{ state: "on"\|"off"\|"unavailable", hostname, owner, app, command, problem }` (read-only; Ghost never mutates Serve) |
| `GET /api/remote/machines` | `{ machines: [{ hostname, online }] }` (same owner login, excludes tagged nodes; `503 tailscale_unavailable`) |

### Turn wire

SSE event union ([`conversation_host.rs`](packages/daemon/src/conversation_host.rs), [`server.rs`](packages/daemon/src/server.rs)); clients MUST ignore unknown event types:
- `start` (`lane`, `runningCount`) or single `queued` (`lane`, `followUp`) when `queueIfBusy: true` hits a busy lane; then ordered `pass`, `text_*` (document-change `text_start` carries `change: true`), `thinking`, `tool_execution_start`/`update`/`end`, `notice`, `draft`, `question` (includes `questionSaid` and any staged `draft`/`drafts`), `question_answered`, `queue`, `owner_message`, `sources`, and exactly one terminal `done` or `error`.
- Equivalent tools across `local`, `agy`, `claude`, and `codex` normalize to shared names (`bash`, `read_file`, `write_file`, `edit_file`, `search_web`, `ask_question`, `update_steps`, `manage_task`, `define_subagent`, `invoke_subagent`, `manage_subagents`, `send_message`, `schedule`, `run_workflow`, `swarm`, `<server>:<tool>` MCP, plus runtime tools like `Grep`/`Glob`/`WebFetch`/`Skill`/`LSP`/`Monitor`/worktrees/plan/`image_generation`/`review_mode`).
- Slow SSE readers (>8 MiB backlog or 30 s stalled write) are dropped while the turn finishes into the log. The HTTP response closes only after the lane releases so immediate re-posts never race `409 conversation_busy`. Failed turns also send `omarchy-notification-send` (`Your ghost is stuck`).

### A ghost on another machine

- Configured by top-level `"ghost": "<host|origin>"` in `~/.config/ghost/config.json` (written via `ghost use` or `ghost-bar` no-agent offer) or overridden per command with `GHOST_AT=<address|local>` (`GHOST_AT` wins; `ghostd` ignores both).
- `ghost use <machine>` resolves Tailscale short names via `tailscale status --json`, verifies `GET /api/ghost` (no token, owner admitted, `model != false`) before atomically saving (mode `0600`), and exits `3` (unreachable), `4` (refused), or `1` (other). `ghost use` with no args probes local + non-tagged online owner tailnet machines (3 s timeout) and prompts on a TTY. `ghost use local` removes the key.
- When set, clients never touch local port/token/home; they send no `Authorization` and no `Origin` over system `libcurl` TLS with strict cert verification. All commands, files, and Trash execute on the remote host.

### `ghost` CLI

Defined in [`cli/mod.rs`](packages/daemon/src/cli/mod.rs). Never mutates the ghost home directly (`ghost use` and `ghost setup` edit local `config.json`; `ghost setup` also manages the optional local `ghost-decision.service` under `$XDG_DATA_HOME/ghost/decision/` and `$XDG_CONFIG_HOME/systemd/user/ghost-decision.service`). Verbs cover every daemon operation (`say`, `answer`, `show`, `stop`, `new`, `instructions`, `inbox`, `for-you`, `model`, `decide`, `setup`, `use`, `status`, `help`). `-q` prints primary output only; changes confirm in one sentence ending with a period. `ghost help <topic>` works offline.

## Limits and credentials

- `agy`, `claude`, and `codex` own their own auth and Omarchy usage files.
- `google/gemini-decision-1` key resolution order: `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `~/.config/ghost/gemini-api-key` (`0600`), read-only `~/.pi/agent/auth.json` (plain `google.key` string only; never executes shell commands). Local `llama.cpp` uses optional `LLAMA_API_KEY` / `LLAMA_DECISION_API_KEY`. Secrets never enter logs or API responses.
- Ghost imposes no turn, concurrency (beyond the 3-lane pool), or spend cap.

## Package boundaries

Single Arch package `ghost` (`ghostd`, `ghost`, `ghost-bar`, user unit, docs, desktop entry/icons; zero `nodejs`/`npm`). Removing it preserves all user data.
- `packages/daemon`: `ghostd` + `ghost` CLI.
- `packages/bar` ([README](packages/bar/README.md)): `ghost-bar` (`io.github.ferdousbhai.Ghost`), GTK4 layer-shell + omui; release builds omit `qa`.
- `packages/plugin`: QML bar widget installed under `/usr/share/ghost/omarchy-plugin`.
- `packages/web` ([README](packages/web/README.md)): static `summonghost.com` (not packaged; published via `publish.sh`).
- `packaging/` ([README](packaging/release/README.md)): Arch recipe, `check.sh`, and release scripts.
- Browser automation belongs to `agent-browser` (`owner` session over loopback CDP under one owner-wide `flock`; see `ghost help browser`).

### What answers

Selected by [`answerer.rs`](packages/daemon/src/answerer.rs) and [`quota.rs`](packages/daemon/src/quota.rs) from `model` and `modelOrder` (bare `"cloud"` is rejected):
1. **Automatic default (`model` absent or `"default"`)**: walks `modelOrder` (default `["local", "agy", "claude", "codex"]`).
   - `local`: ready when `omarchy-local-ai` (local or paired tailnet text model) or standalone `llama.cpp` (`LLAMA_BASE_URL`, default `127.0.0.1:9931`, excluding decision-only models) answers.
   - `agy` / `claude` / `codex`: ready when binary exists AND Omarchy usage (`$XDG_STATE_HOME/omarchy/agents/usage/{agy,claude,codex}.json`, general limits < `0.995` ignoring expired `resetsAt`) and live cooldowns are not exhausted.
   - With a decision model + both local and non-exhausted cloud available, routing classifies personal/confidential turns to `local` (never overflowing busy `local` to cloud) and coding/reasoning/general turns to cloud in `modelOrder`.
   - Pre-output live quota errors record a cooldown, spawn detached `omarchy agent usage update --limits-only <agent>`, and fail over to the next runtime. Switching to a CLI without an existing session prepends a bounded `<prior-conversation>` slice from `.conversation.jsonl`.
2. **Local pinned (`"local"`, `"local/<recipe>"`, `"llama.cpp/<id>"`)**: strictly local; never falls back to cloud.
3. **CLI pinned (`"agy"`, `"claude"`, `"codex"`, or `<runtime>/<id>` / `<agy-id>`)**: strictly that runtime; never falls back.

Runtime adapters:
- **Local (`local_turn.rs`, `omarchy_engine.rs`)**: OpenAI-compatible SSE (`POST /chat/completions`, supports `reasoning_content` and `<think>`); holds `omarchy-local-ai` models during passes; replays `.conversation.jsonl` (images as base64 `image_url`, reasoning stripped for KV cache) with user-boundary sliding window (emitting a `notice` when overflow trims earlier context). Exposes 5 tools: `bash` (head 40 + tail 80 lines / 12 KiB inline cap, full spill to `0600` temp file, `<output>` wrapped), `read_file` (default 200 lines / 12 KiB, explicit range 400 lines / 24 KiB, feeds Sources), `edit_file` (atomic unique replacement, feeds Document changes), `write_file` (atomic write/append, feeds Document changes), `ask_question`.
- **`agy` ACP (`agy_turn.rs`)**: persistent `agy acp --disable-telemetry --add-dir <Documents>` with a continuous stdout reader thread (ACP v1, `auto` mode, auto-allows `request_permission` even while idle, `elicitation/create` -> `ask_question`, native `image` blocks, `plan` -> `update_steps`, `notice`/`compaction_update`/background-task re-updates -> `notice`, `usage_update` step boundaries, unsolicited post-`end_turn` wakeups logged as follow-up replies on that lane, re-resumes session if `instructions.md` changes, tracks tier/context/usage).
- **Claude Code (`claude_turn.rs`, `$GHOST_CLAUDE`)**: persistent `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --replay-user-messages --permission-prompt-tool stdio --system-prompt-snapshot off --append-system-prompt <persona> [--add-dir <Documents>] [--resume <id>] [--model <id>]` with a continuous stdout reader thread. Native base64 Anthropic `image` blocks, `AskUserQuestion` + `ExitPlanMode` via `can_use_tool`, `message_stop` step boundaries, `system` `task_started`/`task_progress`/`task_notification`/`compact_boundary` -> `notice`/`ToolUpdate`, unsolicited post-`result` wakeups and permissions handled while idle without colliding with subsequent turns, `rate_limit_event` detection, `interrupt` + 5 s watchdog.
- **Codex CLI (`codex_turn.rs`, `$GHOST_CODEX`)**: persistent `codex app-server --stdio` with a continuous stdout reader thread (`experimentalApi: true`, `approvalPolicy: "never"`, `sandbox: "danger-full-access"`, `developerInstructions`). Native `localImage` inputs, `turn/plan/updated` -> `update_steps`, `agentMessage` completion step boundaries, `contextCompaction`/`thread/compacted`/`process/exited`/`model/rerouted` -> `notice`, unsolicited post-`turn/completed` wakeups and approvals handled while idle, all 3 question paths (`requestUserInput`, `mcpServer/elicitation/request`, async `agentMessage.questions` via `turn/steer` / continuation `turn/start`), `turn/interrupt` + 5 s watchdog.

### Decision model

Pure-Rust classifier ([`decision_client.rs`](packages/daemon/src/decision_client.rs) over `libcurl`) answering typed `choice`/`bool`/`score` questions with calibrated probabilities and zero prose. Configured independently via `decisionModel`:
1. **`google/gemini-decision-1`**: `https://generativelanguage.googleapis.com/v1beta/decisions` (`GOOGLE_DECISIONS_BASE_URL` in tests), up to 12 concurrent keep-alive requests, 2 retries on 429/5xx. Sends item payloads to Google; never used as silent fallback.
2. **`llama.cpp/<model>`**: probes `LLAMA_DECISION_BASE_URL` -> `LLAMA_BASE_URL` -> both `127.0.0.1:9932` and `127.0.0.1:9931`. Requires `"decisions"` in `/v1/models` `output_modalities`, posts to `/v1/systemone` (supports multimodal `images`). Runs sequentially over keep-alive to preserve prompt cache. Chat models never qualify. `ghost setup` (local default) downloads SHA-256-verified `ferdous/ghost-decision-0.8b-GGUF` (`774 MiB`, Apache-2.0) and a prebuilt CPU `llama-server` into `$XDG_DATA_HOME/ghost/decision/` and runs it as `ghost-decision.service` on `127.0.0.1:9932` (reversible via `ghost setup --remove-decision`).
3. **Automatic local (absent or `"local"`)**: live-probes local `llama.cpp` endpoints (600 ms timeout, 5 s cache); returns `409 no_decision_model` if none reachable.

## Lifecycle invariants

- One daemon process owns the conversation, running up to 3 concurrent execution lanes (and queueing follow-ups per busy lane).
- A follow-up queues on its lane until the pass ends, whatever answers. The owner may steer a queued one into the running pass (`POST /api/conversation/steer`, [`turn.rs`](packages/daemon/src/turn.rs) `Steer`), and it goes as that harness's own client sends one mid-turn: `claude` is written it on stdin (`priority: "next"`; a `/command` is never handed over) and takes it at its next tool boundary (or as a turn of its own right after, which the pass waits for), `codex` is steered it (`turn/steer`), and `agy` is sent it as a second `session/prompt`, which ends the first and carries the turn on. Each goes under an id of its own, which says when it is taken: Claude's echo or `command_lifecycle` `started` of its `uuid`, Codex's `userMessage` item with its `clientUserMessageId`, agy's answer to the prompt before it. Steered, it shows in `steering` (`queue` events carry `steering` when any is); taken, it leaves `followUp`, the stream says `queue` then `owner_message`, and the log splits the pass there (`assistant`, `user` `origin: "follow_up"`, `assistant`). `local` takes none (`409 cannot_steer`). One the harness refuses or gives up unread (Claude's `cancelled`, `discarded`, `refused`) stays queued and runs after the pass; a `claude`/`codex` process left holding one it never took is retired, so only Ghost's next pass answers it.
- Control files are capped at 1 MiB, strictly validated (unknown config keys refused), and atomically replaced by rename (daemon-owned state stores `for-you.json` and `inbox.json` use compact atomic JSON without the 1 MiB control-file ceiling); symlinks are followed except for the bearer token file.
- Process teardown tracks exact spawned PIDs/process groups (closes inherited pipes, kills surviving group members on cancel, leaves normal detached background jobs alone; never kills by pattern).
- Logs redact secrets/private payloads and emit JSON fields in journal `MESSAGE`.
- Package install requires no owner setup; removal preserves ghost home, XDG config/state, and Documents.
- Destructive actions are reversible by default (Trash, Undo, disable).
- Self-restart is always a transient systemd unit handoff (`docs/self-maintenance.md#restarting-yourself`), never in-process.
