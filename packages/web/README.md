# The summonghost.com page

[summonghost.com](https://summonghost.com) is how an owner reaches Ghost on
their machines from a phone or any other device on their tailnet; a machine
with Ghost installed can use its own bar and `ghost` command instead
([CONTRACTS.md](../../CONTRACTS.md#a-ghost-on-another-machine)). Each machine
has one ghost and one continuous conversation, so the page has two screens like
a messaging app: the machine list and one machine's chat at `#/<host>`.

Owners' instructions are in [docs/mobile.md](../../docs/mobile.md).

## Design

### Architecture and setup

Cloudflare serves `public/` as static assets (a Worker with assets and no
script). The site stores nothing of anyone's and has no accounts, cookies,
analytics, or server code; adding any of these is a product decision for the
owner.

The browser calls `https://<machine>.<tailnet>.ts.net[:port]/api/...` directly
on each machine's `ghostd` through Tailscale Serve, which stamps the caller's
Tailscale login; `ghostd` admits the owner by that identity with no token,
sign-in, pairing, or credentials. Ghost's side of the contract is in
[`CONTRACTS.md`](../../CONTRACTS.md): `remote.apps` admits
`https://summonghost.com` with CORS and Private-Network preflight,
`GET /api/remote/machines` lists the owner's other machines, and the rest is
the daemon API and turn wire. Change both sides in one commit.

Because the page is published when the owner approves and packages reach
machines later, the page can be ahead of a machine's Ghost. Until 1.0 it
targets the current release only, and a machine it cannot talk to is told to
update Ghost.

One-time setup per machine is Tailscale's
`tailscale serve --bg --https=443 http://127.0.0.1:7717`, followed by the
`https://summonghost.com/#add=<host>` link printed by `ghost status`. Hosts are
`host[:port]` and must end in `.ts.net`. After reaching one machine as owner,
the page asks `/api/remote/machines` and probes each online host's
`/api/remote/whoami`, listing each that answers as owner.

### Machine list

Each row represents one machine, showing its name, the last message's words and
time, an unread mark, `asks` while the ghost's question is open, "working…"
while a turn runs, and a menu to remove the machine. `GET /api/conversation`
provides the time and status marks; because its `preview` is the conversation's
first words, the last message is read from the transcript's last entry.
`localStorage` (`summonghost.machines.v1`) keeps each machine's `host`, `role`,
`ghost` presence flag, and `seen` timestamp, wrapped in `try`/`catch` so the
page still works without storage; no conversation text is stored. Removed hosts
are remembered so discovery does not re-add them. Offline machines stay listed
with their last-seen time. A link to a machine not listed stays in the address
bar and prompts to add it.

### Chat and working steps

A chat is one continuous thread: owner bubbles on the right, ghost bubbles on
the left, newest at the bottom. It opens on the newest 30 messages; scrolling
up (or tapping "Earlier messages") loads the previous page while preserving
scroll position, and new arrivals auto-scroll only when the reader is already
at the bottom. Transcript entries carry no timestamps, so bubbles show none.

A turn's working is folded rather than omitted. A ghost bubble closes at its
words; reasoning, handoff notes, and commands sit in a `<details>` block above
it ("Thought, ran 3 commands, 1 failed") that opens in order with full command
output. Working with no words yet uses the same line without a bubble, and a
stop hook's continuation is its own folded line. Running turns render through
the same pipeline as finished ones ([`thread.js`](public/js/thread.js): `fold`
turns wire events into transcript-shaped messages, `thread` turns those into
bubbles), so a fold opened mid-turn stays open once the transcript replaces it.
Below the thread, a typing bubble shows the current command and elapsed time.
Under an answer sit the cards of what the ghost looked at
(`CONTRACTS.md` "Sources"): app, title, sender/date, and opening text, with
remaining items folded; items live on the machine, so cards do not open
anything here.

The chat supports the turn wire; photos shrunk and uploaded on send; the
follow-up queue (while a turn runs, the send button queues text or stops the
turn when the composer is empty); stopping, which returns queued text to the
composer; changed Markdown documents rendered as their name above two-colour
`diff` blocks; open questions with recommended-first option buttons (and
descriptions) above a "Type something" composer while hiding the duplicate
numbered list on the active bubble (answered questions keep their numbered list
as the record); read marking only while the page is visible and focused; and
starting over behind the chat menu and a confirmation dialog noting that the
conversation moves to that machine's Trash.

### Alerts and errors

Web Push ([`push.js`](public/js/push.js)) runs without a site backend: the
browser generates a signing key (`localStorage` key `summonghost.push.v1`),
subscribes, and registers both with each machine reached as owner, and each
machine's `ghostd` encrypts and sends its own alerts
(`CONTRACTS.md` "Push alerts"). The service worker suppresses alerts while that
machine's chat is open and focused, opens it on tap, and tags each alert by
machine so a machine's newer alert replaces only its own older one.

Because browsers hide why a cross-origin fetch failed, [`net.js`](public/js/net.js)
diagnoses errors by elimination: denied `local-network` permission; a `no-cors`
probe succeeding (meaning Ghost is outdated or `remote.apps` excludes this
origin); otherwise unreachable. A `401` means not the owner. When every machine
is unreachable, a banner asks whether Tailscale is connected.

## Rules

- Serve everything from `public/`, without third-party JavaScript, external
  fonts, or a CDN.
- Keep the strict CSP in [`public/_headers`](public/_headers): `script-src
  'self'`, `style-src 'self'` (no inline style attributes in markup; setting
  styles from JS is fine), and `connect-src 'self' https://*.ts.net:*`.
- Plain HTML, CSS, and JS modules, with no build step and no package manager.
- The service worker caches the app shell (its `SHELL` list) and nothing
  else, and never touches requests to machines.
- Light and dark both follow `prefers-color-scheme`. Lay out for phones first
  (390px), and use two columns from 900px.
- No test writes to a real ghost: its one conversation is the owner's. Walk the
  page against a scratch `ghostd` (below).

## Check and publish

```sh
bash packages/web/check.sh             # part of the gate
bash packages/web/publish.sh --dry-run # what a publish would change
bash packages/web/publish.sh           # publish HEAD's page, and wait for it
```

`check.sh` runs [`check.html`](check.html) in headless Chromium: every script
parses, the service worker's list names exactly the files that exist and an
alert is tagged by its machine, machine names normalize, and
[`thread.js`](public/js/thread.js) holds: the route, the bubbles a transcript
makes and their folded working, the last bubble without an open question's
numbered answers, a running turn's events against the transcript
they become, paging, and the list's times.

Publishing is the owner's call, like a release. `publish.sh` deploys
`public/` as the Cloudflare Worker `summonghost`, which has no script and
only serves those files, with Cloudflare's `cf` alone
([`worker.json`](worker.json) is the Worker's settings, and names
summonghost.com and www as its domains): it writes the Build Output that
`cf deploy --prebuilt` uploads, so there is no wrangler and no `package.json`.

A machine only admits the `https://summonghost.com` origin, and only with the
identity Tailscale Serve stamps. Before publishing, walk the page on loopback
against scratch `ghostd` instances (never the owner's):

- a scratch `ghostd` per machine, started as
  [`packages/bar/dev/stand-in.sh`](../bar/dev/stand-in.sh) does, with
  `remote.owner` set in its config so Tailscale is not queried, and a scripted
  model server recorded as one Omarchy's engine set up;
- one small TLS server standing in for both ends: for `summonghost.com` it
  serves `public/` with the headers of [`_headers`](public/_headers), the CSP
  included; for each `<machine>.<tailnet>.ts.net` it proxies to that `ghostd`
  and stamps `Tailscale-User-Login`, exercising the daemon's real Origin, CORS,
  and identity checks;
- headless Chromium over CDP on its own profile, with `--host-resolver-rules`
  mapping those names to the TLS server and everything else to `~NOTFOUND`, and
  `--ignore-certificate-errors`.

On the live site, granting `local-network` over CDP (`Browser.setPermission`,
`Browser.grantPermissions`) may leave it denied; setting
`profile.content_settings.exceptions.local_network` for
`https://summonghost.com:443,*` to `"setting": 1` in the stopped profile's
`Default/Preferences` works. Enable `Emulation.setFocusEmulationEnabled` so
read marking runs.

## Not yet verified

- The collapsible "For you" drawer (`/api/for-you`, Refresh, dismiss) and folded
  `<for-you>` transcript items: written, checked by `check.sh`, and not yet
  looked at in a live browser or published.
- The composer saying "Message (cloud model)" for a machine whose ghost a
  cloud model answers (`model.where` in `GET /api/ghost`): written, and not
  yet looked at in a browser.
- The one-chat page on the live site, through a real Tailscale Serve, and on
  a real phone.
- iPhone Safari: it has no Local Network Access prompt, and its behaviour with
  a public origin calling a tailnet address is unknown.
- Discovery listing a second machine: `/api/remote/machines` answers the
  page, but no other machine of the owner's ran Ghost when it was tried.
- Alerts on a real phone, Apple's push service, and an alert arriving with
  the page closed. Checked on 2026-11-25 in desktop Chromium only (Google push
  service, test alert and real turn alert shown by the service worker). Alerts
  from two machines keeping separate tags is checked in `check.html` only.
