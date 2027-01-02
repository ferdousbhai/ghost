/**
 * Optional Google account session, cloud machine sync, `For you memory`
 * progress & overnight toggle, Stripe subscription ($5/month or $49/year),
 * and API key linking for `for-you learn` and `ghost learn`.
 *
 * Signed-out users keep zero server state and talk directly to machines over Tailscale.
 */

const $ = (id) => document.getElementById(id);
const el = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
};

const AUTH_ERRORS = {
  unconfigured: "Google Sign-In is not configured on this server.",
  cancelled: "Sign-in was cancelled.",
  invalid_state: "Sign-in expired. Try again.",
  token_failed: "Google did not complete sign-in. Try again.",
  profile_failed: "Could not read your Google profile. Try again.",
  unverified_email: "Your Google account email must be verified.",
};

const BILLING_NOTES = {
  success: "Subscription active.",
  cancelled: "Checkout cancelled; no charge was made.",
};

let state = {
  loaded: false,
  user: null,
  creditCents: 0,
  isHouse: false,
  authConfigured: false,
  stripeConfigured: false,
  firstAwakeningUsed: false,
  firstAwakeningThreshold: 25,
  subscriptionActive: false,
  subscriptionPlan: "",
  subscriptionPeriodEnd: 0,
  updateOvernight: true,
  summary: {
    pendingOverrides: 0,
    lastUpdatedAt: 0,
    activeRunId: "",
    previousRunId: "",
    scoreBefore: null,
    scoreAfter: null,
    examTotal: null,
    receipts: [],
  },
  recentRuns: [],
  keys: [],
};

let onSyncCallback = null;
let onStateChangeCallback = null;
let pushQueue = null;
let pushPending = null;

async function fetchJson(path, init = {}) {
  const res = await fetch(path, { cache: "no-store", credentials: "same-origin", ...init });
  const body = await res.json().catch(() => ({}));
  if (!res.ok) {
    const msg = typeof body?.error === "string"
      ? body.error
      : (body?.error?.message || body?.message || `Request failed (${res.status})`);
    const err = new Error(msg);
    err.status = res.status;
    err.code = body?.code || body?.error?.code || "";
    err.body = body;
    throw err;
  }
  return body;
}

/** Matches legacy `#/train` hashes so stale bookmarks redirect cleanly to Account / For you memory. */
export function isLegacyTrainHash(hash) {
  return /^#\/train(?:[/?]|$)/.test(String(hash || ""));
}

/** Matches `#account` or `#/account` hashes (with optional `?auth=` or `?billing=` query). */
export function isAccountHash(hash) {
  return /^#\/?account(?:[/?]|$)/.test(String(hash || ""));
}

/** Rewrites `#/train` (preserving any `?auth=` or `?billing=` query) to `#account`. */
export function rewriteLegacyTrainHash(hash) {
  const raw = String(hash || "");
  if (!isLegacyTrainHash(raw)) return null;
  const qIdx = raw.indexOf("?");
  return qIdx >= 0 ? `#account${raw.slice(qIdx)}` : "#account";
}

export function authNoticeFromHash(hash) {
  const m = /[?&]auth=([a-z_]+)/.exec(String(hash || ""));
  return m ? (AUTH_ERRORS[m[1]] || "Sign-in could not be completed.") : "";
}

export function billingNoticeFromHash(hash) {
  const m = /[?&]billing=([a-z_]+)/.exec(String(hash || ""));
  return m ? (BILLING_NOTES[m[1]] || "") : "";
}

export function formatUsd(cents) {
  const n = Number(cents) || 0;
  const sign = n < 0 ? "-" : "";
  return `${sign}$${(Math.abs(n) / 100).toFixed(2)}`;
}

/** Plain-English `For you memory` progress line (zero ML jargon). */
export function formatMemoryProgress({
  firstAwakeningUsed = false,
  firstAwakeningThreshold = 25,
  summary = {},
  recentRuns = [],
} = {}) {
  const threshold = Math.max(1, Number(firstAwakeningThreshold) || 25);
  const pending = Math.max(0, Math.floor(Number(summary?.pendingOverrides) || 0));
  const scoreAfter = typeof summary?.scoreAfter === "number" ? summary.scoreAfter : null;
  const scoreBefore = typeof summary?.scoreBefore === "number" ? summary.scoreBefore : null;
  const examTotal = typeof summary?.examTotal === "number" ? summary.examTotal : null;

  if (scoreAfter !== null && examTotal !== null && examTotal > 0) {
    const delta = scoreBefore !== null && scoreAfter > scoreBefore
      ? ` (+${scoreAfter - scoreBefore})`
      : "";
    return `Updated · ${scoreAfter}/${examTotal} on your recent calls${delta}`;
  }
  if (firstAwakeningUsed || (Array.isArray(recentRuns) && recentRuns.length > 0)) {
    return pending > 0 ? `Updated · ${pending} new calls learned` : "Updated";
  }
  return `${Math.min(pending, threshold)} / ${threshold} calls learned toward your first free update`;
}

export function getState() {
  return state;
}

function formatDate(ms) {
  if (!ms) return "";
  try {
    return new Date(ms).toLocaleDateString(undefined, { month: "short", day: "numeric", year: "numeric" });
  } catch {
    return "";
  }
}

function formatTime(ms) {
  if (!ms) return "";
  try {
    return new Date(ms).toLocaleString(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
  } catch {
    return "";
  }
}

function initialsOf(user) {
  const src = (user?.name || user?.email || "?").trim();
  const parts = src.split(/\s+/).filter(Boolean);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return src.slice(0, 2).toUpperCase();
}

function renderKeys() {
  const list = $("key-list");
  if (!list) return;
  list.replaceChildren();
  if (!state.keys.length) {
    list.append(el("p", "faint", "No API keys yet."));
    return;
  }
  for (const k of state.keys) {
    const row = el("div", "key-row");
    const info = el("div", "", `${k.name} (${k.prefix})${k.lastUsedAt ? ` · used ${formatTime(k.lastUsedAt)}` : ""}`);
    const rev = el("button", "for-you-btn", "Revoke");
    rev.type = "button";
    rev.onclick = async () => {
      rev.disabled = true;
      try {
        await fetchJson(`/api/keys/${encodeURIComponent(k.id)}`, { method: "DELETE" });
        await loadKeys();
      } catch (err) {
        if ($("key-error")) $("key-error").textContent = err.message;
      }
    };
    row.append(info, rev);
    list.append(row);
  }
}

export function renderAccountSheet() {
  const signInLink = $("account-signin");
  const openBtn = $("account-open");
  const avatar = $("account-avatar");
  const signedOut = $("account-signed-out");
  const signedIn = $("account-signed-in");
  const googleBtn = $("account-google");
  const authNote = $("account-auth-note");
  const emailEl = $("account-email");

  if (signInLink && openBtn) {
    if (state.user) {
      signInLink.hidden = true;
      openBtn.hidden = false;
      if (avatar) avatar.textContent = initialsOf(state.user);
    } else {
      openBtn.hidden = true;
      signInLink.hidden = state.loaded && !state.authConfigured;
    }
  }

  if (!signedOut || !signedIn) return;

  if (!state.user) {
    signedOut.hidden = false;
    signedIn.hidden = true;
    if (googleBtn) googleBtn.hidden = state.loaded && !state.authConfigured;
    if (authNote) {
      authNote.textContent = authNoticeFromHash(location.hash)
        || (state.loaded && !state.authConfigured ? AUTH_ERRORS.unconfigured : "");
    }
    return;
  }

  signedOut.hidden = true;
  signedIn.hidden = false;
  if (emailEl) emailEl.textContent = state.user.email;

  const progressEl = $("memory-progress");
  if (progressEl) {
    progressEl.textContent = formatMemoryProgress(state);
  }

  const receiptsEl = $("memory-receipts");
  if (receiptsEl) {
    const receipts = Array.isArray(state.summary?.receipts) ? state.summary.receipts : [];
    receiptsEl.replaceChildren(...receipts.map((line) => el("li", "", line)));
    receiptsEl.hidden = receipts.length === 0;
  }

  const overnightToggle = $("memory-overnight");
  if (overnightToggle) {
    overnightToggle.checked = Boolean(state.updateOvernight);
  }

  const undoBtn = $("memory-undo");
  if (undoBtn) {
    undoBtn.hidden = !state.summary?.previousRunId;
  }

  const activePlanEl = $("memory-plan-active");
  const subscribeBox = $("memory-subscribe");
  if (activePlanEl && subscribeBox) {
    if (state.isHouse) {
      activePlanEl.hidden = true;
      subscribeBox.hidden = true;
    } else if (state.subscriptionActive) {
      const planLabel = state.subscriptionPlan === "annual" ? "$49/year" : "$5/month";
      const until = formatDate(state.subscriptionPeriodEnd);
      activePlanEl.textContent = until ? `${planLabel} · renews ${until}` : `${planLabel} · active`;
      activePlanEl.hidden = false;
      subscribeBox.hidden = true;
    } else {
      activePlanEl.hidden = true;
      subscribeBox.hidden = !state.stripeConfigured;
    }
  }

  const noteEl = $("memory-note");
  if (noteEl) {
    noteEl.textContent = billingNoticeFromHash(location.hash);
  }

  renderKeys();
}

export function openAccountSheet() {
  const sheet = $("account-sheet");
  if (!sheet) return;
  renderAccountSheet();
  if (!sheet.open) sheet.showModal();
}

/** Handles `#account` and redirects stale `#/train` hashes to `#account`, opening the Account sheet. */
export function syncAccountHash() {
  const rewritten = rewriteLegacyTrainHash(location.hash);
  if (rewritten) {
    history.replaceState(null, "", "/" + rewritten);
    openAccountSheet();
    return true;
  }
  if (isAccountHash(location.hash)) {
    openAccountSheet();
    return true;
  }
  return false;
}

export async function loadMemory() {
  if (!state.user) return null;
  const data = await fetchJson("/api/account/memory");
  state.updateOvernight = Boolean(data?.updateOvernight);
  state.firstAwakeningUsed = Boolean(data?.firstAwakeningUsed);
  state.firstAwakeningThreshold = Number(data?.firstAwakeningThreshold) || 25;
  state.subscriptionActive = Boolean(data?.subscriptionActive);
  state.subscriptionPlan = data?.subscriptionPlan || "";
  state.subscriptionPeriodEnd = Number(data?.subscriptionPeriodEnd) || 0;
  state.creditCents = Number(data?.creditCents) || 0;
  state.isHouse = Boolean(data?.isHouse);
  state.stripeConfigured = Boolean(data?.stripeConfigured);
  if (data?.summary && typeof data.summary === "object") {
    state.summary = data.summary;
  }
  state.recentRuns = Array.isArray(data?.recentRuns) ? data.recentRuns : [];
  renderAccountSheet();
  return data;
}

export async function loadKeys() {
  if (!state.user) return [];
  const data = await fetchJson("/api/keys");
  state.keys = Array.isArray(data?.keys) ? data.keys : [];
  renderKeys();
  return state.keys;
}

async function startSubscription(plan, triggerBtn) {
  const errEl = $("memory-error");
  if (errEl) errEl.textContent = "";
  if (triggerBtn) triggerBtn.disabled = true;
  try {
    const res = await fetchJson("/api/billing/subscribe", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ plan }),
    });
    if (res.url) {
      location.assign(res.url);
      return;
    }
    if (triggerBtn) triggerBtn.disabled = false;
  } catch (err) {
    if (errEl) errEl.textContent = err.message;
    if (triggerBtn) triggerBtn.disabled = false;
  }
}

export async function pullCloudMachines() {
  if (!state.user) return null;
  try { return await fetchJson("/api/account/machines"); } catch { return null; }
}

/** Debounced push of normalized Tailscale machine list to the user's account. */
export function pushCloudMachines(machines, forgotten) {
  if (!state.user) return;
  pushPending = {
    machines: machines.map(({ host, role, ghost, seen }) => ({ host, role, ghost, seen })),
    forgotten: [...forgotten],
  };
  if (pushQueue) return;
  pushQueue = setTimeout(async () => {
    pushQueue = null;
    const payload = pushPending;
    pushPending = null;
    if (!payload || !state.user) return;
    try {
      await fetchJson("/api/account/machines", {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload),
      });
    } catch {
      // Local storage remains authoritative offline; next change or reload resyncs.
    }
  }, 300);
}

export async function refreshAccount() {
  try {
    const me = await fetchJson("/api/me");
    state = {
      ...state,
      loaded: true,
      user: me.user || null,
      creditCents: Number(me.creditCents) || 0,
      isHouse: Boolean(me.isHouse),
      authConfigured: Boolean(me.authConfigured),
      stripeConfigured: Boolean(me.stripeConfigured),
      firstAwakeningUsed: Boolean(me.firstAwakeningUsed),
      firstAwakeningThreshold: Number(me.firstAwakeningThreshold) || 25,
      subscriptionActive: Boolean(me.subscriptionActive),
      subscriptionPlan: me.subscriptionPlan || "",
      subscriptionPeriodEnd: Number(me.subscriptionPeriodEnd) || 0,
      updateOvernight: me.updateOvernight === undefined ? true : Boolean(me.updateOvernight),
    };
  } catch {
    state.loaded = true;
  }
  renderAccountSheet();
  if (state.user) {
    const remote = await pullCloudMachines();
    if (remote && onSyncCallback) onSyncCallback(remote);
    Promise.all([loadMemory(), loadKeys()]).catch(() => {});
    if (/[?&]billing=success\b/.test(location.hash)) {
      setTimeout(() => { loadMemory().catch(() => {}); }, 3000);
    }
  }
  if (onStateChangeCallback) onStateChangeCallback(state);
  return state;
}

export function initAccount({ onRemoteMachines, onStateChange } = {}) {
  onSyncCallback = onRemoteMachines || null;
  onStateChangeCallback = onStateChange || null;

  const sheet = $("account-sheet");
  const openBtn = $("account-open");
  const closeBtn = $("account-close");
  if (openBtn) openBtn.onclick = () => openAccountSheet();
  if (closeBtn && sheet) closeBtn.onclick = () => sheet.close();
  if (sheet) {
    sheet.addEventListener("close", () => {
      if (isAccountHash(location.hash) || isLegacyTrainHash(location.hash)) {
        history.replaceState(null, "", "/#/");
      }
    });
  }

  const logoutBtn = $("account-logout");
  if (logoutBtn) {
    logoutBtn.onclick = async () => {
      try { await fetchJson("/auth/logout", { method: "POST" }); } catch {}
      state.user = null;
      state.creditCents = 0;
      state.isHouse = false;
      state.subscriptionActive = false;
      state.subscriptionPlan = "";
      state.subscriptionPeriodEnd = 0;
      state.keys = [];
      state.recentRuns = [];
      sheet?.close();
      renderAccountSheet();
      if (onStateChangeCallback) onStateChangeCallback(state);
    };
  }

  const overnightToggle = $("memory-overnight");
  if (overnightToggle) {
    overnightToggle.onchange = async () => {
      const nextVal = overnightToggle.checked;
      if ($("memory-error")) $("memory-error").textContent = "";
      try {
        await fetchJson("/api/account/memory", {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ updateOvernight: nextVal }),
        });
        state.updateOvernight = nextVal;
      } catch (err) {
        overnightToggle.checked = !nextVal;
        if ($("memory-error")) $("memory-error").textContent = err.message;
      }
    };
  }

  const undoBtn = $("memory-undo");
  if (undoBtn) {
    undoBtn.onclick = async () => {
      const prevId = state.summary?.previousRunId || "";
      if (!prevId) return;
      undoBtn.disabled = true;
      if ($("memory-error")) $("memory-error").textContent = "";
      try {
        const updated = await fetchJson("/api/account/memory", {
          method: "PUT",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            summary: {
              ...state.summary,
              activeRunId: prevId,
              previousRunId: "",
              lastUpdatedAt: Date.now(),
            },
          }),
        });
        if (updated?.summary) state.summary = updated.summary;
        renderAccountSheet();
      } catch (err) {
        if ($("memory-error")) $("memory-error").textContent = err.message;
      } finally {
        undoBtn.disabled = false;
      }
    };
  }

  const monthlyBtn = $("subscribe-monthly");
  if (monthlyBtn) {
    monthlyBtn.onclick = () => startSubscription("monthly", monthlyBtn);
  }
  const annualBtn = $("subscribe-annual");
  if (annualBtn) {
    annualBtn.onclick = () => startSubscription("annual", annualBtn);
  }

  const keyForm = $("key-form");
  if (keyForm) {
    keyForm.onsubmit = async (event) => {
      event.preventDefault();
      if ($("key-error")) $("key-error").textContent = "";
      if ($("key-create")) $("key-create").disabled = true;
      try {
        const res = await fetchJson("/api/keys", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ name: ($("key-name")?.value || "").trim() || "laptop" }),
        });
        if ($("key-secret-val")) $("key-secret-val").textContent = res.secret || "";
        if ($("key-secret-box")) $("key-secret-box").hidden = !res.secret;
        keyForm.reset();
        await loadKeys();
      } catch (err) {
        if ($("key-error")) $("key-error").textContent = err.message;
      } finally {
        if ($("key-create")) $("key-create").disabled = false;
      }
    };
  }

  const keyCopy = $("key-secret-copy");
  if (keyCopy) {
    keyCopy.onclick = () => {
      const val = $("key-secret-val")?.textContent || "";
      if (!val) return;
      navigator.clipboard?.writeText(val).then(() => {
        keyCopy.textContent = "Copied";
        setTimeout(() => { keyCopy.textContent = "Copy"; }, 1800);
      }, () => {});
    };
  }

  syncAccountHash();
  refreshAccount();
}
