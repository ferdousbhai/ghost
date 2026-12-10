// Cloud and local LLM provider plumbing for Ghost, built on @earendil-works/pi-ai.
//
// Two modes:
//   serve                          Persistent JSONL RPC over stdin/stdout for ghostd
//                                  (stream, classify, abort, model_info, classifier_info,
//                                  local_decision_probe, ping).
//   list [search...]               JSON list of signed-in cloud chat models.
//   classifiers [search...]        JSON list of available decision models (local llama.cpp + cloud).
//   providers                      JSON list of known providers and sign-in status.
//   login <provider> [flags]       Interactive terminal OAuth or API-key sign-in.
//   logout <provider>              Remove stored credentials for a provider.
//
// Credentials are shared with pi in $PI_CODING_AGENT_DIR/auth.json
// (default ~/.pi/agent/auth.json), mode 0600, serialized with a lockfile.

import { execFileSync, spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import {
  chmodSync,
  closeSync,
  existsSync,
  mkdirSync,
  openSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";

import {
  isContextOverflow,
  normalizeContext,
  retryAssistantCall,
} from "@earendil-works/pi-ai";
import { classify as classifyLlamaCpp } from "@earendil-works/pi-ai/api/llama-cpp-classify";
import { streamSimple as streamOpenAICompletions } from "@earendil-works/pi-ai/api/openai-completions";
import { classify as classifySystemOne } from "@earendil-works/pi-ai/api/typesafe-system-one";
import { registerBunOAuthFlows } from "@earendil-works/pi-ai/bun-oauth";
import { registerLazyBedrockProvider } from "@earendil-works/pi-ai/lazy-bedrock-provider";
import { builtinModels } from "@earendil-works/pi-ai/providers/all";
import { formatProviderError, normalizeProviderError } from "@earendil-works/pi-ai/utils/error-body";
import { retryProviderRequest } from "@earendil-works/pi-ai/utils/provider-retry";

registerBunOAuthFlows();
registerLazyBedrockProvider();

const LOCK_STALE_MS = 30_000;
const LOCK_TIMEOUT_MS = 10_000;
const LOCAL_TIMEOUT_MS = 2_147_483_647;
const DEFAULT_LLAMA_BASE_URL = "http://127.0.0.1:9931";
const LLAMA_PROBE_TIMEOUT_MS = 600;
const CLOUD_CLASSIFY_CONCURRENCY = 4;

function agentDir() {
  const configured = process.env.PI_CODING_AGENT_DIR?.trim();
  if (configured) {
    return configured.startsWith("~/")
      ? path.join(os.homedir(), configured.slice(2))
      : configured;
  }
  return path.join(os.homedir(), ".pi", "agent");
}

function stateDir() {
  const xdg = process.env.XDG_STATE_HOME?.trim();
  const base = xdg
    ? xdg.startsWith("~/")
      ? path.join(os.homedir(), xdg.slice(2))
      : xdg
    : path.join(os.homedir(), ".local", "state");
  return path.join(base, "ghost");
}

function readJsonObject(filePath) {
  if (!existsSync(filePath)) return {};
  try {
    const parsed = JSON.parse(readFileSync(filePath, "utf8"));
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed
      : {};
  } catch {
    return {};
  }
}

function writeJsonAtomic(filePath, data) {
  const dir = path.dirname(filePath);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const tmp = path.join(
    dir,
    `.${path.basename(filePath)}.tmp.${process.pid}.${randomBytes(6).toString("hex")}`,
  );
  writeFileSync(tmp, `${JSON.stringify(data, null, 2)}\n`, {
    encoding: "utf8",
    mode: 0o600,
  });
  chmodSync(tmp, 0o600);
  renameSync(tmp, filePath);
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function withFileLock(targetPath, fn) {
  const dir = path.dirname(targetPath);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const lockPath = `${targetPath}.lock`;
  const deadline = Date.now() + LOCK_TIMEOUT_MS;
  let fd;
  while (true) {
    try {
      fd = openSync(lockPath, "wx", 0o600);
      break;
    } catch (error) {
      if (error?.code !== "EEXIST") throw error;
      try {
        const stats = statSync(lockPath);
        if (Date.now() - stats.mtimeMs > LOCK_STALE_MS) {
          unlinkSync(lockPath);
          continue;
        }
      } catch {
        continue;
      }
      if (Date.now() >= deadline) {
        throw new Error(`Timed out waiting for lock on ${targetPath}`);
      }
      await sleep(25);
    }
  }
  try {
    return await fn();
  } finally {
    try {
      closeSync(fd);
    } catch {}
    try {
      unlinkSync(lockPath);
    } catch {}
  }
}

function resolveCommandKey(credential) {
  if (
    !credential ||
    credential.type !== "api_key" ||
    typeof credential.key !== "string" ||
    !credential.key.startsWith("!")
  ) {
    return credential;
  }
  const command = credential.key.slice(1).trim();
  if (!command) return credential;
  const output = execFileSync("/bin/sh", ["-c", command], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
  return { ...credential, key: output };
}

/** Persistent CredentialStore sharing pi's ~/.pi/agent/auth.json schema. */
class FileCredentialStore {
  constructor(filePath) {
    this.filePath = filePath;
    this.chains = new Map();
  }

  enqueue(providerId, task) {
    const previous = this.chains.get(providerId) ?? Promise.resolve();
    const run = previous.then(task, task);
    const tail = run.then(
      () => {
        if (this.chains.get(providerId) === tail) {
          this.chains.delete(providerId);
        }
      },
      () => {
        if (this.chains.get(providerId) === tail) {
          this.chains.delete(providerId);
        }
      },
    );
    this.chains.set(providerId, tail);
    return run;
  }

  async read(providerId) {
    const all = readJsonObject(this.filePath);
    const entry = all[providerId];
    if (!entry || typeof entry !== "object") return undefined;
    return resolveCommandKey(entry);
  }

  async list() {
    const all = readJsonObject(this.filePath);
    const info = [];
    for (const [providerId, entry] of Object.entries(all)) {
      if (entry && typeof entry === "object" && (entry.type === "api_key" || entry.type === "oauth")) {
        info.push({ providerId, type: entry.type });
      }
    }
    return info;
  }

  async modify(providerId, fn) {
    return this.enqueue(providerId, () =>
      withFileLock(this.filePath, async () => {
        const all = readJsonObject(this.filePath);
        const raw = all[providerId];
        const current = raw && typeof raw === "object" ? raw : undefined;
        const next = await fn(current);
        if (next === undefined) {
          return current;
        }
        all[providerId] = next;
        writeJsonAtomic(this.filePath, all);
        return next;
      }),
    );
  }

  async delete(providerId) {
    await this.enqueue(providerId, () =>
      withFileLock(this.filePath, async () => {
        if (!existsSync(this.filePath)) return;
        const all = readJsonObject(this.filePath);
        if (!(providerId in all)) return;
        delete all[providerId];
        writeJsonAtomic(this.filePath, all);
      }),
    );
  }
}

/** Persistent ModelsStore sharing pi's ~/.pi/agent/models-store.json schema. */
class FileModelsStore {
  constructor(filePath) {
    this.filePath = filePath;
  }

  async read(providerId) {
    const all = readJsonObject(this.filePath);
    const entry = all[providerId];
    return entry && typeof entry === "object" ? entry : undefined;
  }

  async write(providerId, entry) {
    await withFileLock(this.filePath, async () => {
      const all = readJsonObject(this.filePath);
      all[providerId] = entry;
      writeJsonAtomic(this.filePath, all);
    });
  }

  async delete(providerId) {
    await withFileLock(this.filePath, async () => {
      if (!existsSync(this.filePath)) return;
      const all = readJsonObject(this.filePath);
      if (!(providerId in all)) return;
      delete all[providerId];
      writeJsonAtomic(this.filePath, all);
    });
  }
}

function stableDeviceId() {
  const file = path.join(stateDir(), "device-id");
  try {
    const existing = readFileSync(file, "utf8").trim();
    if (existing) return existing;
  } catch {}
  const fresh = randomUUID();
  try {
    mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
    writeFileSync(file, `${fresh}\n`, { encoding: "utf8", mode: 0o600 });
  } catch {}
  return fresh;
}

function googleDecisionsModel(baseUrl) {
  return {
    type: "classifier",
    id: "gemini-decision-1",
    name: "Gemini Decision 1",
    api: "google-decisions",
    provider: "google",
    baseUrl:
      process.env.GOOGLE_DECISIONS_BASE_URL?.trim() ||
      baseUrl ||
      "https://generativelanguage.googleapis.com/v1beta",
    input: ["text", "image"],
    cost: { input: 0.1, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: 262144,
  };
}

function googleWireQuestions(questions) {
  const out = {};
  for (const [id, question] of Object.entries(questions)) {
    if (question.type === "bool") {
      const criteria = {};
      if (typeof question.criteria?.true === "string" && question.criteria.true.trim()) {
        criteria.true_description = question.criteria.true;
      }
      if (typeof question.criteria?.false === "string" && question.criteria.false.trim()) {
        criteria.false_description = question.criteria.false;
      }
      out[id] = {
        type: "noul",
        instructions: question.instructions,
        ...(Object.keys(criteria).length > 0 ? { criteria } : {}),
      };
    } else if (question.type === "choice") {
      out[id] = {
        type: "choice",
        instructions: question.instructions,
        criteria: question.criteria,
      };
    } else {
      out[id] = {
        type: "score",
        instructions: question.instructions,
        criteria: question.criteria,
      };
    }
  }
  return out;
}

function googleWireInput(context) {
  const text = typeof context.state === "string" ? context.state : JSON.stringify(context.state);
  const images = Array.isArray(context.images) ? context.images : [];
  if (images.length === 0) return text;
  return [
    { type: "text", text },
    ...images.map((image) => ({
      type: "image",
      data: image.data,
      mime_type: image.mimeType,
    })),
  ];
}

function parseGoogleDecisionAnswers(rawAnswers, context) {
  if (!rawAnswers || typeof rawAnswers !== "object" || Array.isArray(rawAnswers)) {
    throw new Error("Google Decisions API returned an unexpected response.");
  }
  const parsed = {};
  for (const [id, question] of Object.entries(context.questions)) {
    const answer = rawAnswers[id];
    if (!answer || typeof answer !== "object" || Array.isArray(answer)) {
      throw new Error(`Google Decisions API did not return an answer for ${id}.`);
    }
    if (question.type === "bool") {
      if (answer.type !== "noul" || typeof answer.noul !== "number" || !Number.isFinite(answer.noul)) {
        throw new Error(`Google Decisions API did not return a bool answer for ${id}.`);
      }
      parsed[id] = { type: "bool", probability: answer.noul };
    } else if (question.type === "choice") {
      if (
        answer.type !== "choice" ||
        typeof answer.choice !== "string" ||
        !answer.probabilities ||
        typeof answer.probabilities !== "object" ||
        typeof answer.confidence !== "number"
      ) {
        throw new Error(`Google Decisions API did not return a choice answer for ${id}.`);
      }
      parsed[id] = {
        type: "choice",
        choice: answer.choice,
        probabilities: answer.probabilities,
        confidence: answer.confidence,
      };
    } else {
      if (answer.type !== "score" || typeof answer.score !== "number" || typeof answer.confidence !== "number") {
        throw new Error(`Google Decisions API did not return a score answer for ${id}.`);
      }
      parsed[id] = {
        type: "score",
        score: answer.score,
        confidence: answer.confidence,
      };
    }
  }
  return parsed;
}

function parseGoogleDecisionUsage(rawUsage, model) {
  if (!rawUsage || typeof rawUsage !== "object") return undefined;
  const totalInput = Number(rawUsage.total_input_tokens ?? rawUsage.totalInputTokens ?? rawUsage.input_tokens) || 0;
  const cacheRead = Math.min(
    Number(rawUsage.total_cached_tokens ?? rawUsage.totalCachedTokens ?? 0) || 0,
    totalInput,
  );
  const output = Number(rawUsage.total_output_tokens ?? rawUsage.totalOutputTokens ?? rawUsage.output_tokens) || 0;
  const input = Math.max(0, totalInput - cacheRead);
  const totalTokens = Number(rawUsage.total_tokens ?? rawUsage.totalTokens) || totalInput + output;
  const rate = Number(model.cost?.input) || 0;
  const inputCost = (totalInput / 1_000_000) * rate;
  return {
    input,
    output,
    cacheRead,
    cacheWrite: 0,
    totalTokens,
    cost: { input: inputCost, output: 0, cacheRead: 0, cacheWrite: 0, total: inputCost },
  };
}

/** Direct Google Gemini Decisions API (`POST <baseUrl>/decisions` with `x-goog-api-key`). */
async function classifyGoogleDecisions(model, context, options) {
  const output = {
    api: model.api,
    provider: model.provider,
    model: model.id,
    answers: {},
    stopReason: "stop",
    timestamp: Date.now(),
  };
  try {
    const apiKey = options?.apiKey;
    if (!apiKey) {
      throw new Error("No API key configured for google.");
    }
    const base = String(model.baseUrl || "https://generativelanguage.googleapis.com/v1beta").replace(/\/+$/u, "");
    const url = `${base}/decisions`;
    const payload = {
      model: model.id,
      input: googleWireInput(context),
      questions: googleWireQuestions(context.questions),
    };
    const body = await retryProviderRequest(
      async () => {
        const res = await fetch(url, {
          method: "POST",
          headers: {
            "content-type": "application/json",
            accept: "application/json",
            "x-goog-api-key": apiKey,
          },
          body: JSON.stringify(payload),
          signal: options?.signal,
        });
        if (!res.ok) {
          const err = new Error(`Google Decisions API returned ${res.status}`);
          err.status = res.status;
          err.headers = res.headers;
          err.body = await res.text();
          throw err;
        }
        return res.json();
      },
      { maxRetries: options?.maxRetries ?? 2, signal: options?.signal },
    );
    const usage = parseGoogleDecisionUsage(body?.usage, model);
    if (usage) output.usage = usage;
    output.answers = parseGoogleDecisionAnswers(body?.answers, context);
    return output;
  } catch (error) {
    output.answers = {};
    output.stopReason = options?.signal?.aborted ? "aborted" : "error";
    output.errorMessage = formatProviderError(normalizeProviderError(error), "Google Decisions API error");
    return output;
  }
}

function attachGoogleDecisions(models) {
  const google = models.getProvider("google");
  if (!google || models.getModelOfType("classifier", "google", "gemini-decision-1")) {
    return;
  }
  const decisionModel = googleDecisionsModel(google.baseUrl);
  const originalAll = google.getAllModels ? () => google.getAllModels() : () => google.getModels();
  const originalClassify = google.classify?.bind(google);
  const wrapped = Object.create(google);
  wrapped.getAllModels = () => [...originalAll(), decisionModel];
  wrapped.classify = async (model, context, options) => {
    if (model.api === "google-decisions") {
      return classifyGoogleDecisions(model, context, options);
    }
    if (originalClassify) {
      return originalClassify(model, context, options);
    }
    return {
      api: model.api,
      provider: model.provider,
      model: model.id,
      answers: {},
      stopReason: "error",
      errorMessage: `Unsupported Google classifier API: ${model.api}`,
      timestamp: Date.now(),
    };
  };
  models.setProvider(wrapped);
}

async function createGhostModels() {
  const dir = agentDir();
  const credentials = new FileCredentialStore(path.join(dir, "auth.json"));
  const modelsStore = new FileModelsStore(path.join(dir, "models-store.json"));
  const models = builtinModels({ credentials, modelsStore });
  attachGoogleDecisions(models);
  await models.refresh({ allowNetwork: false });
  return models;
}

function llamaBaseUrl() {
  const configured = process.env.LLAMA_BASE_URL?.trim();
  const raw = configured || DEFAULT_LLAMA_BASE_URL;
  return raw.replace(/\/+$/u, "").replace(/\/v1$/u, "");
}

function llamaApiKey() {
  return process.env.LLAMA_API_KEY?.trim() || "";
}

/** Probe a local llama.cpp server/router (`/v1/models`) for decision and chat models. */
async function discoverLlamaModels() {
  const root = llamaBaseUrl();
  const key = llamaApiKey();
  const headers = key ? { authorization: `Bearer ${key}` } : {};
  try {
    const res = await fetch(`${root}/v1/models`, {
      headers,
      signal: AbortSignal.timeout(LLAMA_PROBE_TIMEOUT_MS),
    });
    if (!res.ok) return [];
    const body = await res.json();
    const list = Array.isArray(body?.data) ? body.data : Array.isArray(body?.models) ? body.models : [];
    const found = [];
    for (const entry of list) {
      const id = typeof entry?.id === "string" ? entry.id.trim() : typeof entry?.name === "string" ? entry.name.trim() : "";
      if (!id) continue;
      const modalities = entry?.architecture?.output_modalities ?? entry?.meta?.output_modalities;
      const isNativeDecision = Array.isArray(modalities) && modalities.includes("decisions");
      const context = Number(entry?.meta?.n_ctx_train ?? entry?.contextWindow ?? entry?.n_ctx_train) || null;
      found.push({
        provider: "llama.cpp",
        id,
        name: typeof entry?.name === "string" && entry.name.trim() ? entry.name.trim() : id,
        api: isNativeDecision ? "typesafe-system-one" : "llama-cpp-classify",
        endpoint: `${root}/v1`,
        context,
        nativeDecision: isNativeDecision,
        input: ["text"],
      });
    }
    found.sort((a, b) => Number(b.nativeDecision) - Number(a.nativeDecision));
    return found;
  } catch {
    return [];
  }
}

async function resolveCloudClassifier(models, spec, allowNetwork = false) {
  const parsed = splitModelChoice(spec);
  if (!parsed) {
    return { error: `Invalid decision model "${spec}".` };
  }
  const provider = models.getProvider(parsed.provider);
  if (!provider) {
    return { error: `Unknown provider "${parsed.provider}".` };
  }
  let model = models.getModelOfType("classifier", parsed.provider, parsed.modelId);
  if (!model) {
    await models.refresh({ providers: [parsed.provider], allowNetwork: false });
    model = models.getModelOfType("classifier", parsed.provider, parsed.modelId);
  }
  if (!model && allowNetwork) {
    await models.refresh({ providers: [parsed.provider], allowNetwork: true });
    model = models.getModelOfType("classifier", parsed.provider, parsed.modelId);
  }
  if (!model) {
    return { error: `Unknown decision model "${spec}". Run \`ghost decide model list\` to see available decision models.` };
  }
  return { model };
}

function buildLocalClassifierModel(target) {
  const context = Number(target.context) > 0 ? Number(target.context) : 32768;
  const api = target.api === "typesafe-system-one" ? "typesafe-system-one" : "llama-cpp-classify";
  return {
    type: "classifier",
    id: String(target.model),
    name: String(target.name || target.model),
    api,
    provider: target.provider || "local",
    baseUrl: String(target.endpoint),
    input: ["text"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: context,
  };
}

function addUsage(total, part) {
  total.input += part.input;
  total.cacheRead += part.cacheRead;
  total.cacheWrite += part.cacheWrite;
  total.output += part.output;
  total.totalTokens += part.totalTokens;
  total.cost += part.cost;
}

async function mapWithConcurrency(items, limit, fn) {
  const results = new Array(items.length);
  let next = 0;
  const workers = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (next < items.length) {
      const index = next++;
      results[index] = await fn(items[index], index);
    }
  });
  await Promise.all(workers);
  return results;
}

async function handleClassify(models, request, activeStreams) {
  const { id, target, items, questions, options } = request;
  const controller = new AbortController();
  activeStreams.set(id, controller);
  try {
    if (!Array.isArray(items) || items.length === 0) {
      throw new Error("No items provided to classify.");
    }
    if (!questions || typeof questions !== "object" || Array.isArray(questions) || Object.keys(questions).length === 0) {
      throw new Error("No questions provided to classify.");
    }

    let runOne;
    let modelLabel;
    let providerLabel;
    let apiLabel;
    let concurrency = 1;

    if (target?.kind === "cloud") {
      const resolved = await resolveCloudClassifier(models, target.model, true);
      if (resolved.error) {
        writeLine({ id, type: "error", error: resolved.error });
        return;
      }
      const { model } = resolved;
      modelLabel = `${model.provider}/${model.id}`;
      providerLabel = model.provider;
      apiLabel = model.api;
      concurrency = CLOUD_CLASSIFY_CONCURRENCY;
      const temperature = typeof options?.temperature === "number" ? options.temperature : undefined;
      runOne = (item) =>
        models.classify(
          model,
          {
            state: item.state,
            ...(Array.isArray(item.images) && item.images.length > 0 ? { images: item.images } : {}),
            questions,
          },
          {
            signal: controller.signal,
            ...(temperature !== undefined ? { temperature } : {}),
          },
        );
    } else if (target?.kind === "local_llama") {
      const model = buildLocalClassifierModel(target);
      modelLabel = target.chosen || `${model.provider}/${model.id}`;
      providerLabel = model.provider;
      apiLabel = model.api;
      concurrency = 1;
      const apiKey = target.apiKey || llamaApiKey() || "none";
      const temperature = typeof options?.temperature === "number" ? options.temperature : undefined;
      const runner = model.api === "typesafe-system-one" ? classifySystemOne : classifyLlamaCpp;
      runOne = (item) =>
        runner(
          model,
          {
            state: item.state,
            ...(Array.isArray(item.images) && item.images.length > 0 ? { images: item.images } : {}),
            questions,
          },
          {
            ...(apiKey ? { apiKey } : {}),
            signal: controller.signal,
            maxRetries: 0,
            timeoutMs: LOCAL_TIMEOUT_MS,
            ...(temperature !== undefined ? { temperature } : {}),
          },
        );
    } else {
      throw new Error(`Unknown classify target kind: ${target?.kind}`);
    }

    const totalUsage = normalizeUsage(null);
    const results = await mapWithConcurrency(items, concurrency, async (item) => {
      if (controller.signal.aborted) {
        return { ok: false, error: "Aborted." };
      }
      const outcome = await runOne(item);
      const usage = normalizeUsage(outcome?.usage);
      addUsage(totalUsage, usage);
      if (outcome?.stopReason === "stop") {
        return { ok: true, answers: outcome.answers ?? {}, usage };
      }
      return {
        ok: false,
        error: outcome?.errorMessage || (outcome?.stopReason === "aborted" ? "Aborted." : "Classification failed."),
        usage,
      };
    });

    if (controller.signal.aborted) {
      writeLine({ id, type: "error", error: "Decision request aborted." });
      return;
    }

    writeLine({
      id,
      type: "classify_done",
      model: modelLabel,
      provider: providerLabel,
      api: apiLabel,
      results,
      usage: totalUsage,
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    writeLine({ id, type: "error", error: controller.signal.aborted ? "Decision request aborted." : message });
  } finally {
    activeStreams.delete(id);
  }
}

function splitModelChoice(spec) {
  const slash = typeof spec === "string" ? spec.indexOf("/") : -1;
  if (slash <= 0 || slash === spec.length - 1) return null;
  return { provider: spec.slice(0, slash), modelId: spec.slice(slash + 1) };
}

async function resolveCloudModel(models, spec, allowNetwork = false) {
  const parsed = splitModelChoice(spec);
  if (!parsed) {
    return { error: `Invalid cloud model "${spec}".` };
  }
  const provider = models.getProvider(parsed.provider);
  if (!provider) {
    return { error: `Unknown provider "${parsed.provider}".` };
  }
  let model = models.getModel(parsed.provider, parsed.modelId);
  if (!model) {
    await models.refresh({ providers: [parsed.provider], allowNetwork: false });
    model = models.getModel(parsed.provider, parsed.modelId);
  }
  if (!model && allowNetwork) {
    await models.refresh({ providers: [parsed.provider], allowNetwork: true });
    model = models.getModel(parsed.provider, parsed.modelId);
  }
  if (!model) {
    return { error: `Unknown model "${spec}".` };
  }
  return { model };
}

function writeLine(record) {
  process.stdout.write(`${JSON.stringify(record)}\n`);
}

function normalizeUsage(usage) {
  if (!usage || typeof usage !== "object") {
    return { input: 0, cacheRead: 0, cacheWrite: 0, output: 0, totalTokens: 0, cost: 0 };
  }
  return {
    input: Number(usage.input) || 0,
    cacheRead: Number(usage.cacheRead) || 0,
    cacheWrite: Number(usage.cacheWrite) || 0,
    output: Number(usage.output) || 0,
    totalTokens: Number(usage.totalTokens) || 0,
    cost: Number(usage.cost?.total) || 0,
  };
}

function buildLocalModel(target) {
  const context = Number(target.context) > 0 ? Number(target.context) : 32768;
  return {
    id: String(target.model),
    name: String(target.name || target.model),
    api: "openai-completions",
    provider: "omarchy-local",
    baseUrl: String(target.endpoint),
    reasoning: true,
    input: ["text"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: context,
    maxTokens: context,
  };
}

function stripMaxTokens(payload) {
  if (!payload || typeof payload !== "object") return payload;
  const { max_completion_tokens: _c, max_tokens: _t, ...rest } = payload;
  return rest;
}

async function consumeStream(id, eventStream) {
  let finalMessage = null;
  for await (const event of eventStream) {
    switch (event.type) {
      case "text_delta":
        if (event.delta) {
          writeLine({ id, type: "text_delta", delta: event.delta });
        }
        break;
      case "thinking_delta":
        if (event.delta) {
          writeLine({ id, type: "thinking_delta", delta: event.delta });
        }
        break;
      case "toolcall_start": {
        const block = event.partial?.content?.[event.contentIndex];
        writeLine({
          id,
          type: "toolcall_start",
          contentIndex: event.contentIndex,
          toolCallId: block?.id ?? "",
          toolName: block?.name ?? "",
        });
        break;
      }
      case "toolcall_delta":
        if (event.delta) {
          writeLine({
            id,
            type: "toolcall_delta",
            contentIndex: event.contentIndex,
            delta: event.delta,
          });
        }
        break;
      case "toolcall_end": {
        const call = event.toolCall;
        writeLine({
          id,
          type: "toolcall_end",
          contentIndex: event.contentIndex,
          toolCallId: call?.id ?? "",
          toolName: call?.name ?? "",
          args: call?.arguments ?? {},
          argumentsError: call?.argumentsError ?? null,
        });
        break;
      }
      case "done":
        finalMessage = event.message;
        break;
      case "error":
        finalMessage = event.error;
        break;
      default:
        break;
    }
  }
  if (!finalMessage) {
    finalMessage = await eventStream.result();
  }
  return finalMessage;
}

async function handleStream(models, request, activeStreams) {
  const { id, target, systemPrompt, messages, tools, options } = request;
  const controller = new AbortController();
  activeStreams.set(id, controller);
  try {
    const context = {
      messages: Array.isArray(messages) ? messages : [],
      ...(typeof systemPrompt === "string" && systemPrompt.length > 0
        ? { systemPrompt }
        : {}),
      ...(Array.isArray(tools) && tools.length > 0 ? { tools } : {}),
    };

    let finalMessage;
    let contextWindow;

    if (target?.kind === "local") {
      const model = buildLocalModel(target);
      contextWindow = model.contextWindow;
      const transcript = normalizeContext(context);
      const streamOpts = {
        apiKey: target.apiKey || "none",
        signal: controller.signal,
        maxRetries: 0,
        timeoutMs: LOCAL_TIMEOUT_MS,
        ...(options?.stripMaxTokens !== false ? { onPayload: stripMaxTokens } : {}),
      };
      finalMessage = await consumeStream(
        id,
        streamOpenAICompletions(model, transcript, streamOpts),
      );
    } else if (target?.kind === "cloud") {
      const resolved = await resolveCloudModel(models, target.model, true);
      if (resolved.error) {
        writeLine({
          id,
          type: "done",
          message: {
            stopReason: "error",
            errorMessage: resolved.error,
            isOverflow: false,
            usage: normalizeUsage(null),
            content: [],
            rawMessage: null,
          },
        });
        return;
      }
      const { model } = resolved;
      contextWindow = model.contextWindow;
      const retryPolicy =
        options?.retry === false
          ? { enabled: false, maxRetries: 0, baseDelayMs: 2000 }
          : { enabled: true, maxRetries: 3, baseDelayMs: 2000 };
      const produce = async () => {
        const streamOpts = {
          signal: controller.signal,
          cacheRetention: "short",
          ...(options?.stripMaxTokens ? { onPayload: stripMaxTokens } : {}),
        };
        const stream = models.streamSimple(model, context, streamOpts);
        return consumeStream(id, stream);
      };
      finalMessage = await retryAssistantCall(
        produce,
        retryPolicy,
        controller.signal,
        {
          onRetryScheduled(attempt, maxAttempts, delayMs, errorMessage) {
            writeLine({
              id,
              type: "retry",
              attempt,
              maxAttempts,
              delayMs,
              errorMessage,
            });
          },
        },
      );
    } else {
      throw new Error(`Unknown stream target kind: ${target?.kind}`);
    }

    const overflow =
      finalMessage && typeof finalMessage === "object"
        ? isContextOverflow(finalMessage, contextWindow)
        : false;
    writeLine({
      id,
      type: "done",
      message: {
        stopReason: finalMessage?.stopReason ?? "error",
        errorMessage: finalMessage?.errorMessage ?? null,
        isOverflow: overflow,
        usage: normalizeUsage(finalMessage?.usage),
        content: Array.isArray(finalMessage?.content) ? finalMessage.content : [],
        rawMessage: finalMessage ?? null,
      },
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    writeLine({
      id,
      type: "done",
      message: {
        stopReason: controller.signal.aborted ? "aborted" : "error",
        errorMessage: controller.signal.aborted ? null : message,
        isOverflow: false,
        usage: normalizeUsage(null),
        content: [],
        rawMessage: null,
      },
    });
  } finally {
    activeStreams.delete(id);
  }
}

async function runServe() {
  const models = await createGhostModels();
  const activeStreams = new Map();
  let partial = "";

  const handleLine = (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    let request;
    try {
      request = JSON.parse(trimmed);
    } catch {
      return;
    }
    const id = String(request.id ?? "");
    switch (request.type) {
      case "ping":
        writeLine({ id, type: "pong" });
        break;
      case "abort": {
        const controller = activeStreams.get(String(request.targetId ?? ""));
        if (controller) controller.abort();
        break;
      }
      case "model_info":
        resolveCloudModel(models, request.model, false)
          .then((resolved) => {
            if (resolved.model) {
              writeLine({
                id,
                type: "model_info",
                found: true,
                name: resolved.model.name || resolved.model.id,
                context: resolved.model.contextWindow || null,
              });
            } else {
              writeLine({ id, type: "model_info", found: false, name: null, context: null });
            }
          })
          .catch(() => {
            writeLine({ id, type: "model_info", found: false, name: null, context: null });
          });
        break;
      case "classifier_info": {
        const spec = String(request.model ?? "");
        const parsed = splitModelChoice(spec);
        if (parsed?.provider === "llama.cpp") {
          discoverLlamaModels()
            .then((found) => {
              const hit = found.find((entry) => entry.id === parsed.modelId);
              if (hit) {
                writeLine({
                  id,
                  type: "classifier_info",
                  found: true,
                  local: true,
                  name: hit.name,
                  context: hit.context,
                  api: hit.api,
                  endpoint: hit.endpoint,
                });
              } else {
                writeLine({
                  id,
                  type: "classifier_info",
                  found: false,
                  local: true,
                  name: parsed.modelId,
                  context: null,
                  api: null,
                  endpoint: `${llamaBaseUrl()}/v1`,
                });
              }
            })
            .catch(() => {
              writeLine({ id, type: "classifier_info", found: false, local: true, name: parsed.modelId, context: null, api: null, endpoint: null });
            });
        } else {
          resolveCloudClassifier(models, spec, false)
            .then((resolved) => {
              if (resolved.model) {
                writeLine({
                  id,
                  type: "classifier_info",
                  found: true,
                  local: false,
                  name: resolved.model.name || resolved.model.id,
                  context: resolved.model.contextWindow || null,
                  api: resolved.model.api,
                  endpoint: null,
                });
              } else {
                writeLine({ id, type: "classifier_info", found: false, local: false, name: null, context: null, api: null, endpoint: null });
              }
            })
            .catch(() => {
              writeLine({ id, type: "classifier_info", found: false, local: false, name: null, context: null, api: null, endpoint: null });
            });
        }
        break;
      }
      case "local_decision_probe":
        discoverLlamaModels()
          .then((found) => {
            const picked = found[0];
            if (picked) {
              writeLine({
                id,
                type: "local_decision_probe",
                found: true,
                model: picked.id,
                name: picked.name,
                api: picked.api,
                endpoint: picked.endpoint,
                context: picked.context,
              });
            } else {
              writeLine({ id, type: "local_decision_probe", found: false });
            }
          })
          .catch(() => {
            writeLine({ id, type: "local_decision_probe", found: false });
          });
        break;
      case "classify":
        void handleClassify(models, request, activeStreams);
        break;
      case "stream":
        void handleStream(models, request, activeStreams);
        break;
      default:
        writeLine({ id, type: "error", error: `Unknown command: ${request.type}` });
        break;
    }
  };

  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    partial += chunk;
    let newline;
    while ((newline = partial.indexOf("\n")) !== -1) {
      const line = partial.slice(0, newline);
      partial = partial.slice(newline + 1);
      handleLine(line);
    }
  });
  process.stdin.on("end", () => {
    if (partial.trim()) handleLine(partial);
    for (const controller of activeStreams.values()) {
      controller.abort();
    }
  });
}

async function listProvidersStatus(models) {
  const providers = models.getProviders();
  const checks = await Promise.all(
    providers.map(async (provider) => {
      try {
        const check = await models.checkAuth(provider.id);
        return { provider: provider.id, signedIn: Boolean(check) };
      } catch {
        return { provider: provider.id, signedIn: false };
      }
    }),
  );
  return checks;
}

async function runProviders() {
  const models = await createGhostModels();
  const providers = await listProvidersStatus(models);
  writeLine({ providers });
}

function matchesSearch(provider, modelId, terms) {
  if (terms.length === 0) return true;
  const hay = `${provider}/${modelId}`.toLowerCase();
  return terms.every((term) => hay.includes(term.toLowerCase()));
}

async function runList(searchTerms) {
  const models = await createGhostModels();
  const statuses = await listProvidersStatus(models);
  const emptyDynamic = statuses
    .filter((entry) => entry.signedIn && models.getModels(entry.provider).length === 0)
    .map((entry) => entry.provider);
  if (emptyDynamic.length > 0) {
    await models.refresh({ providers: emptyDynamic, allowNetwork: true });
  }
  const available = await models.getAvailable();
  const listed = available
    .filter((model) => matchesSearch(model.provider, model.id, searchTerms))
    .map((model) => ({
      provider: model.provider,
      model: model.id,
      name: model.name || model.id,
      context: model.contextWindow || null,
    }));
  writeLine({ models: listed });
}

async function runClassifiers(searchTerms) {
  const [models, localModels] = await Promise.all([createGhostModels(), discoverLlamaModels()]);
  const statuses = await listProvidersStatus(models);
  const emptyDynamic = statuses
    .filter((entry) => entry.signedIn && models.getModelsOfType("classifier", entry.provider).length === 0)
    .map((entry) => entry.provider);
  if (emptyDynamic.length > 0) {
    await models.refresh({ providers: emptyDynamic, allowNetwork: true });
  }
  const available = await models.getAvailableOfType("classifier");
  const combined = [
    ...localModels.map((model) => ({
      provider: model.provider,
      model: model.id,
      name: model.name,
      context: model.context,
      api: model.api,
      local: true,
      input: model.input,
    })),
    ...available.map((model) => ({
      provider: model.provider,
      model: model.id,
      name: model.name || model.id,
      context: model.contextWindow || null,
      api: model.api,
      local: false,
      input: Array.isArray(model.input) ? model.input : ["text"],
    })),
  ];
  const listed = combined.filter((entry) => matchesSearch(entry.provider, entry.model, searchTerms));
  writeLine({ models: listed });
}

function openBrowser(url) {
  try {
    const child = spawn("xdg-open", [url], {
      detached: true,
      stdio: "ignore",
    });
    child.unref();
  } catch {}
}

function promptLine(question, hidden = false, signal = undefined) {
  if (signal?.aborted) {
    return Promise.reject(signal.reason ?? new Error("Cancelled."));
  }
  if (!hidden || !process.stdin.isTTY) {
    const rl = createInterface({ input: process.stdin, output: process.stdout });
    return new Promise((resolve, reject) => {
      const onAbort = () => {
        rl.close();
        reject(signal?.reason ?? new Error("Cancelled."));
      };
      signal?.addEventListener("abort", onAbort, { once: true });
      rl.once("SIGINT", () => {
        signal?.removeEventListener("abort", onAbort);
        rl.close();
        reject(new Error("Cancelled."));
      });
      rl.question(question, (answer) => {
        signal?.removeEventListener("abort", onAbort);
        rl.close();
        resolve(answer);
      });
    });
  }
  return new Promise((resolve, reject) => {
    process.stdout.write(question);
    const stdin = process.stdin;
    const wasRaw = stdin.isRaw;
    stdin.setRawMode(true);
    stdin.resume();
    stdin.setEncoding("utf8");
    let value = "";
    const finish = (error, result) => {
      signal?.removeEventListener("abort", onAbort);
      stdin.setRawMode(Boolean(wasRaw));
      stdin.pause();
      stdin.off("data", onData);
      process.stdout.write("\n");
      if (error) reject(error);
      else resolve(result);
    };
    const onAbort = () => finish(signal?.reason ?? new Error("Cancelled."));
    signal?.addEventListener("abort", onAbort, { once: true });
    const onData = (chunk) => {
      for (const ch of chunk) {
        if (ch === "\r" || ch === "\n") {
          finish(null, value);
          return;
        }
        if (ch === "\u0003") {
          finish(new Error("Cancelled."));
          return;
        }
        if (ch === "\u007f" || ch === "\b") {
          value = value.slice(0, -1);
        } else {
          value += ch;
        }
      }
    };
    stdin.on("data", onData);
  });
}

async function runLogin(args) {
  const providerId = args.find((arg) => !arg.startsWith("-"));
  const forceApiKey = args.includes("--api-key");
  const noBrowser = args.includes("--no-browser");
  if (!providerId) {
    throw new Error("Usage: login <provider> [--api-key] [--no-browser]");
  }
  const models = await createGhostModels();
  const provider = models.getProvider(providerId);
  if (!provider) {
    throw new Error(`Unknown provider "${providerId}".`);
  }
  let method;
  if (forceApiKey) {
    if (!provider.auth.apiKey?.login) {
      throw new Error(`Provider "${providerId}" does not support API-key sign-in.`);
    }
    method = "api_key";
  } else if (provider.auth.oauth) {
    method = "oauth";
  } else if (provider.auth.apiKey?.login) {
    method = "api_key";
  } else {
    throw new Error(`Provider "${providerId}" uses ambient environment credentials and has no interactive sign-in.`);
  }

  const controller = new AbortController();
  const onSigint = () => controller.abort();
  process.once("SIGINT", onSigint);

  const interaction = {
    signal: controller.signal,
    async prompt(authPrompt) {
      if (authPrompt.type === "select") {
        process.stdout.write(`\n${authPrompt.message}\n`);
        for (let i = 0; i < authPrompt.options.length; i++) {
          process.stdout.write(`  ${i + 1}. ${authPrompt.options[i].label}\n`);
        }
        const answer = (
          await promptLine(
            `Enter number (1-${authPrompt.options.length}): `,
            false,
            authPrompt.signal ?? controller.signal,
          )
        ).trim();
        const index = Number.parseInt(answer, 10) - 1;
        const picked = authPrompt.options[index];
        if (!picked) throw new Error("Invalid selection.");
        return picked.id;
      }
      const suffix = authPrompt.placeholder ? ` (${authPrompt.placeholder})` : "";
      const answer = await promptLine(
        `${authPrompt.message}${suffix}: `,
        authPrompt.type === "secret",
        authPrompt.signal ?? controller.signal,
      );
      return answer.trim();
    },
    notify(event) {
      switch (event.type) {
        case "auth_url":
          process.stdout.write(`\nOpen this URL in your browser:\n${event.url}\n`);
          if (event.instructions) {
            process.stdout.write(`${event.instructions}\n`);
          }
          if (!noBrowser) openBrowser(event.url);
          break;
        case "device_code":
          process.stdout.write(`\nOpen this URL in your browser:\n${event.verificationUri}\n`);
          process.stdout.write(`Enter code: ${event.userCode}\n`);
          if (!noBrowser && event.openBrowserOnConfirm !== false) {
            openBrowser(event.verificationUri);
          }
          break;
        case "info":
        case "progress":
          process.stdout.write(`${event.message}\n`);
          break;
        default:
          break;
      }
    },
  };

  try {
    await models.login(providerId, method, interaction, {
      getDeviceId: stableDeviceId,
      agentName: "ghost",
    });
    await models.refresh({ providers: [providerId], allowNetwork: true, force: true }).catch(() => {});
    const label =
      method === "oauth" && provider.auth.oauth?.signedInLabel
        ? provider.auth.oauth.signedInLabel
        : `Signed in to ${providerId}.`;
    process.stdout.write(`${label}\n`);
  } finally {
    process.off("SIGINT", onSigint);
  }
}

async function runLogout(args) {
  const providerId = args[0];
  if (!providerId) {
    throw new Error("Usage: logout <provider>");
  }
  const models = await createGhostModels();
  if (!models.getProvider(providerId)) {
    throw new Error(`Unknown provider "${providerId}".`);
  }
  await models.logout(providerId);
  writeLine({ provider: providerId, loggedOut: true });
}

async function main() {
  const [command, ...rest] = process.argv.slice(2);
  switch (command) {
    case "serve":
      await runServe();
      break;
    case "providers":
      await runProviders();
      break;
    case "list":
      await runList(rest);
      break;
    case "classifiers":
      await runClassifiers(rest);
      break;
    case "login":
      await runLogin(rest);
      break;
    case "logout":
      await runLogout(rest);
      break;
    default:
      process.stderr.write("Usage: provider.mjs <serve|providers|list|classifiers|login|logout>\n");
      process.exit(2);
  }
}

main().catch((error) => {
  const message = error instanceof Error ? error.message : String(error);
  process.stderr.write(`${message}\n`);
  process.exit(1);
});
