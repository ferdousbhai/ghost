# `summonghost.com` (`packages/web`)

Phone and browser client for reaching Ghost on your tailnet machines directly over Tailscale, plus an optional Google-authenticated Cloudflare Worker for syncing device hostnames and running Tinker-style prepaid LoRA training on Google Cloud L4 GPUs. Owner setup lives in [docs/mobile.md](../../docs/mobile.md); daemon-side CORS/Tailscale checks live in `packages/daemon/src/server.rs` and `remote.rs`.

## Codebase index

| Path | Owns |
|---|---|
| `public/index.html`, `public/app.css` | Mobile-first (390 px, two-column >= 900 px) shell following `prefers-color-scheme` with Machines, Chat, and Train views |
| `public/js/app.js` | Machine list (`#/`), `#add=` confirmation dialog, chat view (`#/<host>`), train view routing (`#/train`), composer, photo upload, For you drawer |
| `public/js/account.js` | Optional Google Sign-In chrome, cloud machine sync, prepaid credit balance/top-ups, live cost quote, `SG_API_KEY` manager, and Google Cloud training run console |
| `public/js/thread.js` | Pure transcript/turn-wire projection (`fold` + `thread`), paging (30 msgs/page), question stripping |
| `public/js/markdown.js` | Safe DOM-node Markdown + two-color diff renderer (never `innerHTML` on model text) |
| `public/js/tool-call.js` | Normalized tool-call summaries and `update_steps` rendering |
| `public/js/net.js` | Direct `https://<host>.ts.net/api/*` fetches + cross-origin failure diagnosis |
| `public/js/push.js`, `public/sw.js` | Browser-generated VAPID key (`summonghost.push.v1`), per-machine push registration, app-shell cache (`SHELL`), notification tagging/focus suppression |
| `public/js/store.js` | `localStorage` (`summonghost.machines.v1`) machine/removed list plus deterministic `mergeMachines()` for optional cloud sync (never stores conversation text) |
| `worker/` (`index.js`, `auth.js`, `billing.js`, `keys.js`, `crypto.js`, `machines.js`, `gcp.js`, `training.js`, `validate.js`, `test.mjs`) | Zero-dependency ES-module Cloudflare Worker: Google OAuth 2.0 + PKCE S256, `sg_live_...` API keys, Stripe Checkout + HMAC webhook + atomic D1 prepaid credit ledger, R2 streaming shards/checkpoints/GGUFs, ephemeral GCP L4 VM orchestration |
| `schema.sql`, `worker.json`, `public/_headers` | Cloudflare D1 schema (`summonghost`), Build Output Worker config (D1 `DB`, R2 `TRAINING_BUCKET`, static `ASSETS`), and strict CSP |
| `check.html`, `check.sh` | Headless Chromium UI checks plus `node --test worker/test.mjs` (part of `.githooks/verify`) |
| `publish.sh` | Deploys `public/` and `worker/` via `cf deploy --prebuilt` (no Wrangler, no `node_modules`) |

## Architecture and gotchas

- **Zero-login local-first chat**: signed-out users never hit the Worker backend; the browser calls each machine's `https://<machine>.<tailnet>.ts.net[:port]/api/*` directly over Tailscale Serve. Conversations, photos, and push keys never touch Cloudflare servers, even when signed in.
- **Zero free hosted compute or R2 storage**: every non-house account starts at `$0.00` credit. Hosted training reserves estimated token cost (`$1.50 / 1M` tok Decision 0.8B, `$4.00 / 1M` tok Agent 4B on Spot; `1.5x` on Dedicated) atomically from D1 before writing to R2 or launching a VM, settles exact tokenizer-counted tokens on completion, and refunds unused reserve. R2 lifecycle rules auto-delete `shards/` after 7 days and `artifacts/` + `checkpoints/` after 30 days.
- **Tinker-style API keys & LoRA checkpoints**: users can mint `sg_live_...` API keys (`Authorization: Bearer sg_live_...`) for headless CLI/flywheel automation, download both `.gguf` weights and `lora.tar.gz` checkpoints, and chain runs via `parentRunId`.
- **Isolated ephemeral GCP L4 VMs**: capped at 1 active VM per user with a 3-hour `maxRunDuration`, `serviceAccounts: []` (zero GCP IAM permissions), and a single run-scoped bearer token; the Worker deletes the VM immediately on terminal callback or user cancel.
- **Strict rules**: zero third-party JS/fonts/CDNs, zero inline `style=` attributes in HTML, zero Wrangler or `node_modules`, service worker caches only `SHELL` and never intercepts `/api/*`, `/auth/*`, or `*.ts.net`.

## Secrets (set via `cf workers secrets update`)

- `SESSION_SECRET`: 32-byte random secret signing short-lived OAuth state/PKCE cookies.
- `GCP_SERVICE_ACCOUNT_JSON`: least-privilege GCP trainer SA (`roles/compute.instanceAdmin.v1` + `roles/iam.serviceAccountUser`).
- `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`: Google OAuth 2.0 Web Client with Authorized Redirect URI `https://summonghost.com/auth/google/callback`.
- `STRIPE_SECRET_KEY` and `STRIPE_WEBHOOK_SECRET`: Stripe live/test secret key and webhook signing secret for `https://summonghost.com/api/billing/webhook` (`checkout.session.completed`).

## Check and publish

```sh
bash packages/web/check.sh             # headless Chromium + Worker tests
bash packages/web/publish.sh --dry-run # preview cf deploy --prebuilt diff
bash packages/web/publish.sh           # publish HEAD via cf alone
```
