# Status: resumed on 2026-11-24

Ghost targets one assistant per machine that works with the owner's data
through each app's command line rather than replacing those apps' interfaces.
Answers show source cards for the items the ghost looked at
([Sources](../CONTRACTS.md#sources)), while the apps remain the place where
data lives. Current direction:

- Local model first (via Omarchy's engine), with an owner-chosen cloud model
  (`ghost model <provider>/<model>`) on machines that cannot run one; never
  silent fallback. Every turn runs in Ghost's Rust loop and tools over a
  bundled `@earendil-works/pi-ai` provider bridge (`packages/provider`,
  sharing `~/.pi/agent/auth.json` with `pi`), with no `pi-coding-agent`
  dependency.
- Separate decision model (`ghost decide`, `POST /api/decide`, and a Decision
  model picker in the widget card) for fast calibrated `choice`/`bool`/`score`
  classification of mail, messages, and lists — supporting local `llama.cpp`
  (`/v1/systemone` native decision models and `llama-cpp-classify`), Omarchy's
  local engine, direct Google `google/gemini-decision-1` (`v1beta/decisions`),
  and `@earendil-works/pi-ai`'s built-in cloud classifiers — plus a hybrid
  decision-filtered **For you** feed (`ghost for-you`, `/api/for-you`,
  `<for-you>` turn context, consolidated Ghost bar count badge + grouped card
  with Open/tick-reminder/1-click-action/Ask-Ghost/Dismiss and Handled/Undo
  ledger, and phone page) curating inbox arrivals, hot-reloaded periodic
  `"sources"` snapshots (`gh`, `gwscli`, `hey`, `icloud`, `cloudmail`, chats)
  with declarative reversible `actions`/`auto`/`dryRun` shadow mode, due
  Reminders, recent Notes snippets, and sub-agent/worker results.
- Background workers (`ghost-job-*` systemd units) handle tasks longer than a
  minute, running coding agents in auto mode when judgment is needed.
- One continuous conversation (no threads), with handoffs updating the owner's
  `Notes` folder and writing a short handoff note.
- Bottom-of-screen bar (`ghost-bar`) plus Omarchy bar widget; no desktop window.
- No release, and no publish of the page, without the owner's go.

What is built is in [`CONTRACTS.md`](../CONTRACTS.md); how it got there is in
Git history.

## Unproven

- Workers on a real model (`0.19.0`): handing work longer than a minute to a
  background worker (`ghost help background`, chosen on 2026-12-09 over forking
  the conversation). Unproven: whether the model hands work off when it should,
  whether `claude`/`codex`/`agy` auto modes run a brief unattended, and whether
  two Claude workers message each other.
- Daily review (`ghost help review`, `ghost-review.timer`; `0.17.0`, expanded
  in `0.19.0`): tested as text and payload only, never run on a real model
  against the owner's messages, mail, and reminders. Unknown: whether it finds
  what matters, daily cloud cost, whether the `Review` note prevents duplicate
  items, and whether worker fixes are right.
- Onboarding setup and provider tools (`0.18.0`): `ghost help setup` has not
  run on a real model (including installing and signing into tools inside a
  turn). No `gwscli` command has been run signed in (sign-in flow and JSON
  cards unseen), and no `hey` or `icloud` card or watcher (`hey watch`,
  `icloud mail/calendar/reminders watch`) has run on a real turn or under
  `ghostd` (tested on stand-in lines only).
- Handoffs and notes on a real model: note quality over real use, whether the
  remaining quarter of context is room enough to write notes, and the context
  overflow handoff path (scripted model only).
- Watchers and live config reload: `cloudmail watch` ran for under a minute on
  a scratch daemon, and WhatsApp/Telegram items have since landed on the
  owner's machine, but no watcher has been proved long-running under `ghostd`.
  Hot-reloading `events` in `config.json` without restart is tested on
  stand-ins only, not the live install.
- Local model via Omarchy's engine: Omarchy's engine does not yet run on the
  owner's machines (no Apple Silicon support; no supported GPU on the
  ThinkPad), so every machine currently uses a named cloud model
  (`ghost model <provider>/<model>`). The engine integration is proven on a
  stand-in only, and prompts taking more than five minutes to read on a local
  model are untested.
- Bundled `@earendil-works/pi-ai` provider bridge (`packages/provider`):
  interactive OAuth sign-in (`ghost model login`) and real cloud streaming
  against live Anthropic/OpenAI/Google endpoints are not yet verified end to
  end on the live install (tested against a stand-in OpenAI-compatible server
  and local `~/.pi/agent/auth.json` discovery). Note for next release:
  `omacom/omarchy-pkgs`'s `pkgbuilds/ghost/PKGBUILD` needs a PR swapping
  `pi-coding-agent` for `nodejs` in `depends` and adding `npm` to `makedepends`
  (matching `packaging/omarchy/pkgbuilds/ghost/PKGBUILD.in`).
- Decision models and **For you** (`ghost decide`, `ghost for-you`,
  `ghost help decide`, periodic `"sources"` polling + declarative
  `actions`/`auto`/`dryRun`/Undo ledger in `config.json`, direct
  `google/gemini-decision-1`, and local `llama.cpp` `/v1/systemone` /
  `llama-cpp-classify`, plus the Ghost bar badge and grouped For you card):
  `google/gemini-decision-1` live-tested against
  `generativelanguage.googleapis.com/v1beta/decisions` on synthetic items
  (1.06 s / $0.00014 for 4 items × 3 questions), with end-to-end daemon,
  action-runner, CLI, and widget contract checks verified on stand-ins; not yet
  run on real owner mail/messages, a real local `llama serve` GGUF decision
  model (`Julia-1`/`Kev`/`OpenJev`), or the live Omarchy desktop bar.
- Prompt and recipe wording: the Simplified Technical English rewrite of the
  seed, policy sections, handoff prompt, and `self`/`background`/`memory`
  recipes has not been evaluated on a real model.
- Bar and widget on a real desktop: dictation into the bar, switching windows
  putting it away, document-change link click and Enter, capsule click/keyboard
  pass-through, the widget card on screen (including the inbox line), the
  completion edge ring, desktop failure notifications, and retry notices.
- Bar against a ghost on a second physical machine: prompt naming that machine,
  no-model ghost offer, and dictation into it. The `ghost` CLI is proven there
  (2026-11-30, ThinkPad to this machine over Tailscale Serve: `ghost use`,
  `ghost status`, and a streaming turn).
- Phone page (`packages/web`): last published with `0.15.3`; current one-chat
  changes (including source cards and cloud-model composer label) are
  unpublished, with unverified items listed in
  [its README](../packages/web/README.md#not-yet-verified).

## Releases

Omarchy's `sync-upstream` follows GitHub tags every six hours, rewrites only
`pkgver` and checksums in `pkgbuilds/ghost`, and promotes through `edge` →
`rc` → `stable`. Ahead of that sync, a release's `install.sh` (checked against
its SHA-256 in [getting-started.md](getting-started.md#1-install-the-package))
installs from the repo or builds `ghost-recipe.tar.gz`. The page is published
separately by `packages/web/publish.sh` on the owner's go. `products.json`
matches ferdousbhai.com's `content/products.json` (checked 2026-12-09).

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
