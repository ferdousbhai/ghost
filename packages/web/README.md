# `summonghost.com` (`packages/web`)

Phone and browser client for reaching Ghost on your tailnet machines directly over Tailscale, plus an optional Google-authenticated Cloudflare Worker for syncing device hostnames and managing custom Google Cloud L4 Ghost training runs. Owner setup lives in [docs/mobile.md](../../docs/mobile.md); daemon-side CORS/Tailscale checks live in `packages/daemon/src/server.rs` and `remote.rs`.

## Codebase index

| Path | Owns |
|---|---|
| `public/index.html`, `public/app.css` | Mobile-first (390 px, two-column >= 900 px) shell following `prefers-color-scheme` with Machines, Chat, and Train views |
| `public/js/app.js` | Machine list (`#/`), `#add=` confirmation dialog, chat view (`#/<host>`), train view routing (`#/train`), composer, photo upload, For you drawer |
| `public/js/account.js` | Optional Google Sign-In chrome, cloud machine sync push/pull, and Google Cloud training run manager |
| `public/js/thread.js` | Pure transcript/turn-wire projection (`fold` + `thread`), paging (30 msgs/page), question stripping |
| `public/js/markdown.js` | Safe DOM-node Markdown + two-color diff renderer (never `innerHTML` on model text) |
| `public/js/tool-call.js` | Normalized tool-call summaries and `update_steps` rendering |
| `public/js/net.js` | Direct `https://<host>.ts.net/api/*` fetches + cross-origin failure diagnosis |
| `public/js/push.js`, `public/sw.js` | Browser-generated VAPID key (`summonghost.push.v1`), per-machine push registration, app-shell cache (`SHELL`), notification tagging/focus suppression |
| `public/js/store.js` | `localStorage` (`summonghost.machines.v1`) machine/removed list plus deterministic `mergeMachines()` for optional cloud sync (never stores conversation text) |
| `worker/` (`index.js`, `auth.js`, `crypto.js`, `machines.js`, `gcp.js`, `training.js`, `validate.js`, `test.mjs`) | Zero-dependency ES-module Cloudflare Worker: Google OAuth 2.0 + PKCE S256, D1 sessions and device sync, R2 streaming shards/GGUF artifacts, ephemeral GCP Compute Engine L4 VM orchestration |
| `schema.sql`, `worker.json`, `public/_headers` | Cloudflare D1 schema (`summonghost`), Build Output Worker config (D1 `DB`, R2 `TRAINING_BUCKET`, static `ASSETS`), and strict CSP |
| `check.html`, `check.sh` | Headless Chromium UI checks plus `node --test worker/test.mjs` (part of `.githooks/verify`) |
| `publish.sh` | Deploys `public/` and `worker/` via `cf deploy --prebuilt` (no Wrangler, no `node_modules`) |

## Architecture and gotchas

- **Zero-login local-first chat**: signed-out users never hit the Worker backend; the browser calls each machine's `https://<machine>.<tailnet>.ts.net[:port]/api/*` directly over Tailscale Serve. Conversations, photos, and push keys never touch Cloudflare servers, even when signed in.
- **Optional Google account**: signing in via `/auth/google` (Authorization Code + PKCE S256, `HttpOnly; Secure; SameSite=Lax` hashed D1 session cookie) unlocks cross-device `.ts.net` machine sync (`/api/account/machines`) and Google Cloud L4 training run management (`/api/training/runs`).
- **Isolated ephemeral GCP L4 VMs**: hosted GPU launches are gated by `CLOUD_TRAIN_ALLOWLIST` and capped at 1 active VM per user with a 3-hour `maxRunDuration`. Each VM receives `serviceAccounts: []` (zero GCP IAM permissions) and a single run-scoped bearer token; the Worker deletes the VM immediately on terminal callback or user cancel.
- **Strict rules**: zero third-party JS/fonts/CDNs, zero inline `style=` attributes in HTML, zero Wrangler or `node_modules`, service worker caches only `SHELL` and never intercepts `/api/*`, `/auth/*`, or `*.ts.net`.

## Secrets (set via `cf workers secrets update`)

- `SESSION_SECRET`: 32-byte random secret signing short-lived OAuth state/PKCE cookies.
- `GCP_SERVICE_ACCOUNT_JSON`: least-privilege GCP trainer SA (`roles/compute.instanceAdmin.v1` + `roles/iam.serviceAccountUser`).
- `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`: Google OAuth 2.0 Web Client with Authorized Redirect URI `https://summonghost.com/auth/google/callback`.

## Check and publish

```sh
bash packages/web/check.sh             # headless Chromium + Worker tests
bash packages/web/publish.sh --dry-run # preview cf deploy --prebuilt diff
bash packages/web/publish.sh           # publish HEAD via cf alone
```
