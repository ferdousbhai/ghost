/**
 * Optional Google account session, cloud machine sync, prepaid credit billing
 * (Stripe Checkout + ledger), SG_API_KEY management, and Google Cloud LoRA
 * training runs manager for SummonGhost.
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

const ACTIVE_STATUSES = new Set(["queued", "provisioning", "training", "evaluating", "uploading"]);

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
  gcpProject: "",
  gcpZone: "asia-southeast1-b",
  allowedZones: [],
  models: [],
  gpuTiers: [],
  minTopupCents: 500,
  maxTopupCents: 50000,
  quickTopupDollars: [5, 20, 50],
  ledger: [],
  keys: [],
  runs: [],
  lastShardBytes: 0,
};

let pollTimer = 0;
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

/** Computes minimum whole-dollar Stripe top-up needed to cover a run quote shortfall. */
export function computeShortfallDollars(quoteCents, balanceCents, minCents = 500, maxCents = 50000) {
  const diff = Math.max(0, (Number(quoteCents) || 0) - (Number(balanceCents) || 0));
  if (diff <= 0) return 0;
  const minDollars = Math.ceil((Number(minCents) || 500) / 100);
  const maxDollars = Math.floor((Number(maxCents) || 50000) / 100);
  return Math.min(maxDollars, Math.max(minDollars, Math.ceil(diff / 100)));
}

function parseTopupInput(raw, minDollars, maxDollars) {
  const trimmed = String(raw ?? "").trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const n = Number(trimmed);
  if (!Number.isSafeInteger(n) || n < minDollars || n > maxDollars) return null;
  return n;
}

function syncTopupUi() {
  const input = $("topup-amount");
  const submitBtn = $("topup-submit");
  const quickEl = $("topup-quick");
  if (!input || !submitBtn) return;
  const minDollars = Math.ceil((state.minTopupCents || 500) / 100);
  const maxDollars = Math.floor((state.maxTopupCents || 50000) / 100);
  input.min = String(minDollars);
  input.max = String(maxDollars);
  const valid = parseTopupInput(input.value, minDollars, maxDollars);
  submitBtn.textContent = valid ? `Add $${valid}` : "Add credits";
  if (quickEl) {
    for (const chip of quickEl.querySelectorAll(".quick-chip")) {
      const active = valid !== null && Number(chip.dataset.dollars) === valid;
      chip.classList.toggle("active", active);
      chip.setAttribute("aria-pressed", active ? "true" : "false");
    }
  }
}

async function startTopupCheckout(rawDollars, triggerBtn, errorEl) {
  const minDollars = Math.ceil((state.minTopupCents || 500) / 100);
  const maxDollars = Math.floor((state.maxTopupCents || 50000) / 100);
  const amountDollars = parseTopupInput(rawDollars, minDollars, maxDollars);
  if (errorEl) errorEl.textContent = "";
  if (!amountDollars) {
    if (errorEl) errorEl.textContent = `Enter a whole dollar amount between $${minDollars} and $${maxDollars}.`;
    return;
  }
  if (triggerBtn) triggerBtn.disabled = true;
  try {
    const res = await fetchJson("/api/billing/checkout", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ amountDollars }),
    });
    if (res.url) {
      location.assign(res.url);
      return;
    }
    if (triggerBtn) triggerBtn.disabled = false;
  } catch (err) {
    if (errorEl) errorEl.textContent = err.message;
    if (triggerBtn) triggerBtn.disabled = false;
  }
}

/** Client-side mirror of Worker token pricing quote (used for instant UI preview). */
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

function formatBytes(bytes) {
  const n = Number(bytes) || 0;
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

function formatTokens(n) {
  const v = Number(n) || 0;
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M tok`;
  if (v >= 1000) return `${Math.round(v / 1000)}k tok`;
  return `${v} tok`;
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

function summarizeReport(report) {
  if (!report || typeof report !== "object") return "";
  if (report.eval40 && typeof report.eval40.passed === "number") {
    return `40-case eval: ${report.eval40.passed}/${report.eval40.total || 40}`;
  }
  if (report.quants && typeof report.quants === "object") {
    const bits = [];
    for (const [q, info] of Object.entries(report.quants)) {
      if (typeof info?.passed === "number") bits.push(`${q}: ${info.passed}/${info.total || 40}`);
    }
    if (bits.length) return bits.join(" · ");
  }
  if (typeof report.total_correct === "number" && typeof report.total_cases === "number") {
    return `Score: ${report.total_correct}/${report.total_cases}`;
  }
  return "";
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
    signInLink.href = isTrainHash(location.hash) ? "/auth/google?next=%2F%23%2Ftrain" : "/auth/google?next=%2F";
  }

  if (trainLink) {
    if (isTrainHash(location.hash)) trainLink.setAttribute("aria-current", "page");
    else trainLink.removeAttribute("aria-current");
  }

  if (trainSub) {
    const active = state.runs.find((r) => ACTIVE_STATUSES.has(r.status));
    if (active) {
      trainSub.textContent = `${active.status} · ${active.progressPct}%`;
      trainSub.classList.add("working");
    } else if (state.user) {
      trainSub.classList.remove("working");
      const bal = state.isHouse ? "House" : formatUsd(state.creditCents);
      trainSub.textContent = `${bal} · Google Cloud L4`;
    } else {
      trainSub.classList.remove("working");
      trainSub.textContent = "Google Cloud L4";
    }
  }
}

function renderBilling() {
  const balEl = $("billing-balance");
  const topupForm = $("billing-topup");
  const quickEl = $("topup-quick");
  const noteEl = $("billing-note");
  const ledgerEl = $("billing-ledger");
  if (!balEl || !topupForm) return;

  balEl.textContent = state.isHouse
    ? `${formatUsd(state.creditCents)} (House)`
    : formatUsd(state.creditCents);

  topupForm.hidden = !state.stripeConfigured;
  if (state.stripeConfigured) {
    if (quickEl) {
      const presets = state.quickTopupDollars.length ? state.quickTopupDollars : [5, 20, 50];
      const key = presets.join(",");
      if (quickEl.dataset.rendered !== key) {
        quickEl.replaceChildren();
        for (const dollars of presets) {
          const btn = el("button", "quick-chip", `$${dollars}`);
          btn.type = "button";
          btn.dataset.dollars = String(dollars);
          btn.onclick = () => {
            const input = $("topup-amount");
            if (input) input.value = String(dollars);
            if ($("billing-error")) $("billing-error").textContent = "";
            syncTopupUi();
          };
          quickEl.append(btn);
        }
        quickEl.dataset.rendered = key;
      }
    }
    syncTopupUi();
  }

  if (noteEl) {
    const hashNote = billingNoticeFromHash(location.hash);
    if (hashNote) {
      noteEl.textContent = hashNote;
    } else if (!state.stripeConfigured) {
      noteEl.textContent = state.isHouse
        ? "House billing active."
        : state.creditCents > 0
          ? "Card top-ups via Stripe are activating shortly. Your credit balance can launch runs now."
          : "Card top-ups via Stripe are activating shortly. Self-host runs anytime with ghost-models.";
    } else {
      noteEl.textContent = "";
    }
  }

  if (ledgerEl) {
    ledgerEl.replaceChildren();
    if (!state.ledger.length) {
      ledgerEl.append(el("p", "faint", "No credit activity yet."));
    } else {
      for (const entry of state.ledger) {
        const row = el("div", "ledger-row");
        const left = el("div", "", `${entry.note || entry.kind} · ${formatTime(entry.createdAt)}`);
        const amt = el(
          "span",
          entry.amountCents >= 0 ? "ledger-pos" : "ledger-neg",
          `${entry.amountCents >= 0 ? "+" : ""}${formatUsd(entry.amountCents)}`,
        );
        row.append(left, amt);
        ledgerEl.append(row);
      }
    }
  }
}

function updateQuotePreview() {
  const quoteEl = $("train-quote");
  const modelSel = $("train-model");
  const tierSel = $("train-tier");
  const epochsSel = $("train-epochs");
  const submitBtn = $("train-submit");
  const topupRunBtn = $("train-topup-run");
  if (!quoteEl || !modelSel) return;

  const model = state.models.find((m) => m.id === modelSel.value);
  const tier = state.gpuTiers.find((t) => t.id === tierSel?.value) || state.gpuTiers[0];
  const quote = previewQuote({
    model,
    tier,
    shardBytes: state.lastShardBytes,
    epochs: Number(epochsSel?.value || 3),
  });
  const minReserveCents = model
    ? Math.round((Number(model.minCents) || 150) * (Number(tier?.multiplier) || 1))
    : 0;
  const requiredCents = quote ? quote.reservedCents : minReserveCents;
  const shortfallDollars = (!state.isHouse && state.stripeConfigured && requiredCents > 0 && state.creditCents < requiredCents)
    ? computeShortfallDollars(requiredCents, state.creditCents, state.minTopupCents, state.maxTopupCents)
    : 0;

  if (submitBtn && topupRunBtn) {
    submitBtn.hidden = shortfallDollars > 0;
    topupRunBtn.hidden = shortfallDollars <= 0;
    if (shortfallDollars > 0) {
      topupRunBtn.textContent = `Top up $${shortfallDollars} to run`;
      topupRunBtn.dataset.dollars = String(shortfallDollars);
    } else {
      topupRunBtn.dataset.dollars = "";
    }
  }

  if (!quote) {
    quoteEl.hidden = true;
    return;
  }
  quoteEl.hidden = false;
  const short = !state.isHouse && state.creditCents < quote.reservedCents;
  quoteEl.classList.toggle("shortfall", short);
  if (state.isHouse) {
    quoteEl.textContent = `Est. ~${formatTokens(quote.estimatedTokens)} · Retail value ${formatUsd(quote.reservedCents)} (House billing)`;
  } else if (short) {
    quoteEl.textContent = `Est. ~${formatTokens(quote.estimatedTokens)} · Reserve ${formatUsd(quote.reservedCents)} · Short ${formatUsd(quote.reservedCents - state.creditCents)}`;
  } else {
    quoteEl.textContent = `Est. ~${formatTokens(quote.estimatedTokens)} · Reserve ${formatUsd(quote.reservedCents)} (${formatUsd(quote.rateCentsPerM)}/1M tok) · Unused refunded on settle`;
  }
}

function syncModelOptions() {
  const modelSel = $("train-model");
  const quantSel = $("train-quant");
  const tierSel = $("train-tier");
  const zoneSel = $("train-zone");
  const parentSel = $("train-parent");
  const hintEl = $("train-model-hint");
  if (!modelSel || !quantSel) return;

  if (!modelSel.options.length && state.models.length) {
    for (const m of state.models) {
      const opt = el("option", "", m.name);
      opt.value = m.id;
      modelSel.append(opt);
    }
  }
  const chosen = state.models.find((m) => m.id === modelSel.value) || state.models[0];
  if (chosen) {
    const prevQuant = quantSel.value;
    quantSel.replaceChildren();
    for (const q of chosen.allowedQuants || [chosen.defaultQuant]) {
      const opt = el("option", "", q);
      opt.value = q;
      quantSel.append(opt);
    }
    if ((chosen.allowedQuants || []).includes(prevQuant)) quantSel.value = prevQuant;
    if (hintEl) {
      hintEl.textContent = `${chosen.summary} ${formatUsd(chosen.rateCentsPerM)}/1M tok (min ${formatUsd(chosen.minCents)} Spot).`;
    }
  }
  if (tierSel && !tierSel.options.length && state.gpuTiers.length) {
    for (const t of state.gpuTiers) {
      const opt = el("option", "", t.label);
      opt.value = t.id;
      tierSel.append(opt);
    }
  }
  if (zoneSel && !zoneSel.options.length && state.allowedZones.length) {
    for (const z of state.allowedZones) {
      const opt = el("option", "", z);
      opt.value = z;
      zoneSel.append(opt);
    }
    if (state.gcpZone && state.allowedZones.includes(state.gcpZone)) {
      zoneSel.value = state.gcpZone;
    }
  }
  if (parentSel && chosen) {
    const prev = parentSel.value;
    parentSel.replaceChildren();
    const baseOpt = el("option", "", "Base model (fresh LoRA)");
    baseOpt.value = "";
    parentSel.append(baseOpt);
    const compatible = state.runs.filter((r) => r.hasCheckpoint && r.targetModel === chosen.id);
    for (const r of compatible) {
      const opt = el("option", "", `${r.label || r.id} (${formatTime(r.createdAt)})`);
      opt.value = r.id;
      parentSel.append(opt);
    }
    if (compatible.some((r) => r.id === prev)) parentSel.value = prev;
  }
  updateQuotePreview();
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
        $("key-error").textContent = err.message;
      }
    };
    row.append(info, rev);
    list.append(row);
  }
}

function renderRuns() {
  const list = $("train-runs");
  if (!list) return;
  list.replaceChildren();
  if (!state.runs.length) {
    list.append(el("p", "note", "No training runs yet."));
    return;
  }
  for (const run of state.runs) {
    const card = el("article", "run-card");
    const top = el("div", "run-head");
    const titleBox = el("div", "run-title-box");
    const title = el("strong", "run-title", run.label ? `${run.modelName} · ${run.label}` : run.modelName);
    const costLabel = run.isHouse
      ? "House"
      : run.settledAt
        ? formatUsd(run.billedCents)
        : `res. ${formatUsd(run.reservedCents)}`;
    const tokLabel = run.actualTokens > 0
      ? formatTokens(run.actualTokens)
      : run.estimatedTokens > 0
        ? `~${formatTokens(run.estimatedTokens)}`
        : "";
    const meta = el(
      "div",
      "sub",
      [
        run.quantization,
        `${run.epochs} ep`,
        run.gpuTier === "l4-spot" ? "Spot L4" : "Dedicated L4",
        tokLabel,
        costLabel,
        run.parentRunId ? `from ${run.parentRunId.slice(0, 10)}` : "",
        formatTime(run.createdAt),
      ].filter(Boolean).join(" · "),
    );
    titleBox.append(title, meta);
    const pill = el("span", `run-status status-${run.status}`, run.status.replace(/_/g, " "));
    top.append(titleBox, pill);
    card.append(top);

    if (ACTIVE_STATUSES.has(run.status) || run.progressPct > 0) {
      const bar = el("progress", "progress-track");
      bar.max = 100;
      bar.value = Math.max(2, Math.min(100, run.progressPct || 0));
      card.append(bar);
    }
    if (run.stageText) {
      card.append(el("p", "run-stage", run.gcpVmName ? `${run.stageText} (${run.gcpVmName})` : run.stageText));
    }
    const scoreLine = summarizeReport(run.report);
    if (scoreLine) card.append(el("p", "run-score", scoreLine));
    if (run.error) card.append(el("p", "error", run.error));

    if (run.hasArtifact || run.hasCheckpoint) {
      const art = el("div", "run-artifact");
      const dlRow = el("div", "run-downloads");
      if (run.hasArtifact) {
        const dl = el("a", "pill", `Download GGUF (${formatBytes(run.artifactBytes)})`);
        dl.href = `/api/training/runs/${encodeURIComponent(run.id)}/download`;
        dlRow.append(dl);
      }
      if (run.hasCheckpoint) {
        const ckpt = el("a", "for-you-btn", `LoRA checkpoint (${formatBytes(run.checkpointBytes)})`);
        ckpt.href = `/api/training/runs/${encodeURIComponent(run.id)}/checkpoint`;
        const resumeBtn = el("button", "for-you-btn", "Resume LoRA");
        resumeBtn.type = "button";
        resumeBtn.onclick = () => {
          $("train-model").value = run.targetModel;
          syncModelOptions();
          $("train-parent").value = run.id;
          $("train-form").scrollIntoView({ behavior: "smooth" });
        };
        dlRow.append(ckpt, resumeBtn);
      }
      art.append(dlRow);
      if (run.installCommand) {
        const pre = el("pre", "cmd-box");
        pre.append(el("code", "", run.installCommand));
        const copyBtn = el("button", "for-you-btn", "Copy install command");
        copyBtn.type = "button";
        copyBtn.onclick = () => {
          navigator.clipboard?.writeText(run.installCommand).then(() => {
            copyBtn.textContent = "Copied";
            setTimeout(() => { copyBtn.textContent = "Copy install command"; }, 1800);
          }, () => {});
        };
        art.append(pre, copyBtn);
      }
      card.append(art);
    }

    const actions = el("div", "run-actions");
    if (ACTIVE_STATUSES.has(run.status)) {
      const cancelBtn = el("button", "for-you-btn", "Stop VM");
      cancelBtn.type = "button";
      cancelBtn.onclick = async () => {
        cancelBtn.disabled = true;
        try {
          await fetchJson(`/api/training/runs/${encodeURIComponent(run.id)}/cancel`, { method: "POST" });
          await Promise.all([loadRuns(), loadBilling()]);
        } catch (err) {
          $("train-error").textContent = err.message;
        } finally {
          cancelBtn.disabled = false;
        }
      };
      actions.append(cancelBtn);
    }

    const delBtn = el("button", "for-you-btn", "Delete");
    delBtn.type = "button";
    delBtn.onclick = async () => {
      if (!delBtn.classList.contains("danger")) {
        delBtn.classList.add("danger");
        delBtn.textContent = "Tap again to delete";
        setTimeout(() => { delBtn.classList.remove("danger"); delBtn.textContent = "Delete"; }, 3000);
        return;
      }
      delBtn.disabled = true;
      try {
        await fetchJson(`/api/training/runs/${encodeURIComponent(run.id)}`, { method: "DELETE" });
        await Promise.all([loadRuns(), loadBilling()]);
      } catch (err) {
        $("train-error").textContent = err.message;
      }
    };
    actions.append(delBtn);

    const logDetails = el("details", "work run-log");
    const logSummary = el("summary", "", "Events");
    const logBody = el("div", "run-events");
    logDetails.append(logSummary, logBody);
    logDetails.ontoggle = async () => {
      if (!logDetails.open) return;
      logBody.textContent = "Loading…";
      try {
        const detail = await fetchJson(`/api/training/runs/${encodeURIComponent(run.id)}`);
        logBody.replaceChildren();
        const evs = detail?.run?.events || [];
        if (!evs.length) {
          logBody.append(el("p", "faint", "No events yet."));
        } else {
          for (const ev of evs) {
            const line = el("div", `event-row event-${ev.level}`);
            line.append(el("span", "sub", formatTime(ev.createdAt)), el("span", "", ev.message));
            logBody.append(line);
          }
        }
      } catch (err) {
        logBody.textContent = err.message;
      }
    };

    card.append(actions, logDetails);
    list.append(card);
  }
}

export function renderTrainView() {
  renderAccountChrome();
  const signedOut = $("train-signed-out");
  const signedIn = $("train-signed-in");
  const sub = $("train-sub");
  const authNote = $("train-auth-note");
  const billingFoot = $("train-billing-foot");
  const signInBtn = $("train-signin");
  const refreshBtn = $("train-refresh");
  if (!signedOut || !signedIn) return;

  const hashNotice = authNoticeFromHash(location.hash);
  if (state.user) {
    signedOut.hidden = true;
    signedIn.hidden = false;
    if (refreshBtn) refreshBtn.hidden = false;
    if (sub) sub.textContent = `${state.isHouse ? "House" : formatUsd(state.creditCents)} · ${state.gcpZone}`;
    renderBilling();
    syncModelOptions();
    renderKeys();
    renderRuns();
  } else {
    signedOut.hidden = false;
    signedIn.hidden = true;
    if (refreshBtn) refreshBtn.hidden = true;
    if (sub) sub.textContent = "Google Cloud L4";
    if (signInBtn) signInBtn.hidden = state.loaded && !state.authConfigured;
    if (billingFoot && state.loaded) {
      billingFoot.textContent = state.stripeConfigured
        ? "Prepaid credits from $5 ($5-$500) with a 1M token minimum per run; unused reserve is refunded on settle."
        : "Prepaid credits from $5 ($5-$500) with a 1M token minimum per run; unused reserve is refunded on settle. Card top-ups via Stripe are activating shortly.";
    }
    if (authNote) {
      authNote.textContent = hashNotice
        || (state.loaded && !state.authConfigured ? AUTH_ERRORS.unconfigured : "");
    }
  }
}

function schedulePolling() {
  clearTimeout(pollTimer);
  pollTimer = 0;
  const hasActive = state.user && state.runs.some((r) => ACTIVE_STATUSES.has(r.status));
  if (!hasActive || !isTrainHash(location.hash) || document.visibilityState !== "visible") return;
  pollTimer = setTimeout(() => {
    Promise.all([loadRuns(), loadBilling()]).catch(() => {});
  }, 10000);
}

export async function loadBilling() {
  if (!state.user) return null;
  const data = await fetchJson("/api/billing");
  state.creditCents = Number(data?.creditCents) || 0;
  state.isHouse = Boolean(data?.isHouse);
  state.stripeConfigured = Boolean(data?.stripeConfigured);
  state.minTopupCents = Number(data?.minTopupCents) || state.minTopupCents;
  state.maxTopupCents = Number(data?.maxTopupCents) || state.maxTopupCents;
  state.quickTopupDollars = Array.isArray(data?.quickTopupDollars) && data.quickTopupDollars.length
    ? data.quickTopupDollars
    : state.quickTopupDollars;
  state.ledger = Array.isArray(data?.ledger) ? data.ledger : [];
  renderTrainView();
  return data;
}

export async function loadKeys() {
  if (!state.user) return [];
  const data = await fetchJson("/api/keys");
  state.keys = Array.isArray(data?.keys) ? data.keys : [];
  renderKeys();
  return state.keys;
}

export async function loadRuns() {
  if (!state.user) return [];
  const data = await fetchJson("/api/training/runs");
  state.runs = Array.isArray(data?.runs) ? data.runs : [];
  if (typeof data?.creditCents === "number") state.creditCents = data.creditCents;
  renderTrainView();
  schedulePolling();
  return state.runs;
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
      gcpProject: me.gcpProject || "",
      gcpZone: me.gcpZone || "asia-southeast1-b",
      allowedZones: Array.isArray(me.allowedZones) ? me.allowedZones : [],
      models: Array.isArray(me.models) ? me.models : [],
      gpuTiers: Array.isArray(me.gpuTiers) ? me.gpuTiers : [],
      minTopupCents: Number(me.minTopupCents) || 500,
      maxTopupCents: Number(me.maxTopupCents) || 50000,
      quickTopupDollars: Array.isArray(me.quickTopupDollars) && me.quickTopupDollars.length
        ? me.quickTopupDollars
        : [5, 20, 50],
    };
  } catch {
    state.loaded = true;
  }
  renderTrainView();
  if (state.user) {
    const remote = await pullCloudMachines();
    if (remote && onSyncCallback) onSyncCallback(remote);
    Promise.all([loadBilling(), loadKeys(), loadRuns()]).catch(() => {});
    if (/[?&]billing=success\b/.test(location.hash)) {
      setTimeout(() => { loadBilling().catch(() => {}); }, 3000);
    }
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
      state.runs = [];
      state.ledger = [];
      state.keys = [];
      clearTimeout(pollTimer);
      renderTrainView();
      if (onStateChangeCallback) onStateChangeCallback(state);
    };
  }

  const refreshBtn = $("train-refresh");
  if (refreshBtn) {
    refreshBtn.onclick = () => Promise.all([loadBilling(), loadKeys(), loadRuns()])
      .catch((err) => { $("train-error").textContent = err.message; });
  }

  const topupInput = $("topup-amount");
  if (topupInput) {
    topupInput.oninput = () => {
      if ($("billing-error")) $("billing-error").textContent = "";
      syncTopupUi();
    };
  }

  const topupForm = $("billing-topup");
  if (topupForm) {
    topupForm.onsubmit = async (event) => {
      event.preventDefault();
      await startTopupCheckout($("topup-amount")?.value, $("topup-submit"), $("billing-error"));
    };
  }

  const topupRunBtn = $("train-topup-run");
  if (topupRunBtn) {
    topupRunBtn.onclick = async () => {
      await startTopupCheckout(topupRunBtn.dataset.dollars, topupRunBtn, $("train-error"));
    };
  }

  const modelSel = $("train-model");
  if (modelSel) modelSel.onchange = syncModelOptions;
  const tierSel = $("train-tier");
  if (tierSel) tierSel.onchange = updateQuotePreview;
  const epochsSel = $("train-epochs");
  if (epochsSel) epochsSel.onchange = updateQuotePreview;

  const shardInput = $("train-shard");
  const shardMeta = $("train-shard-meta");
  if (shardInput && shardMeta) {
    shardInput.onchange = async () => {
      const file = shardInput.files?.[0];
      if (!file) { state.lastShardBytes = 0; shardMeta.textContent = ""; updateQuotePreview(); return; }
      state.lastShardBytes = file.size;
      const text = await file.text().catch(() => "");
      const rows = text.split(/\r?\n/).filter((l) => l.trim()).length;
      shardMeta.textContent = `${file.name} · ${rows} rows · ${formatBytes(file.size)}`;
      updateQuotePreview();
    };
  }

  const keyForm = $("key-form");
  if (keyForm) {
    keyForm.onsubmit = async (event) => {
      event.preventDefault();
      $("key-error").textContent = "";
      $("key-create").disabled = true;
      try {
        const res = await fetchJson("/api/keys", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ name: ($("key-name")?.value || "").trim() || "CLI key" }),
        });
        $("key-secret-val").textContent = res.secret || "";
        $("key-secret-box").hidden = !res.secret;
        keyForm.reset();
        await loadKeys();
      } catch (err) {
        $("key-error").textContent = err.message;
      } finally {
        $("key-create").disabled = false;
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

  const form = $("train-form");
  if (form) {
    form.onsubmit = async (event) => {
      event.preventDefault();
      const errEl = $("train-error");
      const submitBtn = $("train-submit");
      if (submitBtn?.hidden) return;
      errEl.textContent = "";
      const file = $("train-shard")?.files?.[0];
      if (!file) {
        errEl.textContent = "Attach a scrubbed .jsonl training shard first.";
        return;
      }
      submitBtn.disabled = true;
      try {
        const fd = new FormData();
        fd.set("targetModel", $("train-model").value);
        fd.set("quantization", $("train-quant").value);
        fd.set("gpuTier", $("train-tier").value);
        fd.set("epochs", $("train-epochs").value);
        fd.set("gcpZone", $("train-zone").value);
        fd.set("parentRunId", $("train-parent")?.value || "");
        fd.set("label", ($("train-label")?.value || "").trim());
        fd.set("shard", file, file.name);

        await fetchJson("/api/training/runs", { method: "POST", body: fd });
        form.reset();
        state.lastShardBytes = 0;
        if (shardMeta) shardMeta.textContent = "";
        syncModelOptions();
        await Promise.all([loadBilling(), loadRuns()]);
      } catch (err) {
        errEl.textContent = err.message;
        if (err.code === "insufficient_credits" && typeof err.body?.balanceCents === "number") {
          state.creditCents = err.body.balanceCents;
          renderTrainView();
        }
      } finally {
        submitBtn.disabled = false;
      }
    };
  }

  document.addEventListener("visibilitychange", schedulePolling);
  refreshAccount();
}
