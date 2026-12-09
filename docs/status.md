# Status: resumed on 2026-11-24

The owner reopened Ghost on 2026-11-24 with a narrower aim, and on 2026-11-25
dropped showing their data: "stopped making ghost the interface to all my
data: which is fine, as each of those apps already provide their own
interface and can be easily found by the user". The ghost answers from that
data and works with it through each app's command line; the apps show it.
(Changed on 2026-12-04: an answer shows cards of the items the ghost looked
at for it, as the original Lastbook's assistant does; see "Sources" in
`CONTRACTS.md`. The apps still hold and show the data.)
What they said it must be:

- A local model answers, always. Its tools stay minimal: a shell, and a
  question to the owner. (Changed on 2026-12-01: see "What answers" below.)
- Coding agents run in the background, with their work visible in Ghost as a
  sub-agent's is in a coding agent.
- One continuous conversation, not separate threads, whose handoffs keep a
  document per topic (2026-11-27). (Changed on 2026-12-01: a handoff keeps
  the owner's `Notes` folder current instead; see item 6 under "What
  answers".)
- It lives in the computer, not in an app: a bar at the bottom of the screen,
  no window (2026-11-27).
- No release, and no publish of the page, without the owner's go.

What is built is in [`CONTRACTS.md`](../CONTRACTS.md); how it got there is in
Git history.

## Unproven

- Workers on a real model (0.19.0): the ghost hands work longer than a
  minute to a background worker and ends its turn; a worker that needs
  judgment runs claude, codex or agy in its auto mode, and workers see each
  other through systemd's list of `ghost-job-*` units (`ghost help
  background`, "Background work and hooks" in `CONTRACTS.md`). The owner
  chose this on 2026-12-09 over forking the conversation per prompt, which
  would end the one conversation. Unproven: whether the model hands work off
  when it should, whether the agents' auto modes run a brief through
  unattended, and whether two Claude workers message each other.
- The daily review (`ghost help review`, `ghost-review.timer`; 0.17.0): the recipe and the units are tested as text and as a
  payload, and no review has run on a real model against the owner's
  messages, mail and reminders. Unknown: whether it finds what matters,
  what a day's review costs on a cloud model, whether its `Review` note
  keeps it from raising a thing twice, and whether the fixes it hands to
  workers (0.19.0) are right.
- Notes at a handoff on a real model: whether the ghost keeps good ones,
  and whether the quarter of the context left at a handoff is room enough to
  write them.
- The bar on a real desktop: dictation into it, and turning to another
  window putting it away.
- The bar against a ghost on a second physical machine: its prompt naming
  that machine, its offer of ghosts on a machine with no model, and dictation
  into it. The `ghost` command is proven there (2026-11-30, from a ThinkPad
  to this machine over Tailscale Serve): `ghost use alarm`, `ghost status`
  and a turn that streamed its answer.
- The page (`packages/web`) as one chat per machine is not published, and its
  own list of what is unverified is in
  [its README](../packages/web/README.md#not-yet-verified).

## Not done

- Speed. Inkling 2 Mini answered on the owner's M1 Max at about 8 tokens a
  second, a minute for a one-command answer, and made the machine unusable
  while it ran: the owner dropped Ghost's own `llama-server` on 2026-12-01.
- What answers. The owner decided on 2026-11-30 that pi, the agent harness
  Omarchy installs, runs every turn, and ghostd's own loop goes: one harness
  then reaches Omarchy's model engine, a `llama-server` of Ghost's own, and a
  cloud model. A local model stays the preference; a cloud model is for a
  machine that cannot run one, chosen by its owner and never fallen back to
  silently, and what is answering is to be named in `ghost status`, the bar
  and the page. pi is given the ghost's prompt and its two tools and nothing
  of its own (`pi_turn.rs`, `pi_extension.ts`). In order:
  1. Done: pi can answer a turn, first behind a trial switch.
  2. Done on this machine, one run each on Inkling 2 Mini: five turns took
     27, 22, 8, 8 and 4 s on ghostd's loop and 31, 26, 4, 4 and 5 s through pi,
     all answers right, and a conversation replayed to pi reaches the model
     byte for byte as first sent. With no local model the same turns took 1 to
     4 s on pi's signed-in model. With `contextSize` 6000, through pi: a turn
     stopped mid-command ended its command; a handoff wrote a topic document
     and its note, and the turn after answered from them; a turn too long for
     the context said so and the next turn answered. Not tried: a prompt the
     model takes more than five minutes to read (pi's request timeout is
     lifted for the local model, which a short delay showed works), and the
     bar and the page on a ghost answered through pi.
  3. Done (2026-12-01), released in 0.15.0: ghostd's own loop and the switch are
     gone, pi answers every turn on `local.model`, and the package depends on
     `pi-coding-agent`. A command's output now reaches the model as pi's
     shell bounds it (its last 2000 lines or 50 KB, where ghostd's loop gave
     200 000 characters), so one command outgrows the context far less
     easily. With no `local.model` nothing answers yet.
  4. Done (2026-12-01), released in 0.15.0: the choice of model
     ([CONTRACTS.md](../CONTRACTS.md#what-answers)). A model Omarchy's engine
     has set up answers first, then `local.model`; a cloud model only where
     the owner chose it with `ghost model cloud`, which says what it costs
     and wants `yes` typed at a terminal. `ghost model` and `ghost status`
     name what answers; the bar and the page say `cloud` in the prompt.
     Tried on this machine with a scratch daemon and no local model: nothing
     answered until the choice, then two turns took 4 and 1 s on pi's own
     model, and `ghost model local` went back. Not tried: Omarchy's engine,
     which runs on none of the owner's machines (no Apple Silicon, and no
     supported GPU on the ThinkPad), so that path is built from the engine's
     documentation and proven on a stand-in only; the page's wording in a
     browser; and any of it on the ThinkPad or the beelink, which need a
     release, and on the beelink `pi-coding-agent` signed in.
  5. Done (2026-12-01), released in 0.15.0: Ghost's own `llama-server` is gone
     ("it's currently too slow and makes my computer unusable"). A model on
     the machine is one Omarchy's engine set up; until that engine supports
     the owner's machines, or they change, every machine answers on a cloud
     model, each by `ghost model cloud`. pi's own `bash`, `read`, `edit` and `write` were tried
     the same day and dropped for Ghost's bare `bash` and its question tool: about 1,050
     fewer tokens a request, and no less reliable on Claude Opus 5.5
     (30 of 30 against 29 of 30; the eval is in commit 29cb1526).
  6. Done (2026-12-01), released in 0.15.0: the ghost asks with pi's `question`
     tool, the owner's answer coming back as that call's result, and asks
     for a handoff itself with `ghost handoff`, from its shell (a tool until
     the same day, dropped so that nothing is declared for it on every
     request): the background pass that keeps the notes and writes the
     handoff note. The command takes no words and no options. It is told
     of the command when its context passes three quarters, and nowhere
     else. `character.md` is `instructions.md`, with a new seed. A
     Markdown document a command changes is shown in the reply with its
     lines added and removed, its name a link that opens it; seen in the
     bar's scripted run only, the click and Enter never on a real desktop.
     The ghost's state is the owner's `Notes` folder and nothing else:
     the topic documents of 0.14.0 are gone, and a handoff's writer has
     pi's `read`, `edit` and `write` on that folder alone, with no shell.
     A handoff is pi-durable's in shape: it starts the next context from
     its note alone, with no tail of recent turns, and the note says that
     `ghost show` prints the whole conversation. It still starts by
     itself near the context limit, and when the ghost asks it is written
     at the turn's end (owner, 2026-12-01). A conversation that no longer
     fits is handed off inside the turn and the turn run once more, never
     sent with its older part cut away. Seen on Claude Opus 5.5 in a
     scratch home with scratch documents: `ghost handoff` wrote a note
     in the Notes folder and its handoff note, the next turn answered
     from them, and the ghost ran `ghost handoff` from its own shell.
     The overflow path has run on the scripted model only.
     The ghost has an inbox: ghostd runs the `watch` commands named in
     `events` and hands the ghost who each new item is from and its first
     line with the owner's next message, never starting a turn for it.
     Proven on scripted watchers and a scripted model, and on four real
     lines of `cloudmail watch` fed to a scratch ghost (which found that
     Cloudmail names a sender's address `email`); then (2026-12-01, on the
     owner's go) the real `cloudmail watch` ran under a scratch ghostd on
     Claude Opus 5.5: four items were taken in and handed over with the
     next message, and the model counted them and their senders right.
     No watcher has run under ghostd for longer than a minute, and no
     messenger's at all. Cloud
     Calendar (`cloud-calendar watch`, an event reaching a lead time) and
     Reminders (`icloud-reminders watch`, a reminder falling due) have one
     on their main branches, in no release yet. Omacloud has none and needs none (owner, 2026-12-01).
     Since 2026-12-06 (owner's decision) ghostd follows `events` in the config file and starts or stops only
     the watchers that changed, with no restart, so setup adds each tool's watcher as it connects it. Proven on
     stand-in watchers in a test; not yet on the live install.
     The ghost has a widget in Omarchy's bar again (`packages/plugin`),
     fed by a state file ghostd writes; its icon was rendered with
     `omarchy agent look plugin`, its card never seen on screen. The question was tried on Claude Opus 5.5 through a scratch
     daemon. Since then the prompt also says to find facts itself and to ask one
     question at a time, and the tool to put its recommendation first. Every text a ghost reads (the seed, the prompt's sections, the `self`, `background` and `memory` recipes, the handoff's prompt) was then rewritten in Simplified Technical English, with what a ghost need not be told cut, and the seed no longer asks for Mermaid, which Apple Notes does not draw. None of that wording is tried on a model. The trim to the newest part is still there behind the handoff.

## Released in 0.18.0

Setup (owner, 2026-12-06): "Ghost onboarding flow should setup all the tools
and messaging clients ... only the tools needed." It is a recipe, `ghost help
setup`, which the first meeting offers before the style and the prompt's
index names (Ghost section 933 to 971 characters, First meeting 290 to 361).
No code of ghostd's knows a service. Not tried on any model: whether a ghost
follows it, and each tool's install and sign-in from inside a turn.

One tool for each provider (owner, 2026-12-06). The guides sent all of Google
to `gws` (since replaced by `gwscli`, below) and HEY to `hey`; Cloudmail is the row for mail on the owner's own
domains, and Cloud Calendar and Cloud Contacts for iCloud alone, until iCloud
for Omarchy has commands of its own for them. The chats are three tools with
three skills again: 0.17.0's line on one `messages` skill is taken back,
since that skill is dropped before any release of Messages had it. A card
no longer needs an app of the owner's to say its item: ghostd reads the
items in the JSON any command printed, by the names of their fields
([Sources](../CONTRACTS.md#sources)). The inbox can run `hey watch`
([Inbox](../CONTRACTS.md#inbox)); Gmail has no watcher, since
`gws gmail +watch` needs a Google Cloud project with Pub/Sub. Unproven, all
of it: the field names were taken from `gws schema`, from `hey`'s help and
from the parsers and stand-ins of Cloudmail, Cloud Calendar and Cloud
Contacts, and no command of `hey` or `gws` was run on the owner's data, so
no card of either has been seen, and no line of the real `hey watch` has
reached an inbox. `products.json` matches ferdousbhai.com's `content/products.json` (checked
on 2026-12-09).

Google through `gwscli` alone (owner, 2026-12-06). `gws`
(github.com/googleworkspace/cli) had been taken for Google's official tool by
mistake: it is a community tool, "not an officially supported Google
product". Google's own CLI, `gwscli`, came out on 2026-11-24, built for
agents, and from 2027-02-01 Google wants agents to reach Workspace through it
or its MCP servers. The owner does not want both, so `gws` is dropped:
Routing, the catalog row (Google Workspace CLI, installed by Google's
`install.sh`), `setup` (install, `gwscli logging off`, its skill, the OAuth
client made on Google's console page, then `auth setup` and `auth login`
typed by the owner), `style` and `review` name `gwscli` only. What it lacks
was read from its `--help` (1.0.6): no Google Keep, no Gmail attachment's
content, no delete of a Gmail filter or label, no new or edited contact
(`people` only searches); Routing tells the ghost to say so and try no other
tool. It has no watch command, so Google has no watcher yet. Unproven: no
`gwscli` command was run signed in, so neither the sign-in steps nor a card
of its JSON have been seen.

Everything in iCloud through one command (owner, 2026-12-06). iCloud for
Omarchy 0.17.0 (released 2026-12-06) replaces its programs with one,
`icloud <app> <verb>`, which has iCloud Mail, Calendar and Contacts too; Cloud
Calendar and Cloud Contacts are retired, and Cloudmail is mail on the owner's
own domains alone. The guides' Routing sends everything in iCloud to `icloud`
(and names `icloud schema`), the iCloud row's CLI is `icloud`, and the rows of
Cloud Calendar and Cloud Contacts are gone; `setup`, `style` and `review` read
iCloud mail and calendar through it. Every item `icloud` says is app
`icloud` with the id `<app>:<id>`: its card has the icon and name of that app
and opens by `icloud open <id>` ([Sources](../CONTRACTS.md#sources)); a card
of the old names (`icloud-notes` and the rest) already logged shows with a
plain glyph and opens nothing. The suggested watchers are `icloud mail watch`, `icloud calendar
watch` and `icloud reminders watch` ([Inbox](../CONTRACTS.md#inbox)), taken
from their `--help` and tried on made-up lines only: none has run under
ghostd, and no card of `icloud` has been seen on a real turn. The bar builds
on omui 0.6.3, whose QA answers only the display's real roundtrips.

## Releases

The last release is 0.19.0 (2026-12-09). 0.19.0 adds: workers (the ghost hands work longer than a minute to a background worker and ends its turn; a worker that needs judgment runs claude, codex or agy in its auto mode, on a brief that stops before anything is sent, paid or deleted; workers are seen in the widget, the bar's capsule and `ghost status`); a daily review that also checks failed CI runs on the owner's repositories, their open pull requests and issues, and their local checkouts, and hands each fix to a worker, which commits it on a new branch and never pushes; a failed turn said as "Your ghost is stuck", in the provider's own words where it gave a reason, else pi's; the bar's prompt saying "Chat with your ghost", and its capsule "Stopped" (gone after four seconds) or "Stuck". Not tried before the release: workers on a real model, any agent's auto mode running a brief unattended, two workers messaging each other, and the review's fixes; the page was not published with it. 0.18.0 (2026-12-06, on the owner's go) added: setup (`ghost help setup`, offered at the first meeting; a password is typed in Omarchy's floating terminal); one tool for each provider (Google through `gwscli` alone, HEY through `hey` with `hey watch`, everything in iCloud through `icloud`, Cloudmail for the owner's own domains, the three chats with their own skills); a card for an item in any command's JSON; `notes:a.md` for a note at the top of Notes; ghostd following `events` in its config with no restart; what the ghost is doing said in plain words in the bar, the widget and the page; the model and the dictation key leaving the prompt once something is typed; GitHub in the daily review. Not tried before the release: setup on a real model, a `gwscli` sign-in, and any card or watcher of `hey`, `gwscli` or `icloud` on a real turn; the page was not published with it. 0.17.0 (2026-12-05) added: the daily review (`ghost help review` and `ghost-review.timer`, off until its owner turns it on), and two lines of the guides (GitHub through `gh`; saved chats through the one `messages` skill). No review had run on a real model before the release. 0.16.0 (2026-12-05) added: cards under an answer of what the ghost looked at for it (each of the owner's apps says what its command showed; a card opens its item by `<app> open <id>`, what else was looked at is a fold, and the page draws the cards too, though the page was not published with it); a handoff of an idle conversation on a cloud model while its cache is warm; usage counted in `ghost status`. Not seen on the owner's desktop or on a real turn before the release: any card. 0.15.5 (2026-12-04) added: the bar as a pill that shrinks to a capsule while the ghost works (what it is doing, then how the turn ended; a click makes it whole, its button sends it off), the ghost's state in the pill, failures as a red card, number keys for a question's answers, the turn counter and the model in the prompt's small print, Ctrl+Shift+C to copy an answer; the plainer card (latest version of each model, Reach as one line, the inbox line that shows what waits on a click); `ghost help style`. Not seen on the owner's desktop before the release: the capsule passing clicks and the keyboard through, and the card's inbox line. 0.15.4 (2026-12-02; 0.15.1 to 0.15.3 were the day before) added: `ghost model list`, `login <provider>` and `<provider>/<model>`, with no typed yes; the widget card's drop-down of every model, in pi's order (the owner chose that after three rankings each left a model out); a model on the owner's machines chosen and reached as Omarchy does it, by the engine's overlay, the pinned default and a paired machine's model included, proven with pi on a stand-in only; the keys that work, said under the prompt; a cloud failure's way out. The inbox has since held real WhatsApp and Telegram items on the owner's machine. Cloud Calendar 0.4.2 (same day) makes its `watch` lose no event to a long interval. Since 0.15.0: the bar fades away while the ghost works and never comes back by itself; the widget breathes yellow then, with a tooltip of what the ghost is doing, and is red when it waits on the owner; a ring of light round the screen's edges says the ghost is ready; a question can carry a preview; an answer read in the bar is read; a failed turn is said in a desktop notification in the provider's own words, and pi's retries are said as they happen. The page was published again with 0.15.3. On the owner's desktop the fade, the colours and the tooltip's place were seen by the owner; the ring, the notification and the retry notice have not yet been seen there. A running shell has to be restarted (`omarchy restart shell`) to load an updated widget. 0.15.0 was the same day, 0.14.4 the day before. Omarchy's package repository follows each
release by itself: a bot opens the version's pull request there within six
hours and merges it once the package builds and loads on every ring. Its
recipe is this repository's (omacom/omarchy-pkgs #3712, merged 2026-11-28).
0.14.2 never reached it (#3915): its client linked the system's OpenSSL,
and Omarchy builds once against the newest OpenSSL and ships that build to
machines with an older one. Since 0.14.3 the client's TLS is the system's
libcurl, named the same on every ring, and the package step refuses a binary
linked to anything whose name is not (`packaging/release/check-links.sh`).
0.14.3's client crashed on reaching another machine's ghost (HTTP/2 agreed
on in the handshake); 0.14.4 is the fix. Omarchy built it and merged it on
2026-11-30 (#4129).

0.15.0 needs Omarchy's recipe changed, which its sync does not do (it
rewrites only the version and checksums): every turn now needs
`pi-coding-agent`, and the recipe there did not depend on it.
omacom/omarchy-pkgs #4252, opened 2026-12-01 with the owner's go, adds the
dependency; it was open, its checks passing, when 0.15.0 was published.
It keeps the `ghost-runtime` conflict and replacement this tree's recipe
has dropped: removing them there also changes Omarchy's
`release/owners.json` and an approval, which is a pull request of its own. Until it merges, a machine with no pi (the beelink)
that takes 0.15.0 from Omarchy has a ghost nothing answers. The same
recipe can later call `packaging/check.sh` in `check()`, after which
`packaging/arch/test-check-dependencies.sh` can go.
The page was published with 0.15.0 (2026-12-01, on the owner's go), since
it reads a question's options as `{ label, description? }`. Its checks
passed and the live files were compared with the release's; the walk on
loopback in `packages/web/README.md` was not repeated for it.
A release's `install.sh`, downloaded and checked against its SHA-256 before
it runs ([getting-started.md](getting-started.md#1-install-the-package)),
installs a release ahead of Omarchy's sync. The page is published by
`packages/web/publish.sh`, on the owner's go, as the Cloudflare Worker that
serves summonghost.com.

## Compatibility

Until 1.0 nothing is kept for an earlier version: not its config keys, its
log records or parts, nor its home layout. The owner decided this on
2026-11-26. A machine upgraded across a break is set right by hand: one that
still has `sessions/<id>/` in its ghost home carries a conversation over,
with ghostd stopped, by `mv sessions/<id> conversation`. The one exception is
packaging, and it is Omarchy's: its copy of the recipe still `replaces` and
`conflicts` with `ghost-runtime` (this tree's dropped both in 0.15.0),
because without it `omarchy update` would stop on a file conflict for anyone
who installed 0.11.9 from Omarchy's repository.

## Open issues worth keeping

- #54: expose packaged Ghost under Omarchy Install > AI with a reversible
  lifecycle.
