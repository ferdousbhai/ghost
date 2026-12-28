# Work from a phone

Phone client: [summonghost.com](https://summonghost.com) (direct Tailscale chat with zero server chat storage or required account; optional Google Sign-In adds device-list sync and cloud model training; technical details in [packages/web/README.md](../packages/web/README.md)).

## Setup

1. Enable HTTPS certificates in Tailscale admin console (`DNS -> HTTPS Certificates`) and set operator if prompted (`sudo tailscale set --operator=$USER`).
2. Expose `ghostd` over HTTPS (`tailscale serve` HTTP is rejected because the page is HTTPS):
   ```sh
   tailscale serve --bg --https=443 http://127.0.0.1:7717
   ```
   Disable anytime with `tailscale serve --https=443 off`.
3. Open the `https://summonghost.com/#add=<hostname>` link printed by `ghost status` on a phone signed into the same tailnet. Once one machine answers, the page discovers your other tailnet ghosts automatically.

Gotchas:
- The host machine must stay awake, logged in, and online.
- Chrome asks once to allow Local Network Access.
- Only your own Tailscale login is admitted. To block web access while keeping remote `ghost` CLI / `ghost-bar`, set `"remote": { "apps": [] }` in `~/.config/ghost/config.json`.
- Replies are marked read only while that machine's chat is visible and focused.

## Completion alerts (Web Push)

Enable **"Alert this device when a ghost finishes"** on the machines screen. One switch covers every machine you own.

- **iPhone gotcha**: Safari allows Web Push only after adding SummonGhost to the Home Screen and opening it from there.
- Each machine encrypts and posts alerts directly to your browser's push service (Apple/Google/Mozilla/Microsoft); `summonghost.com` sees nothing. Cancelled turns stay quiet; offline devices receive alerts up to 24 h later; failed sends are logged, not retried.

## Remote desktop

Ghost does not stream the desktop or take remote input; use [wayvnc](https://github.com/any1/wayvnc) separately if needed.
