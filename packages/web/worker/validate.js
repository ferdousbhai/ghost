/**
 * Shared validation for tailnet hostnames, training recipes, and uploaded shards.
 */

export const MAX_MACHINES = 64;
export const MAX_FORGOTTEN = 128;
export const MAX_SHARD_BYTES = 15 * 1024 * 1024;
export const MAX_SHARD_ROWS = 20000;
export const MAX_ARTIFACT_BYTES = 8 * 1024 * 1024 * 1024;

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

export const MODELS = {
  "ghost-decision-0.8b": {
    id: "ghost-decision-0.8b",
    name: "Ghost Decision 0.8B",
    summary: "Fast CPU triage, lane routing, and privacy split (~774 MiB Q8_0).",
    baseModel: "labqoat/qev-0.8b",
    repoUrl: "https://github.com/ferdousbhai/ghost-decision.git",
    defaultQuant: "Q8_0",
    allowedQuants: ["Q8_0"],
    estMinutes: 18,
    estSpotUsd: "$0.10",
    estStdUsd: "$0.28",
    installHint: "mv <file.gguf> ~/.local/share/ghost/decision/ghost-decision-0.8b-Q8_0.gguf && systemctl --user restart ghost-decision.service",
  },
  "ghost-agent-4b": {
    id: "ghost-agent-4b",
    name: "Ghost Agent 4B",
    summary: "Local 5-tool personal assistant (~2.4 GiB Q4_K_M or ~4.0 GiB Q8_0).",
    baseModel: "Qwen/Qwen3-4B-Instruct-2507",
    repoUrl: "https://github.com/ferdousbhai/ghost-agent.git",
    defaultQuant: "Q4_K_M",
    allowedQuants: ["Q4_K_M", "Q8_0"],
    estMinutes: 30,
    estSpotUsd: "$0.16",
    estStdUsd: "$0.45",
    installHint: "mkdir -p ~/.local/share/ghost/models && mv <file.gguf> ~/.local/share/ghost/models/",
  },
};

export const GPU_TIERS = {
  "l4-spot": { id: "l4-spot", label: "GCP L4 Spot (~$0.30/hr)", spot: true },
  "l4-standard": { id: "l4-standard", label: "GCP L4 Standard (~$0.85/hr)", spot: false },
};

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
  { name: "GitHub token", re: /\bgh[pousr]_[0-9A-Za-z]{30,}\b/ },
  { name: "AWS access key", re: /\bAKIA[0-9A-Z]{16}\b/ },
  { name: "Slack token", re: /\bxox[baprs]-[0-9A-Za-z-]{10,}\b/ },
  { name: "US SSN", re: /\b\d{3}-\d{2}-\d{4}\b/ },
];

const EMAIL_RE = /\b[a-zA-Z0-9._%+-]+@([a-zA-Z0-9.-]+\.[a-zA-Z]{2,})\b/g;
const SAFE_EMAIL_DOMAINS = new Set([
  "example.com",
  "example.org",
  "example.net",
  "test.example",
  "local.test",
]);

/** Validates UTF-8 JSONL shard format and blocks obvious unredacted keys or personal emails. */
export function validateTrainingShard(text, targetModel) {
  const bytes = new TextEncoder().encode(text).byteLength;
  if (bytes === 0) return { ok: false, error: "Shard file is empty." };
  if (bytes > MAX_SHARD_BYTES) {
    return { ok: false, error: `Shard exceeds ${Math.round(MAX_SHARD_BYTES / (1024 * 1024))} MiB limit.` };
  }
  const lines = String(text).split(/\r?\n/);
  let rows = 0;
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
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return { ok: false, error: `Line ${i + 1}: each JSONL row must be an object.` };
    }
    if (targetModel === "ghost-agent-4b") {
      if (!Array.isArray(parsed.messages) || parsed.messages.length < 2) {
        return { ok: false, error: `Line ${i + 1}: ghost-agent rows need a "messages" array with at least 2 turns.` };
      }
      const hasAssistant = parsed.messages.some((m) => m && m.role === "assistant");
      if (!hasAssistant) {
        return { ok: false, error: `Line ${i + 1}: "messages" must include at least one assistant turn.` };
      }
    } else {
      const okDecision = (typeof parsed.state === "string" && Array.isArray(parsed.questions) && parsed.targets && typeof parsed.targets === "object")
        || Array.isArray(parsed.messages)
        || (typeof parsed.prompt === "string" && parsed.prompt.length > 0)
        || (typeof parsed.input === "string" && parsed.input.length > 0);
      if (!okDecision) {
        return { ok: false, error: `Line ${i + 1}: ghost-decision rows need {state, questions, targets} (from ghost-decision) or "messages"/"prompt".` };
      }
    }
    for (const pat of SECRET_PATTERNS) {
      if (pat.re.test(raw)) {
        return { ok: false, error: `Line ${i + 1}: blocked potential ${pat.name}. Scrub secrets before uploading.` };
      }
    }
    EMAIL_RE.lastIndex = 0;
    let m;
    while ((m = EMAIL_RE.exec(raw)) !== null) {
      const domain = m[1].toLowerCase();
      if (!SAFE_EMAIL_DOMAINS.has(domain) && !domain.endsWith(".example") && !domain.endsWith(".example.com")) {
        return {
          ok: false,
          error: `Line ${i + 1}: blocked non-synthetic email domain (${domain}). Replace personal emails with @example.com first.`,
        };
      }
    }
  }
  if (rows === 0) return { ok: false, error: "Shard contains no JSONL rows." };
  return { ok: true, rows, bytes };
}

export function sanitizeFilename(name, fallback = "model.gguf") {
  const base = String(name || "").split(/[\\/]/).pop() || fallback;
  const clean = base.replace(/[^a-zA-Z0-9._-]/g, "_").slice(0, 120);
  return clean && clean.endsWith(".gguf") ? clean : fallback;
}
