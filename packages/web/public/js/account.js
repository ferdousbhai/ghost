/**
 * Optional Google account session, cloud machine sync, and Google Cloud
 * training runs manager for SummonGhost.
 *
 * When signed out, nothing is stored on the server and Tailscale chat works
 * identically from localStorage alone.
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
  unconfigured: "Google Sign-In is not configured yet on this server. Set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET via cf workers secrets update.",
  cancelled: "Google sign-in was cancelled.",
  invalid_state: "Sign-in expired or did not match this browser. Try again.",
  token_failed: "Google did not complete sign-in. Try again.",
  profile_failed: "Could not read your Google profile. Try again.",
  unverified_email: "Your Google account email must be verified to sign in.",
};

let state = {
  loaded: false,
  user: null,
  authConfigured: false,
  gcpConfigured: false,
  canCloudTrain: false,
  gcpProject: "",
  gcpZone: "asia-southeast1-b",
  allowedZones: [],
  models: [],
  gpuTiers: [],
  runs: [],
  runsLoaded: false,
  lastCliCommand: "",
  error: "",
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

function formatBytes(bytes) {
  const n = Number(bytes) || 0;
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MiB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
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

  if (state.user) {
    signInLink.hidden = true;
    menu.hidden = false;
    avatar.textContent = initialsOf(state.user);
    emailEl.textContent = state.user.email;
  } else {
    menu.hidden = true;
    signInLink.hidden = false;
    signInLink.href = state.authConfigured ? "/auth/google?next=%2F" : "#/train";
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
      trainSub.textContent = state.runs.length
        ? `${state.runs.length} ${state.runs.length === 1 ? "run" : "runs"} · Google Cloud L4`
        : "Google Cloud L4";
    } else {
      trainSub.classList.remove("working");
      trainSub.textContent = "Google Cloud L4 · Sign in";
    }
  }
}

function syncModelOptions() {
  const modelSel = $("train-model");
  const quantSel = $("train-quant");
  const tierSel = $("train-tier");
  const zoneSel = $("train-zone");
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
      hintEl.textContent = `${chosen.summary} Est. ${chosen.estMinutes} min (${chosen.estSpotUsd} Spot / ${chosen.estStdUsd} Standard).`;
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
}

function renderRuns() {
  const list = $("train-runs");
  if (!list) return;
  list.replaceChildren();
  if (!state.runs.length) {
    list.append(el("p", "note", "No training runs yet. Upload a scrubbed .jsonl shard above to start one."));
    return;
  }
  for (const run of state.runs) {
    const card = el("article", "run-card");
    const top = el("div", "run-head");
    const titleBox = el("div", "run-title-box");
    const title = el("strong", "run-title", run.label ? `${run.modelName} · ${run.label}` : run.modelName);
    const meta = el(
      "div",
      "sub",
      [
        run.quantization,
        run.gpuTier === "l4-spot" ? "Spot L4" : "Standard L4",
        run.gcpZone,
        run.shardRows ? `${run.shardRows} rows` : "",
        formatTime(run.createdAt),
      ].filter(Boolean).join(" · "),
    );
    titleBox.append(title, meta);
    const pill = el("span", `run-status status-${run.status}`, run.status.replace(/_/g, " "));
    top.append(titleBox, pill);
    card.append(top);

    if (ACTIVE_STATUSES.has(run.status) || run.progressPct > 0) {
      const track = el("div", "progress-track");
      const bar = el("div", "progress-fill");
      bar.style.width = `${Math.max(2, Math.min(100, run.progressPct || 0))}%`;
      track.append(bar);
      card.append(track);
    }
    if (run.stageText) {
      card.append(el("p", "run-stage", run.gcpVmName ? `${run.stageText} (${run.gcpVmName})` : run.stageText));
    }
    const scoreLine = summarizeReport(run.report);
    if (scoreLine) {
      card.append(el("p", "run-score", scoreLine));
    }
    if (run.error) {
      card.append(el("p", "error", run.error));
    }

    if (run.hasArtifact) {
      const art = el("div", "run-artifact");
      const dl = el("a", "pill", `Download ${run.artifactFilename || "GGUF"} (${formatBytes(run.artifactBytes)})`);
      dl.href = `/api/training/runs/${encodeURIComponent(run.id)}/download`;
      art.append(dl);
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
          await loadRuns();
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
        await loadRuns();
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
  const signInBtn = $("train-signin");
  const refreshBtn = $("train-refresh");
  if (!signedOut || !signedIn) return;

  const hashNotice = authNoticeFromHash(location.hash);
  if (state.user) {
    signedOut.hidden = true;
    signedIn.hidden = false;
    refreshBtn.hidden = false;
    sub.textContent = state.canCloudTrain
      ? `${state.gcpProject} · ${state.gcpZone}`
      : `${state.user.email} · self-hosted GCP CLI`;
    syncModelOptions();
    const submitBtn = $("train-submit");
    if (submitBtn) {
      submitBtn.textContent = state.canCloudTrain ? "Launch on Google Cloud L4" : "Create self-hosted GCP run";
    }
    const cliBox = $("train-cli-box");
    const cliCode = $("train-cli-code");
    if (cliBox && cliCode) {
      cliBox.hidden = !state.lastCliCommand;
      cliCode.textContent = state.lastCliCommand;
    }
    renderRuns();
  } else {
    signedOut.hidden = false;
    signedIn.hidden = true;
    refreshBtn.hidden = true;
    sub.textContent = "Google Cloud L4";
    if (signInBtn) {
      signInBtn.hidden = !state.authConfigured;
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
    loadRuns().catch(() => {});
  }, 10000);
}

export async function loadRuns() {
  if (!state.user) return [];
  const data = await fetchJson("/api/training/runs");
  state.runs = Array.isArray(data?.runs) ? data.runs : [];
  state.runsLoaded = true;
  renderTrainView();
  schedulePolling();
  return state.runs;
}

export async function pullCloudMachines() {
  if (!state.user) return null;
  try {
    return await fetchJson("/api/account/machines");
  } catch {
    return null;
  }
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
      authConfigured: Boolean(me.authConfigured),
      gcpConfigured: Boolean(me.gcpConfigured),
      canCloudTrain: Boolean(me.canCloudTrain),
      gcpProject: me.gcpProject || "",
      gcpZone: me.gcpZone || "asia-southeast1-b",
      allowedZones: Array.isArray(me.allowedZones) ? me.allowedZones : [],
      models: Array.isArray(me.models) ? me.models : [],
      gpuTiers: Array.isArray(me.gpuTiers) ? me.gpuTiers : [],
    };
  } catch {
    state.loaded = true;
  }
  renderTrainView();
  if (state.user) {
    const remote = await pullCloudMachines();
    if (remote && onSyncCallback) onSyncCallback(remote);
    loadRuns().catch(() => {});
  }
  if (onStateChangeCallback) onStateChangeCallback(state);
  return state;
}

export function initAccount({ onRemoteMachines, onStateChange } = {}) {
  onSyncCallback = onRemoteMachines || null;
  onStateChangeCallback = onStateChange || null;

  const menuLink = document.querySelector("#account-menu .menu-link");
  if (menuLink) {
    menuLink.onclick = () => { $("account-menu").open = false; };
  }

  const logoutBtn = $("account-logout");
  if (logoutBtn) {
    logoutBtn.onclick = async () => {
      $("account-menu").open = false;
      try {
        await fetchJson("/auth/logout", { method: "POST" });
      } catch {}
      state.user = null;
      state.runs = [];
      state.lastCliCommand = "";
      clearTimeout(pollTimer);
      renderTrainView();
      if (onStateChangeCallback) onStateChangeCallback(state);
    };
  }

  const refreshBtn = $("train-refresh");
  if (refreshBtn) {
    refreshBtn.onclick = () => loadRuns().catch((err) => { $("train-error").textContent = err.message; });
  }

  const modelSel = $("train-model");
  if (modelSel) modelSel.onchange = syncModelOptions;

  const shardInput = $("train-shard");
  const shardMeta = $("train-shard-meta");
  if (shardInput && shardMeta) {
    shardInput.onchange = async () => {
      const file = shardInput.files?.[0];
      if (!file) { shardMeta.textContent = ""; return; }
      const text = await file.text().catch(() => "");
      const rows = text.split(/\r?\n/).filter((l) => l.trim()).length;
      shardMeta.textContent = `${file.name} · ${rows} rows · ${formatBytes(file.size)}`;
    };
  }

  const cliCopy = $("train-cli-copy");
  if (cliCopy) {
    cliCopy.onclick = () => {
      if (!state.lastCliCommand) return;
      navigator.clipboard?.writeText(state.lastCliCommand).then(() => {
        cliCopy.textContent = "Copied";
        setTimeout(() => { cliCopy.textContent = "Copy"; }, 1800);
      }, () => {});
    };
  }

  const form = $("train-form");
  if (form) {
    form.onsubmit = async (event) => {
      event.preventDefault();
      const errEl = $("train-error");
      const submitBtn = $("train-submit");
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
        fd.set("gcpZone", $("train-zone").value);
        fd.set("label", ($("train-label")?.value || "").trim());
        fd.set("mode", state.canCloudTrain ? "cloud" : "cli");
        fd.set("shard", file, file.name);

        const res = await fetchJson("/api/training/runs", { method: "POST", body: fd });
        state.lastCliCommand = res.cliCommand || "";
        form.reset();
        if (shardMeta) shardMeta.textContent = "";
        syncModelOptions();
        await loadRuns();
      } catch (err) {
        errEl.textContent = err.message;
      } finally {
        submitBtn.disabled = false;
      }
    };
  }

  document.addEventListener("visibilitychange", schedulePolling);
  refreshAccount();
}
