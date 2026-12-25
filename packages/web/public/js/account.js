/**
 * Optional Google account session, cloud machine sync, and custom training
 * route chrome for SummonGhost.
 *
 * Signed-out users keep zero server state and talk directly to machines over Tailscale.
 * Custom training UI is currently held on a "Coming soon" screen while backend
 * Worker training endpoints remain intact.
 */

const $ = (id) => document.getElementById(id);

const AUTH_ERRORS = {
  unconfigured: "Google Sign-In is not configured yet on this server. Set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET via cf.",
  cancelled: "Google sign-in was cancelled.",
  invalid_state: "Sign-in expired or did not match this browser. Try again.",
  token_failed: "Google did not complete sign-in. Try again.",
  profile_failed: "Could not read your Google profile. Try again.",
  unverified_email: "Your Google account email must be verified to sign in.",
};

const BILLING_NOTES = {
  success: "Payment completed. Credits appear as soon as Stripe confirms the webhook.",
  cancelled: "Checkout cancelled; no charge was made.",
};

let state = {
  loaded: false,
  user: null,
  creditCents: 0,
  isHouse: false,
  authConfigured: false,
  gcpConfigured: false,
  stripeConfigured: false,
};

let onSyncCallback = null;
let onStateChangeCallback = null;
let pushQueue = null;
let pushPending = null;

async function fetchJson(path, init = {}) {
  const res = await fetch(path, { cache: "no-store", credentials: "same-origin", ...init });
  const body = await res.json().catch(() => ({}));
  if (!res.ok) {
    const err = new Error(body?.error?.message || `Request failed (${res.status})`);
    err.status = res.status;
    err.code = body?.error?.code || "";
    err.body = body;
    throw err;
  }
  return body;
}

export function isTrainHash(hash) {
  return /^#\/train(?:[/?]|$)/.test(String(hash || ""));
}

export function getState() {
  return state;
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

/** Client-side mirror of Worker token pricing quote (retained for contract tests). */
export function previewQuote({ model, tier, shardBytes, epochs }) {
  if (!model || !shardBytes) return null;
  const mult = Number(tier?.multiplier) || 1;
  const ep = Math.max(1, Math.min(5, Math.round(Number(epochs) || 3)));
  const estimatedTokens = Math.max(1000, Math.ceil((shardBytes / 4) * 1.15) * ep);
  const rateCentsPerM = Math.round((Number(model.rateCentsPerM) || 150) * mult);
  const minCents = Math.round((Number(model.minCents) || 150) * mult);
  const reservedCents = Math.max(minCents, Math.ceil((estimatedTokens / 1_000_000) * rateCentsPerM));
  return { estimatedTokens, rateCentsPerM, minCents, reservedCents };
}

function initialsOf(user) {
  const src = (user?.name || user?.email || "?").trim();
  const parts = src.split(/\s+/).filter(Boolean);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return src.slice(0, 2).toUpperCase();
}

function renderAccountChrome() {
  const signInLink = $("account-signin");
  const menu = $("account-menu");
  const avatar = $("account-avatar");
  const emailEl = $("account-email");
  const trainSub = $("train-entry-sub");
  const trainLink = $("train-entry");
  if (!signInLink || !menu) return;

  if (state.user) {
    signInLink.hidden = true;
    menu.hidden = false;
    avatar.textContent = initialsOf(state.user);
    emailEl.textContent = state.user.email;
  } else {
    menu.hidden = true;
    signInLink.hidden = state.loaded && !state.authConfigured;
    signInLink.href = "/auth/google?next=%2F";
  }

  if (trainLink) {
    if (isTrainHash(location.hash)) trainLink.setAttribute("aria-current", "page");
    else trainLink.removeAttribute("aria-current");
  }

  if (trainSub) {
    trainSub.classList.remove("working");
    trainSub.textContent = "Coming soon";
  }
}

export function renderTrainView() {
  renderAccountChrome();
  const authNote = $("train-auth-note");
  if (authNote) {
    authNote.textContent = authNoticeFromHash(location.hash);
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
      gcpConfigured: Boolean(me.gcpConfigured),
      stripeConfigured: Boolean(me.stripeConfigured),
    };
  } catch {
    state.loaded = true;
  }
  renderTrainView();
  if (state.user) {
    const remote = await pullCloudMachines();
    if (remote && onSyncCallback) onSyncCallback(remote);
  }
  if (onStateChangeCallback) onStateChangeCallback(state);
  return state;
}

export function initAccount({ onRemoteMachines, onStateChange } = {}) {
  onSyncCallback = onRemoteMachines || null;
  onStateChangeCallback = onStateChange || null;

  const menuLink = document.querySelector("#account-menu .menu-link");
  if (menuLink) menuLink.onclick = () => { $("account-menu").open = false; };

  const logoutBtn = $("account-logout");
  if (logoutBtn) {
    logoutBtn.onclick = async () => {
      $("account-menu").open = false;
      try { await fetchJson("/auth/logout", { method: "POST" }); } catch {}
      state.user = null;
      state.creditCents = 0;
      state.isHouse = false;
      renderTrainView();
      if (onStateChangeCallback) onStateChangeCallback(state);
    };
  }

  refreshAccount();
}
