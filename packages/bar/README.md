# `ghost-bar`

Ghost's only desktop window: a single-instance GTK4 layer-shell prompt (`gtk4-layer-shell`, omui) near the bottom of the screen, positioned just above Omarchy's dictation overlay.

## Codebase index

| Path | Owns |
|---|---|
| `src/main.rs` | Single-instance launch (`--prefill`, `--lane`, newer/rebuilt binary replaces running bar) and omui app boot |
| `src/bar.rs` | Two-row composer card, answer panel, attention-first open, parallel lane tabs, capsule mode, history stepping, `ask_question` UI, source cards, remote-ghost picker |
| `src/api.rs` | Daemon discovery (`ghostd::client`, 5 s timeout) and SSE turn streaming |
| `src/md.rs` | Streaming Markdown-to-Pango renderer with in-place tail updates and `file://` diff links |
| `src/dictation.rs` | Cached `hyprctl binds -j` lookup for Omarchy's dictation shortcut |
| `src/style.css` | Bar-only CSS built on omui `@om_*` tokens |
| `dev/qa.sh`, `dev/stand-in.sh`, `dev/qa/*.jsonl` | Headless Broadway QA suite via pinned `omui/dev/qa.sh` |

## Behavior and gotchas

- **Stateless client**: reads the daemon transcript on summon and turn completion so terminal and phone turns stay in sync. It displays rendered Markdown answers, the active tool status line, `update_steps` checklists, `ask_question` option chips (single/multi-select and multi-step), and Sources cards, while raw reasoning and command output stay in `ghost show`.
- **Attention-first & parallel lanes**: summoning `ghost-bar` while an unread reply, error, or open `ask_question` waits opens directly to that lane's output (ordered by completion time) alongside the input box, marking only that lane read. When 2+ parallel lanes have unread replies, open questions, or active turns, compact lane pills appear at the top of the panel to switch between them; pass `--lane <id>` to jump directly to a lane or `--prefill <text>` to open a clean composer with prefilled text.
- **Two-row composer**: full-width prompt on top, quiet footer below (answering model with cloud icon when remote, contextual hint `↑ earlier` or `Ctrl+C stop`, dictation mic button). Settled answers have their own footer (`N / M` history counter + Copy).
- **No local model/CLI**: on a machine without a `ghost` config, local model, or installed agent CLI (`agy`, `claude`, `codex`), summoning queries tailnet ghosts via `ghostd::ghosts` and offers a picker that writes `"ghost"` into `~/.config/ghost/config.json` (`ghost use local` reverts).

## Keys

| Key | Action |
|---|---|
| `Enter` | Send prompt (while a turn runs, from here or another device, daemon routes it: queued behind the running turn it belongs to, which then shows it as a `Queued: …` row with a `Steer` button that sends it into that turn now (agy, Claude Code and Codex take it mid-turn; the local model when the turn ends), or an unrelated parallel aside; send failures return text to prompt). On an empty prompt, opens the changed document linked in the answer. |
| `Shift+Enter` or leading `? ` | Force a fresh parallel aside lane immediately without waiting on a running turn. |
| `Escape` or click-away | Dismiss bar (shrinks to no-keyboard capsule mid-turn; hides when idle; click-away ignores stray taps within 500 ms of typing). Never stops a running turn. |
| `Ctrl+C` | Copy selected text when a selection is active; otherwise stop running turn, clear prompt, or hide bar if prompt is empty. |
| `Up` / `Down` (`Page Up` / `Page Down`) | Step through recent exchanges in the current thread. With an open question and empty prompt, arrow keys (`Left`/`Right` too) navigate options while page keys still browse history. |
| `Ctrl+Tab` / `Ctrl+Shift+Tab`, `Alt+Left` / `Alt+Right` (`Alt+[` / `Alt+]`), `Alt+Up` / `Alt+Down`, `Ctrl+PageUp` / `Ctrl+PageDown`, or `Alt+1`-`9` | Switch between parallel conversation threads (or scroll over the thread pills). |
| `Ctrl+W` (`Ctrl+Shift+W`), pill `×`, or middle-click | Close a conversation thread (stops it first if still running). |
| `Ctrl+N` / `Ctrl+T` or `+` | Start a fresh unpinned conversation thread. |
| `1`-`9` / `Space` | Pick single-select option or toggle multi-select option (`Enter` confirms multi-select) when prompt is empty. |
| `Ctrl+Shift+C` | Copy current answer as raw Markdown. |
| `Ctrl+Q` | Quit `ghost-bar`. |

## Testing

Run `bash packages/bar/dev/qa.sh` (never test against the live desktop). Builds `ghost-bar` with `--features qa` (omitted from release builds) and drives all QA scripts over private Broadway against a scratch release `ghostd` and `dev/stand-in.sh` (covering local, remote Tailscale Serve stand-in, and no-agent tailnet discovery).
