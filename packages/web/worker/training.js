/**
 * Ghost Decision 0.8B memory consolidation runs:
 * - Outcome-gated authorization cascade:
 *   1) House user (`isHouse`): free.
 *   2) Active subscriber (`subscription_status` in `active`/`trialing`, `period_end > now`):
 *      included (`billing_mode = "subscription"`, max 1 concurrent & 8 promoted runs per rolling 30d).
 *   3) Earned First Awakening (`first_awakening_used === 0` & `distinctRows >= 25`):
 *      1 free run (`billing_mode = "first_awakening"`, $0 card required; marked used ONLY on `succeeded`).
 *   4) Legacy prepaid credits (`credit_cents >= 150`): reserves 150 cents, bills 150 cents ONLY on
 *      `succeeded`, refunds 100% ($0 billed) on `failed`, `failed_gate`, `preempted`, `launch_failed`, or `cancelled`.
 *   5) Otherwise HTTP 402 `subscription_required`.
 * - Immediately deletes R2 input shard (`shard_key`) on ANY terminal state.
 * - Retains up to the 10 most recent promoted `lora.gguf` artifacts per user in R2.
 */
import {
  apiError,
  assertSameOriginIfCookie,
  canonicalOrigin,
  isGcpConfigured,
  isHouseUser,
  isSubscriptionActive,
  json,
  SECURITY_HEADERS,
} from "./auth.js";
import { addCredits, getUserCreditCents, reserveCredits, settleRunCredits } from "./billing.js";
import { randomHex, randomToken, sha256Hex, timingSafeEqual } from "./crypto.js";
import { deleteTrainingVm, getTrainingVmStatus, launchTrainingVm } from "./gcp.js";
import {
  ALLOWED_GCP_ZONES,
  CREDIT_RUN_PRICE_CENTS,
  DECISION_ARTIFACT_FILENAME,
  estimateRunQuote,
  FIRST_AWAKENING_MIN_ROWS,
  GPU_TIERS,
  LOCKED_BASE_REVISION,
  MAX_ARTIFACT_BYTES,
  MAX_CHECKPOINT_BYTES,
  MAX_RETAINED_ARTIFACTS_PER_USER,
  MAX_SUBSCRIPTION_RUNS_PER_30D,
  MODELS,
  sanitizeFilename,
  validateTrainingShard,
} from "./validate.js";

const ACTIVE_STATUSES = new Set(["queued", "provisioning", "training", "evaluating", "uploading"]);
const TERMINAL_STATUSES = new Set(["succeeded", "failed", "failed_gate", "cancelled", "preempted"]);
const RECONCILE_AFTER_MS = 90 * 1000;
const ROLLING_30D_MS = 30 * 24 * 60 * 60 * 1000;

function r2Bucket(env) {
  return env?.TRAINING_BUCKET || env?.ARTIFACTS;
}

function minCentsOfRun(row) {
  const recipe = MODELS[row.target_model];
  return recipe ? recipe.creditPriceCents : CREDIT_RUN_PRICE_CENTS;
}

function parseReport(row) {
  if (!row?.report_json) return null;
  try {
    const parsed = JSON.parse(row.report_json);
    return parsed && typeof parsed === "object" ? parsed : null;
  } catch {
    return null;
  }
}

function computePromotionPassed(row, report) {
  if (row.promotion_passed === 1 || row.promotion_passed === true) return true;
  if (row.promotion_passed === 0 || row.promotion_passed === false) return false;
  if (row.status === "failed_gate" || row.status === "failed" || row.status === "cancelled" || row.status === "preempted") {
    return false;
  }
  if (row.status === "succeeded") {
    const promo = report?.promotion;
    if (promo && typeof promo === "object") {
      if (promo.promote === false || promo.promoted === false || promo.passed === false) return false;
    }
    if (report?.promotion_passed === false) return false;
    return true;
  }
  return null;
}

export function serializeRun(row, events = null) {
  const report = parseReport(row);
  const recipe = MODELS[row.target_model] || null;
  const artifactName = row.artifact_filename || "";
  const baseRevision = (typeof report?.base_revision === "string" && report.base_revision)
    || row.base_revision
    || recipe?.baseRevision
    || LOCKED_BASE_REVISION;
  const promotionPassed = computePromotionPassed(row, report);
  const installCommand = recipe ? recipe.installHint : "";

  const out = {
    id: row.id,
    label: row.label || "",
    targetModel: row.target_model,
    modelName: recipe?.name || row.target_model,
    baseModel: row.base_model,
    baseRevision,
    quantization: row.quantization,
    gpuTier: row.gpu_tier,
    epochs: Number(row.epochs) || 3,
    gcpProject: row.gcp_project || "",
    gcpZone: row.gcp_zone || "",
    gcpVmName: row.gcp_vm_name || "",
    status: row.status,
    progressPct: row.progress_pct || 0,
    stageText: row.stage_text || "",
    hasShard: Boolean(row.shard_key),
    shardRows: row.shard_rows || 0,
    distinctRows: Number(row.distinct_rows) || 0,
    shardBytes: row.shard_bytes || 0,
    estimatedTokens: Number(row.estimated_tokens) || 0,
    actualTokens: Number(row.actual_tokens) || 0,
    rateCentsPerM: Number(row.rate_cents_per_m) || 0,
    reservedCents: Number(row.reserved_cents) || 0,
    billedCents: Number(row.billed_cents) || 0,
    billingMode: row.billing_mode || (row.is_house ? "house" : "credits"),
    isHouse: Boolean(row.is_house),
    settledAt: row.settled_at || null,
    promotionPassed,
    hasArtifact: Boolean(row.artifact_key),
    artifactBytes: Number(row.artifact_bytes) || 0,
    artifactSha256: row.artifact_sha256 || "",
    artifactFilename: artifactName,
    hasCheckpoint: Boolean(row.checkpoint_key),
    checkpointBytes: Number(row.checkpoint_bytes) || 0,
    installCommand,
    report,
    error: row.error_text || "",
    createdAt: row.created_at,
    updatedAt: row.updated_at,
    finishedAt: row.finished_at || null,
  };
  if (events) {
    out.events = events.map((e) => ({
      id: e.id,
      level: e.level,
      message: e.message,
      createdAt: e.created_at,
    }));
  }
  return out;
}

async function addEvent(env, runId, level, message, now = Date.now()) {
  await env.DB.prepare(
    "INSERT INTO training_events (run_id, level, message, created_at) VALUES (?1, ?2, ?3, ?4)",
  ).bind(runId, level, String(message).slice(0, 1000), now).run();
}

/** Immediately deletes the R2 input shard and clears `shard_key` when a run reaches ANY terminal state. */
async function purgeInputShard(env, runId, shardKey) {
  const bucket = r2Bucket(env);
  if (shardKey && bucket) {
    await bucket.delete(shardKey).catch(() => {});
  }
  if (shardKey) {
    await env.DB.prepare("UPDATE training_runs SET shard_key = '' WHERE id = ?1").bind(runId).run();
  }
}

/** Keeps up to the 10 most recent promoted `lora.gguf` artifacts per user in R2, pruning older artifacts. */
async function pruneOldPromotedArtifacts(env, userId, latestRunId = "") {
  const res = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 50",
  ).bind(userId).all();
  const rows = (res?.results || [])
    .filter((r) => r.status === "succeeded" && Boolean(r.artifact_key))
    .sort((a, b) => (b.created_at - a.created_at) || (a.id === latestRunId ? -1 : b.id === latestRunId ? 1 : 0));
  if (rows.length <= MAX_RETAINED_ARTIFACTS_PER_USER) return;

  const bucket = r2Bucket(env);
  for (const stale of rows.slice(MAX_RETAINED_ARTIFACTS_PER_USER)) {
    if (stale.artifact_key && bucket) {
      await bucket.delete(stale.artifact_key).catch(() => {});
    }
    if (stale.checkpoint_key && bucket) {
      await bucket.delete(stale.checkpoint_key).catch(() => {});
    }
    await env.DB.prepare(
      "UPDATE training_runs SET artifact_key = '', checkpoint_key = '' WHERE id = ?1",
    ).bind(stale.id).run();
  }
}

async function reconcileVmIfStale(env, row, now = Date.now(), fetchImpl = fetch) {
  if (!ACTIVE_STATUSES.has(row.status) || !row.gcp_vm_name || !isGcpConfigured(env)) return row;
  if (now - (row.updated_at || 0) < RECONCILE_AFTER_MS) return row;
  try {
    const vmStatus = await getTrainingVmStatus(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl);
    if (vmStatus === "NOT_FOUND" || vmStatus === "TERMINATED") {
      const preempted = row.gpu_tier === "l4-spot";
      const nextStatus = preempted ? "preempted" : "failed";
      const msg = preempted
        ? "Spot GPU instance was preempted before finishing. No charge was made."
        : "GPU instance stopped before reporting completion. No charge was made.";
      await purgeInputShard(env, row.id, row.shard_key);
      await env.DB.prepare(
        "UPDATE training_runs SET status = ?1, promotion_passed = 0, shard_key = '', stage_text = ?2, error_text = ?3, updated_at = ?4, finished_at = ?4 WHERE id = ?5 AND status = ?6",
      ).bind(nextStatus, "Instance stopped", msg, now, row.id, row.status).run();
      await settleRunCredits(env, row, {
        outcome: nextStatus,
        actualTokens: Number(row.actual_tokens) || 0,
        minCents: minCentsOfRun(row),
        note: preempted ? "Full refund after Spot preemption" : "Full refund after unexpected VM stop",
      });
      await addEvent(env, row.id, "error", msg, now);
      const refreshed = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(row.id).first();
      return refreshed || row;
    }
  } catch {
    // Keep current DB status if GCP status probe fails transiently.
  }
  return row;
}

export async function handleListRuns(user, env, fetchImpl = fetch) {
  const res = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 50",
  ).bind(user.id).all();
  const rows = res?.results || [];
  const now = Date.now();
  const runs = [];
  for (const row of rows) {
    const fresh = await reconcileVmIfStale(env, row, now, fetchImpl);
    runs.push(serializeRun(fresh));
  }
  return json({ runs, creditCents: await getUserCreditCents(env, user.id) });
}

export async function handleGetRun(runId, user, env, fetchImpl = fetch) {
  const row = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row) return apiError(404, "not_found", "Training run not found.");
  const fresh = await reconcileVmIfStale(env, row, Date.now(), fetchImpl);
  const evRes = await env.DB.prepare(
    "SELECT id, level, message, created_at FROM training_events WHERE run_id = ?1 ORDER BY id DESC LIMIT 50",
  ).bind(runId).all();
  return json({ run: serializeRun(fresh, (evRes?.results || []).reverse()) });
}

async function parseCreateInput(request) {
  const ct = (request.headers.get("content-type") || "").toLowerCase();
  if (ct.includes("multipart/form-data")) {
    const form = await request.formData();
    let shardText = "";
    const file = form.get("shard");
    if (file && typeof file !== "string" && file.size > 0) {
      shardText = await file.text();
    } else if (typeof form.get("shardText") === "string" && form.get("shardText").trim()) {
      shardText = form.get("shardText");
    }
    const rawTarget = form.get("targetModel");
    const rawOverrideCount = form.get("overrideCount");
    return {
      targetModel: rawTarget === null ? "ghost-decision-0.8b" : String(rawTarget),
      quantization: String(form.get("quantization") || ""),
      gpuTier: String(form.get("gpuTier") || "l4-spot"),
      gcpZone: String(form.get("gcpZone") || ""),
      epochs: Number(form.get("epochs") || 3),
      label: String(form.get("label") || ""),
      overrideCount: rawOverrideCount === null ? 0 : Math.floor(Number(rawOverrideCount) || 0),
      shardText,
    };
  }
  const body = await request.json();
  return {
    targetModel: body?.targetModel === undefined ? "ghost-decision-0.8b" : String(body.targetModel),
    quantization: String(body?.quantization || ""),
    gpuTier: String(body?.gpuTier || "l4-spot"),
    gcpZone: String(body?.gcpZone || ""),
    epochs: Number(body?.epochs || 3),
    label: String(body?.label || ""),
    overrideCount: Number.isSafeInteger(body?.overrideCount) ? body.overrideCount : 0,
    shardText: typeof body?.shardText === "string" ? body.shardText : "",
  };
}

export async function handleCreateRun(request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user, env);
  if (csrf) return csrf;
  if (!isGcpConfigured(env)) {
    return apiError(503, "gcp_unconfigured", "Hosted consolidation is not configured on this server.");
  }

  let input;
  try {
    input = await parseCreateInput(request);
  } catch {
    return apiError(400, "invalid_body", "Could not parse training run request.");
  }

  const recipe = MODELS[input.targetModel];
  if (!recipe) {
    return apiError(400, "invalid_model", `Only ${Object.keys(MODELS).join(", ")} is supported.`);
  }
  const quant = input.quantization || recipe.defaultQuant;
  if (!recipe.allowedQuants.includes(quant)) {
    return apiError(400, "invalid_quant", `Quantization must be one of: ${recipe.allowedQuants.join(", ")}.`);
  }
  const gpuTier = GPU_TIERS[input.gpuTier] ? input.gpuTier : "l4-spot";
  const gcpZone = input.gcpZone
    ? (ALLOWED_GCP_ZONES.includes(input.gcpZone) ? input.gcpZone : null)
    : (env.GCP_ZONE || "asia-southeast1-b");
  if (!gcpZone) {
    return apiError(400, "invalid_zone", "Selected Google Cloud zone is not supported for L4 GPUs.");
  }
  const label = input.label.trim().slice(0, 80);

  if (!input.shardText.trim()) {
    return apiError(400, "shard_required", "A non-empty ghost-decision-0.8b JSONL shard is required.");
  }
  const shardCheck = validateTrainingShard(input.shardText, recipe.id);
  if (!shardCheck.ok) {
    return apiError(400, "invalid_shard", shardCheck.error);
  }

  const active = await env.DB.prepare(
    "SELECT id FROM training_runs WHERE user_id = ?1 AND status IN ('queued','provisioning','training','evaluating','uploading') LIMIT 1",
  ).bind(user.id).first();
  if (active) {
    return apiError(409, "run_in_progress", "One memory update is already active. Wait for it or cancel it first.");
  }

  const now = Date.now();
  const userRow = (await env.DB.prepare("SELECT * FROM users WHERE id = ?1").bind(user.id).first()) || user;
  const house = isHouseUser(env, user);
  const subActive = isSubscriptionActive(userRow, now);
  const firstAwakeningUsed = Boolean(userRow?.first_awakening_used);

  const quote = estimateRunQuote({
    targetModel: recipe.id,
    shardBytes: shardCheck.bytes,
    epochs: input.epochs,
  });
  const runId = "run_" + randomHex(10);

  let billingMode = "";
  let reservedCents = 0;
  let balanceAfterCents = await getUserCreditCents(env, user.id);

  if (house) {
    billingMode = "house";
  } else if (subActive) {
    const recentRes = await env.DB.prepare(
      "SELECT * FROM training_runs WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 50",
    ).bind(user.id).all();
    const promoted30d = (recentRes?.results || []).filter(
      (r) => r.status === "succeeded" && Number(r.created_at) >= now - ROLLING_30D_MS,
    ).length;
    if (promoted30d >= MAX_SUBSCRIPTION_RUNS_PER_30D) {
      return apiError(
        429,
        "monthly_run_limit",
        `Up to ${MAX_SUBSCRIPTION_RUNS_PER_30D} promoted memory updates are included every 30 days.`,
      );
    }
    billingMode = "subscription";
  } else if (
    !firstAwakeningUsed
    && (
      shardCheck.distinctRows >= FIRST_AWAKENING_MIN_ROWS
      || (
        input.overrideCount >= FIRST_AWAKENING_MIN_ROWS
        && shardCheck.distinctRows >= Math.ceil(FIRST_AWAKENING_MIN_ROWS * 0.8)
        && shardCheck.distinctRows === shardCheck.rows
      )
    )
  ) {
    billingMode = "first_awakening";
  } else if (balanceAfterCents >= CREDIT_RUN_PRICE_CENTS) {
    const resv = await reserveCredits(
      env,
      user.id,
      CREDIT_RUN_PRICE_CENTS,
      runId,
      "Reserve For you memory update ($1.50, charged only if promoted)",
    );
    if (resv.ok) {
      billingMode = "credits";
      reservedCents = CREDIT_RUN_PRICE_CENTS;
      balanceAfterCents = resv.balanceCents;
    }
  }

  if (!billingMode) {
    return json(
      {
        error: "Subscribe to For you memory ($5/mo or $49/yr) after your first free update.",
        code: "subscription_required",
        firstAwakeningUsed,
        distinctRows: shardCheck.distinctRows,
        requiredDistinctRows: FIRST_AWAKENING_MIN_ROWS,
      },
      402,
    );
  }

  const runToken = randomToken(32);
  const runTokenHash = await sha256Hex(runToken);
  const shardKey = `shards/${user.id}/${runId}.jsonl`;
  const bucket = r2Bucket(env);

  try {
    await bucket.put(shardKey, input.shardText, {
      httpMetadata: { contentType: "application/x-ndjson" },
    });
  } catch (err) {
    if (billingMode === "credits" && reservedCents > 0) {
      await addCredits(env, {
        userId: user.id,
        amountCents: reservedCents,
        kind: "refund",
        externalRef: `r2fail:${runId}`,
        note: "Full refund: shard upload failed",
      }).catch(() => {});
    }
    return apiError(500, "storage_failed", err?.message || "Failed to stage shard in R2.");
  }

  await env.DB.prepare(
    `INSERT INTO training_runs (
      id, user_id, label, target_model, base_model, base_revision, quantization, gpu_tier,
      epochs, parent_run_id, gcp_project, gcp_zone, gcp_vm_name, status, progress_pct, stage_text,
      shard_key, shard_rows, distinct_rows, shard_bytes,
      estimated_tokens, actual_tokens, rate_cents_per_m, reserved_cents, billed_cents, billing_mode, is_house,
      run_token_hash, created_at, updated_at
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10, ?11, '', 'provisioning', 2, ?12, ?13, ?14, ?15, ?16, ?17, 0, ?18, ?19, 0, ?20, ?21, ?22, ?23, ?23)`,
  ).bind(
    runId,
    user.id,
    label,
    recipe.id,
    recipe.baseModel,
    recipe.baseRevision,
    quant,
    gpuTier,
    quote.epochs,
    env.GCP_PROJECT || "",
    gcpZone,
    `Starting consolidation in ${gcpZone}`,
    shardKey,
    shardCheck.rows,
    shardCheck.distinctRows,
    shardCheck.bytes,
    quote.estimatedTokens,
    quote.rateCentsPerM,
    reservedCents,
    billingMode,
    house ? 1 : 0,
    runTokenHash,
    now,
  ).run();

  const origin = canonicalOrigin(request, env);
  try {
    const launched = await launchTrainingVm(
      env,
      {
        apiOrigin: origin,
        runId,
        runToken,
        targetModel: recipe.id,
        epochs: quote.epochs,
        gpuTier,
        gcpProject: env.GCP_PROJECT,
        gcpZone,
        hasShard: true,
      },
      fetchImpl,
    );
    await env.DB.prepare(
      "UPDATE training_runs SET gcp_project = ?1, gcp_zone = ?2, gcp_vm_name = ?3, updated_at = ?4 WHERE id = ?5",
    ).bind(launched.project, launched.zone, launched.vmName, Date.now(), runId).run();
    await addEvent(
      env,
      runId,
      "info",
      `Started ephemeral consolidation instance ${launched.vmName} in ${launched.zone}`,
      Date.now(),
    );
  } catch (err) {
    const msg = err?.message || "Failed to create ephemeral consolidation instance.";
    await purgeInputShard(env, runId, shardKey);
    const failRow = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
    await env.DB.prepare(
      "UPDATE training_runs SET status = 'failed', promotion_passed = 0, stage_text = 'Launch failed', error_text = ?1, shard_key = '', updated_at = ?2, finished_at = ?2 WHERE id = ?3",
    ).bind(msg.slice(0, 1500), Date.now(), runId).run();
    if (failRow) {
      await settleRunCredits(env, failRow, {
        outcome: "launch_failed",
        note: "Full refund: instance did not start",
      });
    }
    await addEvent(env, runId, "error", msg, Date.now());
    const failedUpdated = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
    return json(
      {
        run: serializeRun(failedUpdated),
        creditCents: await getUserCreditCents(env, user.id),
        error: { code: "gcp_launch_failed", message: msg },
      },
      502,
    );
  }

  const row = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
  return json({ run: serializeRun(row), quote, billingMode, creditCents: balanceAfterCents }, 201);
}

export async function handleCancelRun(runId, request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user, env);
  if (csrf) return csrf;
  const row = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row) return apiError(404, "not_found", "Training run not found.");
  if (TERMINAL_STATUSES.has(row.status)) {
    return json({ run: serializeRun(row), creditCents: await getUserCreditCents(env, user.id) });
  }
  let deleteNote = "Cancelled by user";
  if (row.gcp_vm_name && isGcpConfigured(env)) {
    try {
      await deleteTrainingVm(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl);
      deleteNote = `Stopped instance ${row.gcp_vm_name}`;
    } catch (err) {
      deleteNote = `Cancelled; cleanup warning: ${err?.message || "unknown error"}`;
    }
  }
  const now = Date.now();
  await purgeInputShard(env, runId, row.shard_key);
  await env.DB.prepare(
    "UPDATE training_runs SET status = 'cancelled', promotion_passed = 0, shard_key = '', stage_text = 'Cancelled', updated_at = ?1, finished_at = ?1 WHERE id = ?2",
  ).bind(now, runId).run();
  const settled = await settleRunCredits(env, row, {
    outcome: "cancelled",
    actualTokens: Number(row.actual_tokens) || 0,
    minCents: minCentsOfRun(row),
    note: "Full refund on cancel",
  });
  await addEvent(
    env,
    runId,
    "warn",
    `${deleteNote}${settled.refundCents > 0 ? ` (refunded $${(settled.refundCents / 100).toFixed(2)})` : ""}`,
    now,
  );
  const updated = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
  return json({ run: serializeRun(updated), creditCents: await getUserCreditCents(env, user.id) });
}

export async function handleDeleteRun(runId, request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user, env);
  if (csrf) return csrf;
  const row = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row) return apiError(404, "not_found", "Training run not found.");
  if (row.gcp_vm_name && !TERMINAL_STATUSES.has(row.status) && isGcpConfigured(env)) {
    await deleteTrainingVm(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl).catch(() => {});
  }
  if (!row.settled_at) {
    await settleRunCredits(env, row, {
      outcome: "cancelled",
      actualTokens: Number(row.actual_tokens) || 0,
      minCents: minCentsOfRun(row),
      note: "Refund on run delete",
    });
  }
  const bucket = r2Bucket(env);
  if (row.shard_key && bucket) await bucket.delete(row.shard_key).catch(() => {});
  if (row.artifact_key && bucket) await bucket.delete(row.artifact_key).catch(() => {});
  if (row.checkpoint_key && bucket) await bucket.delete(row.checkpoint_key).catch(() => {});
  await env.DB.prepare("DELETE FROM training_runs WHERE id = ?1 AND user_id = ?2").bind(runId, user.id).run();
  return json({ ok: true, creditCents: await getUserCreditCents(env, user.id) });
}

export async function handleDownloadArtifact(runId, user, env) {
  const row = await env.DB.prepare(
    "SELECT artifact_key, artifact_filename FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row?.artifact_key) return apiError(404, "not_found", "No adapter artifact for this run.");
  const obj = await r2Bucket(env).get(row.artifact_key);
  if (!obj) return apiError(404, "not_found", "Artifact file expired or is no longer in storage.");
  const filename = sanitizeFilename(row.artifact_filename, DECISION_ARTIFACT_FILENAME, ".gguf");
  const headers = new Headers({
    "content-type": "application/octet-stream",
    "content-disposition": `attachment; filename="${filename}"`,
    "cache-control": "private, no-store",
    ...SECURITY_HEADERS,
  });
  if (typeof obj.size === "number") headers.set("content-length", String(obj.size));
  return new Response(obj.body, { status: 200, headers });
}

export async function handleDownloadCheckpoint(runId, user, env) {
  const row = await env.DB.prepare(
    "SELECT checkpoint_key, target_model FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row?.checkpoint_key) return apiError(404, "not_found", "No checkpoint saved for this run.");
  const obj = await r2Bucket(env).get(row.checkpoint_key);
  if (!obj) return apiError(404, "not_found", "Checkpoint expired or is no longer in storage.");
  const filename = sanitizeFilename(`${row.target_model}-${runId}-lora.tar.gz`, `${runId}-lora.tar.gz`, ".tar.gz");
  const headers = new Headers({
    "content-type": "application/gzip",
    "content-disposition": `attachment; filename="${filename}"`,
    "cache-control": "private, no-store",
    ...SECURITY_HEADERS,
  });
  if (typeof obj.size === "number") headers.set("content-length", String(obj.size));
  return new Response(obj.body, { status: 200, headers });
}

/** Verifies the ephemeral VM's one-time run-scoped bearer token using constant-time hash comparison. */
async function authenticateRunToken(request, runId, env) {
  const auth = request.headers.get("authorization") || "";
  const match = /^Bearer\s+([A-Za-z0-9_-]{24,128})$/.exec(auth);
  if (!match) return null;
  const row = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
  if (!row) return null;
  const hash = await sha256Hex(match[1]);
  if (!timingSafeEqual(hash, row.run_token_hash)) return null;
  return row;
}

export async function handleVmGetShard(runId, request, env) {
  const row = await authenticateRunToken(request, runId, env);
  if (!row) return apiError(401, "unauthorized", "Invalid run token.");
  if (!row.shard_key) return apiError(404, "no_shard", "Run has no uploaded shard.");
  const obj = await r2Bucket(env).get(row.shard_key);
  if (!obj) return apiError(404, "not_found", "Shard not found.");
  return new Response(obj.body, {
    status: 200,
    headers: {
      "content-type": "application/x-ndjson; charset=utf-8",
      "cache-control": "no-store",
      ...SECURITY_HEADERS,
    },
  });
}

const VALID_VM_STATUSES = new Set([
  "provisioning",
  "training",
  "evaluating",
  "uploading",
  "succeeded",
  "failed",
  "failed_gate",
  "preempted",
]);

export async function handleVmCallback(runId, request, env, ctx, fetchImpl = fetch) {
  const row = await authenticateRunToken(request, runId, env);
  if (!row) return apiError(401, "unauthorized", "Invalid run token.");
  if (row.status === "cancelled") {
    return json({ ok: true, cancelled: true });
  }
  let body;
  try {
    body = await request.json();
  } catch {
    return apiError(400, "invalid_json", "Callback payload must be JSON.");
  }

  let status = VALID_VM_STATUSES.has(body?.status) ? body.status : row.status;
  const reportObj = body?.report && typeof body.report === "object" ? body.report : null;
  if (
    status === "succeeded"
    && reportObj
    && (
      reportObj.promotion?.promote === false
      || reportObj.promotion?.promoted === false
      || reportObj.promotion?.passed === false
      || reportObj.promotion_passed === false
    )
  ) {
    status = "failed_gate";
  }

  const pct = typeof body?.progressPct === "number" && Number.isFinite(body.progressPct)
    ? Math.max(0, Math.min(100, Math.round(body.progressPct)))
    : row.progress_pct;
  const actualTokens = typeof body?.actualTokens === "number" && Number.isFinite(body.actualTokens) && body.actualTokens > 0
    ? Math.max(Number(row.actual_tokens) || 0, Math.floor(body.actualTokens))
    : (Number(row.actual_tokens) || 0);
  const stageText = typeof body?.stageText === "string"
    ? body.stageText.trim().slice(0, 200)
    : row.stage_text;
  const errorText = typeof body?.error === "string"
    ? body.error.trim().slice(0, 2000)
    : row.error_text;
  const reportJson = reportObj
    ? JSON.stringify(reportObj).slice(0, 128000)
    : row.report_json;
  const baseRevision = (typeof reportObj?.base_revision === "string" && /^[0-9a-f]{7,64}$/i.test(reportObj.base_revision))
    ? reportObj.base_revision
    : (row.base_revision || LOCKED_BASE_REVISION);

  const isTerminal = TERMINAL_STATUSES.has(status);
  const promotionPassed = status === "succeeded" ? 1 : (isTerminal ? 0 : row.promotion_passed ?? null);
  const now = Date.now();
  const finishedAt = isTerminal ? now : row.finished_at;

  if (isTerminal) {
    await purgeInputShard(env, runId, row.shard_key);
    // Never keep unverified weights if a run finishes in failed_gate / failed / preempted!
    if (status !== "succeeded" && row.artifact_key) {
      await r2Bucket(env)?.delete(row.artifact_key).catch(() => {});
    }
  }

  await env.DB.prepare(
    `UPDATE training_runs
     SET status = ?1, progress_pct = ?2, actual_tokens = ?3, stage_text = ?4, error_text = ?5,
         report_json = ?6, base_revision = ?7, promotion_passed = ?8,
         shard_key = CASE WHEN ?9 = 1 THEN '' ELSE shard_key END,
         artifact_key = CASE WHEN ?10 = 1 THEN '' ELSE artifact_key END,
         updated_at = ?11, finished_at = ?12
     WHERE id = ?13`,
  ).bind(
    status,
    pct,
    actualTokens,
    stageText,
    errorText,
    reportJson,
    baseRevision,
    promotionPassed,
    isTerminal ? 1 : 0,
    isTerminal && status !== "succeeded" ? 1 : 0,
    now,
    finishedAt,
    runId,
  ).run();

  if (stageText) {
    const level = (status === "failed" || status === "failed_gate" || status === "preempted") ? "error" : "info";
    await addEvent(env, runId, level, stageText, now);
  }

  if (isTerminal) {
    const settled = await settleRunCredits(env, row, {
      outcome: status,
      actualTokens: actualTokens || Number(row.estimated_tokens) || 0,
      minCents: minCentsOfRun(row),
      note: status === "succeeded"
        ? "Settled promoted memory update"
        : `Full refund (${status})`,
    });
    if (settled.settled && settled.refundCents > 0) {
      await addEvent(env, runId, "info", `Refunded $${(settled.refundCents / 100).toFixed(2)}`, Date.now());
    }
    if (status === "succeeded") {
      await pruneOldPromotedArtifacts(env, row.user_id, runId);
    }
    if (row.gcp_vm_name && isGcpConfigured(env)) {
      const reap = deleteTrainingVm(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl)
        .then(() => addEvent(env, runId, "info", `Deleted ephemeral instance ${row.gcp_vm_name}`, Date.now()))
        .catch(() => {});
      if (ctx?.waitUntil) ctx.waitUntil(reap);
      else await reap;
    }
  }

  return json({ ok: true });
}

export async function handleVmPutArtifact(runId, request, env) {
  const row = await authenticateRunToken(request, runId, env);
  if (!row) return apiError(401, "unauthorized", "Invalid run token.");
  if (row.status === "cancelled") return apiError(409, "cancelled", "Run was cancelled.");
  if (!request.body) return apiError(400, "empty_body", "Artifact upload body is empty.");

  const contentLength = Number(request.headers.get("content-length") || 0);
  if (contentLength > MAX_ARTIFACT_BYTES) {
    return apiError(413, "too_large", "Adapter artifact exceeds 256 MiB limit.");
  }
  const filename = sanitizeFilename(
    request.headers.get("x-artifact-filename"),
    DECISION_ARTIFACT_FILENAME,
    ".gguf",
  );
  const sha = String(request.headers.get("x-artifact-sha256") || "").toLowerCase();
  const cleanSha = /^[0-9a-f]{64}$/.test(sha) ? sha : "";
  const artifactKey = `artifacts/${row.user_id}/${row.id}/${filename}`;

  const putRes = await r2Bucket(env).put(artifactKey, request.body, {
    httpMetadata: { contentType: "application/octet-stream" },
  });
  const bytes = typeof putRes?.size === "number" ? putRes.size : contentLength;
  const now = Date.now();
  await env.DB.prepare(
    `UPDATE training_runs
     SET artifact_key = ?1, artifact_filename = ?2, artifact_bytes = ?3, artifact_sha256 = ?4, updated_at = ?5
     WHERE id = ?6`,
  ).bind(artifactKey, filename, bytes, cleanSha, now, runId).run();
  await addEvent(env, runId, "info", `Stored ${filename} (${(bytes / (1024 * 1024)).toFixed(1)} MiB)`, now);
  return json({ ok: true, filename, bytes });
}

export async function handleVmPutCheckpoint(runId, request, env) {
  const row = await authenticateRunToken(request, runId, env);
  if (!row) return apiError(401, "unauthorized", "Invalid run token.");
  if (row.status === "cancelled") return apiError(409, "cancelled", "Run was cancelled.");
  if (!request.body) return apiError(400, "empty_body", "Checkpoint upload body is empty.");

  const contentLength = Number(request.headers.get("content-length") || 0);
  if (contentLength > MAX_CHECKPOINT_BYTES) {
    return apiError(413, "too_large", "Checkpoint exceeds 1 GiB limit.");
  }
  const checkpointKey = `checkpoints/${row.user_id}/${row.id}/lora.tar.gz`;
  const putRes = await r2Bucket(env).put(checkpointKey, request.body, {
    httpMetadata: { contentType: "application/gzip" },
  });
  const bytes = typeof putRes?.size === "number" ? putRes.size : contentLength;
  const now = Date.now();
  await env.DB.prepare(
    "UPDATE training_runs SET checkpoint_key = ?1, checkpoint_bytes = ?2, updated_at = ?3 WHERE id = ?4",
  ).bind(checkpointKey, bytes, now, runId).run();
  return json({ ok: true, bytes });
}
