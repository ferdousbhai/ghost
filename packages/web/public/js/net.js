/**
 * Talking to one machine's ghostd over Tailscale, and saying in plain words
 * why that failed. The browser carries no token and no cookie: Tailscale
 * Serve tells ghostd who is calling.
 */

/** A failure the person can act on; `kind` picks how the app shows it. */
export class MachineError extends Error {
  constructor(kind, message, status = 0, code = "") {
    super(message);
    this.kind = kind;
    this.status = status;
    this.code = code;
  }
}

/** `host[:port]` from whatever was typed or linked: a URL, a bare name, a trailing dot. */
export function normalizeHost(input, tailnet = "") {
  let value = String(input || "").trim().toLowerCase();
  value = value.replace(/^[a-z]+:\/\//, "").replace(/[/?#].*$/, "");
  const parts = value.split(":");
  if (parts.length > 2) return null;
  const [rawName, port = ""] = parts;
  let name = (rawName || "").replace(/\.$/, "");
  if (!name) return null;
  let portNum = 0;
  if (port) {
    portNum = Number(port);
    if (!/^\d{1,5}$/.test(port) || portNum < 1 || portNum > 65535) return null;
  }
  if (!name.includes(".") && tailnet) name += "." + tailnet;
  const labels = name.split(".");
  if (name.length > 253 || !name.endsWith(".ts.net") || labels.length < 4) return null;
  if (labels.some((part) => !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(part))) return null;
  return portNum && portNum !== 443 ? name + ":" + portNum : name;
}

/** The machine's own name: the first label of its tailnet address. */
export const shortName = (host) => host.split(".")[0];
/** The name shown for a machine: its own name, with the port when it isn't the usual one. */
export const label = (host) => shortName(host) + (host.includes(":") ? ":" + host.split(":")[1] : "");
/** The tailnet a host is on, e.g. `tail1234.ts.net`. */
export const tailnetOf = (host) => host.split(":")[0].split(".").slice(1).join(".");

export const base = (host) => "https://" + host;

/** Chrome's permission for a public site to reach private addresses, such as tailnet ones. */
async function localNetworkPermission() {
  try {
    return (await navigator.permissions.query({ name: "local-network" })).state;
  } catch {
    return null;
  }
}

/**
 * Why a fetch to `host` never got an answer. A browser hides the reason, so
 * it is found by elimination: the local-network permission, then a no-cors
 * request that succeeds when the machine answers without allowing this app.
 */
export async function diagnose(host) {
  const name = shortName(host);
  const permission = await localNetworkPermission();
  if (permission === "denied") {
    return new MachineError(
      "local-network",
      "This browser is blocking summonghost.com from reaching your machines. In the site settings for summonghost.com (the icon left of the address), set Local network access to Allow, then reload.",
    );
  }
  try {
    const signal = typeof AbortSignal?.timeout === "function" ? AbortSignal.timeout(5000) : undefined;
    await fetch(base(host) + "/api/remote/whoami", { mode: "no-cors", cache: "no-store", credentials: "omit", signal });
    return new MachineError(
      "outdated",
      `Ghost on ${name} doesn't let this app in. Update Ghost on ${name}, or check that its remote.apps setting includes https://summonghost.com.`,
    );
  } catch {}
  if (permission === "prompt") {
    return new MachineError(
      "unreachable",
      `Can't reach ${name}. If your browser asks to let summonghost.com reach devices on your network, choose Allow. Otherwise check that Tailscale is connected on this device.`,
    );
  }
  return new MachineError(
    "unreachable",
    `Can't reach ${name}. Check that Tailscale is connected on this device. If it is, ${name} may be off or asleep, or it is not served to your tailnet (ghost status on that machine says how).`,
  );
}

function refusal(host, status, error) {
  const name = shortName(host);
  const code = error?.code || "";
  if (status === 401) {
    return new MachineError(
      "not-owner",
      `${name} only answers its owner. This device is signed in to Tailscale as someone else.`,
      status,
      code,
    );
  }
  if (code === "forbidden_origin") {
    return new MachineError("outdated", `Ghost on ${name} has this app turned off (remote.apps).`, status, code);
  }
  return new MachineError("http", error?.message || `${name} answered ${status}.`, status, code);
}

/** One raw request to a machine; network failures come back explained. */
export async function request(host, path, { diagnose: explain = true, ...init } = {}) {
  let response;
  try {
    response = await fetch(base(host) + "/api" + path, { cache: "no-store", credentials: "omit", ...init });
  } catch (error) {
    if (!explain || init.signal?.aborted) throw error;
    throw await diagnose(host);
  }
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    throw refusal(host, response.status, body.error);
  }
  return response;
}

/** A JSON request; a body object is sent as JSON. */
export async function api(host, path, { method = "GET", body, signal, diagnose: explain = true } = {}) {
  const init = { method, signal, diagnose: explain };
  if (body !== undefined) {
    if (body instanceof Blob) {
      init.body = body;
      init.headers = { "content-type": body.type || "image/jpeg" };
    } else {
      init.body = JSON.stringify(body);
      init.headers = { "content-type": "application/json" };
    }
  }
  return (await request(host, path, init)).json();
}

export const seg = (value) => encodeURIComponent(value);

/** Compact idempotency key (`<= 64` printable ASCII chars) for send and queue POSTs. */
export function makeRequestId() {
  if (typeof crypto?.randomUUID === "function") return crypto.randomUUID();
  const bytes = new Uint8Array(16);
  if (typeof crypto?.getRandomValues === "function") {
    crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
  }
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** Extracts non-empty withdrawn queued follow-up strings from `POST /api/conversation/stop`. */
export function collectWithdrawn(data) {
  if (!Array.isArray(data?.withdrawn)) return [];
  const out = [];
  for (const entry of data.withdrawn) {
    if (!Array.isArray(entry?.texts)) continue;
    for (const text of entry.texts) {
      if (typeof text === "string" && text.trim()) out.push(text.trim());
    }
  }
  return out;
}

/** Prepends withdrawn follow-ups ahead of any existing draft text, separated by a blank line. */
export function prependWithdrawn(withdrawnTexts, existingDraft = "") {
  const restored = (Array.isArray(withdrawnTexts) ? withdrawnTexts : [])
    .filter((t) => typeof t === "string" && t.trim())
    .map((t) => t.trim())
    .join("\n\n");
  const current = String(existingDraft || "");
  if (!restored) return current;
  if (!current.trim()) return restored;
  return restored + "\n\n" + current;
}

/**
 * Parses an SSE invalidation payload and decides whether a loaded view can skip
 * a redundant `GET /api/conversation` reload based on monotonic `rev`.
 */
export function shouldSkipSseRev(rawData, lastRev, loaded) {
  let data = null;
  if (rawData && typeof rawData === "object") {
    data = rawData;
  } else if (typeof rawData === "string") {
    try { data = JSON.parse(rawData); } catch { return { rev: null, skip: false }; }
  }
  if (data && (data.type === "for_you_immediate" || data.type === "for-you-immediate")) {
    return { rev: null, skip: false, immediate: true, payload: data };
  }
  const rev = data && typeof data.rev === "number" && Number.isFinite(data.rev) ? data.rev : null;
  if (rev === null) return { rev: null, skip: false };
  return { rev, skip: Boolean(loaded && typeof lastRev === "number" && rev <= lastRev) };
}

export const SSE_SILENCE_MS = 35_000;
export const SSE_ERROR_DEBOUNCE_MS = 1_500;

/**
 * Manages one machine's `/api/events` SSE stream with monotonic `rev` skip,
 * 35 s keepalive silence watchdog (`event: ping` / `onopen` / `onmessage`),
 * and debounced `Offline` / `Reconnecting…` status reporting.
 */
export function createSseWatcher({
  url,
  createSource = (u) => new EventSource(u),
  isLoaded = () => false,
  isVisible = () => typeof document === "undefined" || document.visibilityState === "visible",
  isOnline = () => typeof navigator === "undefined" || navigator.onLine !== false,
  onReload = () => {},
  onForYouImmediate = () => {},
  onStatus = () => {},
  silenceMs = SSE_SILENCE_MS,
  errorDebounceMs = SSE_ERROR_DEBOUNCE_MS,
  setTimer = setTimeout,
  clearTimer = clearTimeout,
}) {
  let source = null;
  let hadConnected = false;
  let reloadOnOpen = false;
  let lastRev = null;
  let stale = false;
  let closed = false;
  let silenceTimer = 0;
  let errorTimer = 0;
  let status = "";

  const emitStatus = (next) => {
    if (next === status) return;
    status = next;
    onStatus(next);
  };
  const clearSilence = () => {
    if (!silenceTimer) return;
    clearTimer(silenceTimer);
    silenceTimer = 0;
  };
  const clearError = () => {
    if (!errorTimer) return;
    clearTimer(errorTimer);
    errorTimer = 0;
  };
  const scheduleReconnecting = () => {
    if (closed || errorTimer || status === "reconnecting") return;
    errorTimer = setTimer(() => {
      errorTimer = 0;
      if (closed) return;
      emitStatus(isOnline() ? "reconnecting" : "offline");
    }, errorDebounceMs);
  };
  const triggerReload = () => {
    try {
      const result = onReload();
      if (result && typeof result.catch === "function") {
        result.catch(() => { lastRev = null; });
      }
    } catch {
      lastRev = null;
    }
  };
  const resetWatchdog = () => {
    clearSilence();
    if (closed) return;
    silenceTimer = setTimer(() => {
      silenceTimer = 0;
      if (closed) return;
      if (isVisible() && isOnline()) {
        reopen(true);
      } else {
        stale = true;
      }
    }, silenceMs);
  };
  const attach = () => {
    if (closed) return;
    const s = createSource(url);
    source = s;
    resetWatchdog();
    s.onopen = () => {
      if (closed || source !== s) return;
      clearError();
      stale = false;
      emitStatus("");
      resetWatchdog();
      const needsReload = hadConnected || reloadOnOpen;
      hadConnected = true;
      reloadOnOpen = false;
      if (needsReload) {
        lastRev = null;
        triggerReload();
      }
    };
    s.addEventListener("ping", () => {
      if (closed || source !== s) return;
      stale = false;
      resetWatchdog();
    });
    const onNamedImmediate = (event) => {
      if (closed || source !== s) return;
      stale = false;
      resetWatchdog();
      let payload = null;
      if (typeof event?.data === "string" && event.data) {
        try { payload = JSON.parse(event.data); } catch {}
      }
      try { onForYouImmediate(payload); } catch {}
    };
    if (typeof s.addEventListener === "function") {
      s.addEventListener("for_you_immediate", onNamedImmediate);
      s.addEventListener("for-you-immediate", onNamedImmediate);
    }
    s.onmessage = (event) => {
      if (closed || source !== s) return;
      stale = false;
      resetWatchdog();
      const parsed = shouldSkipSseRev(event?.data, lastRev, isLoaded());
      if (parsed.immediate) {
        try { onForYouImmediate(parsed.payload); } catch {}
        return;
      }
      if (parsed.skip) return;
      if (parsed.rev !== null) lastRev = parsed.rev;
      triggerReload();
    };
    s.onerror = () => {
      if (closed || source !== s) return;
      if (!isOnline()) {
        clearError();
        emitStatus("offline");
        return;
      }
      scheduleReconnecting();
    };
  };
  const reopen = (debouncedStatus) => {
    if (closed) return;
    clearSilence();
    if (source) {
      const prev = source;
      source = null;
      try { prev.close(); } catch {}
    }
    lastRev = null;
    stale = false;
    reloadOnOpen = true;
    if (debouncedStatus) scheduleReconnecting();
    else emitStatus(isOnline() ? "reconnecting" : "offline");
    attach();
  };

  if (!isOnline()) emitStatus("offline");
  attach();

  return {
    onOffline() {
      if (closed) return;
      clearError();
      emitStatus("offline");
    },
    onOnline() {
      if (closed) return;
      if (stale || !source || source.readyState !== 1) {
        reopen(false);
      } else {
        clearError();
        emitStatus("");
        resetWatchdog();
      }
    },
    onVisible() {
      if (closed || !isOnline()) return;
      if (stale || !source || source.readyState === 2) {
        reopen(true);
      } else {
        resetWatchdog();
      }
    },
    resetRev() {
      lastRev = null;
    },
    get lastRev() {
      return lastRev;
    },
    close() {
      closed = true;
      clearSilence();
      clearError();
      if (source) {
        const prev = source;
        source = null;
        try { prev.close(); } catch {}
      }
    },
  };
}

// ── Bounded client-error batching ───────────────────────────────────────────

export const ERROR_NEW_BATCH_MS = 1_000;
export const ERROR_REPEAT_BATCH_MS = 10_000;
export const ERROR_NEW_PER_MINUTE = 20;
export const ERROR_KNOWN_MAX = 100;
export const ERROR_MESSAGE_MAX = 2_000;
export const ERROR_FRAME_MAX = 300;
export const ERROR_FRAMES_MAX = 20;
export const ERROR_STACK_MAX = 4_000;
const ERROR_BATCH_MAX = 20;

const V8_FRAME = /^\s*at (?:(.*?) \()?(\S+?):(\d+):(\d+)\)?\s*$/;
const AT_FRAME = /^\s*(.*?)@(\S+?):(\d+):(\d+)\s*$/;

function errorMessageOf(value) {
  try {
    if (value instanceof Error) return String(value);
    if (typeof value === "string") return value;
    if (value && typeof value === "object") return JSON.stringify(value) || String(value);
    return String(value);
  } catch {
    return `[unprintable ${typeof value}]`;
  }
}

function errorStackOf(value) {
  try {
    const stack = value && typeof value === "object" ? Reflect.get(value, "stack") : undefined;
    return typeof stack === "string" ? stack : "";
  } catch {
    return "";
  }
}

function cutText(text, max) {
  return text.length > max ? text.slice(0, max) : text;
}

export function parseStackFrames(stack, max = ERROR_FRAMES_MAX) {
  if (typeof stack !== "string" || !stack) return [];
  const frames = [];
  for (const line of stack.split("\n")) {
    const match = V8_FRAME.exec(line) || AT_FRAME.exec(line);
    if (!match) continue;
    const [, fn = "", url = "", lineNo, colNo] = match;
    const formatted = fn ? `${fn} (${url}:${lineNo}:${colNo})` : `${url}:${lineNo}:${colNo}`;
    frames.push(cutText(formatted, ERROR_FRAME_MAX));
    if (frames.length >= max) break;
  }
  return frames;
}

/**
 * Bounded client-error collector: deduplicates by `(kind, message, firstFrame)`,
 * caps new errors at 20/min and 100 known keys, truncates messages/frames/stacks,
 * batches new errors at 1 s and repeat counts at 10 s, and swallows send failures.
 */
export function createErrorCollector({
  canSend = () => true,
  send = () => {},
  now = () => Date.now(),
  setTimer = setTimeout,
  clearTimer = clearTimeout,
  newBatchMs = ERROR_NEW_BATCH_MS,
  repeatBatchMs = ERROR_REPEAT_BATCH_MS,
  newPerMinute = ERROR_NEW_PER_MINUTE,
  knownMax = ERROR_KNOWN_MAX,
} = {}) {
  const known = new Map();
  const pending = new Map();
  let minuteFrom = 0;
  let minuteNews = 0;
  let newTimer = 0;
  let repeatTimer = 0;
  let lastSentAt = 0;

  const hasUnsentCounts = () => {
    for (const item of known.values()) if (item.unsent > 0) return true;
    return false;
  };
  const scheduleNew = () => {
    if (!canSend() || newTimer) return;
    if (repeatTimer) { clearTimer(repeatTimer); repeatTimer = 0; }
    newTimer = setTimer(() => { newTimer = 0; flush(); }, newBatchMs);
  };
  const scheduleCounts = () => {
    if (!canSend() || newTimer || repeatTimer) return;
    const wait = lastSentAt ? Math.max(0, lastSentAt + repeatBatchMs - now()) : repeatBatchMs;
    repeatTimer = setTimer(() => { repeatTimer = 0; flush(); }, wait);
  };
  const flush = () => {
    if (newTimer) { clearTimer(newTimer); newTimer = 0; }
    if (repeatTimer) { clearTimer(repeatTimer); repeatTimer = 0; }
    if (!canSend()) return;
    const batch = [];
    for (const [key, entry] of [...pending.entries()]) {
      if (batch.length >= ERROR_BATCH_MAX) break;
      pending.delete(key);
      batch.push(entry);
      known.delete(key);
      known.set(key, { kind: entry.kind, message: entry.message, frame: entry.frame || "", unsent: 0 });
    }
    while (known.size > knownMax) known.delete(known.keys().next().value);
    for (const entry of known.values()) {
      if (batch.length >= ERROR_BATCH_MAX) break;
      if (entry.unsent <= 0) continue;
      const item = { kind: entry.kind, message: entry.message, count: entry.unsent };
      if (entry.frame) item.frame = entry.frame;
      batch.push(item);
      entry.unsent = 0;
    }
    if (!batch.length) return;
    lastSentAt = now();
    try {
      const result = send({ errors: batch });
      if (result && typeof result.catch === "function") result.catch(() => {});
    } catch {}
    if (pending.size > 0) scheduleNew();
    else if (hasUnsentCounts()) scheduleCounts();
  };

  const capture = (kind, value, fallbackFrame = "") => {
    const cleanKind = cutText(String(kind || "error").trim() || "error", 40);
    const message = cutText(errorMessageOf(value).trim(), ERROR_MESSAGE_MAX);
    if (!message) return;
    const frames = parseStackFrames(errorStackOf(value), ERROR_FRAMES_MAX);
    const frame = frames[0] || cutText(String(fallbackFrame || "").trim(), ERROR_FRAME_MAX);
    const stack = frames.length ? cutText(frames.join("\n"), ERROR_STACK_MAX) : (frame || undefined);
    const key = JSON.stringify([cleanKind, message, frame]);
    const queued = pending.get(key);
    if (queued) {
      queued.count += 1;
      return;
    }
    const seen = known.get(key);
    if (seen) {
      seen.unsent += 1;
      scheduleCounts();
      return;
    }
    const t = now();
    if (!minuteFrom || t - minuteFrom >= 60_000) {
      minuteFrom = t;
      minuteNews = 0;
    }
    if (minuteNews >= newPerMinute) return;
    minuteNews += 1;
    const entry = { kind: cleanKind, message, count: 1 };
    if (frame) entry.frame = frame;
    if (stack) entry.stack = stack;
    pending.set(key, entry);
    scheduleNew();
  };

  const frameOfEvent = (event) => (
    event?.filename ? `${event.filename}:${event.lineno || 0}:${event.colno || 0}` : ""
  );

  return {
    capture,
    onErrorEvent(event) {
      if (!event) return;
      if (event.error !== null && event.error !== undefined) capture("error", event.error, frameOfEvent(event));
      else if (event.message) capture("error", String(event.message), frameOfEvent(event));
    },
    onRejectionEvent(event) {
      if (!event) return;
      capture("unhandledrejection", event.reason);
    },
    poke() {
      if (!canSend()) return;
      if (pending.size > 0) scheduleNew();
      else if (hasUnsentCounts()) scheduleCounts();
    },
    flush,
    get knownSize() { return known.size; },
    get pendingSize() { return pending.size; },
    dispose() {
      if (newTimer) { clearTimer(newTimer); newTimer = 0; }
      if (repeatTimer) { clearTimer(repeatTimer); repeatTimer = 0; }
    },
  };
}
