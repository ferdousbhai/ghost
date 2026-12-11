# `ghost-bar`

Ghost's bar: a prompt near the bottom of the screen, over whatever else is
there, and above it what the owner asked with the whole of what the ghost
answers. What it is to the rest of Ghost (a client of the daemon's API, one
instance, dictation) is in [`CONTRACTS.md`](../../CONTRACTS.md#package-boundaries);
this page is how it behaves.

## On screen

Nothing of it stays on screen. The prompt goes when a question is sent. The
answer stays until the owner puts the bar away: all of it, as Markdown,
scrolling past about half the screen's height, with the active `agy` tool as one
status line and live `update_steps` progress as a compact checklist. Reasoning,
commands and what they printed are not in it: `ghost show` lists them. A live
mid-turn `ask_question` elicitation is shown with its question header and option
chips under it (single-select, multi-select checkboxes, or multi-question steps).
The arrow keys move among them while nothing is typed; `Enter`, a click, or
`1`–`9` picks an option (or toggles a multi-select option, with `Space`/`1`–`9`
toggling and `Enter` confirming). Any other answer is typed into the prompt,
which stays under them as their last row and says "Type something";
what is typed is submitted when `Enter` is pressed.

The prompt sits just above where Omarchy's dictation shows what it hears, so
neither covers the other. It is a two-row composer card matching the answer
panel: the full-width input row on top, and a quiet footer row underneath with
the answering model on the left, the one contextual key cue when relevant
(`↑ earlier` when idle with history, or `Ctrl+C stop` while a turn runs), and
(where the machine has dictation) a microphone button on the right whose tooltip
names Hyprland's dictation binding; a click on the microphone does the same as
the key. Settled answers carry their own quiet footer row in the answer panel
with the turn counter (`N / M`) while stepping through history and a Copy button
(`Ctrl+Shift+C`).

## Keys

| Key | What it does |
|---|---|
| `Enter` | Sends what is in the prompt; while a turn runs, as a follow-up to it. What could not be sent comes back to the prompt. With nothing typed, it opens the document the answer on screen changed, as a click on the document's name does. |
| `Escape`, or a click off the bar | Puts the bar away. While a turn runs, shrinks it to a capsule where the prompt was so the screen is the owner's; when idle, hides it. It stops nothing: a running turn runs on and is on screen when the bar is summoned again; an answer that had ended while on screen is not. While it is on screen the bar has the keyboard. |
| `Ctrl+C` | As in a terminal: stops the running turn; with none, empties the prompt; with nothing to empty, puts the bar away. |
| `Up`, `Down` (`Page Up`, `Page Down`) | Back and forth through the conversation's newest messages, an exchange at a time. With a question open and nothing typed, the arrows (`Left` and `Right` too) are on its answers, and the page keys still go through the conversation. |
| A click on the capsule | When put away mid-turn, the bar shrinks to a capsule with no keyboard: a click on it, or the key that summons the bar, makes it whole again. Its × sends it off the screen. |
| `1` to `9` | With a question open and nothing typed, gives (single-select) or toggles (multi-select) the answer of that number. |
| `Space` | With a multi-select question open and nothing typed, toggles the highlighted answer. |
| `Ctrl+Shift+C` | Copies the answer on screen, as the ghost wrote it. |
| `Ctrl+Q` | Ends the bar. |

Summoning the bar (`ghost-bar` again, which is what a key binding runs) shows
it with its prompt and gives it the keyboard. The conversation is read again
each time it is summoned and when a turn ends, so it shows what was said from
the terminal or the page. A launch of another version or rebuilt binary
replaces the running bar automatically.

It reaches the daemon through the CLI's own client (`ghostd::client`), found
afresh for each request, which gives up after 5 s. A port, config or token
file it cannot use is an error line in the bar. Where the owner's ghost is on
another machine, the empty prompt says which ("Chat with your ghost on beelink"),
and a ghost there that cannot be reached or refuses this machine is that
error line. The model that answers is named in the quiet row under the input
(with a cloud before one that is not on the machine) and stays visible while
typing so the input row never shifts.

On a machine with no `agy` installed and no ghost set, the bar has nothing
to ask, so when it is summoned it looks for the owner's ghost on their other
machines, as `ghost use` does, and shows "No agent on this machine. Use the
ghost on:" with a row for each machine whose ghost answers. The rows are
chosen as a question's answers are: the arrows, `Enter` or a click. The one
chosen is asked and saved (the `ghost` key of this machine's config), and
the prompt is that ghost's at once; `ghost use local` undoes it. With none
found, or no Tailscale to look with, the line says what is missing and how
to get it, and no row is offered. A machine with `agy`, or with a ghost
already set, never sees this.

## Working on it

The look is [omui](https://github.com/ferdousbhai/omui)'s, on Omarchy's
current theme; [`style.css`](src/style.css) holds only Ghost's own rules, on
omui's `@om_*` colours. [`dev/qa.sh`](dev/qa.sh) walks the main flows, with
screenshots, in a bar built with the `qa` feature, against a scratch ghostd (the
release build) and a stand-in `agy` CLI, through omui's own `dev/qa.sh` (from the
omui `Cargo.lock` pins) on a private broadway display, once as a
ghost on another machine behind a stand-in for Tailscale Serve, and three times as
a machine with no `agy`, whose `tailscale` is a stand-in first on the bar's
`PATH`; never try a change on the owner's session.
