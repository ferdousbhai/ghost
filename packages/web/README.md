# `summonghost.com` (`packages/web`)

Static phone/browser client for reaching Ghost on your tailnet machines (no backend, no accounts, no build step). Owner setup lives in [docs/mobile.md](../../docs/mobile.md); daemon-side CORS/Tailscale checks live in `packages/daemon/src/server.rs` and `remote.rs`.

## Codebase index

| Path | Owns |
|---|---|
| `public/index.html`, `public/app.css` | Mobile-first (390 px, two-column >= 900 px) shell following `prefers-color-scheme` |
| `public/js/app.js` | Machine list (`#/`), `#add=` confirmation dialog, chat view (`#/<host>`), composer, photo upload, For you drawer, lane/question UI |
| `public/js/thread.js` | Pure transcript/turn-wire projection (`fold` + `thread`), paging (30 msgs/page), question stripping |
| `public/js/markdown.js` | Safe DOM-node Markdown + two-color diff renderer (never `innerHTML` on model text) |
| `public/js/tool-call.js` | Normalized tool-call summaries and `update_steps` rendering |
| `public/js/net.js` | Direct `https://<host>.ts.net/api/*` fetches + cross-origin failure diagnosis |
| `public/js/push.js`, `public/sw.js` | Browser-generated VAPID key (`summonghost.push.v1`), per-machine push registration, app-shell cache (`SHELL`), notification tagging/focus suppression |
| `public/js/store.js` | `localStorage` (`summonghost.machines.v1`) machine/removed list (wrapped in `try`/`catch`; never stores conversation text) |
| `public/_headers`, `worker.json` | Strict CSP (`script-src 'self'`, `style-src 'self'`, `connect-src 'self' https://*.ts.net:*`) and Cloudflare static-asset Worker config |
| `check.html`, `check.sh` | Headless Chromium unit/contract checks (part of `.githooks/verify`) |
| `publish.sh` | Deploys `public/` via `cf deploy --prebuilt` (owner's go only) |

## Architecture and gotchas

- **Zero server**: browser calls each machine's `https://<machine>.<tailnet>.ts.net[:port]/api/*` directly; Tailscale Serve stamps the caller's identity (no token/cookies). Pre-1.0, the published page targets only the current daemon release. Change daemon + web contracts in one commit.
- **Same pipeline live and settled**: `thread.js` `fold()` turns live SSE events into transcript-shaped messages before `thread()` builds bubbles, so expanded `<details>` working folds stay open when the settled transcript replaces the stream.
- **Cross-origin error diagnosis (`net.js`)**: browsers hide cross-origin failure causes, so `net.js` distinguishes denied `local-network` permission, a succeeding `no-cors` probe (outdated Ghost or excluded `remote.apps` origin), `401` (wrong tailnet user), and unreachable host.
- **Strict rules**: zero third-party JS/fonts/CDNs, zero inline `style=` attributes in HTML (JS style mutation is allowed), zero build tools/Wrangler/package managers, service worker caches only `SHELL` and never intercepts tailnet API calls.
- **Cards**: Sources and changed-document links render as display-only text on the page (files live on the remote machine).

## Check, local loopback walk, and publish

```sh
bash packages/web/check.sh             # headless Chromium tests (required by gate)
bash packages/web/publish.sh --dry-run # preview deploy diff
bash packages/web/publish.sh           # publish HEAD (owner's go only; uses `cf` alone)
```

Before publishing, test against scratch `ghostd` instances (never the owner's): run a loopback TLS proxy serving `public/` (with `_headers`) for `summonghost.com` and proxying `*.ts.net` to scratch `ghostd` (`remote.owner` set) with `Tailscale-User-Login` stamped; drive headless Chromium with `--host-resolver-rules` and `--ignore-certificate-errors`.
- **CDP gotcha**: `Browser.grantPermissions` may leave `local-network` denied; set `profile.content_settings.exceptions.local_network["https://summonghost.com:443,*"].setting = 1` in the stopped profile's `Default/Preferences` and enable `Emulation.setFocusEmulationEnabled` so read-marking triggers.

## Not yet verified

- Collapsible For you drawer (`/api/for-you`, Refresh, dismiss) and folded `<for-you>` transcript items in a live browser (tested in `check.sh` only; unpublished).
- Cloud composer label (`Message (cloud model)`) in a live browser.
- Live `summonghost.com` through real Tailscale Serve on a physical phone, iPhone Safari Local Network Access behavior, multi-machine discovery on a second live machine, and Apple Push / closed-page Web Push delivery (desktop Chromium + Google Push verified 2026-11-25; multi-machine alert tagging tested in `check.html` only).
