# ghost

**No release and no web publish without the owner's go. Read [docs/status.md](docs/status.md) before starting.**

Native Rust daemon (`ghostd`), CLI (`ghost`), GTK4 layer-shell bar (`ghost-bar`), Omarchy QML bar plugin (`packages/plugin`), and static phone web client (`packages/web`) for a single owner on their own machine.

## Codebase index

| Path | Owns |
|---|---|
| `packages/daemon/src/server.rs`, `http.rs`, `token.rs`, `remote.rs` | Authenticated loopback HTTP/SSE server, bearer token, Tailscale Serve identity + CORS |
| `packages/daemon/src/conversation_host.rs`, `conversation_log.rs`, `lanes.rs`, `sidecars.rs` | Unified append-only log, parallel execution lanes (max 3 concurrent / 12 routable), read marks, Trash reset |
| `packages/daemon/src/answerer.rs`, `quota.rs`, `turn.rs`, `prompt_policy.rs`, `persona.rs` | Quota-aware frontier-first multi-runtime dispatch (`agy -> claude -> codex -> local`), system prompt + size budget test |
| `packages/daemon/src/local_turn.rs`, `tool_guard.rs`, `omarchy_engine.rs`, `agy_turn.rs`, `claude_turn.rs`, `codex_turn.rs` | Pure-Rust 3-tool local agent (`bash`, `edit_file`, `ask_question`; `read_file`/`write_file` dropped to cut ~240 schema tokens/turn and small-model routing friction while keeping atomic unique-match edits) behind deterministic static provenance, dry-run `plan_hash`/`STALE_PLAN` confirmation, and loopback-only `ghost-decision-0.8b` injection veto (`tool_guard.rs`), plus unchanged stdio adapters for `agy` ACP, Claude `stream-json`, Codex `app-server` |
| `packages/daemon/src/decision.rs`, `decision_client.rs`, `for_you_client.rs` | Pure-Rust decision engine (`libcurl`) for privacy-split `local`/`cloud` routing + `ghost decide model`/`audit`, and loopback bridge to standalone `for-youd` (`ferdousbhai/for-you`) for poller wakeups + `/api/for-you*` proxy |
| `packages/daemon/src/sources.rs`, `changes.rs`, `push.rs`, `ghosts.rs` | `GHOST_SOURCES` cards, Markdown change diffs, RFC 8291/8292 Web Push, tailnet discovery |
| `packages/daemon/src/cli/`, `help_topics.rs`, `world.rs`, `learn.rs`, `learn_decision.rs` | `ghost` CLI, prompt-visible `ghost help <topic>` recipes, local SWM (`ghost world`), symbolic feedback miner (`ghost instructions learn`), and `ghost-decision-0.8b` `--lora` consolidation + rollback (`ghost learn`) |
| `packages/bar/src/` | `ghost-bar` GTK4/omui client + `packages/bar/dev/qa.sh` headless Broadway QA |
| `packages/plugin/` | `Widget.qml`, `Card.qml`, `Glow.qml` (driven solely by `$XDG_RUNTIME_DIR/ghost/state.json` + `ghost` CLI) |
| `packages/web/` | `summonghost.com` client + optional Google-auth Cloudflare Worker (`check.sh` in headless Chromium + Node Worker tests; `publish.sh` via `cf` alone) |

## Non-obvious rules and gotchas

1. **Never touch the live install**: never test against `~/.local/share/ghost`, port `7717`, or the owner's desktop. Use scratch homes and `packages/bar/dev/qa.sh` (private Broadway display). Live deploy/canary steps live in [docs/self-maintenance.md](docs/self-maintenance.md).
2. **Never kill by pattern**: never run `pkill -f` or `pgrep | kill`. Multiple agent sessions share this checkout; kill only exact PIDs captured at spawn.
3. **Never run `git stash`**: shared checkout. Commit directly to `main` (no task PRs unless asked). Clean up any worktrees after use.
4. **Hit every surface**: check daemon API, `ghost` CLI, `ghost-bar`, `packages/plugin`, `packages/web`, and model tools. Update `help_topics.rs` / `prompt_policy.rs` in the same commit. Every byte of `prompt_policy.rs` is paid on every turn; justify any budget-test increase in the commit message.
5. **Security & remote boundary**: `ghostd` binds `127.0.0.1` only and serves no HTML. Every `/api/*` route requires either the `0600` bearer token (refused whenever a web `Origin` is present) or verified Tailscale Serve identity (`remote.apps` allowlist; `[]` blocks web origins). Never scrape credentials or log secrets/private payloads.
6. **Privacy & Documents**: never scan, index, or auto-inject `Notes/`; uninstalling Ghost or running `ghost new --yes` never touches Documents (`ghost new --yes` archives `.conversation.jsonl` to `archive/` before trashing `conversation/`). Privacy-split local/cloud routing requires a **local** decision model (`!cloud`); `local`-routed lane summaries never enter privacy-split `cloud` turns, and `local` lanes never escalate to cloud.
7. **Prefer existing tools & explicit fallbacks**: prefer installed CLIs, `~/.agents/skills`, and Omarchy facilities over new Ghost machinery; never bundle CLIs, never silently fall back to `google/gemini-decision-2`, and pinned local/CLI runtimes never fall back.
8. **Reversibility**: pair every write/delete with a way back (Trash, archive, undo, disable) and a way to inspect it. Delete superseded machinery instead of keeping parallel paths.
9. **Cloudflare CLI**: use `cf` alone (`cf cli search "..."`) for `packages/web` Worker/DNS work; never Wrangler.
10. **Subtractive UI & clean copy**: cut redundant sections, controls, logos, and repeated CTAs across `ghost-bar`, `packages/plugin`, `packages/web`, and docs; drop restating subtitles and defensive hedges.
11. **Web security & visual checks**: preserve strict CSP, `X-Frame-Options`, `Permissions-Policy`, `Referrer-Policy`, `X-Content-Type-Options`, and `Cache-Control` headers across `packages/web/public/_headers` and `packages/web/worker/`; never trust raw `X-Forwarded-Host`/`Proto` on cached or redirect responses; verify headless desktop and mobile renders.
12. **Push, CI, and live lag**: commit straight to `main`, run `.githooks/verify`, push, and watch triggered GitHub Actions workflows green (`gh run watch`); report if locally installed `ghost`/`ghostd`/`ghost-bar` binaries or running `ghostd.service`/`ghost-decision.service` lag `HEAD` without restarting live services.

## Verification

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
bash packages/bar/dev/qa.sh
bash packages/web/check.sh
```

Enable the repo hook once per clone: `git config core.hooksPath .githooks`. Pushing to `main` requires `.githooks/verify` to have passed on that exact clean commit tree (format, clippy, release build, tests, bar QA, web check, packaging checks). Run `.githooks/verify` right after committing so `git push` is instant; never bypass with `--no-verify`. Record any flaky test from `.git/ghost-verify-last.log` before re-running.
