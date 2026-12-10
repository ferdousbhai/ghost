# Getting started

Install Ghost and talk to it from its bar or the terminal.

What the pieces are, and why Ghost stops where it does, is in
[CONTRACTS.md](../CONTRACTS.md).

## 0. What you need

- **Omarchy**. Ghost depends on that desktop; there is no generic
  Arch/Hyprland support promise.
- **The package's dependencies** —
  pacman installs them with the package.
- **A model to answer.** One Omarchy's engine has set up on this machine,
  so your notes, chats, mail and files stay on the computer, or a cloud
  model you choose ([section 5](#5-the-model)). Without one Ghost answers nothing.

## 1. Install the package

Install the `ghost` package from Omarchy's repository; `omarchy update` keeps
it current. (An **Install → AI → Ghost** menu entry that does this and
section 3 in one step is proposed in
[#54](https://github.com/ferdousbhai/ghost/issues/54).)

```sh
omarchy pkg add ghost
```

Omarchy's repository takes a few hours or more to carry a new release. To
install the latest release now, run this as yourself:

```sh
curl -fsSLO https://github.com/ferdousbhai/ghost/releases/download/v0.14.4/install.sh
echo "056d4f02ab759a6b1e7b860a261b8ed1184bde8d6e7b03ee95608659dfcc468b  install.sh" | sha256sum -c && bash install.sh
```

The second line runs the installer only if it is the file this page was
written for (its SHA-256), so nothing unchecked runs. It installs from Omarchy's repository when that already has the latest
release, and otherwise builds Omarchy's own recipe for it; either way the
package is the same, and `omarchy update` keeps it current afterwards.
It also starts Ghost for your login (section 3).

To run from a checkout instead, follow
[the maintenance runbook](self-maintenance.md).

### Product skills through Bash

At your first conversation the ghost offers to connect what you use, and
only that: it asks which of Google, HEY, iCloud (one tool, `icloud`, for
mail, calendar, contacts, notes and reminders), mail on your own domain,
WhatsApp, Telegram, Signal and GitHub you have (it does not
ask about one it finds set up), and installs the tool for each after your
yes. A password or a code you type in a terminal window that opens for it,
which the ghost does not read. Say "set up my
accounts" at any time to do it again or add one (`ghost help setup` is its
recipe).

Nothing else to install: a ghost reads the product index with `ghost help
products`. It lists the recommended products; the ghost installs a product
when needed, and the product installs its own skill
(`<cli> skill install`). Ghost uses
these product CLIs from the model's shell, reading each one's skill; no
daemon integration is needed.

Each skill explains how to detect and install its missing CLI and use existing
accounts. The owner completes sign-in windows and keeps passwords/recovery keys
out of chat. Installing a package does not authorize sending messages, changing
mail routing, or restoring/syncing files.

A ghost sees the
same skills your agents do (`~/.agents/skills`); Ghost adds none of its own. Source checkouts are
never loaded into the conversation automatically. No daemon restart is needed.

## 2. Where shared notes go

Nothing to install. Your XDG Documents directory (`xdg-user-dir DOCUMENTS`,
usually `~/Documents`) is the owner-shared scope: the ghost reads and writes
it from its shell. Two folders there matter to a ghost, with or without
iCloud: `Notes` (Markdown notes, yours and its own: its memory, which it
keeps current) and `Reminders` (your to-do list, one checklist per list, to
which it adds what it needs you to do). Ghost does not index the directory
or read any of it until a request calls for it. For search by meaning, a
ghost can offer to install Recall, which indexes only the folders you choose.

## 3. Confirm setup

The package only puts files in place. After `omarchy pkg add ghost`, start
Ghost for this login (the installer script has already done it):

```sh
systemctl --user enable --now ghostd.service
```

`ghostd.service` is `PartOf=graphical-session.target`: it comes up with your
compositor and dies with it, and binds `127.0.0.1:7717`. Ghost in your app
launcher summons the bar (`ghost-bar`): a prompt near the bottom of the
screen, with what you ask and the ghost's answer above it.
Bind a key to it in `~/.config/hypr/bindings.lua` so it is always one press
away, for example `o.bind("ALT + G", "Ghost", "ghost-bar")`. To speak
instead of typing, press your dictation key while the prompt is open (the
prompt shows it beside a microphone); what you said is in the prompt, and
`Enter` sends it.

Confirm the client can reach and authenticate to the daemon:

```sh
ghost status
```

It prints the daemon URL, the token file path, the ghost, and whether it is
served to your tailnet; that it prints at all means the daemon answered and
accepted the token (otherwise it exits 3 or 4). The bearer token is minted on
first run at `~/.local/state/ghost/api-token` (mode 0600); the bar and CLI read
that file themselves, and `ghostd api-token` prints it for curl or debugging.
To replace it, delete the file and `systemctl --user restart ghostd`.

## 4. Your ghost

Each machine has one ghost, at home in `~/.local/share/ghost/`. The first time
ghostd starts it makes that directory with a seeded `instructions.md`;
The ghost has no name: it is your ghost on this machine, and `ghost status`
says so. The file is its instructions: how it writes,
how it shows things, and what you told it to do always; `ghost instructions`
prints it.

The conversation is one, and outlasts the model's context: when it nears
that, a copy of the ghost brings the notes in your `Notes` folder up to date
and the conversation carries on from a short handoff note. With a cloud
model the same happens once a long conversation has sat idle for three
minutes, so that your next message does not pay for all of it again;
`ghost status` says what the model was asked since ghostd started. The notes are
what the ghost knows: they are
ordinary files, yours to read, correct or delete; `ghost status` says where
they are. `ghost new --yes` starts the conversation over and
leaves them.

The ghost can be told what arrived while you were away. Name each app's
watch command under `events` in `~/.config/ghost/config.json`, for example
`{ "events": { "mail": ["cloudmail", "watch"], "whatsapp": ["wacli", "watch"] } }`,
and restart ghostd. The ghost is then handed who each new item is from and
its first line with your next message, and `ghost inbox` lists what waits.
HEY's own command is watched with
`"hey": ["hey", "watch", "--json", "--events", "new", "--since", "{since}"]`;
name it or a Cloudmail before 0.10.1 that has your HEY account linked, not
both, or the same mail is told twice. iCloud's are
`"mail": ["icloud", "mail", "watch"]`,
`"calendar": ["icloud", "calendar", "watch"]` (an event 10 minutes before it
starts) and `"reminders": ["icloud", "reminders", "watch"]` (a reminder
falling due). Google has no watcher yet: `gwscli` has no watch command.
Nothing is watched until you name it, and the ghost never starts a turn for
what arrives.

Once you send a message the bar stays open while the ghost works so you can
watch it live. Pressing `Esc` or clicking off the bar mid-turn shrinks it to a
small capsule so the screen is yours; the capsule says what the ghost is doing,
a click on it brings the bar back, and its × sends it away. The ghost's icon in Omarchy's bar is yellow while it works
and turns red when it has answered or has a question for you; a ring of
light round the screen's edges says so too, for a few seconds. A click on it
summons the prompt, with what the ghost said above it; a right click shows what
answers, its open question, a running turn's command with Stop, and whether
your phone can reach it.

While `instructions.md` is still the seed, the ghost knows it has not met you: it
helps with what you asked first, learns about you in the gaps, and offers a
draft of its instructions for your approval before writing them. Nothing is blocked
waiting for that.

## 5. The model

A turn runs on a text model Omarchy's engine has set up on this machine:

```sh
omarchy models use best text
```

Ghost finds it from the engine's own record, starts it when a turn needs it
and holds it while the turn runs. Ghost runs no model server of its own.
Omarchy offers a model only where it has measured one for the machine's GPU;
`omarchy models list` says which fit.

A machine that cannot run a model can have a cloud model answer instead,
by your choice alone: `ghost model cloud`. `ghost model list` shows the models
of providers `pi` is signed in to, `ghost model providers` lists every provider
and which are signed in, `ghost model <provider>/<model>` chooses one of them,
`ghost model login [provider] [--api-key] [--no-browser]` signs you in (guided
when no provider is named), and `ghost model logout <provider>` signs out; all
of them hand to `pi`, which keeps the models and the sign in. A right click on
the ghost's icon lists `Local`, the signed-in providers with their models and
sign-out, and `+ Add provider` to sign in. Each turn then sends the model's provider
the ghost's whole prompt, the conversation, and everything its commands
print. It is the model `pi` is set to, under your sign-in for it; `ghost
model local` goes back, and `ghost model` or `ghost status` says which
answers. Ghost never chooses a cloud model by itself.

The model has two tools, a shell that runs as you and a question to you
with answers to pick from, and Ghost has no
model picker or provider login of its own. For work on code it runs your coding
agent (Claude Code, Codex, or Antigravity, when it is your Omarchy default
agent) by that agent's own command, in the
project's directory, with that agent's own sign-in. What it hands that agent
leaves the machine; with a model on your machine, nothing else does.

## 6. First conversation

Summon Ghost from your app launcher, or with the key you bound. Type in the
prompt, and `Enter` sends: the answer takes the prompt's place, and stays
until you press `Esc` or click off it, neither of which stops the
ghost. `Ctrl+C` stops a running turn. The rest of what the bar does is in
[its README](https://github.com/ferdousbhai/ghost/blob/master/packages/bar/README.md).
It is one conversation, and `ghost show` in a terminal lists all of it, the
ghost's reasoning and commands included.

Your notes, mail, photos and the rest stay in their own apps. The ghost
reaches them through each app's command line, and installs or connects one
when you ask it to (`ghost help products` is its guide).

When the ghost needs a decision it asks instead of guessing, with the ways
forward as answers to pick from, the one it recommends first; your next
message is the answer.

## 7. The same ghost from the terminal

```sh
ghost say "What should I focus on today?"
ghost show
ghost stop
ghost new --yes
```

`ghost say` streams the turn; tool activity goes to stderr so stdout stays the
answer. A ghost has one conversation, and every surface is in it: the bar
shows what was said from the terminal, and the reverse. While a turn is
running, `--follow-up` queues text to run after it; with none running it
becomes the next turn, which is how a ghost's own background command reports
back. `ghost new --yes` starts over: the conversation so far goes to Trash,
whole, and the next message begins a new one.

The CLI talks to this machine's ghost. It never edits a ghost home directly:
every change to a ghost goes through the daemon.

### From another machine

To talk to the ghost on your machine at home from a laptop, install Ghost on
the laptop, sign it in to the same tailnet, and turn [remote access](#9-optional-once-you-are-talking)
on at home. Then summon the bar on the laptop. With no model of its own, it
looks for your ghost on your other machines and offers it:

```text
No model on this machine. Use the ghost on:
  beelink
```

`Enter` takes it. From a terminal, `ghost use` lists the same ghosts to pick
from by number, and `ghost use beelink` names one outright (a machine's
Tailscale name, short or in full); a laptop that has a model of its own is
never offered another's ghost, so there it is this command. Either way the
ghost is asked first, and saved only once it has answered as yours.

The laptop's bar and `ghost` command are then that ghost's: the bar's prompt
says "Chat with your ghost on beelink", and `ghost status` begins with its address.
The ghost still works on its own machine: the commands it runs, and the files
it reads and writes, are the home machine's, not the laptop's.
`ghost use local` goes back to the laptop's own ghost. No token is copied:
your Tailscale login is what lets the laptop in.

What is saved is one key in the laptop's `~/.config/ghost/config.json`,
`{ "ghost": "beelink.your-tailnet.ts.net" }`, which you can also write by
hand. `GHOST_AT=<address> ghost …` does the same for one command, and
`GHOST_AT=local` reaches the laptop's own ghost.

`--json` gives you the raw API shape (one event object per line for streams),
`-q` drops secondary output, and `ghost help exit-codes` lists the stable exit
codes.

## 8. Where everything lives

| Path | What |
|---|---|
| `~/.local/share/ghost/` | the ghost home: `instructions.md`; `conversation/`, the one conversation (its log, attachments, and the directory the ghost's commands run in) |
| `~/.config/ghost/config.json` | daemon config (port, ghost home, remote owner and apps, `model`, your choice of a cloud model, and `events`, the apps whose new mail and messages the ghost is told of), and `ghost`, the address of a ghost on another machine, which `ghost use` writes — optional; a missing file is fine, a malformed one or an unknown key is an error |
| `~/.config/ghost/hooks.json` | hook configuration, also edited with `ghost hooks` |
| `~/.local/state/ghost/api-token` | the daemon bearer token |
| `~/.local/state/ghost/push.json` | the devices that get alerts, with their keys |
| XDG Pictures | browser screenshots, unless you name another destination |

`GHOST_HOME` moves the ghost home, `GHOSTD_CONFIG` the config file, and
`GHOSTD_API_TOKEN_FILE` the API token file.
`GHOSTD_PORT` moves the port the daemon binds on `127.0.0.1` and the CLI and
bar dial (7717 by default).

Nothing in that list is owned by pacman. Upgrading or removing the package
leaves the ghost home, the conversation, tokens, and your documents untouched.

## 9. Optional, once you are talking

- **Use websites.** Install agent-browser; `ghost help browser` covers signed-in Chromium
  setup, shared-session tab locking, and cleanup.
- **Talk instead of typing.** Omarchy's dictation types into the bar's
  prompt as into any app; the prompt shows the key that starts it. Ghost adds no speech stack of its own.
- **Hooks.** [hooks.md](hooks.md); a ghost can write its own with `ghost hooks`.
- **Remote access.** Tailscale Serve is the opt-in: `tailscale serve --bg --https=443 http://127.0.0.1:7717`
  turns it on and `tailscale serve --https=443 off` turns it off. `ghost
  status` then prints the summonghost.com link that adds this machine to the
  page, the phone client ([mobile](mobile.md)); your other computers reach it
  with their own bar and `ghost` command ([From another machine](#from-another-machine)).
  Only your own login gets in. On a
  phone, the camera attaches photos; dictate
  with the keyboard's own mic.

## 10. If something is wrong

| Symptom | Check |
|---|---|
| `cannot reach ghostd` / "ghostd is not answering" | `systemctl --user status ghostd.service`; `journalctl --user -u ghostd -e` |
| `unauthorized` (exit 4) | `ghostd api-token` as the owner; the bar and CLI read `~/.local/state/ghost/api-token` |
| A turn fails at once | `ghost model` says what answers, or that nothing does; `journalctl --user -u ghostd -e` has the error |

After an upgrade, restart the daemon to load the new build:

```sh
systemctl --user restart ghostd.service
```
