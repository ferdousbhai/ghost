/**
 * Outcome-gated billing:
 * - For you memory subscription ($5/mo or $49/yr) via Stripe Checkout + idempotent webhooks.
 * - Earned First Awakening: 1 free update after >=25 distinct overrides, marked used ONLY on `succeeded`.
 * - Legacy prepaid credit ledger: reserves $1.50 (150 cents), charges ONLY on `succeeded`,
 *   and refunds 100% ($0 charged) on `failed`, `failed_gate`, `preempted`, `launch_failed`, or `cancelled`.
 * - Pure REST + Web Crypto HMAC-SHA256 webhook verification (zero npm deps).
 */
import { apiError, assertSameOriginIfCookie, canonicalOrigin, isHouseUser, isSubscriptionActive, json } from "./auth.js";
import { randomHex, timingSafeEqual } from "./crypto.js";
import {
  computeFinalCharge,
  CREDIT_RUN_PRICE_CENTS,
  formatTopupLabel,
  MAX_TOPUP_CENTS,
  MIN_TOPUP_CENTS,
  parseTopupCents,
  QUICK_TOPUP_DOLLARS,
  SUBSCRIPTION_PLANS,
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

/** Atomically reserves prepaid credits before launching a credit-backed run. */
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
 * Idempotently settles a run once it reaches a terminal outcome:
 * - Marks `first_awakening_used = 1` ONLY when `billing_mode === "first_awakening"` AND `outcome === "succeeded"`.
 * - For legacy credit runs, bills $1.50 (150 cents) ONLY on `succeeded` and refunds 100% otherwise.
 */
export async function settleRunCredits(env, run, { outcome, actualTokens = 0, minCents = CREDIT_RUN_PRICE_CENTS, note = "" }) {
  if (!run?.id || run.settled_at) return { settled: false, billedCents: run?.billed_cents || 0, refundCents: 0 };
  const billingMode = run.billing_mode || (run.is_house ? "house" : "credits");
  const reserved = Number(run.reserved_cents) || 0;
  const billedCents = (run.is_house || billingMode !== "credits")
    ? 0
    : computeFinalCharge({
      minCents,
      reservedCents: reserved,
      outcome,
    });
  const now = Date.now();
  const claim = await env.DB.prepare(
    "UPDATE training_runs SET settled_at = ?1, billed_cents = ?2, actual_tokens = CASE WHEN ?3 > actual_tokens THEN ?3 ELSE actual_tokens END WHERE id = ?4 AND settled_at IS NULL",
  ).bind(now, billedCents, Math.max(0, Math.floor(Number(actualTokens) || 0)), run.id).run();
  if (!claim?.meta?.changes) {
    return { settled: false, billedCents, refundCents: 0 };
  }

  if (billingMode === "first_awakening" && outcome === "succeeded") {
    await env.DB.prepare(
      "UPDATE users SET first_awakening_used = 1, updated_at = ?1 WHERE id = ?2",
    ).bind(now, run.user_id).run();
  }

  const refundCents = (run.is_house || billingMode !== "credits") ? 0 : Math.max(0, reserved - billedCents);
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
      (note || `Full refund (${outcome})`).slice(0, 200),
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
  const now = Date.now();
  const row = await env.DB.prepare("SELECT * FROM users WHERE id = ?1").bind(user.id).first();
  const balanceCents = Number(row?.credit_cents ?? user.creditCents) || 0;
  const res = await env.DB.prepare(
    "SELECT id, kind, amount_cents, balance_after_cents, run_id, note, created_at FROM credit_ledger WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 30",
  ).bind(user.id).all();
  return json({
    creditCents: balanceCents,
    isHouse: isHouseUser(env, user),
    stripeConfigured: isStripeConfigured(env),
    firstAwakeningUsed: Boolean(row?.first_awakening_used ?? user.firstAwakeningUsed),
    subscriptionActive: isSubscriptionActive(row || user, now),
    subscriptionPlan: row?.subscription_plan || user.subscriptionPlan || "",
    subscriptionStatus: row?.subscription_status || user.subscriptionStatus || "",
    subscriptionPeriodEnd: Number(row?.subscription_period_end ?? user.subscriptionPeriodEnd) || 0,
    plans: Object.values(SUBSCRIPTION_PLANS),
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

/** Starts a Stripe Subscription Checkout session ($5/mo or $49/yr). */
export async function handleCreateSubscription(request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user, env);
  if (csrf) return csrf;
  if (!env?.STRIPE_SECRET_KEY) {
    return apiError(503, "stripe_unconfigured", "Stripe Checkout is not active yet. Check back shortly.");
  }
  let body;
  try {
    body = await request.json();
  } catch {
    return apiError(400, "invalid_json", "Request body must be JSON.");
  }
  const planId = typeof body?.plan === "string" ? body.plan.trim().toLowerCase() : "";
  const plan = Object.prototype.hasOwnProperty.call(SUBSCRIPTION_PLANS, planId)
    ? SUBSCRIPTION_PLANS[planId]
    : null;
  if (!plan) {
    return apiError(400, "invalid_plan", 'Choose "monthly" ($5/mo) or "annual" ($49/yr).');
  }

  const origin = canonicalOrigin(request, env);
  const userRow = await env.DB.prepare("SELECT * FROM users WHERE id = ?1").bind(user.id).first();
  const existingCustomer = userRow?.stripe_customer_id || user.stripeCustomerId || "";

  const params = new URLSearchParams({
    mode: "subscription",
    client_reference_id: user.id,
    success_url: `${origin}/#account?billing=success`,
    cancel_url: `${origin}/#account?billing=cancelled`,
    "line_items[0][price_data][currency]": "usd",
    "line_items[0][price_data][unit_amount]": String(plan.amountCents),
    "line_items[0][price_data][recurring][interval]": plan.interval,
    "line_items[0][price_data][product_data][name]": plan.productName,
    "line_items[0][quantity]": "1",
    "metadata[user_id]": user.id,
    "metadata[plan]": plan.id,
    "subscription_data[metadata][user_id]": user.id,
    "subscription_data[metadata][plan]": plan.id,
  });
  if (existingCustomer) {
    params.set("customer", existingCustomer);
  } else {
    params.set("customer_email", user.email);
  }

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
  return json({
    url: data.url,
    sessionId: data.id,
    plan: plan.id,
    amountCents: plan.amountCents,
  });
}

/** Legacy prepaid credit top-up Checkout session. */
export async function handleCreateCheckout(request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user, env);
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

  const origin = canonicalOrigin(request, env);
  const params = new URLSearchParams({
    mode: "payment",
    customer_email: user.email,
    client_reference_id: user.id,
    success_url: `${origin}/#account?billing=success`,
    cancel_url: `${origin}/#account?billing=cancelled`,
    "line_items[0][price_data][currency]": "usd",
    "line_items[0][price_data][unit_amount]": String(amountCents),
    "line_items[0][price_data][product_data][name]": `For you memory credits (${label})`,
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

function normalizeEpochMs(value) {
  const n = Math.floor(Number(value) || 0);
  if (n <= 0) return 0;
  return n < 1e11 ? n * 1000 : n;
}

function inferSubscriptionPlan(obj) {
  const metaPlan = String(
    obj?.metadata?.plan
    || obj?.subscription_details?.metadata?.plan
    || "",
  ).toLowerCase();
  if (metaPlan === "monthly" || metaPlan === "annual") return metaPlan;

  const interval = String(
    obj?.items?.data?.[0]?.price?.recurring?.interval
    || obj?.items?.data?.[0]?.plan?.interval
    || obj?.plan?.interval
    || obj?.lines?.data?.[0]?.price?.recurring?.interval
    || obj?.lines?.data?.[0]?.plan?.interval
    || "",
  ).toLowerCase();
  if (interval === "year") return "annual";
  if (interval === "month") return "monthly";

  const amount = Number(
    obj?.amount_total
    ?? obj?.amount_paid
    ?? obj?.items?.data?.[0]?.price?.unit_amount
    ?? obj?.plan?.amount
    ?? 0,
  );
  if (amount === 4900) return "annual";
  if (amount === 500) return "monthly";
  return "";
}

function defaultPeriodMsForPlan(plan) {
  return plan === "annual" ? 365 * 24 * 60 * 60 * 1000 : 31 * 24 * 60 * 60 * 1000;
}

async function resolveStripeUser(env, obj) {
  const userId = String(
    obj?.metadata?.user_id
    || obj?.subscription_details?.metadata?.user_id
    || obj?.client_reference_id
    || "",
  ).trim();
  if (userId) {
    const byId = await env.DB.prepare("SELECT * FROM users WHERE id = ?1").bind(userId).first();
    if (byId) return byId;
  }
  const subId = typeof obj?.subscription === "string"
    ? obj.subscription
    : (typeof obj?.id === "string" && obj.id.startsWith("sub_") ? obj.id : "");
  if (subId) {
    const bySub = await env.DB.prepare("SELECT * FROM users WHERE stripe_subscription_id = ?1").bind(subId).first();
    if (bySub) return bySub;
  }
  const customerId = typeof obj?.customer === "string" ? obj.customer : (obj?.customer?.id || "");
  if (customerId) {
    const byCust = await env.DB.prepare("SELECT * FROM users WHERE stripe_customer_id = ?1").bind(customerId).first();
    if (byCust) return byCust;
  }
  const email = String(obj?.customer_email || "").trim().toLowerCase();
  if (email) {
    const byEmail = await env.DB.prepare("SELECT * FROM users WHERE email = ?1").bind(email).first();
    if (byEmail) return byEmail;
  }
  return null;
}

async function saveUserSubscription(env, userRow, next) {
  const now = Date.now();
  await env.DB.prepare(
    `UPDATE users
     SET stripe_customer_id = ?1,
         stripe_subscription_id = ?2,
         subscription_plan = ?3,
         subscription_status = ?4,
         subscription_period_end = ?5,
         updated_at = ?6
     WHERE id = ?7`,
  ).bind(
    next.customerId ?? userRow.stripe_customer_id ?? "",
    next.subscriptionId ?? userRow.stripe_subscription_id ?? "",
    next.plan ?? userRow.subscription_plan ?? "",
    next.status ?? userRow.subscription_status ?? "",
    Math.max(0, Math.floor(Number(next.periodEnd ?? userRow.subscription_period_end ?? 0))),
    now,
    userRow.id,
  ).run();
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

  const type = String(event?.type || "");
  const obj = event?.data?.object;

  if (type === "checkout.session.completed" && obj) {
    if (obj.mode === "subscription") {
      const target = await resolveStripeUser(env, obj);
      if (target) {
        const customerId = typeof obj.customer === "string" ? obj.customer : (obj.customer?.id || target.stripe_customer_id || "");
        const subscriptionId = typeof obj.subscription === "string" ? obj.subscription : (obj.subscription?.id || target.stripe_subscription_id || "");
        const plan = inferSubscriptionPlan(obj) || target.subscription_plan || "monthly";
        const explicitEnd = normalizeEpochMs(obj.current_period_end);
        const periodEnd = Math.max(
          Number(target.subscription_period_end) || 0,
          explicitEnd || (Date.now() + defaultPeriodMsForPlan(plan)),
        );
        const status = (obj.payment_status === "paid" || obj.status === "complete")
          ? "active"
          : (target.subscription_status || "active");
        await saveUserSubscription(env, target, {
          customerId,
          subscriptionId,
          plan,
          status,
          periodEnd,
        });
      }
    } else if (obj.payment_status === "paid") {
      const userId = String(obj.metadata?.user_id || obj.client_reference_id || "");
      const amountCents = Math.floor(Number(obj.metadata?.amount_cents || obj.metadata?.credit_cents || obj.amount_total || 0));
      if (userId && Number.isSafeInteger(amountCents) && amountCents > 0) {
        const userExists = await env.DB.prepare("SELECT id FROM users WHERE id = ?1").bind(userId).first();
        if (userExists) {
          await addCredits(env, {
            userId,
            amountCents,
            kind: "topup",
            externalRef: `stripe:${obj.id}`,
            note: `Stripe credit top-up (${formatTopupLabel(amountCents)})`,
          });
        }
      }
    }
  } else if (type === "invoice.paid" && obj) {
    const target = await resolveStripeUser(env, obj);
    if (target) {
      const customerId = typeof obj.customer === "string" ? obj.customer : (target.stripe_customer_id || "");
      const subscriptionId = typeof obj.subscription === "string" ? obj.subscription : (target.stripe_subscription_id || "");
      const plan = inferSubscriptionPlan(obj) || target.subscription_plan || "monthly";
      const linePeriodEnd = normalizeEpochMs(obj.lines?.data?.[0]?.period?.end || obj.period_end);
      const periodEnd = linePeriodEnd
        || Number(target.subscription_period_end)
        || (Date.now() + defaultPeriodMsForPlan(plan));
      await saveUserSubscription(env, target, {
        customerId,
        subscriptionId,
        plan,
        status: "active",
        periodEnd,
      });
    }
  } else if (type === "customer.subscription.updated" && obj) {
    const target = await resolveStripeUser(env, obj);
    if (target) {
      const customerId = typeof obj.customer === "string" ? obj.customer : (target.stripe_customer_id || "");
      const subscriptionId = typeof obj.id === "string" ? obj.id : (target.stripe_subscription_id || "");
      const plan = inferSubscriptionPlan(obj) || target.subscription_plan || "monthly";
      const status = String(obj.status || target.subscription_status || "");
      const periodEnd = normalizeEpochMs(obj.current_period_end) || Number(target.subscription_period_end) || 0;
      await saveUserSubscription(env, target, {
        customerId,
        subscriptionId,
        plan,
        status,
        periodEnd,
      });
    }
  } else if (type === "customer.subscription.deleted" && obj) {
    const target = await resolveStripeUser(env, obj);
    if (target) {
      const customerId = typeof obj.customer === "string" ? obj.customer : (target.stripe_customer_id || "");
      const subscriptionId = typeof obj.id === "string" ? obj.id : (target.stripe_subscription_id || "");
      const endedAt = normalizeEpochMs(obj.ended_at || obj.canceled_at || obj.current_period_end);
      await saveUserSubscription(env, target, {
        customerId,
        subscriptionId,
        plan: inferSubscriptionPlan(obj) || target.subscription_plan || "",
        status: "canceled",
        periodEnd: endedAt || Number(target.subscription_period_end) || 0,
      });
    }
  }

  return json({ received: true });
}

/** House/owner-only manual credit grant endpoint for promo or support credits. */
export async function handleAdminGrantCredits(request, user, env) {
  const csrf = assertSameOriginIfCookie(request, user, env);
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
