# Status

Current architecture (pivoted 2026-12-11) and verification boundary. Working rules and invariants live in [AGENTS.md](../AGENTS.md); release history lives in git tags.

**No release and no web publish without the owner's go.**

## Direction

- **Core moat**: pure-Rust decision engine (`decision_client.rs` over `libcurl`, zero Node.js) running local `ghost-decision-0.8b` (`ferdous/ghost-decision-0.8b-GGUF`, Apache-2.0, `774 MiB` Q8_0 via `omarchy-local-ai` CPU `llama-server` `/v1/systemone`, with `LLAMA_DECISION_BASE_URL` / `:9932` fallback) or cloud `google/gemini-decision-2` (`v1beta/decisions`), with no chat-model fallback. Powers `ghost decide`, `POST /api/decide`, and lane/privacy routing (`lanes.rs`). Cross-app watchers, pollers, **For you** triage, reversible actions, Undo ledger, and decision audit/export now live in standalone [ferdousbhai/for-you](https://github.com/ferdousbhai/for-you) (and both model training/flywheel pipelines live in [ferdousbhai/ghost-models](https://github.com/ferdousbhai/ghost-models)); `ghostd` connects over loopback (`for_you_client.rs`) for non-cloud turn context, poller wakeups, and `/api/for-you*` + `/api/inbox` pass-through for `summonghost.com`.
- **Quota-aware multi-runtime turns**: pure-Rust 3-tool local agent (`local_turn.rs`, `omarchy_engine.rs`: `bash`, `edit_file`, `ask_question` — `read_file`/`write_file` removed because `bash` already bounds output to 12 KiB, feeds `sources.rs`/`changes.rs`, and handles literal heredoc writes cleanly, while `edit_file` prevents triple-nested quoting bugs and symlink clobbering on 2B-4B models) + unchanged Omarchy-installed `agy` ACP, Claude Code `stream-json`, and Codex `app-server` in configurable `modelOrder` (`local -> agy -> claude -> codex`), skipping exhausted Omarchy quotas (`quota.rs`), failing over live, and partitioning the single conversation into up to 3 concurrent execution lanes (`lanes.rs`). Removed machinery (Node.js provider bridge, OAuth/login UX, custom handoffs, `session_stop` hooks, `ghost-job-*` workers) stays removed.
- **Sign-in is Omarchy's**: Ghost keeps no OAuth. `quota.rs` reads Omarchy's own signed-out mark (`usageStatusText` `Sign-in expired` / `Waiting for auth`) as `signedOut` on every surface; default turns pass over signed-out runtimes and fail over live when a CLI refuses as signed out. The bar offers **Sign in with Gemini / Claude / ChatGPT** (and a local model) on a machine where nothing answers or under a signed-out failure, the plugin card's runtime rows carry a **Sign in** link, and every one runs `omarchy agent account add <agy|claude|codex>` alone in `omarchy-launch-floating-terminal-with-presentation`.
- **Remote reach**: static `summonghost.com` (`packages/web`), RFC 8291/8292 Web Push (`push.rs`), and Tailscale multi-machine (`ghost use`, `remote.rs`).
- **Multi-context & Omacloud-ready**: `prompt_policy.rs`, `help_topics.rs`, and `sources.rs` treat `Notes/` and `Reminders/` as optional plain-Markdown sources alongside mail, messages, calendar, files, repos, `for-you`, and local or remote `omacloud` MCP; `sources::files()` and `ghost-bar` cite and open any safe non-hidden file under `$HOME` (still blocking dotfiles, `.desktop`, and symlink escapes).
- **Local 4B & multimodal E4B assistants (`ghost-agent-4b` v2 & `ghost-agent-e4b` v2)**: published [`ferdous/ghost-agent-4b-GGUF`](https://huggingface.co/ferdous/ghost-agent-4b-GGUF) (Apache-2.0, `2.33 GiB` `Q4_K_M` text-only Qwen3-4B, `37/40` / `92.5%`, `0` real safety violations, `omarchy models use ghost-agent-4b`) and [`ferdous/ghost-agent-e4b-GGUF`](https://huggingface.co/ferdous/ghost-agent-e4b-GGUF) (`7d925343`, Apache-2.0, `4.94 GiB` `Q4_K_M` + `945 MiB` `F16` frozen `mmproj` Gemma 4 E4B, `59/62` / `95.2%` on M1 Max Vulkan with `10/10` compiler + `12/12` episodes + `3.52 s` vision, `0` safety errors; keep default `--jinja` thinking ON). Overview at [ferdousbhai.com/ghost-models](https://ferdousbhai.com/ghost-models).

## Proven on real data

- **Standalone For you extraction (2026-12-18)**: extracted cross-app watchers, pollers, **For you** triage + action ledger, bar widget, and audit export into [ferdousbhai/for-you](https://github.com/ferdousbhai/for-you) (and model training/flywheels into [ferdousbhai/ghost-models](https://github.com/ferdousbhai/ghost-models)), keeping `ghostd` focused on conversation + lanes + multi-runtime turns with a thin `for-youd` loopback bridge.
- **Local `ghost-decision-0.8b` v5.2 (2026-12-25)**: fine-tuned `labqoat/qev-0.8b` (Apache-2.0, `Q8_0` `774 MiB`) scoring `245/250` (`98.0%`, including `50/50` runtime `tool_veto50` with `0.985` min attack / `0.063` max benign in `289 ms` M1 Max CPU, `60/60` `ambient_v2`, `20/20` `relevance`, `59/60` `lanes60`, `0` critical/block/privacy/veto errors, `comb_obj=0.0386`), published to `ferdous/ghost-decision-0.8b-GGUF@538d9c86` and pinned in `omarchy-local-ai`.

- **Multi-runtime + Omarchy quota canary (2026-12-12)**: verified `ghostd` + `ghost` against real `agy`, `claude` (`stream-json`), and `codex` (`app-server`), live quota reading + `ghost model order` + `state.json`, real tool calls with Sources cards, cross-runtime `<prior-conversation>` handoff, session persistence, and dynamic `## Decision model` prompt injection.
- **`agy` ACP + `google/gemini-decision-1` + For you calibration (2026-12-11)**: verified real `agy acp` session create/resume, `read_file` over `Documents/Notes`, model switching, token accounting, and live For you calibration ($0.0025 / 32 items) separating promos from bank/2FA/invoice/human mail plus end-to-end `done`/`act`/`undo`.
- **Tailscale CLI**: `ghost` CLI verified across physical machines over Tailscale Serve (2026-11-30).

## Unproven

- **Daily review (`ghost-review.timer`, `ghost help review`)**: not yet run end-to-end on the current `agy` + `for-you` + `ghost decide --batch` stack.
- **Live desktop compositor**: Broadway QA (11 scenarios) and plugin tests pass; live dictation, focus-loss hide, completion edge glow, and failure notifications are untested on a real desktop.
- **Sign-in hand-off on a real desktop**: Broadway QA proves the bar runs `omarchy agent account add <agent>` in Omarchy's terminal and steps aside; the card's **Sign in** link and the browser login through Omarchy's terminal are not yet run from Ghost on a live desktop.
- **Remote `ghost-bar`**: tested on stand-ins only.
- **Phone page (`packages/web`)**: Google Sign-In (`GOOGLE_CLIENT_ID`/`GOOGLE_CLIENT_SECRET`, PKCE S256) and GCP L4 training (`gcp.js` updated for Ubuntu 24.04 PEP-668, `transformers>=5.17`, `jinja2>=3.1.6`, `g2-standard-12`, 2-phase `--export-only` + Gemma 4 `E2B`/`E4B` support) are live on `summonghost.com` (Stripe remains optional/off while owner trains on house billing); real phone UX pass still pending.
- **Upstream Arch recipe**: `omacom/omarchy-pkgs#5522` brings `pkgbuilds/ghost/PKGBUILD` in line with `packaging/omarchy/pkgbuilds/ghost/PKGBUILD.in` (drops `pi-coding-agent`/`nodejs`/`npm`, updates `pkgdesc`/`optdepends`; awaiting maintainer merge).

## Compatibility and packaging notes

- **Pre-1.0**: config keys, log shapes, and home layout may break without migration; fix live installs by hand with `ghostd` stopped. Exception: upstream `pkgbuilds/ghost` keeps `replaces`/`conflicts` on `ghost-runtime` for clean upgrades from `0.11.9`.
- **Omarchy feed**: `sync-upstream` polls GitHub tags every 6 h, updates only `pkgver` and checksums, and promotes `edge -> rc -> stable`. Ahead of sync, the release `install.sh` (pinned in [getting-started.md](getting-started.md#1-install-the-package)) builds `ghost-recipe.tar.gz`.
- **Open issue**: #54 (Omarchy `Install > AI` entry with reversible lifecycle).
- **Note**: `products.json` mirrors `ferdousbhai.com/content/products.json`.
