# Ghost hooks

Ghost owns an awaited lifecycle boundary around each pass of a
conversation turn. A coding agent the ghost runs from its shell (Claude Code,
Codex, …) keeps its own native hook behavior;
Ghost does not translate, duplicate, or await those hooks.

Ghost supports one event, `session_stop`. It runs after a pass ends and before
Ghost emits the turn's terminal `done` frame, and can accept the pass or return
context for a continuation pass. Alerts when a turn ends need no hook: the page
turns them on ([mobile.md](mobile.md#completion-alerts)).

## Configuration

User hooks live beside the daemon config, normally
`~/.config/ghost/hooks.json`; `GHOSTD_CONFIG` moves both and `GHOSTD_HOOKS`
names this file alone.

```json
{
  "hooks": {
    "session_stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/check-final-answer",
            "timeout": 10
          }
        ]
      }
    ]
  }
}
```

Ghost reads the file at startup and whenever `PUT /api/hooks/config`
replaces it (`ghost hooks set` uses that route, so no restart is needed; a
manual file edit still requires a restart). Groups and handlers run in file
order. A document naming an unknown event, or any top-level key other than
`hooks`, is refused both at startup and by `PUT /api/hooks/config`.
Configured command strings must be non-empty and contain no NUL byte, and a
command's `timeout` (seconds, default 30) must be greater than 0 and at most
600. `name` (≤ 80 chars) and `description` (≤ 240) are optional, have defaults,
and are what `ghost hooks` shows. While a `session_stop` handler runs, the turn
stream carries `hook_start`/`hook_end` with its `name` and `event`. It runs
out of sight: the reply already reads as finished, and only a continuation
shows. The first `session_stop` handler that requests a continuation wins.

Ghost registers no built-in hooks, and ghostd starts no turn of its own.
Hooks run for every turn with the daemon user's permissions, so `hooks.json`
is trusted machine configuration rather than portable ghost data. There is no
second hook mechanism and a ghost home carries no executable extension code.

Each machine command runs in an owned process group. Abort, timeout, or more
than 1 MiB of stdout terminates the whole descendant tree (TERM, then KILL
after 3 s) and drains its pipes before the lifecycle boundary returns; the
last 8 KiB of stderr is kept for a block reason. A hook ends with its own
process: output still arriving 2 s after it exits is dropped, so a descendant
that left the group (`setsid job &`) and still holds the pipes cannot hold the
daemon's hook promise open. A hook that cannot be started is logged and fails
open; it never fails the owner turn or exposes the command/error payload.

## `session_stop` protocol

A command receives JSON on stdin. `messages` contains only the current assistant
pass, not the conversation's history or prior tool results; `last_assistant_message`
contains the same message directly:

```json
{
  "type": "session_stop",
  "owner_prompt": "Please verify the result.",
  "messages": [{
    "role": "assistant",
    "content": [{ "type": "text", "text": "The answer." }]
  }],
  "turn_id": "95d8e048-e69e-4a0e-95a4-f10ad22f42d7",
  "last_assistant_message": {
    "role": "assistant",
    "content": [{ "type": "text", "text": "The answer." }]
  },
  "transcript_path": "/home/me/.local/share/ghost/conversation/.conversation.jsonl",
  "stop_hook_active": false,
  "ghost_home": "/home/me/.local/share/ghost",
  "cwd": "/home/me/.local/share/ghost/conversation"
}
```

`messages` exposes only that pass, its content Ghost's assistant parts
(`thinking`, `text`, and `toolCall` with its `output`, and `failed: true` on a
call that failed). `owner_prompt` is the owner's request and `turn_id` a UUID
naming it; both stay fixed across hook continuations, and every owner request,
a queued follow-up included, gets a fresh `turn_id`.
`transcript_path` is the conversation log on disk
([`conversation_log.rs`](../packages/daemon/src/conversation_log.rs)), one JSON
object per line, so a hook can review the whole owner turn, not just the
current pass: an owner message is `{"type":"user","text"}` with no `origin`;
follow-ups, hook continuations, and inbox items carry `origin` `"follow_up"`,
`"hook"`, or `"inbox"`. Skip any record type you do not know. It is untrusted
content exactly like `messages`.

Exit 0 with no output or `{}` accepts the pass. Either response below requests a
continuation:

```json
{ "continue": true, "additionalContext": "Revise the answer and verify the claim." }
```

```json
{ "decision": "block", "reason": "The final answer failed policy X." }
```

`continue`/`decision` without non-empty context is ignored. Exit 2 also blocks,
using stderr as the reason (or a default message if stderr is empty). Other
exit codes, malformed output, and timeouts are logged and fail open.
Handlers are cancelled when the turn is stopped.

The owner's queued follow-up outranks a hook: Ghost skips `session_stop` for a
pass while a follow-up waits, and drops a continuation when one arrives while
the hook runs, so a hook never needs to watch for the owner typing. Nor is
`session_stop` asked while the ghost's own question (its `question` tool) is open: the
turn is waiting on the owner, and a continuation is not their answer. Ghost sets
`stop_hook_active: true` on continuation passes. The hook owns its
continuation policy, the same way Codex Stop hooks do: Ghost will keep honoring
a blocking result until the hook accepts, the turn is stopped, or the hook fails
open. Use `stop_hook_active` to avoid a loop that will never resolve. A
blocking result is injected as a user-role prompt (`Stop hook feedback:\n` plus
the reason), so the latest instruction is the hook's reason rather than a
repeat of `owner_prompt`. In client views, `ghost show` prints it under
`**Stop hook:**`, `ghost say` prints `Stop hook · <reason>` on stderr, and the
page folds it under "A stop hook had the ghost go on".

Trusted command hooks that need a classifier can invoke
`ghostd hook-complete`. It reads
`{ "prompt": "..." }` from stdin (other fields are ignored), asks the
daemon (`POST /api/complete`, at the port and
token a hook's environment names), and returns `{ "text": "..." }`: one
completion on the model that answers turns ([What answers](../CONTRACTS.md#what-answers)), with no persona,
conversation, or tools. A hook's prompt stays on the machine unless the owner
chose a cloud model. It is
refused where no model answers, and so is a call when the daemon is not
running. `hook-complete` sets no deadline of its own: the calling hook's
`timeout` kills its process group, which closes the request and stops the
completion.

## Status and editing

The active hooks are the handlers in the `hooks.json` the daemon admitted.
`GET /api/hooks/config` (and `ghost hooks show`) returns `{ path, document }`;
`ghost hooks` displays the table of handlers using the defaults for missing
`name` or `description`. `PUT /api/hooks/config` (and `ghost hooks set <file>`, where `<file>` is the
document itself with `hooks` at the top level) validates the document with the
same loader (refusing stray keys so a pasted `{ path, document }` reply cannot
empty the file), writes it atomically, and swaps the live handlers for the next
boundary. A rejected document returns 400 naming the offending field and changes
nothing.

