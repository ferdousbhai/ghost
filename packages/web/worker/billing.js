/**
 * Tinker-style prepaid credit ledger and Stripe Checkout integration.
 * Pure REST + Web Crypto HMAC-SHA256 webhook verification (zero npm deps).
 *
 * Invariants:
 * - Zero free hosted compute: every non-house user must have prepaid balance >= quote.
 * - Atomic reserve (`WHERE credit_cents >= ?`) prevents double-spend races.
 * - Atomic idempotent settle (`WHERE settled_at IS NULL`) prevents double-refunds.
 * - Idempotent webhook credit (`external_ref UNIQUE`) prevents double-credits.
 */
import { apiError, assertSameOriginIfCookie, isHouseUser, json } from "./auth.js";
import { randomHex, timingSafeEqual } from "./crypto.js";
import {
  computeFinalCharge,
  formatTopupLabel,
  MAX_TOPUP_CENTS,
  MIN_TOPUP_CENTS,
  parseTopupCents,
  QUICK_TOPUP_DOLLARS,
} from "./validate.js";

const STRIPE_API = "https://api.stripe.com/v1";
const WEBHOOK_TOLERANCE_SEC = 300;
const enc = new TextEncoder();

export function isStripeConfigured(env) {
  return Boolean(env?.STRIPE_SECRET_KEY && env?.STRIPE_WEBHOOK_SECRET);
}

async function hmacSha256Hex(secret, message) {
  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(String(secret)),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = new Uint8Array(await crypto.subtle.sign("HMAC", key, enc.encode(message)));
  return Array.from(sig, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** Verifies Stripe-Signature (`t=...,v1=...`) with replay window and constant-time compare. */
export async function verifyStripeSignature(secret, header, rawBody, nowSec = Math.floor(Date.now() / 1000)) {
  if (!secret || !header) return false;
  let timestamp = 0;
  const sigs = [];
  for (const part of String(header).split(",")) {
    const [k, v] = part.split("=");
    if (k === "t") timestamp = Number(v);
    else if (k === "v1" && v) sigs.push(v.toLowerCase());
  }
  if (!Number.isFinite(timestamp) || timestamp <= 0 || !sigs.length) return false;
  if (Math.abs(nowSec - timestamp) > WEBHOOK_TOLERANCE_SEC) return false;
  const expected = await hmacSha256Hex(secret, `${timestamp}.${rawBody}`);
  return sigs.some((s) => timingSafeEqual(s, expected));
}

export async function getUserCreditCents(env, userId) {
  const row = await env.DB.prepare("SELECT credit_cents FROM users WHERE id = ?1").bind(userId).first();
  return Number(row?.credit_cents) || 0;
}

/** Atomically reserves prepaid credits before launching a cloud training run. */
export async function reserveCredits(env, userId, amountCents, runId, note = "") {
  const now = Date.now();
  const upd = await env.DB.prepare(
    "UPDATE users SET credit_cents = credit_cents - ?1, updated_at = ?2 WHERE id = ?3 AND credit_cents >= ?1",
  ).bind(amountCents, now, userId).run();
  if (!upd?.meta?.changes) {
    return { ok: false, balanceCents: await getUserCreditCents(env, userId) };
  }
  const balanceAfter = await getUserCreditCents(env, userId);
  await env.DB.prepare(
    `INSERT INTO credit_ledger (id, user_id, kind, amount_cents, balance_after_cents, run_id, note, created_at)
     VALUES (?1, ?2, 'reserve', ?3, ?4, ?5, ?6, ?7)`,
  ).bind("led_" + randomHex(10), userId, -amountCents, balanceAfter, runId, note.slice(0, 200), now).run();
  return { ok: true, balanceCents: balanceAfter };
}

/**
 * Idempotently settles a run's credit reservation once it finishes, fails, or cancels.
 * Refunds `reserved_cents - billed_cents` cleanly to the user's prepaid balance.
 */
export async function settleRunCredits(env, run, { outcome, actualTokens = 0, minCents = 0, vmBooted = false, note = "" }) {
  if (!run?.id || run.settled_at) return { settled: false, billedCents: run?.billed_cents || 0, refundCents: 0 };
  const billedCents = run.is_house
    ? 0
    : computeFinalCharge({
      actualTokens,
      rateCentsPerM: Number(run.rate_cents_per_m) || 0,
      minCents,
      reservedCents: Number(run.reserved_cents) || 0,
      outcome,
      vmBooted,
    });
  const now = Date.now();
  const claim = await env.DB.prepare(
    "UPDATE training_runs SET settled_at = ?1, billed_cents = ?2, actual_tokens = CASE WHEN ?3 > actual_tokens THEN ?3 ELSE actual_tokens END WHERE id = ?4 AND settled_at IS NULL",
  ).bind(now, billedCents, Math.max(0, Math.floor(Number(actualTokens) || 0)), run.id).run();
  if (!claim?.meta?.changes) {
    return { settled: false, billedCents, refundCents: 0 };
  }
  const reserved = Number(run.reserved_cents) || 0;
  const refundCents = run.is_house ? 0 : Math.max(0, reserved - billedCents);
  if (refundCents > 0) {
    await env.DB.prepare(
      "UPDATE users SET credit_cents = credit_cents + ?1, updated_at = ?2 WHERE id = ?3",
    ).bind(refundCents, now, run.user_id).run();
    const balanceAfter = await getUserCreditCents(env, run.user_id);
    await env.DB.prepare(
      `INSERT INTO credit_ledger (id, user_id, kind, amount_cents, balance_after_cents, run_id, note, created_at)
       VALUES (?1, ?2, 'refund', ?3, ?4, ?5, ?6, ?7)`,
    ).bind(
      "led_" + randomHex(10),
      run.user_id,
      refundCents,
      balanceAfter,
      run.id,
      (note || `Settlement refund (${outcome})`).slice(0, 200),
      now,
    ).run();
  }
  return { settled: true, billedCents, refundCents };
}

/** Idempotently adds prepaid credits (Stripe top-up or owner admin grant). */
export async function addCredits(env, { userId, amountCents, kind, externalRef, note }) {
  const cents = Math.floor(Number(amountCents) || 0);
  if (cents <= 0) throw new Error("Credit amount must be positive.");
  if (externalRef) {
    const existing = await env.DB.prepare(
      "SELECT id FROM credit_ledger WHERE external_ref = ?1",
    ).bind(externalRef).first();
    if (existing) {
      return { applied: false, balanceCents: await getUserCreditCents(env, userId) };
    }
  }
  const now = Date.now();
  const prevBalance = await getUserCreditCents(env, userId);
  const nextBalance = prevBalance + cents;
  await env.DB.batch([
    env.DB.prepare(
      `INSERT INTO credit_ledger (id, user_id, kind, amount_cents, balance_after_cents, run_id, external_ref, note, created_at)
       VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7, ?8)`,
    ).bind("led_" + randomHex(10), userId, kind, cents, nextBalance, externalRef || null, String(note || "").slice(0, 200), now),
    env.DB.prepare(
      "UPDATE users SET credit_cents = credit_cents + ?1, updated_at = ?2 WHERE id = ?3",
    ).bind(cents, now, userId),
  ]);
  return { applied: true, balanceCents: await getUserCreditCents(env, userId) };
}

export async function handleGetBilling(user, env) {
  const balanceCents = await getUserCreditCents(env, user.id);
  const res = await env.DB.prepare(
    "SELECT id, kind, amount_cents, balance_after_cents, run_id, note, created_at FROM credit_ledger WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 30",
  ).bind(user.id).all();
  return json({
    creditCents: balanceCents,
    isHouse: isHouseUser(env, user),
    stripeConfigured: isStripeConfigured(env),
    minTopupCents: MIN_TOPUP_CENTS,
    maxTopupCents: MAX_TOPUP_CENTS,
    quickTopupDollars: QUICK_TOPUP_DOLLARS,
    ledger: (res?.results || []).map((r) => ({
      id: r.id,
      kind: r.kind,
      amountCents: r.amount_cents,
      balanceAfterCents: r.balance_after_cents,
      runId: r.run_id || "",
      note: r.note || "",
      createdAt: r.created_at,
    })),
  });
}

export async function handleCreateCheckout(request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user);
  if (csrf) return csrf;
  if (!env?.STRIPE_SECRET_KEY) {
    return apiError(503, "stripe_unconfigured", "Stripe Checkout is not active yet. Check back shortly.");
  }
  let body;
  try { body = await request.json(); } catch {
    return apiError(400, "invalid_json", "Request body must be JSON.");
  }
  const parsed = parseTopupCents(body);
  if (!parsed.ok) {
    return apiError(400, "invalid_amount", parsed.error);
  }
  const amountCents = parsed.amountCents;
  const label = formatTopupLabel(amountCents);

  const origin = new URL(request.url).origin;
  const params = new URLSearchParams({
    mode: "payment",
    customer_email: user.email,
    client_reference_id: user.id,
    success_url: `${origin}/#/train?billing=success`,
    cancel_url: `${origin}/#/train?billing=cancelled`,
    "line_items[0][price_data][currency]": "usd",
    "line_items[0][price_data][unit_amount]": String(amountCents),
    "line_items[0][price_data][product_data][name]": `Ghost Training Credits (${label})`,
    "line_items[0][price_data][product_data][description]": "Prepaid token credits for Ghost LoRA training on Google Cloud L4 GPUs.",
    "line_items[0][quantity]": "1",
    "metadata[user_id]": user.id,
    "metadata[amount_cents]": String(amountCents),
    "metadata[credit_cents]": String(amountCents),
    "payment_intent_data[metadata][user_id]": user.id,
    "payment_intent_data[metadata][amount_cents]": String(amountCents),
  });

  const stripeRes = await fetchImpl(`${STRIPE_API}/checkout/sessions`, {
    method: "POST",
    headers: {
      authorization: `Bearer ${env.STRIPE_SECRET_KEY}`,
      "content-type": "application/x-www-form-urlencoded",
    },
    body: params,
  });
  const data = await stripeRes.json().catch(() => null);
  if (!stripeRes.ok || !data?.url) {
    return apiError(502, "stripe_error", data?.error?.message || "Could not start Stripe Checkout.");
  }
  return json({ url: data.url, sessionId: data.id, amountCents });
}

export async function handleStripeWebhook(request, env) {
  if (!env?.STRIPE_WEBHOOK_SECRET) {
    return apiError(503, "stripe_unconfigured", "Stripe webhook secret is not configured.");
  }
  const rawBody = await request.text();
  const sigHeader = request.headers.get("stripe-signature") || "";
  const valid = await verifyStripeSignature(env.STRIPE_WEBHOOK_SECRET, sigHeader, rawBody);
  if (!valid) {
    return apiError(400, "invalid_signature", "Invalid Stripe webhook signature.");
  }
  let event;
  try { event = JSON.parse(rawBody); } catch {
    return apiError(400, "invalid_json", "Webhook body is not JSON.");
  }
  if (event?.type === "checkout.session.completed") {
    const sess = event.data?.object;
    if (sess?.payment_status === "paid") {
      const userId = String(sess.metadata?.user_id || sess.client_reference_id || "");
      const amountCents = Math.floor(Number(sess.metadata?.amount_cents || sess.metadata?.credit_cents || sess.amount_total || 0));
      if (userId && Number.isSafeInteger(amountCents) && amountCents > 0) {
        const userExists = await env.DB.prepare("SELECT id FROM users WHERE id = ?1").bind(userId).first();
        if (userExists) {
          await addCredits(env, {
            userId,
            amountCents,
            kind: "topup",
            externalRef: `stripe:${sess.id}`,
            note: `Stripe credit top-up (${formatTopupLabel(amountCents)})`,
          });
        }
      }
    }
  }
  return json({ received: true });
}

/** House/owner-only manual credit grant endpoint for promo or support credits. */
export async function handleAdminGrantCredits(request, user, env) {
  const csrf = assertSameOriginIfCookie(request, user);
  if (csrf) return csrf;
  if (!isHouseUser(env, user)) {
    return apiError(403, "forbidden", "Admin access required.");
  }
  let body;
  try { body = await request.json(); } catch {
    return apiError(400, "invalid_json", "Request body must be JSON.");
  }
  const email = String(body?.email || "").trim().toLowerCase();
  const amountCents = Math.floor(Number(body?.amountCents) || 0);
  const note = String(body?.note || "Owner credit grant").trim().slice(0, 160);
  if (!email || amountCents <= 0 || amountCents > 100_000_00) {
    return apiError(400, "invalid_grant", "Provide a valid user email and positive amountCents.");
  }
  const target = await env.DB.prepare("SELECT id, email FROM users WHERE email = ?1").bind(email).first();
  if (!target) {
    return apiError(404, "user_not_found", `No signed-up user with email ${email}.`);
  }
  const res = await addCredits(env, {
    userId: target.id,
    amountCents,
    kind: "grant",
    externalRef: body?.ref ? `grant:${String(body.ref).slice(0, 80)}` : null,
    note,
  });
  return json({ ok: true, email: target.email, balanceCents: res.balanceCents });
}
