/**
 * Tinker-style Google Cloud Ghost training runs:
 * - Prepaid credits strictly required for every hosted run (zero free compute/R2).
 * - Atomic reserve -> exact token metering -> idempotent settle/refund.
 * - LoRA checkpoint storage & resume (`parentRunId`) + streaming GGUF download.
 */
import { apiError, assertSameOriginIfCookie, isGcpConfigured, isHouseUser, json, SECURITY_HEADERS } from "./auth.js";
import { addCredits, getUserCreditCents, reserveCredits, settleRunCredits } from "./billing.js";
import { randomHex, randomToken, sha256Hex, timingSafeEqual } from "./crypto.js";
import { deleteTrainingVm, getTrainingVmStatus, launchTrainingVm } from "./gcp.js";
import {
  ALLOWED_GCP_ZONES,
  estimateRunQuote,
  GPU_TIERS,
  MAX_ARTIFACT_BYTES,
  MAX_CHECKPOINT_BYTES,
  MODELS,
  sanitizeFilename,
  validateTrainingShard,
} from "./validate.js";

const ACTIVE_STATUSES = new Set(["queued", "provisioning", "training", "evaluating", "uploading"]);
const TERMINAL_STATUSES = new Set(["succeeded", "failed", "cancelled"]);
const RECONCILE_AFTER_MS = 90 * 1000;

function minCentsOfRun(row) {
  const recipe = MODELS[row.target_model];
  const tier = GPU_TIERS[row.gpu_tier] || GPU_TIERS["l4-spot"];
  return recipe ? Math.round(recipe.minCents * tier.multiplier) : 150;
}

function serializeRun(row, events = null) {
  let report = null;
  if (row.report_json) {
    try { report = JSON.parse(row.report_json); } catch {}
  }
  const recipe = MODELS[row.target_model] || null;
  const artifactName = row.artifact_filename || "";
  const installCommand = artifactName && recipe
    ? recipe.installHint.replace("<file.gguf>", artifactName)
    : "";
  const out = {
    id: row.id,
    label: row.label || "",
    targetModel: row.target_model,
    modelName: recipe?.name || row.target_model,
    baseModel: row.base_model,
    quantization: row.quantization,
    gpuTier: row.gpu_tier,
    epochs: Number(row.epochs) || 3,
    parentRunId: row.parent_run_id || "",
    gcpProject: row.gcp_project || "",
    gcpZone: row.gcp_zone || "",
    gcpVmName: row.gcp_vm_name || "",
    status: row.status,
    progressPct: row.progress_pct || 0,
    stageText: row.stage_text || "",
    hasShard: Boolean(row.shard_key),
    shardRows: row.shard_rows || 0,
    shardBytes: row.shard_bytes || 0,
    estimatedTokens: Number(row.estimated_tokens) || 0,
    actualTokens: Number(row.actual_tokens) || 0,
    rateCentsPerM: Number(row.rate_cents_per_m) || 0,
    reservedCents: Number(row.reserved_cents) || 0,
    billedCents: Number(row.billed_cents) || 0,
    isHouse: Boolean(row.is_house),
    settledAt: row.settled_at || null,
    hasArtifact: Boolean(row.artifact_key),
    artifactBytes: row.artifact_bytes || 0,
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

async function reconcileVmIfStale(env, row, now = Date.now(), fetchImpl = fetch) {
  if (!ACTIVE_STATUSES.has(row.status) || !row.gcp_vm_name || !isGcpConfigured(env)) return row;
  if (now - (row.updated_at || 0) < RECONCILE_AFTER_MS) return row;
  try {
    const vmStatus = await getTrainingVmStatus(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl);
    if (vmStatus === "NOT_FOUND" || vmStatus === "TERMINATED") {
      const preempted = row.gpu_tier === "l4-spot";
      const msg = preempted
        ? "GCP Spot L4 VM was preempted before finishing. Prepaid credits refunded in full."
        : "GCP L4 VM stopped before reporting completion.";
      await env.DB.prepare(
        "UPDATE training_runs SET status = 'failed', stage_text = ?1, error_text = ?2, updated_at = ?3, finished_at = ?3 WHERE id = ?4 AND status = ?5",
      ).bind("VM stopped", msg, now, row.id, row.status).run();
      await settleRunCredits(env, row, {
        outcome: preempted ? "preempted" : "failed",
        actualTokens: Number(row.actual_tokens) || 0,
        minCents: minCentsOfRun(row),
        vmBooted: (row.progress_pct || 0) >= 5,
        note: preempted ? "Full refund after GCP Spot preemption" : "Settlement after unexpected VM stop",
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
    return {
      targetModel: String(form.get("targetModel") || ""),
      quantization: String(form.get("quantization") || ""),
      gpuTier: String(form.get("gpuTier") || "l4-spot"),
      gcpZone: String(form.get("gcpZone") || ""),
      epochs: Number(form.get("epochs") || 3),
      parentRunId: String(form.get("parentRunId") || "").trim(),
      label: String(form.get("label") || ""),
      shardText,
    };
  }
  const body = await request.json();
  return {
    targetModel: String(body?.targetModel || ""),
    quantization: String(body?.quantization || ""),
    gpuTier: String(body?.gpuTier || "l4-spot"),
    gcpZone: String(body?.gcpZone || ""),
    epochs: Number(body?.epochs || 3),
    parentRunId: String(body?.parentRunId || "").trim(),
    label: String(body?.label || ""),
    shardText: typeof body?.shardText === "string" ? body.shardText : "",
  };
}

export async function handleCreateRun(request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user);
  if (csrf) return csrf;
  if (!isGcpConfigured(env)) {
    return apiError(503, "gcp_unconfigured", "Hosted Google Cloud training is not configured on this server.");
  }

  let input;
  try {
    input = await parseCreateInput(request);
  } catch {
    return apiError(400, "invalid_body", "Could not parse training run request.");
  }

  const recipe = MODELS[input.targetModel];
  if (!recipe) {
    return apiError(400, "invalid_model", `Choose one of: ${Object.keys(MODELS).join(", ")}.`);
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

  let shardCheck = null;
  if (input.shardText.trim()) {
    shardCheck = validateTrainingShard(input.shardText, recipe.id);
    if (!shardCheck.ok) {
      return apiError(400, "invalid_shard", shardCheck.error);
    }
  }
  const minRows = recipe.id.startsWith("ghost-agent") ? 20 : 10;
  if (!shardCheck || shardCheck.rows < minRows) {
    return apiError(
      400,
      "shard_required",
      `${recipe.name} requires a scrubbed .jsonl training shard with at least ${minRows} rows.`,
    );
  }

  // Optional Tinker-style LoRA checkpoint resume validation.
  let parentRunId = "";
  if (input.parentRunId) {
    const parent = await env.DB.prepare(
      "SELECT id, target_model, checkpoint_key FROM training_runs WHERE id = ?1 AND user_id = ?2",
    ).bind(input.parentRunId, user.id).first();
    if (!parent || !parent.checkpoint_key) {
      return apiError(400, "invalid_parent", "Selected parent checkpoint does not exist or has no saved LoRA weights.");
    }
    if (parent.target_model !== recipe.id) {
      return apiError(400, "parent_model_mismatch", "Parent checkpoint model must match the selected target model.");
    }
    parentRunId = parent.id;
  }

  const active = await env.DB.prepare(
    "SELECT id FROM training_runs WHERE user_id = ?1 AND status IN ('queued','provisioning','training','evaluating','uploading') LIMIT 1",
  ).bind(user.id).first();
  if (active) {
    return apiError(409, "run_in_progress", "One cloud training run is already active. Wait for it or stop it first.");
  }

  const quote = estimateRunQuote({
    targetModel: recipe.id,
    gpuTier,
    shardBytes: shardCheck.bytes,
    epochs: input.epochs,
  });
  const house = isHouseUser(env, user);
  const runId = "run_" + randomHex(10);

  // Anything we pay for (GCP GPU + R2 shard/checkpoint/artifact) MUST be backed by prepaid credits.
  let reservedCents = 0;
  let balanceAfterCents = await getUserCreditCents(env, user.id);
  if (!house) {
    const resv = await reserveCredits(
      env,
      user.id,
      quote.reservedCents,
      runId,
      `Reserve ${recipe.name} (${quote.epochs} ep, ~${Math.round(quote.estimatedTokens / 1000)}k tok)`,
    );
    if (!resv.ok) {
      return apiError(
        402,
        "insufficient_credits",
        `Need $${(quote.reservedCents / 100).toFixed(2)} in prepaid credits to start this run (current balance: $${(resv.balanceCents / 100).toFixed(2)}). Top up credits first.`,
        { quote, balanceCents: resv.balanceCents, shortfallCents: quote.reservedCents - resv.balanceCents },
      );
    }
    reservedCents = quote.reservedCents;
    balanceAfterCents = resv.balanceCents;
  }

  const now = Date.now();
  const runToken = randomToken(32);
  const runTokenHash = await sha256Hex(runToken);
  const shardKey = `shards/${user.id}/${runId}.jsonl`;

  try {
    await env.TRAINING_BUCKET.put(shardKey, input.shardText, {
      httpMetadata: { contentType: "application/x-ndjson" },
    });
  } catch (err) {
    if (!house && reservedCents > 0) {
      await addCredits(env, {
        userId: user.id,
        amountCents: reservedCents,
        kind: "refund",
        externalRef: `r2fail:${runId}`,
        note: "Full refund: shard upload failed",
      }).catch(() => {});
    }
    return apiError(500, "storage_failed", err?.message || "Failed to upload shard to R2.");
  }

  await env.DB.prepare(
    `INSERT INTO training_runs (
      id, user_id, label, target_model, base_model, quantization, gpu_tier,
      epochs, parent_run_id, gcp_project, gcp_zone, gcp_vm_name, status, progress_pct, stage_text,
      shard_key, shard_rows, shard_bytes,
      estimated_tokens, actual_tokens, rate_cents_per_m, reserved_cents, billed_cents, is_house,
      run_token_hash, created_at, updated_at
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '', 'provisioning', 2, ?12, ?13, ?14, ?15, ?16, 0, ?17, ?18, 0, ?19, ?20, ?21, ?21)`,
  ).bind(
    runId,
    user.id,
    label,
    recipe.id,
    recipe.baseModel,
    quant,
    gpuTier,
    quote.epochs,
    parentRunId,
    env.GCP_PROJECT || "",
    gcpZone,
    `Requesting ${GPU_TIERS[gpuTier].label} in ${gcpZone}`,
    shardKey,
    shardCheck.rows,
    shardCheck.bytes,
    quote.estimatedTokens,
    quote.rateCentsPerM,
    reservedCents,
    house ? 1 : 0,
    runTokenHash,
    now,
  ).run();

  const origin = new URL(request.url).origin;
  try {
    const launched = await launchTrainingVm(
      env,
      {
        apiOrigin: origin,
        runId,
        runToken,
        targetModel: recipe.id,
        baseModel: recipe.baseModel,
        quantization: quant,
        gpuTier,
        epochs: quote.epochs,
        gcpProject: env.GCP_PROJECT,
        gcpZone,
        hasShard: true,
        hasParentCheckpoint: Boolean(parentRunId),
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
      `Created GCP VM ${launched.vmName} (${gpuTier}, ${quote.epochs} ep${parentRunId ? `, resuming ${parentRunId}` : ""}) in ${launched.zone}`,
      Date.now(),
    );
  } catch (err) {
    const msg = err?.message || "Failed to create Google Cloud L4 VM.";
    await env.TRAINING_BUCKET.delete(shardKey).catch(() => {});
    const failRow = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
    await env.DB.prepare(
      "UPDATE training_runs SET status = 'failed', stage_text = 'VM launch failed', error_text = ?1, shard_key = '', updated_at = ?2, finished_at = ?2 WHERE id = ?3",
    ).bind(msg.slice(0, 1500), Date.now(), runId).run();
    if (failRow) {
      await settleRunCredits(env, failRow, {
        outcome: "launch_failed",
        vmBooted: false,
        note: "Full refund: GCP VM did not start",
      });
    }
    await addEvent(env, runId, "error", `${msg} (prepaid reserve refunded)`, Date.now());
    const failedUpdated = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
    return json(
      { run: serializeRun(failedUpdated), creditCents: await getUserCreditCents(env, user.id), error: { code: "gcp_launch_failed", message: msg } },
      502,
    );
  }

  const row = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
  return json({ run: serializeRun(row), quote, creditCents: balanceAfterCents }, 201);
}

export async function handleCancelRun(runId, request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOriginIfCookie(request, user);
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
      deleteNote = `Deleted GCP VM ${row.gcp_vm_name}`;
    } catch (err) {
      deleteNote = `Cancelled; VM cleanup warning: ${err?.message || "unknown error"}`;
    }
  }
  const now = Date.now();
  await env.DB.prepare(
    "UPDATE training_runs SET status = 'cancelled', stage_text = 'Cancelled', updated_at = ?1, finished_at = ?1 WHERE id = ?2",
  ).bind(now, runId).run();
  const settled = await settleRunCredits(env, row, {
    outcome: "cancelled",
    actualTokens: Number(row.actual_tokens) || 0,
    minCents: minCentsOfRun(row),
    vmBooted: (row.progress_pct || 0) >= 5,
    note: "Unused reserve refunded on cancel",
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
  const csrf = assertSameOriginIfCookie(request, user);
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
      vmBooted: (row.progress_pct || 0) >= 5,
      note: "Refund on run delete",
    });
  }
  if (row.shard_key) await env.TRAINING_BUCKET.delete(row.shard_key).catch(() => {});
  if (row.artifact_key) await env.TRAINING_BUCKET.delete(row.artifact_key).catch(() => {});
  if (row.checkpoint_key) await env.TRAINING_BUCKET.delete(row.checkpoint_key).catch(() => {});
  await env.DB.prepare("DELETE FROM training_runs WHERE id = ?1 AND user_id = ?2").bind(runId, user.id).run();
  return json({ ok: true, creditCents: await getUserCreditCents(env, user.id) });
}

export async function handleDownloadArtifact(runId, user, env) {
  const row = await env.DB.prepare(
    "SELECT artifact_key, artifact_filename FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row?.artifact_key) return apiError(404, "not_found", "No trained GGUF artifact for this run.");
  const obj = await env.TRAINING_BUCKET.get(row.artifact_key);
  if (!obj) return apiError(404, "not_found", "Artifact file expired or is no longer in storage.");
  const filename = sanitizeFilename(row.artifact_filename, `${runId}.gguf`, ".gguf");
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
  if (!row?.checkpoint_key) return apiError(404, "not_found", "No LoRA checkpoint saved for this run.");
  const obj = await env.TRAINING_BUCKET.get(row.checkpoint_key);
  if (!obj) return apiError(404, "not_found", "LoRA checkpoint expired or is no longer in storage.");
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
  const obj = await env.TRAINING_BUCKET.get(row.shard_key);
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

export async function handleVmGetParentCheckpoint(runId, request, env) {
  const row = await authenticateRunToken(request, runId, env);
  if (!row) return apiError(401, "unauthorized", "Invalid run token.");
  if (!row.parent_run_id) return apiError(404, "no_parent", "Run does not resume from a parent checkpoint.");
  const parent = await env.DB.prepare(
    "SELECT checkpoint_key FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(row.parent_run_id, row.user_id).first();
  if (!parent?.checkpoint_key) return apiError(404, "not_found", "Parent LoRA checkpoint not found.");
  const obj = await env.TRAINING_BUCKET.get(parent.checkpoint_key);
  if (!obj) return apiError(404, "not_found", "Parent LoRA checkpoint expired.");
  return new Response(obj.body, {
    status: 200,
    headers: {
      "content-type": "application/gzip",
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
  const status = VALID_VM_STATUSES.has(body?.status) ? body.status : row.status;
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
  const reportJson = body?.report && typeof body.report === "object"
    ? JSON.stringify(body.report).slice(0, 128000)
    : row.report_json;
  const now = Date.now();
  const finishedAt = TERMINAL_STATUSES.has(status) ? now : row.finished_at;

  await env.DB.prepare(
    `UPDATE training_runs
     SET status = ?1, progress_pct = ?2, actual_tokens = ?3, stage_text = ?4, error_text = ?5, report_json = ?6, updated_at = ?7, finished_at = ?8
     WHERE id = ?9`,
  ).bind(status, pct, actualTokens, stageText, errorText, reportJson, now, finishedAt, runId).run();

  if (stageText) {
    const level = status === "failed" ? "error" : "info";
    await addEvent(env, runId, level, stageText, now);
  }

  if (TERMINAL_STATUSES.has(status)) {
    const settled = await settleRunCredits(env, row, {
      outcome: status === "succeeded" ? "succeeded" : "failed",
      actualTokens: actualTokens || Number(row.estimated_tokens) || 0,
      minCents: minCentsOfRun(row),
      vmBooted: true,
      note: status === "succeeded"
        ? `Settled ${Math.round((actualTokens || row.estimated_tokens || 0) / 1000)}k tokens`
        : "Partial refund after training failure",
    });
    if (settled.settled && settled.refundCents > 0) {
      await addEvent(env, runId, "info", `Settled $${(settled.billedCents / 100).toFixed(2)}; refunded $${(settled.refundCents / 100).toFixed(2)}`, Date.now());
    }
    if (row.gcp_vm_name && isGcpConfigured(env)) {
      const reap = deleteTrainingVm(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl)
        .then(() => addEvent(env, runId, "info", `Deleted ephemeral GCP VM ${row.gcp_vm_name}`, Date.now()))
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
    return apiError(413, "too_large", "Artifact exceeds 8 GiB limit.");
  }
  const filename = sanitizeFilename(request.headers.get("x-artifact-filename"), `${row.target_model}-${runId}.gguf`, ".gguf");
  const sha = String(request.headers.get("x-artifact-sha256") || "").toLowerCase();
  const cleanSha = /^[0-9a-f]{64}$/.test(sha) ? sha : "";
  const artifactKey = `artifacts/${row.user_id}/${row.id}/${filename}`;

  const putRes = await env.TRAINING_BUCKET.put(artifactKey, request.body, {
    httpMetadata: { contentType: "application/octet-stream" },
  });
  const bytes = typeof putRes?.size === "number" ? putRes.size : contentLength;
  const now = Date.now();
  await env.DB.prepare(
    `UPDATE training_runs
     SET artifact_key = ?1, artifact_filename = ?2, artifact_bytes = ?3, artifact_sha256 = ?4, updated_at = ?5
     WHERE id = ?6`,
  ).bind(artifactKey, filename, bytes, cleanSha, now, runId).run();
  await addEvent(env, runId, "info", `Stored ${filename} (${Math.round(bytes / (1024 * 1024))} MiB) in R2`, now);
  return json({ ok: true, filename, bytes });
}

export async function handleVmPutCheckpoint(runId, request, env) {
  const row = await authenticateRunToken(request, runId, env);
  if (!row) return apiError(401, "unauthorized", "Invalid run token.");
  if (row.status === "cancelled") return apiError(409, "cancelled", "Run was cancelled.");
  if (!request.body) return apiError(400, "empty_body", "Checkpoint upload body is empty.");

  const contentLength = Number(request.headers.get("content-length") || 0);
  if (contentLength > MAX_CHECKPOINT_BYTES) {
    return apiError(413, "too_large", "LoRA checkpoint exceeds 1 GiB limit.");
  }
  const checkpointKey = `checkpoints/${row.user_id}/${row.id}/lora.tar.gz`;
  const putRes = await env.TRAINING_BUCKET.put(checkpointKey, request.body, {
    httpMetadata: { contentType: "application/gzip" },
  });
  const bytes = typeof putRes?.size === "number" ? putRes.size : contentLength;
  const now = Date.now();
  await env.DB.prepare(
    "UPDATE training_runs SET checkpoint_key = ?1, checkpoint_bytes = ?2, updated_at = ?3 WHERE id = ?4",
  ).bind(checkpointKey, bytes, now, runId).run();
  await addEvent(env, runId, "info", `Saved resumable LoRA checkpoint (${Math.round(bytes / (1024 * 1024))} MiB)`, now);
  return json({ ok: true, bytes });
}
