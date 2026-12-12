# Status: resumed on 2026-11-24

Ghost targets one always-on local daemon per machine over the owner's local-first
data (`wacli`, `tgcli`, `sigcli`, `icloud`, `cloudmail`, `hey`, `gwscli`, `gh`,
`Reminders`, `Notes`), doubling down on what neither Google Personal Intelligence
nor a standalone coding CLI covers. Current direction (pivoted 2026-12-11):

- **Core moat — pure-Rust decision engine & For you hub:** `decision_client.rs`
  runs directly in Rust over `libcurl` (zero `nodejs` / `npm` runtime
  dependency), supporting native local `llama.cpp` ~1B decision models
  (`/v1/systemone` with multimodal `images` support on `LLAMA_DECISION_BASE_URL`
  / default port `9932` alongside chat `LLAMA_BASE_URL` / `9931`) and direct
  Google `google/gemini-decision-1` (`v1beta/decisions`) with no chat-model
  fallback, powering `ghost decide`, `POST /api/decide`, and the **For you**
  bar badge + grouped card + 1-click reversible actions + Undo ledger
  (`for_you.rs`, `sources_poll.rs`).
- **Quota-aware multi-runtime overlay (`local → agy → claude → codex`):**
  `ghost-bar`, `ghost say`, and `summonghost.com` run conversational turns
  across a pure-Rust local five-tool agent (`local_turn.rs` +
  `omarchy_engine.rs`: `bash`, `read_file`, `edit_file`, `write_file`,
  `ask_question` over `omarchy-local-ai` or standalone `llama.cpp`) and
  Omarchy's installed agent CLIs over their official stdio protocols — **`agy`**
  ACP (`agy_turn.rs`, `.agy-session`), **Claude Code** `stream-json`
  (`claude_turn.rs`, `.claude-session`), and **Codex CLI** `app-server`
  (`codex_turn.rs`, `.codex-session`) — all sharing native image attachments,
  live thoughts, normalized tool cards, Sources/Documents tracking, and live
  mid-turn owner elicitations (`ask_question` / `AskUserQuestion` /
  `requestUserInput`). Automatic default walks configurable `modelOrder`
  (default `local → agy → claude → codex`), reads Omarchy's token quota files
  (`quota.rs`), skips exhausted runtimes, fails over live on pre-output quota
  rejections, and carries `<prior-conversation>` context across switches.
  `ghost model …` pins any runtime/model, `ghost model order …` and the widget
  card reorder priority, and `render_persona` injects a dynamic
  `## Decision model` section telling the agent whether `ghost decide` is live.
  Ghost never bundles any CLI, and its Node.js provider bridge
  (`packages/provider`), OAuth/login UX, custom handoffs, `session_stop` hooks,
  and custom `ghost-job-*` worker orchestration stay removed.
- **Remote & phone reach kept:** `packages/web` (`summonghost.com`), Web Push
  alerts (`push.rs`), and Tailscale multi-machine support (`ghost use`,
  `remote.rs`, `ghosts.rs`) remain first-class.
- **Optional daily review:** `ghost-review.timer` remains opt-in (disabled by
  default), running a concise `agy`-backed review using `ghost for-you` and
  `ghost decide --batch`.
- **Next milestone (local 1B decision + shared Inkling 2 Mini chat):** evaluate
  and fine-tune a public Apache 2.0 ~1B local decision GGUF (`labqoat/qev-0.8b`
  on CPU via `llama-server` `/v1/systemone`, ~1 GiB RAM) alongside cloud
  `google/gemini-decision-1`, and pair a shared local Inkling 2 Mini +
  `ghost-agent` LoRA with the five-tool local agent.
- **No release, and no publish of the page, without the owner's go.**

What is built is in [`CONTRACTS.md`](../CONTRACTS.md); how it got there is in
Git history.

## Proven on real data

- **Live multi-runtime (`agy` + `claude` + `codex`) & Omarchy quota canary (2026-12-12):**
  verified `ghostd` + `ghost` end-to-end against real `/usr/bin/agy`,
  `/usr/bin/claude` (`stream-json`), and `/usr/bin/codex` (`app-server`) with
  real Omarchy usage state (`local → agy (57%) → claude (90%, Max 20x) → codex (100%, Free)`),
  live `ghost model order` reordering/reset and `state.json` publishing,
  real `Bash` / `commandExecution` tool execution with Sources cards,
  cross-runtime `<prior-conversation>` handoff from Claude to Codex,
  `.claude-session` / `.codex-session` persistence, and dynamic
  `## Decision model` prompt awareness (`None configured` and
  `google/gemini-decision-1`).
- **Live `agy` ACP + `google/gemini-decision-1` scratch canary (2026-12-11):**
  verified release `ghostd` + `ghost` end-to-end against real `/usr/bin/agy`
  (`agy models`, `agy acp` session create/resume, `read_file` over `Documents/Notes`
  + source cards, `session/set_model` to `gemini-4-hydrogen-low` reporting
  `Google AI Ultra, 1M context`, and token/cache usage accounting) and real
  `google/gemini-decision-1` (`ghost decide` single/batch + `ghost for-you --refresh`).
- **For you + `google/gemini-decision-1` calibration & actions (2026-12-11):**
  live scratch-daemon canary on `alarm` against real owner Reminders, Notes,
  Gmail (`openUrl`), GitHub notifications, and WhatsApp/mail items ($0.0025 for
  32 items): undated backlog reminders excluded from ambient feed, repeated CI
  failure rows collapsed (`+N older`), orthogonal `auto_clear` + `safety_risk`
  cleanly separated promos (`0.96–0.98`) from bank/QRIS/2FA/invoice/human items
  (`0.01–0.24`, risk `0.75–0.99`), and `done`/`act`/`undo` verified end to end.

## Unproven

- **Daily review (`ghost help review`, `ghost-review.timer`):** not yet run end
  to end on the new `agy` backend with `ghost for-you` + `ghost decide --batch`.
- **Local `llama serve` ~1B GGUF decision model:** `decision_client.rs`'s
  `/v1/systemone` path (including multimodal `images` and dedicated port `9932`
  discovery) is verified on mock servers in Rust unit tests, not yet
  benchmarked against a live local `llama-server` ~1B GGUF (`qev-0.8b` /
  fine-tuned `ghost-decision`) on `alarm`.
- **Long-running `events` watchers & live `sources` pollers:** hot-reload and
  dedupe are verified in unit tests and short scratch canaries; multi-day
  stability under live `ghostd` still to be watched after cutover.
- **Bar and widget on a real desktop:** 11 broadway GTK4 QA scenarios pass on
  the `agy` stand-in, and plugin QML contracts pass unit tests; live desktop
  dictation, window-focus hide, completion edge ring, widget card For you
  actions/Undo drawer, and desktop failure notifications are unverified on a
  live compositor.
- **Bar against a ghost on a second physical machine:** `ghost` CLI is proven
  over Tailscale Serve (2026-11-30); `ghost-bar` remote prompt, no-agent offer,
  and dictation remain tested on stand-ins only.
- **Phone page (`packages/web`):** last published with `0.15.3`; current
  changes (source cards, cloud composer label, etc.) remain unpublished until
  the owner gives the go; unverified items live in
  [its README](../packages/web/README.md#not-yet-verified).
- **Next Arch release packaging note:** `omacom/omarchy-pkgs`'s
  `pkgbuilds/ghost/PKGBUILD` will drop `pi-coding-agent`/`nodejs`/`npm` and add
  `optdepends=('antigravity-cli: ...')` (matching
  `packaging/omarchy/pkgbuilds/ghost/PKGBUILD.in`).

## Releases

Omarchy's `sync-upstream` follows GitHub tags every six hours, rewrites only
`pkgver` and checksums in `pkgbuilds/ghost`, and promotes through `edge` →
`rc` → `stable`. Ahead of that sync, a release's `install.sh` (checked against
its SHA-256 in [getting-started.md](getting-started.md#1-install-the-package))
installs from the repo or builds `ghost-recipe.tar.gz`. The page is published
separately by `packages/web/publish.sh` on the owner's go. `products.json`
matches ferdousbhai.com's `content/products.json` (checked 2026-12-09).

- **0.20.0 (2026-12-11):** pure-Rust decision engine (`google/gemini-decision-1`
  over HTTP/1.1 keep-alive with 12x batch concurrency, plus native local
  `llama.cpp` `/v1/systemone` on `LLAMA_DECISION_BASE_URL`/port `9932` with
  multimodal `images` and no chat-model fallback), **For you** bar badge +
  grouped triage card + 1-click reversible actions + Undo ledger, official
  `agy acp` persistent overlay (with full 15-tool UI and native ACP
  `ask_question`), token-efficient pure-Rust local five-tool agent
  (`omarchy-local-ai` / `llama.cpp`), zero Node.js/`npm`/`pi-coding-agent`
  runtime dependency, and deterministic watcher shutdown. Page not published.
- **0.19.1 (2026-12-10):** `omui` 0.7.1 (QA runner prints crash backtraces and
  uses omui's own `dev/qa.sh`), updated RustCrypto crates for push alerts,
  signed Arch roots in native package CI, empty owner-only `GHOST_SOURCES` per
  pass, and `-T` widget symlink in `omarchy-install-ai-ghost`.
- **0.19.0 (2026-12-09):** background workers (`ghost-job-*`, coding agents in
  auto mode, shown in widget, capsule, and `ghost status`); daily review checks
  CI runs, open PRs/issues, and local checkouts and hands fixes to workers on a
  new branch (never pushed); failed turns reported as "Your ghost is stuck";
  prompt says "Chat with your ghost" and capsule says "Stopped" (fading after
  4 s) or "Stuck". Page not published.
- **0.18.0 (2026-12-06):** `ghost help setup` offered at first meeting (secrets
  typed in Omarchy's floating terminal); one tool per provider (`gwscli` for
  Google, `hey` with `hey watch` for HEY, single `icloud` CLI for all of
  iCloud, Cloudmail for owner domains, separate skills for `wacli`/`tgcli`/`sigcli`);
  generic JSON source cards; `notes:a.md` links; hot-reloaded `events` config
  without restart; plain-word status lines; hiding prompt hints once typing
  starts; GitHub in daily review. Page not published.
- **0.17.0 (2026-12-05):** optional daily review (`ghost help review`,
  `ghost-review.timer`, disabled by default) and GitHub routing via `gh`.
- **0.16.0 (2026-12-05):** source cards under answers (with `<app> open <id>`
  in the bar, fold for other items, and page rendering, unpublished); idle
  handoffs on cloud models while provider cache is warm (3 min idle, ≥20,000
  tokens); usage totals in `ghost status`.
- **0.15.0–0.15.5 (2026-12-01 to 2026-12-04):** switched all turns to `pi` with
  Ghost's bare `bash` and `question` tools and dropped Ghost's own
  `llama-server` (too slow on M1 Max); added opt-in cloud models
  (`ghost model cloud`, `list`, `login`, `<provider>/<model>`), `instructions.md`,
  `Notes`-only state with `ghost handoff`, inbox watchers, document-change
  diffs, Omarchy bar widget (`packages/plugin`) with completion glow and model
  picker, pill bar shrinking to a capsule while working, `Ctrl+Shift+C`,
  number keys for options, and `ghost help style`. Page last published with
  `0.15.3`. Note: `0.15.0` added the `pi-coding-agent` dependency in
  `omacom/omarchy-pkgs` (#4252); once Omarchy's recipe calls
  `packaging/check.sh` in `check()`, `packaging/arch/test-check-dependencies.sh`
  can be removed.
- **0.14.2–0.14.4 (2026-11-28 to 2026-11-30):** moved client TLS to system
  `libcurl` enforced by `packaging/release/check-links.sh` (fixing OpenSSL ring
  mismatch) and fixed remote HTTP/2 crash (`0.14.4`, omarchy-pkgs #4129).

## Compatibility

Until 1.0 nothing is kept for an earlier version: not its config keys, its
log records or parts, nor its home layout. A machine upgraded across a break is
set right by hand (for example, `mv sessions/<id> conversation` with `ghostd`
stopped). The one exception is Omarchy's copy of the recipe, which keeps
`replaces` and `conflicts` on `ghost-runtime` (dropped from this tree in
0.15.0) so `omarchy update` upgrades cleanly from 0.11.9.

## Open issues worth keeping

- #54: expose packaged Ghost under Omarchy Install > AI with a reversible
  lifecycle.
