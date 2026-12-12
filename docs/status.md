# Status

Current architecture (pivoted 2026-12-11) and verification boundary. Contracts live in [CONTRACTS.md](../CONTRACTS.md); release history lives in git tags.

**No release and no web publish without the owner's go.**

## Direction

- **Core moat**: pure-Rust decision engine (`decision_client.rs` over `libcurl`, zero Node.js) running local `llama.cpp` `/v1/systemone` models (port `9932` / `LLAMA_DECISION_BASE_URL`, multimodal `images`) or `google/gemini-decision-1` (`v1beta/decisions`), with no chat-model fallback. Powers `ghost decide`, `POST /api/decide`, and the **For you** bar badge, grouped card, 1-click reversible actions, and Undo ledger (`for_you.rs`, `sources_poll.rs`).
- **Quota-aware multi-runtime turns**: pure-Rust 5-tool local agent (`local_turn.rs`, `omarchy_engine.rs`) + Omarchy-installed `agy` ACP, Claude Code `stream-json`, and Codex `app-server` in configurable `modelOrder` (`local -> agy -> claude -> codex`), skipping exhausted Omarchy quotas (`quota.rs`), failing over live, and partitioning the single conversation into up to 3 concurrent execution lanes (`lanes.rs`). Removed machinery (Node.js provider bridge, OAuth/login UX, custom handoffs, `session_stop` hooks, `ghost-job-*` workers) stays removed.
- **Remote reach**: static `summonghost.com` (`packages/web`), RFC 8291/8292 Web Push (`push.rs`), and Tailscale multi-machine (`ghost use`, `remote.rs`).
- **Next milestone**: benchmark/fine-tune a ~1B local Apache 2.0 decision GGUF (`labqoat/qev-0.8b` via CPU `llama-server` `/v1/systemone`, ~1 GiB RAM) alongside cloud `google/gemini-decision-1`, plus a shared local chat model + LoRA for the 5-tool agent.

## Proven on real data

- **Multi-runtime + Omarchy quota canary (2026-12-12)**: verified `ghostd` + `ghost` against real `agy`, `claude` (`stream-json`), and `codex` (`app-server`), live quota reading + `ghost model order` + `state.json`, real tool calls with Sources cards, cross-runtime `<prior-conversation>` handoff, session persistence, and dynamic `## Decision model` prompt injection.
- **`agy` ACP + `google/gemini-decision-1` + For you calibration (2026-12-11)**: verified real `agy acp` session create/resume, `read_file` over `Documents/Notes`, model switching, token accounting, and live For you calibration ($0.0025 / 32 items) separating promos from bank/2FA/invoice/human mail plus end-to-end `done`/`act`/`undo`.
- **Tailscale CLI**: `ghost` CLI verified across physical machines over Tailscale Serve (2026-11-30).

## Unproven

- **Daily review (`ghost-review.timer`, `ghost help review`)**: not yet run end-to-end on the current `agy` + `ghost for-you` + `ghost decide --batch` stack.
- **Local ~1B GGUF decision server**: `/v1/systemone` path (including multimodal `images` and port `9932`) is verified on mock servers only, not live GGUF hardware.
- **Long-running watchers/pollers**: hot-reload and dedupe pass tests and short canaries; multi-day stability still to observe.
- **Live desktop compositor**: Broadway QA (11 scenarios) and plugin tests pass; live dictation, focus-loss hide, completion edge glow, widget For you actions/Undo drawer, and failure notifications are untested on a real desktop.
- **Remote `ghost-bar`**: tested on stand-ins only.
- **Phone page (`packages/web`)**: last published at `0.22.0` (Sources, For you drawer, cloud composer label, lanes, Steer on a queued message); none of it is checked on a real phone yet. Remaining items in [packages/web/README.md](../packages/web/README.md#not-yet-verified).
- **Upstream Arch recipe**: `omacom/omarchy-pkgs`'s `pkgbuilds/ghost/PKGBUILD` needs to drop `pi-coding-agent`/`nodejs`/`npm` and add `optdepends` matching `packaging/omarchy/pkgbuilds/ghost/PKGBUILD.in`.

## Compatibility and packaging notes

- **Pre-1.0**: config keys, log shapes, and home layout may break without migration; fix live installs by hand with `ghostd` stopped. Exception: upstream `pkgbuilds/ghost` keeps `replaces`/`conflicts` on `ghost-runtime` for clean upgrades from `0.11.9`.
- **Omarchy feed**: `sync-upstream` polls GitHub tags every 6 h, updates only `pkgver` and checksums, and promotes `edge -> rc -> stable`. Ahead of sync, the release `install.sh` (pinned in [getting-started.md](getting-started.md#1-install-the-package)) builds `ghost-recipe.tar.gz`.
- **Open issue**: #54 (Omarchy `Install > AI` entry with reversible lifecycle).
- **Note**: `products.json` mirrors `ferdousbhai.com/content/products.json`.
