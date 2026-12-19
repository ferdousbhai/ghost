/**
 * Google Cloud Ghost training runs CRUD, R2 shard/artifact streaming,
 * VM lifecycle callbacks, and self-hosted CLI fallback.
 */
import { apiError, assertSameOrigin, canDispatchCloudGpu, isGcpConfigured, json } from "./auth.js";
import { randomHex, randomToken, sha256Hex, timingSafeEqual } from "./crypto.js";
import { deleteTrainingVm, getTrainingVmStatus, launchTrainingVm } from "./gcp.js";
import {
  ALLOWED_GCP_ZONES,
  GPU_TIERS,
  MAX_ARTIFACT_BYTES,
  MODELS,
  sanitizeFilename,
  validateTrainingShard,
} from "./validate.js";

const ACTIVE_STATUSES = new Set(["queued", "provisioning", "training", "evaluating", "uploading"]);
const TERMINAL_STATUSES = new Set(["succeeded", "failed", "cancelled"]);
const RECONCILE_AFTER_MS = 90 * 1000;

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
    gcpProject: row.gcp_project || "",
    gcpZone: row.gcp_zone || "",
    gcpVmName: row.gcp_vm_name || "",
    status: row.status,
    progressPct: row.progress_pct || 0,
    stageText: row.stage_text || "",
    hasShard: Boolean(row.shard_key),
    shardRows: row.shard_rows || 0,
    shardBytes: row.shard_bytes || 0,
    hasArtifact: Boolean(row.artifact_key),
    artifactBytes: row.artifact_bytes || 0,
    artifactSha256: row.artifact_sha256 || "",
    artifactFilename: artifactName,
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

function buildCliCommand(run, origin, runToken) {
  const recipe = MODELS[run.target_model];
  const zone = run.gcp_zone || "asia-southeast1-b";
  const spotFlag = run.gpu_tier === "l4-spot" ? "SPOT" : "STANDARD";
  if (run.target_model === "ghost-agent-4b") {
    return [
      `git clone --depth 1 ${recipe.repoUrl} ghost-agent && cd ghost-agent`,
      run.shard_key
        ? `curl -fsSL -H "Authorization: Bearer ${runToken}" "${origin}/api/training/runs/${run.id}/shard" -o custom_shard.jsonl`
        : `# Prepare data/train.jsonl and data/val.jsonl (zero-PII ChatML)`,
      `GCP_PROJECT="<your-gcp-project>" GCP_ZONE="${zone}" GCP_MODEL="${spotFlag}" bash run_gcp_l4.sh "${run.base_model}" ghost-agent-4b "${run.quantization}"`,
    ].join("\n");
  }
  return [
    `git clone --depth 1 ${recipe.repoUrl} ghost-decision && cd ghost-decision`,
    run.shard_key
      ? `curl -fsSL -H "Authorization: Bearer ${runToken}" "${origin}/api/training/runs/${run.id}/shard" -o custom_shard.jsonl`
      : `# Uses tracked raw_shards/ base recipe`,
    `python3 build_dataset.py && python3 train.py --base-repo "${run.base_model}" --out-dir out/local`,
  ].join("\n");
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
      const msg = row.gpu_tier === "l4-spot"
        ? "GCP Spot L4 VM stopped or was preempted before finishing. Retry or pick Standard L4."
        : "GCP L4 VM stopped before reporting completion.";
      await env.DB.prepare(
        "UPDATE training_runs SET status = 'failed', stage_text = ?1, error_text = ?2, updated_at = ?3, finished_at = ?3 WHERE id = ?4 AND status = ?5",
      ).bind("VM stopped", msg, now, row.id, row.status).run();
      await addEvent(env, row.id, "error", msg, now);
      return { ...row, status: "failed", stage_text: "VM stopped", error_text: msg, updated_at: now, finished_at: now };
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
  return json({ runs });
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
      label: String(form.get("label") || ""),
      mode: String(form.get("mode") || "cloud"),
      shardText,
    };
  }
  const body = await request.json();
  return {
    targetModel: String(body?.targetModel || ""),
    quantization: String(body?.quantization || ""),
    gpuTier: String(body?.gpuTier || "l4-spot"),
    gcpZone: String(body?.gcpZone || ""),
    label: String(body?.label || ""),
    mode: String(body?.mode || "cloud"),
    shardText: typeof body?.shardText === "string" ? body.shardText : "",
  };
}

export async function handleCreateRun(request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOrigin(request);
  if (csrf) return csrf;

  let input;
  try {
    input = await parseCreateInput(request);
  } catch {
    return apiError(400, "invalid_body", "Could not parse training run request.");
  }

  const recipe = MODELS[input.targetModel];
  if (!recipe) {
    return apiError(400, "invalid_model", "Choose ghost-decision-0.8b or ghost-agent-4b.");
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
  const minRows = recipe.id === "ghost-agent-4b" ? 20 : 10;
  if (!shardCheck || shardCheck.rows < minRows) {
    return apiError(
      400,
      "shard_required",
      `${recipe.name} requires a scrubbed .jsonl training shard with at least ${minRows} rows.`,
    );
  }

  const wantsCloud = input.mode !== "cli" && canDispatchCloudGpu(env, user);
  if (wantsCloud) {
    const active = await env.DB.prepare(
      "SELECT id FROM training_runs WHERE user_id = ?1 AND status IN ('queued','provisioning','training','evaluating','uploading') LIMIT 1",
    ).bind(user.id).first();
    if (active) {
      return apiError(409, "run_in_progress", "One cloud training run is already active. Wait for it or cancel it first.");
    }
  }

  const now = Date.now();
  const runId = "run_" + randomHex(10);
  const runToken = randomToken(32);
  const runTokenHash = await sha256Hex(runToken);

  let shardKey = "";
  let shardRows = 0;
  let shardBytes = 0;
  if (shardCheck) {
    shardKey = `shards/${user.id}/${runId}.jsonl`;
    shardRows = shardCheck.rows;
    shardBytes = shardCheck.bytes;
    await env.TRAINING_BUCKET.put(shardKey, input.shardText, {
      httpMetadata: { contentType: "application/x-ndjson" },
    });
  }

  const initialStatus = wantsCloud ? "provisioning" : "ready_for_cli";
  const initialStage = wantsCloud
    ? `Requesting ${GPU_TIERS[gpuTier].label} in ${gcpZone}`
    : "Ready to run on your own Google Cloud project";

  await env.DB.prepare(
    `INSERT INTO training_runs (
      id, user_id, label, target_model, base_model, quantization, gpu_tier,
      gcp_project, gcp_zone, gcp_vm_name, status, progress_pct, stage_text,
      shard_key, shard_rows, shard_bytes, run_token_hash, created_at, updated_at
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?17)`,
  ).bind(
    runId,
    user.id,
    label,
    recipe.id,
    recipe.baseModel,
    quant,
    gpuTier,
    wantsCloud ? (env.GCP_PROJECT || "") : "",
    gcpZone,
    initialStatus,
    wantsCloud ? 2 : 0,
    initialStage,
    shardKey,
    shardRows,
    shardBytes,
    runTokenHash,
    now,
  ).run();

  const origin = new URL(request.url).origin;

  if (wantsCloud) {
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
          gcpProject: env.GCP_PROJECT,
          gcpZone,
          hasShard: Boolean(shardKey),
        },
        fetchImpl,
      );
      await env.DB.prepare(
        "UPDATE training_runs SET gcp_project = ?1, gcp_zone = ?2, gcp_vm_name = ?3, updated_at = ?4 WHERE id = ?5",
      ).bind(launched.project, launched.zone, launched.vmName, Date.now(), runId).run();
      await addEvent(env, runId, "info", `Created GCP VM ${launched.vmName} (${gpuTier}) in ${launched.zone}`, Date.now());
    } catch (err) {
      const msg = err?.message || "Failed to create Google Cloud L4 VM.";
      await env.DB.prepare(
        "UPDATE training_runs SET status = 'failed', stage_text = 'VM launch failed', error_text = ?1, updated_at = ?2, finished_at = ?2 WHERE id = ?3",
      ).bind(msg.slice(0, 1500), Date.now(), runId).run();
      await addEvent(env, runId, "error", msg, Date.now());
      const failedRow = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
      return json({ run: serializeRun(failedRow), error: { code: "gcp_launch_failed", message: msg } }, 502);
    }
  } else {
    await addEvent(env, runId, "info", "Created self-hosted training run; copy the CLI command to launch on your GCP project.", now);
  }

  const row = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
  const payload = { run: serializeRun(row) };
  if (!wantsCloud) {
    payload.cliCommand = buildCliCommand(row, origin, runToken);
  }
  return json(payload, 201);
}

export async function handleCancelRun(runId, request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOrigin(request);
  if (csrf) return csrf;
  const row = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row) return apiError(404, "not_found", "Training run not found.");
  if (TERMINAL_STATUSES.has(row.status)) {
    return json({ run: serializeRun(row) });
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
  await addEvent(env, runId, "warn", deleteNote, now);
  const updated = await env.DB.prepare("SELECT * FROM training_runs WHERE id = ?1").bind(runId).first();
  return json({ run: serializeRun(updated) });
}

export async function handleDeleteRun(runId, request, user, env, fetchImpl = fetch) {
  const csrf = assertSameOrigin(request);
  if (csrf) return csrf;
  const row = await env.DB.prepare(
    "SELECT * FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row) return apiError(404, "not_found", "Training run not found.");
  if (row.gcp_vm_name && !TERMINAL_STATUSES.has(row.status) && isGcpConfigured(env)) {
    await deleteTrainingVm(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl).catch(() => {});
  }
  if (row.shard_key) await env.TRAINING_BUCKET.delete(row.shard_key).catch(() => {});
  if (row.artifact_key) await env.TRAINING_BUCKET.delete(row.artifact_key).catch(() => {});
  await env.DB.prepare("DELETE FROM training_runs WHERE id = ?1 AND user_id = ?2").bind(runId, user.id).run();
  return json({ ok: true });
}

export async function handleDownloadArtifact(runId, user, env) {
  const row = await env.DB.prepare(
    "SELECT artifact_key, artifact_filename FROM training_runs WHERE id = ?1 AND user_id = ?2",
  ).bind(runId, user.id).first();
  if (!row?.artifact_key) return apiError(404, "not_found", "No trained GGUF artifact for this run.");
  const obj = await env.TRAINING_BUCKET.get(row.artifact_key);
  if (!obj) return apiError(404, "not_found", "Artifact file is no longer in storage.");
  const filename = sanitizeFilename(row.artifact_filename, `${runId}.gguf`);
  const headers = new Headers({
    "content-type": "application/octet-stream",
    "content-disposition": `attachment; filename="${filename}"`,
    "cache-control": "private, no-store",
    "x-content-type-options": "nosniff",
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
     SET status = ?1, progress_pct = ?2, stage_text = ?3, error_text = ?4, report_json = ?5, updated_at = ?6, finished_at = ?7
     WHERE id = ?8`,
  ).bind(status, pct, stageText, errorText, reportJson, now, finishedAt, runId).run();

  if (stageText) {
    const level = status === "failed" ? "error" : "info";
    await addEvent(env, runId, level, stageText, now);
  }

  // Immediately reap the ephemeral GCP VM once the run reaches a terminal state.
  if (TERMINAL_STATUSES.has(status) && row.gcp_vm_name && isGcpConfigured(env)) {
    const reap = deleteTrainingVm(env, row.gcp_project, row.gcp_zone, row.gcp_vm_name, fetchImpl)
      .then(() => addEvent(env, runId, "info", `Deleted ephemeral GCP VM ${row.gcp_vm_name}`, Date.now()))
      .catch(() => {});
    if (ctx?.waitUntil) ctx.waitUntil(reap);
    else await reap;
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
  const filename = sanitizeFilename(request.headers.get("x-artifact-filename"), `${row.target_model}-${runId}.gguf`);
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
