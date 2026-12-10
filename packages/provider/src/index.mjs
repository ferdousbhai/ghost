// Cloud and local LLM provider plumbing for Ghost, built on @earendil-works/pi-ai.
//
// Two modes:
//   serve                          Persistent JSONL RPC over stdin/stdout for ghostd
//                                  (stream, abort, model_info, ping).
//   list [search...]               JSON list of signed-in cloud models.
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
import { streamSimple as streamOpenAICompletions } from "@earendil-works/pi-ai/api/openai-completions";
import { registerBunOAuthFlows } from "@earendil-works/pi-ai/bun-oauth";
import { registerLazyBedrockProvider } from "@earendil-works/pi-ai/lazy-bedrock-provider";
import { builtinModels } from "@earendil-works/pi-ai/providers/all";

registerBunOAuthFlows();
registerLazyBedrockProvider();

const LOCK_STALE_MS = 30_000;
const LOCK_TIMEOUT_MS = 10_000;
const LOCAL_TIMEOUT_MS = 2_147_483_647;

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

async function createGhostModels() {
  const dir = agentDir();
  const credentials = new FileCredentialStore(path.join(dir, "auth.json"));
  const modelsStore = new FileModelsStore(path.join(dir, "models-store.json"));
  const models = builtinModels({ credentials, modelsStore });
  await models.refresh({ allowNetwork: false });
  return models;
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
    case "login":
      await runLogin(rest);
      break;
    case "logout":
      await runLogout(rest);
      break;
    default:
      process.stderr.write("Usage: provider.mjs <serve|providers|list|login|logout>\n");
      process.exit(2);
  }
}

main().catch((error) => {
  const message = error instanceof Error ? error.message : String(error);
  process.stderr.write(`${message}\n`);
  process.exit(1);
});
