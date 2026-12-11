# Ghost

> **Pivoted on 2026-12-11:** sharp local **For you** triage + pure-Rust decision
> engine + `agy`-backed turns. See
> [docs/status.md](https://github.com/ferdousbhai/ghost/blob/master/docs/status.md).

**Your always-on local ghost over your own data: mail, chats, calendar,
reminders, notes, and GitHub.** Ghost runs on [Omarchy](https://omarchy.org)
as a lightweight native Rust daemon (`ghostd`, zero Node.js dependency) paired
with a fast cloud or local decision model (`google/gemini-decision-1` or a
native `llama.cpp` `/v1/systemone` model) that curates a live **For you** badge,
grouped triage card, 1-click reversible actions, and Undo ledger right in the
Omarchy bar. Conversational turns run on either Omarchy's installed `agy` over
ACP or a pure-Rust local five-tool agent through the bottom-of-screen bar
(`ghost-bar`), the terminal (`ghost`), or your phone
([summonghost.com](https://summonghost.com) over Tailscale).

Talk to it from its bar at the bottom of the screen or the terminal; a ghost
has one conversation, and every surface is in it:

```sh
ghost for-you
ghost say "What should I focus on today?"
ghost say "Continue that thought."
```

Notes and reminders are plain Markdown in the owner's Documents directory,
never indexed or injected. A ghost can maintain its own code
([docs/self-maintenance.md](docs/self-maintenance.md)), and the
[summonghost.com](https://summonghost.com) page
([`packages/web`](packages/web/README.md)) reaches it from a phone over an
opt-in Tailscale Serve address.

Install it from Omarchy's package repository with `omarchy pkg add ghost`,
then follow [getting started](docs/getting-started.md) (ten minutes) to start
it and have a first conversation. The stable boundaries, and why they are
where they are, are in [CONTRACTS.md](CONTRACTS.md).

License: Apache-2.0
