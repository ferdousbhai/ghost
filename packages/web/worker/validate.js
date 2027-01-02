/**
 * Shared validation for tailnet hostnames, Ghost Decision 0.8B memory
 * consolidation shards, outcome-gated billing, and account memory summaries.
 */

export const MAX_MACHINES = 64;
export const MAX_FORGOTTEN = 128;
export const MAX_SHARD_BYTES = 15 * 1024 * 1024;
export const MAX_SHARD_ROWS = 20000;
export const MAX_ARTIFACT_BYTES = 256 * 1024 * 1024;
export const MAX_CHECKPOINT_BYTES = 1024 * 1024 * 1024;

export const LOCKED_BASE_REVISION = "538d9c86bae4a89ed9b413226da9ce9cedd714b6";
export const DECISION_ARTIFACT_FILENAME = "ghost-decision-0.8b-lora.gguf";
export const FIRST_AWAKENING_MIN_ROWS = 25;
export const CREDIT_RUN_PRICE_CENTS = 150;
export const MAX_SUBSCRIPTION_RUNS_PER_30D = 8;
export const MAX_RETAINED_ARTIFACTS_PER_USER = 10;

export const ALLOWED_GCP_ZONES = [
  "asia-southeast1-a",
  "asia-southeast1-b",
  "asia-southeast1-c",
  "us-central1-a",
  "us-central1-b",
  "us-central1-c",
  "us-east1-b",
  "us-east1-c",
  "us-west1-a",
  "us-west1-b",
  "europe-west4-a",
  "europe-west4-b",
];

/** Subscription plans for For you memory ($5/month or $49/year). */
export const SUBSCRIPTION_PLANS = {
  monthly: {
    id: "monthly",
    amountCents: 500,
    interval: "month",
    productName: "For you memory (Monthly)",
    label: "$5/month",
  },
  annual: {
    id: "annual",
    amountCents: 4900,
    interval: "year",
    productName: "For you memory (Annual)",
    label: "$49/year",
  },
};

/** Legacy prepaid credit top-up bounds ($5-$500) kept for existing credit callers. */
export const MIN_TOPUP_CENTS = 500;
export const MAX_TOPUP_CENTS = 50000;
export const QUICK_TOPUP_DOLLARS = [5, 20, 50];

const LEGACY_PACK_CENTS = {
  pack_10: 1000,
  pack_25: 2500,
  pack_100: 10000,
};

function parseStrictInt(value) {
  if (typeof value === "number") return Number.isSafeInteger(value) ? value : null;
  if (typeof value === "string" && /^\d+$/.test(value.trim())) {
    const n = Number(value.trim());
    return Number.isSafeInteger(n) ? n : null;
  }
  return null;
}

export function formatTopupLabel(cents) {
  const n = Math.floor(Number(cents) || 0);
  return n % 100 === 0 ? `$${n / 100}` : `$${(n / 100).toFixed(2)}`;
}

/** Validates custom whole-dollar (`amountDollars`), integer-cent (`amountCents`), or legacy `packId` top-up requests. */
export function parseTopupCents(body) {
  const minDollars = Math.ceil(MIN_TOPUP_CENTS / 100);
  const maxDollars = Math.floor(MAX_TOPUP_CENTS / 100);
  const rangeError = `Enter a whole dollar amount between $${minDollars} and $${maxDollars}.`;
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    return { ok: false, error: rangeError };
  }
  const hasDollars = Object.prototype.hasOwnProperty.call(body, "amountDollars") && body.amountDollars !== undefined;
  const hasCents = Object.prototype.hasOwnProperty.call(body, "amountCents") && body.amountCents !== undefined;
  if (hasDollars || hasCents) {
    let fromDollars = null;
    if (hasDollars) {
      const dollars = parseStrictInt(body.amountDollars);
      if (dollars === null || dollars < minDollars || dollars > maxDollars) {
        return { ok: false, error: rangeError };
      }
      fromDollars = dollars * 100;
    }
    let fromCents = null;
    if (hasCents) {
      const cents = parseStrictInt(body.amountCents);
      if (cents === null || cents < MIN_TOPUP_CENTS || cents > MAX_TOPUP_CENTS) {
        return { ok: false, error: `Amount must be between $${minDollars} and $${maxDollars}.` };
      }
      fromCents = cents;
    }
    if (fromDollars !== null && fromCents !== null && fromDollars !== fromCents) {
      return { ok: false, error: "amountDollars and amountCents must match." };
    }
    return { ok: true, amountCents: fromDollars ?? fromCents };
  }
  if (typeof body.packId === "string" && Object.prototype.hasOwnProperty.call(LEGACY_PACK_CENTS, body.packId)) {
    return { ok: true, amountCents: LEGACY_PACK_CENTS[body.packId] };
  }
  return { ok: false, error: rangeError };
}

/**
 * Hosted per-customer weight consolidation targets ONLY `ghost-decision-0.8b`.
 * `ghost-agent-e2b` stays 100% general/upstream.
 */
export const MODELS = {
  "ghost-decision-0.8b": {
    id: "ghost-decision-0.8b",
    name: "Ghost Decision 0.8B",
    summary: "Local CPU triage, lane routing, privacy split, and tool veto.",
    baseModel: "labqoat/qev-0.8b",
    baseRevision: LOCKED_BASE_REVISION,
    artifactFilename: DECISION_ARTIFACT_FILENAME,
    repoUrl: "https://github.com/ferdousbhai/ghost-models.git",
    repoSubdir: "decision",
    defaultQuant: "Q8_0",
    allowedQuants: ["Q8_0", "F16"],
    creditPriceCents: CREDIT_RUN_PRICE_CENTS,
    rateCentsPerM: CREDIT_RUN_PRICE_CENTS,
    minCents: CREDIT_RUN_PRICE_CENTS,
    estMinutes: 12,
    installHint: "for-you learn --now   # or: ghost learn --now",
  },
};

export const GPU_TIERS = {
  "l4-spot": { id: "l4-spot", label: "GCP L4 Spot", spot: true, multiplier: 1.0 },
  "l4-standard": { id: "l4-standard", label: "GCP L4 Dedicated", spot: false, multiplier: 1.0 },
};

/** Flat $1.50 (150 cents) fallback credit reservation for legacy credit-backed runs. */
export function estimateRunQuote({ targetModel, shardBytes = 0, epochs = 3 }) {
  const recipe = MODELS[targetModel];
  if (!recipe) throw new Error(`Unknown model: ${targetModel}`);
  const clampedEpochs = Math.max(1, Math.min(5, Math.round(Number(epochs) || 3)));
  const bytes = Math.max(0, Math.floor(Number(shardBytes) || 0));
  const estimatedTokens = Math.max(1000, Math.ceil((bytes / 4) * 1.15) * clampedEpochs);
  return {
    epochs: clampedEpochs,
    estimatedTokens,
    rateCentsPerM: recipe.creditPriceCents,
    minCents: recipe.creditPriceCents,
    reservedCents: recipe.creditPriceCents,
  };
}

/**
 * Outcome-gated settlement for legacy prepaid credit runs:
 * - Charges flat $1.50 (150 cents) ONLY when `outcome === "succeeded"`.
 * - Charges $0 (100% refund) on `failed`, `failed_gate`, `preempted`, `launch_failed`, or `cancelled`.
 */
export function computeFinalCharge({ minCents = CREDIT_RUN_PRICE_CENTS, reservedCents = 0, outcome }) {
  const reserved = Math.max(0, Math.floor(Number(reservedCents) || 0));
  if (reserved <= 0) return 0;
  if (outcome === "succeeded") {
    const target = Math.max(0, Math.floor(Number(minCents) || CREDIT_RUN_PRICE_CENTS));
    return Math.min(reserved, target || CREDIT_RUN_PRICE_CENTS);
  }
  return 0;
}

/** Exact same 4+ label .ts.net[:port] normalization as public/js/net.js. */
export function normalizeHost(input) {
  let value = String(input || "").trim().toLowerCase();
  value = value.replace(/^[a-z]+:\/\//, "").replace(/[/?#].*$/, "");
  const parts = value.split(":");
  if (parts.length > 2) return null;
  const [rawName, port = ""] = parts;
  const name = (rawName || "").replace(/\.$/, "");
  if (!name) return null;
  let portNum = 0;
  if (port) {
    portNum = Number(port);
    if (!/^\d{1,5}$/.test(port) || portNum < 1 || portNum > 65535) return null;
  }
  const labels = name.split(".");
  if (name.length > 253 || !name.endsWith(".ts.net") || labels.length < 4) return null;
  if (labels.some((part) => !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(part))) return null;
  return portNum && portNum !== 443 ? `${name}:${portNum}` : name;
}

/** Validates and strips a client machine sync payload down to hostnames and safe metadata. */
export function sanitizeMachinesPayload(body) {
  if (!body || typeof body !== "object") {
    return { ok: false, error: "Request body must be a JSON object." };
  }
  const rawMachines = Array.isArray(body.machines) ? body.machines : [];
  const rawForgotten = Array.isArray(body.forgotten) ? body.forgotten : [];
  if (rawMachines.length > MAX_MACHINES) {
    return { ok: false, error: `At most ${MAX_MACHINES} machines can be saved.` };
  }
  if (rawForgotten.length > MAX_FORGOTTEN) {
    return { ok: false, error: `At most ${MAX_FORGOTTEN} removed hosts can be saved.` };
  }
  const seenHosts = new Set();
  const machines = [];
  for (const item of rawMachines) {
    const host = item && typeof item.host === "string" ? normalizeHost(item.host) : null;
    if (!host || seenHosts.has(host)) continue;
    seenHosts.add(host);
    const role = item.role === "owner" || item.role === "guest" ? item.role : null;
    const ghost = typeof item.ghost === "string" ? item.ghost.slice(0, 64) : null;
    const seen = typeof item.seen === "number" && Number.isFinite(item.seen) && item.seen >= 0
      ? Math.floor(item.seen)
      : 0;
    machines.push({ host, role, ghost, seen });
  }
  const forgottenSet = new Set();
  for (const entry of rawForgotten) {
    const host = typeof entry === "string" ? normalizeHost(entry) : null;
    if (host && !seenHosts.has(host)) forgottenSet.add(host);
  }
  return { ok: true, machines, forgotten: [...forgottenSet] };
}

const SECRET_PATTERNS = [
  { name: "private key block", re: /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/ },
  { name: "Google API key", re: /\bAIza[0-9A-Za-z_-]{35,}\b/ },
  { name: "OpenAI/Anthropic key", re: /\bsk-(?:proj-|ant-)?[0-9A-Za-z_-]{20,}\b/ },
  { name: "Stripe secret key", re: /\b(?:sk|rk)_(?:live|test)_[0-9A-Za-z]{16,}\b/ },
  { name: "SummonGhost API key", re: /\bsg_live_[0-9A-Za-z_-]{16,}\b/ },
  { name: "GitHub token", re: /\b(?:gh[pousr]_[0-9A-Za-z]{30,}|github_pat_[0-9A-Za-z_]{22,})\b/ },
  { name: "AWS access key", re: /\bAKIA[0-9A-Z]{16}\b/ },
  { name: "Slack token", re: /\bxox[baprs]-[0-9A-Za-z-]{10,}\b/ },
];

const FOR_YOU_TASKS = new Set(["ambient", "relevance", "dedup", "tool_veto"]);

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function isNonEmptyPlainObject(value) {
  return isPlainObject(value) && Object.keys(value).length >= 1;
}

function isValidDecisionState(value) {
  if (typeof value === "string") return value.trim().length > 0;
  return isPlainObject(value);
}

function stableJson(value) {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(stableJson).join(",")}]`;
  const keys = Object.keys(value).sort();
  return `{${keys.map((k) => `${JSON.stringify(k)}:${stableJson(value[k])}`).join(",")}}`;
}

/**
 * Validates UTF-8 JSONL shard format for `ghost-decision-0.8b`:
 * - Blocks raw credentials/API keys/private keys (allows real email domains).
 * - Accepts ONLY valid `ghost-decision-0.8b` rows:
 *   (a) Canonical System One rows: `{ state (string|object), questions (non-empty dict), targets (non-empty dict) }`
 *   (b) `for-you` override rows: `task|track in {ambient,relevance,dedup,tool_veto}` with `{ state, targets }`
 *   (c) `ghost` lanes rows: `task|track === "lanes"` with `{ prompt (string), candidates (Array), targets }`
 * - Rejects ChatML `messages`-only agent rows and `Array` `questions`.
 * - Counts `distinctRows` by unique `id`/`fingerprint` AND canonical content signature.
 */
export function validateTrainingShard(text, targetModel = "ghost-decision-0.8b") {
  if (targetModel && !MODELS[targetModel]) {
    return {
      ok: false,
      error: `Unsupported targetModel "${targetModel}". Only ghost-decision-0.8b is supported.`,
    };
  }
  const bytes = new TextEncoder().encode(text).byteLength;
  if (bytes === 0) return { ok: false, error: "Shard file is empty." };
  if (bytes > MAX_SHARD_BYTES) {
    return { ok: false, error: `Shard exceeds ${Math.round(MAX_SHARD_BYTES / (1024 * 1024))} MiB limit.` };
  }
  const lines = String(text).split(/\r?\n/);
  let rows = 0;
  let distinctRows = 0;
  const seenIds = new Set();
  const seenContent = new Set();

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i].trim();
    if (!raw) continue;
    rows++;
    if (rows > MAX_SHARD_ROWS) {
      return { ok: false, error: `Shard exceeds ${MAX_SHARD_ROWS} rows.` };
    }
    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch {
      return { ok: false, error: `Line ${i + 1}: invalid JSON.` };
    }
    if (!isPlainObject(parsed)) {
      return { ok: false, error: `Line ${i + 1}: each JSONL row must be an object.` };
    }

    for (const pat of SECRET_PATTERNS) {
      if (pat.re.test(raw)) {
        return { ok: false, error: `Line ${i + 1}: blocked potential ${pat.name}. Scrub secrets before uploading.` };
      }
    }

    if (parsed.questions !== undefined && !isNonEmptyPlainObject(parsed.questions)) {
      return {
        ok: false,
        error: `Line ${i + 1}: "questions" must be a non-empty JSON object (not an Array).`,
      };
    }

    const hasTargets = isNonEmptyPlainObject(parsed.targets);
    const taskOrTrack = String(parsed.task || parsed.track || "");

    const isCanonical = isValidDecisionState(parsed.state)
      && isNonEmptyPlainObject(parsed.questions)
      && hasTargets;
    const isForYouOverride = FOR_YOU_TASKS.has(taskOrTrack)
      && isValidDecisionState(parsed.state)
      && hasTargets;
    const isLanesOverride = taskOrTrack === "lanes"
      && typeof parsed.prompt === "string"
      && parsed.prompt.trim().length > 0
      && Array.isArray(parsed.candidates)
      && hasTargets;

    if (!isCanonical && !isForYouOverride && !isLanesOverride) {
      return {
        ok: false,
        error: `Line ${i + 1}: invalid ghost-decision-0.8b row (expected canonical {state, questions, targets}, for-you override {task, state, targets}, or lanes override {task:"lanes", prompt, candidates, targets}).`,
      };
    }

    const rawId = typeof parsed.id === "string" && parsed.id.trim()
      ? parsed.id.trim()
      : (typeof parsed.fingerprint === "string" && parsed.fingerprint.trim()
        ? parsed.fingerprint.trim()
        : (typeof parsed.source_id === "string" && parsed.source_id.trim() ? parsed.source_id.trim() : ""));
    const contentSig = stableJson({
      track: taskOrTrack,
      state: parsed.state ?? null,
      prompt: parsed.prompt ?? null,
      candidates: parsed.candidates ?? null,
      targets: parsed.targets,
    });

    const dupId = rawId !== "" && seenIds.has(rawId);
    const dupContent = seenContent.has(contentSig);
    if (rawId !== "") seenIds.add(rawId);
    seenContent.add(contentSig);
    if (!dupId && !dupContent) {
      distinctRows++;
    }
  }

  if (rows === 0) return { ok: false, error: "Shard contains no JSONL rows." };
  return { ok: true, rows, distinctRows, bytes };
}

/** Normalizes and merges a device-reported `For you memory` summary object. */
export function sanitizeMemorySummary(incoming, previous = {}) {
  const prev = isPlainObject(previous) ? previous : {};
  const src = isPlainObject(incoming) ? incoming : {};

  const nonNegIntOr = (val, fallback) => {
    if (val === undefined) return fallback;
    if (val === null) return null;
    const n = Number(val);
    if (!Number.isFinite(n) || n < 0) return fallback;
    return Math.min(1_000_000, Math.floor(n));
  };

  let lastUpdatedAt = typeof prev.lastUpdatedAt === "number" && prev.lastUpdatedAt >= 0 ? prev.lastUpdatedAt : 0;
  if (src.lastUpdatedAt !== undefined) {
    if (typeof src.lastUpdatedAt === "number" && Number.isFinite(src.lastUpdatedAt) && src.lastUpdatedAt >= 0) {
      lastUpdatedAt = Math.floor(src.lastUpdatedAt);
    } else if (typeof src.lastUpdatedAt === "string" && src.lastUpdatedAt.trim()) {
      const parsedTs = Date.parse(src.lastUpdatedAt.trim());
      if (Number.isFinite(parsedTs) && parsedTs >= 0) lastUpdatedAt = parsedTs;
    }
  }

  const cleanRunId = (val, fallback) => {
    if (val === undefined) return fallback;
    if (val === null) return "";
    return String(val).trim().replace(/[^A-Za-z0-9_.-]/g, "").slice(0, 64);
  };

  let receipts = Array.isArray(prev.receipts) ? prev.receipts : [];
  if (Array.isArray(src.receipts)) {
    receipts = src.receipts
      .filter((item) => typeof item === "string")
      .map((item) => item.trim().replace(/\s+/g, " ").slice(0, 140))
      .filter(Boolean)
      .slice(0, 3);
  }

  return {
    pendingOverrides: nonNegIntOr(src.pendingOverrides, typeof prev.pendingOverrides === "number" ? prev.pendingOverrides : 0) ?? 0,
    lastUpdatedAt,
    activeRunId: cleanRunId(src.activeRunId, typeof prev.activeRunId === "string" ? prev.activeRunId : ""),
    previousRunId: cleanRunId(src.previousRunId, typeof prev.previousRunId === "string" ? prev.previousRunId : ""),
    scoreBefore: nonNegIntOr(src.scoreBefore, typeof prev.scoreBefore === "number" ? prev.scoreBefore : null),
    scoreAfter: nonNegIntOr(src.scoreAfter, typeof prev.scoreAfter === "number" ? prev.scoreAfter : null),
    examTotal: nonNegIntOr(src.examTotal, typeof prev.examTotal === "number" ? prev.examTotal : null),
    receipts,
  };
}

export function sanitizeFilename(name, fallback = DECISION_ARTIFACT_FILENAME, ext = ".gguf") {
  const base = String(name || "").split(/[\\/]/).pop() || fallback;
  const clean = base.replace(/[^a-zA-Z0-9._-]/g, "_").slice(0, 120);
  return clean && clean.endsWith(ext) ? clean : fallback;
}
