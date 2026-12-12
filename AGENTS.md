# ghost

**No release, and no publish of the page, without the owner's go. Read `docs/status.md` before starting anything.**

Local Omarchy-native AI daemon and assistant: one ghost per machine, with an always-on pure-Rust decision engine powering the **For you** bar badge, grouped triage card, 1-click reversible actions, and Undo ledger over local-first data, plus quota-aware multi-runtime conversational backends — a pure-Rust local five-tool agent (`omarchy-local-ai` / `llama.cpp`) and Omarchy's installed `agy` (ACP), `claude` (`stream-json`), and `codex` (`app-server`) CLIs (`ghost-bar`, `ghost` CLI, and `summonghost.com` over Tailscale).

## Authoritative contract

`CONTRACTS.md` defines the ghost-home layout, daemon API, what answers and what runs a pass on it, package boundaries, and lifecycle invariants. Read and update it with every contract change; do not duplicate those contracts here or in code comments. It stays trustworthy only through use: when you find a claim the code contradicts, fixing that drift (doc or code, whichever is wrong) is part of the task at hand, not a follow-up.

## Glossary

| Term | Meaning |
|---|---|
| `owner` | The one person this machine and its ghost belong to; there is no other user role. |
| `ghost` | The machine's one assistant, with no name of its own ("the ghost of dous on alarm"), reached from elsewhere over Tailscale. |
| `ghost home` | `~/.local/share/ghost/` (layout in `CONTRACTS.md`). Contains `instructions.md` (how the ghost writes and shows things, plus the owner's standing instructions) and `conversation/`. |
| `agent` (`local` / `agy` / `claude` / `codex`) | Conversational passes run across a pure-Rust local five-tool agent (`local_turn.rs` + `omarchy_engine.rs`) and Omarchy's installed CLIs: `agy` ACP (`agy_turn.rs`, `.agy-session`), Claude Code `stream-json` (`claude_turn.rs`, `.claude-session`), and Codex `app-server` (`codex_turn.rs`, `.codex-session`). Default walks `modelOrder` (`local → agy → claude → codex`), skipping runtimes exhausted in Omarchy usage state (`quota.rs`) and failing over live on rate limits; `ghost model` pins any runtime/model and `ghost model order` reorders fallback priority. |
| `decision model` | Pure-Rust classifier engine (`decision_client.rs` over `libcurl`) running local native `llama.cpp` decision models (`/v1/systemone`) or `google/gemini-decision-1` (`v1beta/decisions`) for `ghost decide` and ambient **For you** triage. |
| `daemon` (`ghostd`) | The HTTP API that owns the conversation, inbox watchers, source pollers, and **For you** triage. |
| `bar` (`ghost-bar`) | The prompt near the bottom of the screen with the answer above it, a client of `ghostd`. Ghost has no window. |
| `page` | summonghost.com (`packages/web`), the phone client. |
| `conversation` | The one continuous exchange between the owner and the ghost; there are no threads. |
| `turn` / `pass` | A turn is one owner message and all the ghost does in answer to it; a pass is one run of `agy` inside a turn (a follow-up starts another). |
| `follow-up` | Text sent while a turn runs, queued as that turn's next pass. |
| `notes` | The `Notes` folder in the owner's Documents directory, Markdown both owner and ghost read and write: the ghost's only lasting state. Everything else it reaches is a source. |

## Taste

Use the simplest design that makes correct behavior obvious. Follow
`CONTRACTS.md`'s product boundary: use existing CLI/skill behavior,
justify new surfaces, and weigh dependencies by installed size. Delete
superseded machinery rather than preserving parallel implementations.

If a rule here fights the task in front of you, say so loudly and get sign-off before breaking it.

## The three ways to hurt yourself

1. Never test or run canaries against the live install (`~/.local/share/ghost`, port 7717, or the owner's desktop). Use scratch ghost homes, and run bar checks via `packages/bar/dev/qa.sh` (a private broadway display) against a scratch `ghostd`. The canary recipe and how to find, deploy to, restart, and verify the live install (which need not use this checkout: a checkout build alone ships nothing) are in `docs/self-maintenance.md`.
2. Never kill processes by pattern (`pkill -f`, `pgrep | kill`, or matching a PID by name). Several agent sessions share this checkout and carry this path in argv; kill only a PID you captured at spawn.
3. Never run `git stash` in this shared checkout, because it can pop another session's stash; commit or branch instead. If you open a PR worktree/branch, clean it up after merge (`git worktree remove`, delete the branch locally and on origin, `git worktree prune`).

## Hit every surface

The common defect here is a change that works on the path you tested and is missing everywhere else. Before calling work done, walk this list and say which entries applied:

- Check every surface: daemon API, `ghost` CLI, the bar, the summonghost.com page (`packages/web`, rules in its README), and the model's tools. A behavior reachable from one is usually reachable from another.
- Update `CONTRACTS.md` first for anything crossing a package boundary or the wire; consumers follow in the same commit.
- Pair every way in with a way out and a way to see it. Starting over needs Trash; a one-way door is a bug.
- Keep prompt-visible policy accurate in the same commit: the system prompt's policy sections and the `ghost help <topic>` recipes (`help_topics.rs`) are contract text the ghost acts on, so changes to restart, unit naming, or CLI flags must update them. Every sentence in the system prompt is paid for on every turn: state each fact once in the fewest exact words, cross-reference rather than restate, and keep exact ceilings in the budget test in `packages/daemon/src/prompt_policy.rs`.

## Commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
bash packages/bar/dev/qa.sh
bash packages/web/check.sh
```

Verify with the smallest proof: the tests you touched (`cargo test -p ghostd --locked <name>`, or `-p ghost-bar`; the bar's scripted QA is `packages/bar/dev/qa.sh`) plus `clippy` for the packages you changed (`cargo clippy -p ghostd --all-targets --locked -- -D warnings`). Behavior changes ship with a focused test. Raising a size in the prompt budget test must be justified in the commit message.

Run the repo-wide gate only when asked, except on a push to `master`. The `pre-push` hook in `.githooks/` (enabled once per clone with `git config core.hooksPath .githooks`) refuses a `master` push until `.githooks/verify` has passed on that tree (format, lints, release build, tests, bar QA, web checks, and packaging checks; the `Native packages` workflow runs the same tests inside the package build on x86_64 and aarch64). Run `.githooks/verify` after the final commit so the push is instant, and never use `--no-verify` to bypass a red result. An unreproducible gate failure is an open flake investigation (suspects: the timing-sensitive daemon stream-lifecycle tests); record the failing test from `.git/ghost-verify-last.log` before re-running.

The daemon and the bar are Rust, in one cargo workspace at the repository root; `packages/web` is the summonghost.com page, plain files published only on the owner's go (`packages/web/publish.sh`). Work in this repository commits directly to `master`, as the owner instructed; do not open task PRs.

## Cloudflare CLI

Use the `cf` CLI alone for Cloudflare work in this repository (the page's
Worker, its domains and DNS): no Wrangler, as a command, a config file or a
dependency. Find commands with `cf cli search "<what you want to do>"`, then check
`<command> --help`.
