/**
 * Cross-device `For you memory` sync endpoint (`GET/PUT /api/account/memory`).
 *
 * Works with browser session cookies (CSRF-checked) AND headless CLI
 * `Authorization: Bearer sg_live_...` calls from `for-you learn` and `ghost learn`.
 */
import {
  apiError,
  assertSameOriginIfCookie,
  isHouseUser,
  isSubscriptionActive,
  json,
} from "./auth.js";
import { isStripeConfigured } from "./billing.js";
import { serializeRun } from "./training.js";
import {
  FIRST_AWAKENING_MIN_ROWS,
  LOCKED_BASE_REVISION,
  MAX_RETAINED_ARTIFACTS_PER_USER,
  sanitizeMemorySummary,
} from "./validate.js";

function parseStoredSummary(raw) {
  let parsed = {};
  if (typeof raw === "string" && raw.trim()) {
    try { parsed = JSON.parse(raw); } catch {}
  }
  return sanitizeMemorySummary(parsed, {});
}

async function buildMemoryResponse(user, env) {
  const now = Date.now();
  const row = (await env.DB.prepare("SELECT * FROM users WHERE id = ?1").bind(user.id).first()) || user;
  const summary = parseStoredSummary(row.memory_summary_json ?? user.memorySummaryJson);
  const updateOvernight = row.update_overnight === undefined || row.update_overnight === null
    ? true
    : Boolean(row.update_overnight);

  const runsRes = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 50",
  ).bind(user.id).all();
  const recentRuns = (runsRes?.results || [])
    .filter((r) => r.status === "succeeded" && Boolean(r.artifact_key))
    .slice(0, MAX_RETAINED_ARTIFACTS_PER_USER)
    .map((r) => {
      const s = serializeRun(r);
      return {
        id: s.id,
        label: s.label,
        status: s.status,
        baseRevision: s.baseRevision,
        promotionPassed: s.promotionPassed,
        artifactFilename: s.artifactFilename,
        artifactBytes: s.artifactBytes,
        artifactSha256: s.artifactSha256,
        downloadPath: `/api/training/runs/${encodeURIComponent(s.id)}/download`,
        createdAt: s.createdAt,
        finishedAt: s.finishedAt,
      };
    });

  return {
    updateOvernight,
    summary,
    firstAwakeningUsed: Boolean(row.first_awakening_used ?? user.firstAwakeningUsed),
    firstAwakeningThreshold: FIRST_AWAKENING_MIN_ROWS,
    subscriptionActive: isSubscriptionActive(row, now),
    subscriptionPlan: row.subscription_plan || user.subscriptionPlan || "",
    subscriptionStatus: row.subscription_status || user.subscriptionStatus || "",
    subscriptionPeriodEnd: Number(row.subscription_period_end ?? user.subscriptionPeriodEnd) || 0,
    creditCents: Number(row.credit_cents ?? user.creditCents) || 0,
    isHouse: isHouseUser(env, user),
    stripeConfigured: isStripeConfigured(env),
    baseRevision: LOCKED_BASE_REVISION,
    recentRuns,
  };
}

export async function handleGetMemory(user, env) {
  return json(await buildMemoryResponse(user, env));
}

export async function handlePutMemory(request, user, env) {
  const csrf = assertSameOriginIfCookie(request, user, env);
  if (csrf) return csrf;

  let body;
  try {
    body = await request.json();
  } catch {
    return apiError(400, "invalid_json", "Request body must be valid JSON.");
  }
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    return apiError(400, "invalid_body", "Request body must be a JSON object.");
  }

  const row = await env.DB.prepare("SELECT * FROM users WHERE id = ?1").bind(user.id).first();
  if (!row) {
    return apiError(404, "not_found", "Account not found.");
  }

  const prevSummary = parseStoredSummary(row.memory_summary_json);
  const incomingSummary = (body.summary && typeof body.summary === "object" && !Array.isArray(body.summary))
    ? body.summary
    : body;
  const nextSummary = sanitizeMemorySummary(incomingSummary, prevSummary);

  const prevOvernight = row.update_overnight === undefined || row.update_overnight === null
    ? true
    : Boolean(row.update_overnight);
  const nextOvernight = typeof body.updateOvernight === "boolean"
    ? body.updateOvernight
    : prevOvernight;

  const now = Date.now();
  await env.DB.prepare(
    "UPDATE users SET update_overnight = ?1, memory_summary_json = ?2, updated_at = ?3 WHERE id = ?4",
  ).bind(nextOvernight ? 1 : 0, JSON.stringify(nextSummary), now, user.id).run();

  return json(await buildMemoryResponse(user, env));
}
