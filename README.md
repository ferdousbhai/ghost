# Ghost

> **Resumed on 2026-11-24 with a narrower aim.** See
> [docs/status.md](https://github.com/ferdousbhai/ghost/blob/master/docs/status.md).

**Your ghost in the shell over your own data: mail, chats, calendar, notes,
photos etc. Local model if your hardware supports it, with your existing AI
subscription also supported.** Ghost runs on
[Omarchy](https://omarchy.org) and works for you, not only answers you: it
handles your notes, reminders, mail, chats, files and photos through the apps
that already hold them, hands long work to workers in the background, and,
once you turn on its daily review, looks through what came in for what waits
on you and fixes what it can before it tells you. A turn runs on a model
Omarchy has set up on the machine, so none of it leaves the computer; or,
where you choose it, on a cloud model.

Talk to it from its bar at the bottom of the screen or the terminal; a ghost
has one conversation, and both are in it:

```sh
ghost say "What should I focus on today?"
ghost say "Continue that thought."
```

The model acts through a shell, and asks you with answers to pick from. Work that takes longer than a minute
runs as a background worker, often a coding agent you already have (Claude Code, Codex or Antigravity), and
reports back into the conversation when it is done.
Notes are Markdown in the owner's Documents directory, never indexed or
injected. A ghost can maintain its own code
([docs/self-maintenance.md](docs/self-maintenance.md)), and the
[summonghost.com](https://summonghost.com) page ([`packages/web`](https://github.com/ferdousbhai/ghost/blob/master/packages/web/README.md)) reaches it from a phone over an
opt-in Tailscale Serve address.

Install it from Omarchy's package repository with `omarchy pkg add ghost`,
then follow [getting started](docs/getting-started.md) (ten minutes) to start
it and have a first conversation. The stable boundaries, and why they are
where they are, are in [CONTRACTS.md](CONTRACTS.md).

License: Apache-2.0
