# `summonghost.com` (`packages/web`)

Phone and browser client for reaching Ghost on your tailnet machines directly over Tailscale, plus an optional Google-authenticated Cloudflare Worker for syncing device hostnames and consolidating `For you` personal judgment (`ghost-decision-0.8b`) overnight. Owner setup lives in [docs/mobile.md](../../docs/mobile.md); daemon-side CORS/Tailscale checks live in `packages/daemon/src/server.rs` and `remote.rs`.

## Codebase index

| Path | Owns |
|---|---|
| `public/index.html`, `public/app.css` | Mobile-first (390 px, two-column >= 900 px) shell following `prefers-color-scheme` with Machines, Chat, and Account (`For you memory`) dialog |
| `public/js/app.js` | Machine list (`#/`), `#add=` confirmation dialog, chat view (`#/<host>`), `#for-you` drawer (with reversible `✓` Done, `Zz` Snooze, and `✕` Dismiss + Undo), composer, photo upload |
| `public/js/account.js` | Optional Google Sign-In chrome, cloud machine sync, `For you memory` progress/receipts/overnight toggle/undo, `$5/month` & `$49/year` Stripe subscription checkout, and `SG_API_KEY` CLI linking |
| `public/js/thread.js` | Pure transcript/turn-wire projection (`fold` + `thread`), paging (30 msgs/page), question stripping |
| `public/js/markdown.js` | Safe DOM-node Markdown + two-color diff renderer (never `innerHTML` on model text) |
| `public/js/tool-call.js` | Normalized tool-call summaries and `update_steps` rendering |
| `public/js/net.js` | Direct `https://<host>.ts.net/api/*` fetches + cross-origin failure diagnosis |
| `public/js/push.js`, `public/sw.js` | Browser-generated VAPID key (`summonghost.push.v1`), per-machine push registration, app-shell cache (`SHELL`), notification tagging/focus suppression |
| `public/js/store.js` | `localStorage` (`summonghost.machines.v1`) machine/removed list plus deterministic `mergeMachines()` for optional cloud sync (never stores conversation text) |
| `worker/` (`index.js`, `auth.js`, `billing.js`, `memory.js`, `keys.js`, `crypto.js`, `machines.js`, `gcp.js`, `training.js`, `validate.js`, `test.mjs`) | Zero-dependency ES-module Cloudflare Worker: Google OAuth 2.0 + PKCE S256, `sg_live_...` API keys, `/api/account/memory`, Stripe Subscription Checkout + HMAC webhook, Earned First Awakening (`>=25` distinct overrides), R2 10-adapter vault + immediate input shard deletion, ephemeral GCP L4 VM orchestration |
| `schema.sql`, `worker.json`, `public/_headers` | Cloudflare D1 schema (`summonghost`), Build Output Worker config (D1 `DB`, R2 `TRAINING_BUCKET`, static `ASSETS`), and strict CSP |
| `check.html`, `check.sh` | Headless Chromium UI checks plus `node --test worker/test.mjs` (part of `.githooks/verify`) |
| `publish.sh` | Deploys `public/` and `worker/` via `cf deploy --prebuilt` (no Wrangler, no `node_modules`) |

## Architecture and gotchas

- Signed-out users never hit the Worker backend; the browser calls each machine's `https://<machine>.<tailnet>.ts.net[:port]/api/*` directly over Tailscale Serve. Conversations, photos, and push keys never touch Cloudflare servers, even when signed in.
- Hosted consolidation targets ONLY `ghost-decision-0.8b` (`538d9c86bae4a89ed9b413226da9ce9cedd714b6`, `~10.8 MiB` `ghost-decision-0.8b-lora.gguf` overlay). Each run mixes overrides (`<=20%` cap) with the 6,700-row offline base replay and enforces `promote.py` (`--lora-only --gpu-eval --promote-gate`); failed gates report `failed_gate` without uploading weights.
- Uploaded R2 input shards are deleted immediately on every terminal state (`succeeded`, `failed`, `failed_gate`, `cancelled`, `preempted`); up to the 10 most recent promoted adapters per user are retained for multi-device sync and `Undo`.
- Outcome-gated billing: 1 Earned First Awakening at `>=25` distinct overrides (`$0`, marked used only on `succeeded`), then `$5/month` or `$49/year` Stripe subscription (or `$1.50` legacy credit fallback charged only on `succeeded`).
- Keep zero third-party JS/fonts/CDNs, zero inline `style=` attributes in HTML, zero Wrangler or `node_modules`, and a service worker that caches only `SHELL` and never intercepts `/api/*`, `/auth/*`, or `*.ts.net`.

## Secrets (set via `cf workers secrets update`)

- `SESSION_SECRET`: 32-byte random secret signing short-lived OAuth state/PKCE cookies.
- `GCP_SERVICE_ACCOUNT_JSON`: least-privilege GCP trainer SA (`roles/compute.instanceAdmin.v1` + `roles/iam.serviceAccountUser`).
- `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`: Google OAuth 2.0 Web Client with Authorized Redirect URI `https://summonghost.com/auth/google/callback`.
- `STRIPE_SECRET_KEY` and `STRIPE_WEBHOOK_SECRET`: Stripe live/test secret key and webhook signing secret for `https://summonghost.com/api/billing/stripe-webhook` (also routed at `/api/billing/webhook`).

## Check and publish

```sh
bash packages/web/check.sh             # headless Chromium + Worker tests
bash packages/web/publish.sh --dry-run # preview cf deploy --prebuilt diff
bash packages/web/publish.sh           # publish HEAD via cf alone
```
