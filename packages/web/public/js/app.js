/**
 * SummonGhost: every machine the owner has added, each with its one ghost and
 * that ghost's one conversation, talked to straight over Tailscale, as a
 * messaging app shows its chats. The route lives in the hash, `#/<host>`, so
 * the back button walks out.
 */
import { initAccount, isAccountHash, isLegacyTrainHash, pushCloudMachines, renderAccountSheet, syncAccountHash } from "./account.js";
import { renderMarkdown } from "./markdown.js";
import {
  api, base, collectWithdrawn, createErrorCollector, createSseWatcher,
  label, makeRequestId, normalizeHost, prependWithdrawn, request, seg, shortName, tailnetOf,
} from "./net.js";
import * as push from "./push.js";
import { load, mergeMachines, save } from "./store.js";
import { activeBubbles, asking, fold, link, newestOffset, olderPage, routeHost, thread, turnEvents, when, worked } from "./thread.js";
import { stepsOf, toolCall } from "./tool-call.js";

const $ = (id) => document.getElementById(id);
const el = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
};
const svg = (name, cls = "icon") => {
  const node = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  node.setAttribute("class", cls);
  node.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", "#i-" + name);
  node.append(use);
  return node;
};

/** In-memory per-host unsent composer drafts; never persisted to localStorage. */
export function createDraftStore() {
  const map = new Map();
  return {
    save(host, value) {
      if (!host) return;
      const text = String(value ?? "");
      if (text) map.set(host, text);
      else map.delete(host);
    },
    get(host) {
      return host ? (map.get(host) || "") : "";
    },
    delete(host) {
      if (host) map.delete(host);
    },
    switchHost(fromHost, toHost, currentValue) {
      if (fromHost) this.save(fromHost, currentValue);
      return this.get(toHost);
    },
    get size() { return map.size; },
  };
}

/**
 * Tracks active touch drags and post-lift momentum flings (`settleMs` after
 * the last touch end or fling scroll) so auto-scroll never writes `scrollTop`
 * mid-drag or mid-fling.
 */
export function createScrollGesture(
  element,
  { settleMs = 150, onSettled = () => {}, setTimer = setTimeout, clearTimer = clearTimeout } = {},
) {
  let touchDown = false;
  let tailTimer = 0;
  let touched = null;

  const clearTail = () => {
    if (!tailTimer) return;
    clearTimer(tailTimer);
    tailTimer = 0;
  };
  const openTail = () => {
    clearTail();
    tailTimer = setTimer(() => {
      tailTimer = 0;
      if (!touchDown) onSettled();
    }, settleMs);
  };
  const untouch = () => {
    if (touched && touched !== element && typeof touched.removeEventListener === "function") {
      touched.removeEventListener("touchend", onTouchEnd);
      touched.removeEventListener("touchcancel", onTouchEnd);
    }
    touched = null;
  };
  function onTouchEnd(event) {
    if (!touchDown) return;
    if (event?.touches?.length > 0) return;
    untouch();
    touchDown = false;
    openTail();
  }
  function onTouchStart(event) {
    touchDown = true;
    clearTail();
    untouch();
    touched = event?.target || null;
    if (touched && touched !== element && typeof touched.addEventListener === "function") {
      touched.addEventListener("touchend", onTouchEnd, { passive: true });
      touched.addEventListener("touchcancel", onTouchEnd, { passive: true });
    }
  }
  function onScroll() {
    if (tailTimer) openTail();
  }

  element.addEventListener("touchstart", onTouchStart, { passive: true });
  element.addEventListener("touchend", onTouchEnd, { passive: true });
  element.addEventListener("touchcancel", onTouchEnd, { passive: true });
  element.addEventListener("scroll", onScroll, { passive: true });

  return {
    get active() { return touchDown || tailTimer !== 0; },
    get touchDown() { return touchDown; },
    cancel() {
      untouch();
      touchDown = false;
      clearTail();
    },
    dispose() {
      untouch();
      touchDown = false;
      clearTail();
      element.removeEventListener("touchstart", onTouchStart);
      element.removeEventListener("touchend", onTouchEnd);
      element.removeEventListener("touchcancel", onTouchEnd);
      element.removeEventListener("scroll", onScroll);
    },
  };
}

/** Wires the floating jump-to-bottom button so tapping it does not dismiss a phone keyboard. */
export function wireJumpButton(button, onJump) {
  const onPointerDown = (event) => { event.preventDefault(); };
  const onClick = () => onJump();
  button.addEventListener("pointerdown", onPointerDown);
  button.addEventListener("click", onClick);
  return () => {
    button.removeEventListener("pointerdown", onPointerDown);
    button.removeEventListener("click", onClick);
  };
}

/** Wires a quiet per-bubble Copy button that copies raw Markdown and shows brief `Copied` feedback. */
export function wireCopyButton(
  button,
  getText,
  { clipboard = typeof navigator !== "undefined" ? navigator.clipboard : null, setTimer = setTimeout, clearTimer = clearTimeout, resetMs = 1800 } = {},
) {
  let timer = 0;
  const onClick = () => {
    const raw = String(getText() || "");
    if (!raw || typeof clipboard?.writeText !== "function") return;
    Promise.resolve(clipboard.writeText(raw)).then(() => {
      button.textContent = "Copied";
      button.dataset.copied = "";
      if (timer) clearTimer(timer);
      timer = setTimer(() => {
        button.textContent = "Copy";
        delete button.dataset.copied;
        timer = 0;
      }, resetMs);
    }, () => {});
  };
  button.addEventListener("click", onClick);
  return () => {
    if (timer) { clearTimer(timer); timer = 0; }
    button.removeEventListener("click", onClick);
  };
}

/** Matches `#for-you` or `#/for-you` deep links from immediate Web Push alerts. */
export function isForYouHash(hash) {
  return /^#\/?for-you(?:[/?]|$)/.test(String(hash || ""));
}

/** Sorts `immediate === true` For you items to the top while preserving relative priority order. */
export function sortForYouItems(items) {
  if (!Array.isArray(items)) return [];
  return [...items].sort((a, b) => Number(b?.immediate === true) - Number(a?.immediate === true));
}

/** Short label for the active model/account pill in the chat header. */
export function formatModelBadge(about) {
  const model = about?.model;
  if (!model || typeof model !== "object" || !model.name) return "";
  const short = String(model.name).split("/").pop() || "";
  if (!short) return "";
  const auth = String(model.auth || "");
  const rawAcct = typeof model.account === "string" ? model.account.trim() : "";
  const matched = rawAcct && Array.isArray(about?.accounts)
    ? about.accounts.find((a) => a?.id === rawAcct && (!auth || a.auth === auth))
    : null;
  const acct = (typeof matched?.label === "string" && matched.label.trim()) || rawAcct;
  if (auth === "api") {
    return acct && acct.toLowerCase() !== short.toLowerCase() ? `${short} · ${acct} · API` : `${short} · API`;
  }
  if (auth === "sub" && rawAcct && rawAcct.toLowerCase() !== "main") {
    return `${short} · ${acct}`;
  }
  return short;
}

const PROVIDER_DISPLAY = {
  agy: "Gemini",
  claude: "Claude",
  codex: "Codex",
  anthropic: "Anthropic",
  openai: "OpenAI",
  gemini: "Gemini",
  openrouter: "OpenRouter",
  deepseek: "DeepSeek",
  fireworks: "Fireworks",
};
const providerLabel = (p) => PROVIDER_DISPLAY[String(p || "").toLowerCase()] || String(p || "");

const hasAppDom = Boolean($("home") && $("chat") && $("log"));

// ── Machines ────────────────────────────────────────────────────────────────

const saved = load();
/**
 * Each: `{ host, role, ghost, seen }` as saved, plus, for this visit only,
 * `status`, `error`, `conv` (its conversation as `GET /api/conversation` gives
 * it) and `last` (its last message's words).
 */
const machines = saved.machines.map((m) => ({ ...m, status: "unknown", error: null, conv: null, last: "" }));
const forgotten = new Set(saved.forgotten);
let localUpdatedAt = saved.updatedAt || 0;
let storageWorks = true;

const machineOf = (host) => machines.find((m) => m.host === host);
function persist(syncRemote = true) {
  localUpdatedAt = Date.now();
  storageWorks = save(machines, [...forgotten], localUpdatedAt);
  if (syncRemote) pushCloudMachines(machines, forgotten);
  renderBanner();
}

function applyRemoteMachines(remote) {
  const merged = mergeMachines(
    { machines, forgotten: [...forgotten], updatedAt: localUpdatedAt },
    remote,
  );
  const nextHosts = new Set(merged.machines.map((m) => m.host));
  for (let i = machines.length - 1; i >= 0; i--) {
    if (!nextHosts.has(machines[i].host)) machines.splice(i, 1);
  }
  const added = [];
  for (const rm of merged.machines) {
    const existing = machineOf(rm.host);
    if (existing) {
      if (rm.seen > existing.seen) {
        existing.seen = rm.seen;
        if (rm.role) existing.role = rm.role;
        if (rm.ghost) existing.ghost = rm.ghost;
      }
    } else {
      const m = { ...rm, status: "unknown", error: null, conv: null, last: "" };
      machines.push(m);
      added.push(m);
    }
  }
  forgotten.clear();
  for (const h of merged.forgotten) forgotten.add(h);
  localUpdatedAt = merged.updatedAt || Date.now();
  storageWorks = save(machines, [...forgotten], localUpdatedAt);
  const remoteHosts = new Set((remote?.machines || []).map((m) => m.host));
  const remoteForgotten = new Set(Array.isArray(remote?.forgotten) ? remote.forgotten : []);
  const changed = machines.length !== remoteHosts.size
    || machines.some((m) => !remoteHosts.has(m.host))
    || forgotten.size !== remoteForgotten.size
    || [...forgotten].some((h) => !remoteForgotten.has(h));
  if (changed) {
    pushCloudMachines(machines, forgotten);
  }
  renderHome();
  for (const m of added) refreshMachine(m);
}

function addMachine(host, fields = {}) {
  forgotten.delete(host);
  let m = machineOf(host);
  if (!m) {
    m = { host, role: null, ghost: null, seen: 0, status: "unknown", error: null, conv: null, last: "", ...fields };
    machines.push(m);
  }
  persist();
  return m;
}

function forgetMachine(host) {
  drafts.delete(host);
  if (chatHost === host) {
    chatHost = null;
    if (prompt) prompt.value = "";
  }
  const at = machines.findIndex((m) => m.host === host);
  if (at >= 0) machines.splice(at, 1);
  forgotten.add(host);
  persist();
  if (route === host) {
    location.hash = link();
    applyRoute();
    return;
  }
  renderHome();
}

const refreshing = new Map();
/** Asks one machine who we are and what its ghost is called; an owner also hears of the owner's other machines. */
function refreshMachine(m) {
  if (refreshing.has(m.host)) return refreshing.get(m.host);
  const run = (async () => {
    m.status = "checking";
    renderHome();
    try {
      const [whoRes, aboutRes] = await Promise.allSettled([
        api(m.host, "/remote/whoami"),
        api(m.host, "/ghost", { diagnose: false }),
      ]);
      if (whoRes.status === "rejected") throw whoRes.reason;
      if (aboutRes.status === "rejected") throw aboutRes.reason;
      const who = whoRes.value, about = aboutRes.value;
      m.role = who.role;
      // A machine has one ghost, its owner's: it has no name beside the machine's.
      m.ghost = typeof about.machine === "string" ? "ghost" : null;
      // Keep the latest in-memory ghost snapshot (model, runtimes, accounts) for the header switcher.
      m.about = about;
      // A cloud model answers there: what is typed then leaves that machine, and the composer says so.
      m.cloud = about.model?.where === "cloud";
      m.seen = Date.now();
      m.status = "online";
      m.error = null;
      persist();
      // The open chat reads its own conversation, and its row with it.
      if (m.host === route) loadConversation().catch(show);
      else await readSummary(m).catch(() => {});
      if (m.role === "owner") discover(m).catch(() => {});
      // A machine reached as owner hears of this device, when alerts are on here.
      if (m.role === "owner") push.sync(m.host).catch(() => {});
      if (wantOpenForYou && !route && m.role === "owner") {
        history.replaceState(null, "", "/" + link(m.host));
        applyRoute();
      }
    } catch (error) {
      m.status = error.kind === "unreachable" ? "offline" : "error";
      m.error = error;
    } finally {
      refreshing.delete(m.host);
      renderHome();
      if (m.host === route) {
        applyRole();
        drawMeta();
      }
    }
  })();
  refreshing.set(m.host, run);
  return run;
}

/** The owner's other tailnet machines, as one machine lists them; each that answers as Ghost joins the list. */
async function discover(m) {
  let listed;
  try {
    listed = (await api(m.host, "/remote/machines")).machines;
  } catch {
    return; // A machine whose tailnet cannot be asked still works alone.
  }
  if (!Array.isArray(listed)) return;
  const expectedTailnet = tailnetOf(m.host);
  await Promise.all(listed.map(async (entry) => {
    const host = normalizeHost(entry?.hostname, expectedTailnet);
    if (!host || tailnetOf(host) !== expectedTailnet || machineOf(host) || forgotten.has(host) || entry.online === false) return;
    try {
      const signal = typeof AbortSignal?.timeout === "function" ? AbortSignal.timeout(4000) : undefined;
      const who = await api(host, "/remote/whoami", { signal, diagnose: false });
      if (who.role !== "owner") return;
    } catch {
      return; // No Ghost there, or not reachable: not a machine to list.
    }
    if (!machineOf(host) && !forgotten.has(host)) refreshMachine(addMachine(host));
  }));
}

const refreshAll = () => Promise.all(machines.map(refreshMachine));

/** Plain-text preview of a bubble's first non-empty line, without building DOM. */
function plainPreview(markdown) {
  for (const raw of String(markdown || "").split("\n")) {
    const line = raw.trim();
    if (!line || /^(`{3,}|~{3,}|([-*_])(\s*\1){2,})$/.test(line)) continue;
    const text = line
      .replace(/^#{1,6}\s+/, "")
      .replace(/^>\s?/, "")
      .replace(/^([-*+]|\d+[.)])\s+/, "")
      .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
      .replace(/[*_`~]/g, "")
      .replace(/\s*\|\s*/g, " ")
      .trim();
    if (text) return text;
  }
  return "";
}

/** What a ghost bubble says in one line: its words, else why it failed, else what it did. */
function lastWords(item) {
  if (!item) return "";
  if (item.kind === "owner") return "You: " + (item.text.split("\n")[0] || "Photo");
  if (item.kind === "inbox") return item.text.includes("<for-you>") ? "For you" : "Arrived while you were away";
  const said = plainPreview(item.text);
  return (said || (item.error ? "Failed: " + item.error : worked(item.steps))).slice(0, 200);
}

/** A machine's row, for a chat that is not open: its conversation's summary and its last message. */
async function readSummary(m) {
  m.conv = await api(m.host, "/conversation");
  if (typeof m.conv.preview === "string" && m.conv.preview) {
    m.last = m.conv.preview;
    return;
  }
  const count = m.conv.messageCount;
  const tail = count ? (await api(m.host, "/conversation/transcript?limit=1&offset=" + (count - 1))).messages : [];
  m.last = lastWords(thread(tail).at(-1));
}

// ── Home: the machines, as a messaging app lists its chats ──────────────────

function renderBanner() {
  const reached = machines.filter((m) => m.status !== "unknown" && m.status !== "checking");
  let text = "";
  if (reached.length && reached.length === machines.length && machines.every((m) => m.error?.kind === "unreachable")) {
    text = "Can't reach any of your machines. Is Tailscale connected on this device?";
  } else if (!storageWorks && machines.length) {
    text = "This browser isn't keeping site data, so this machine list will be forgotten when you close it.";
  }
  $("banner").textContent = text;
}

function ago(time) {
  if (!time) return "never seen";
  const minutes = Math.round((Date.now() - time) / 60000);
  if (minutes < 1) return "seen just now";
  if (minutes < 60) return `seen ${minutes}m ago`;
  if (minutes < 48 * 60) return `seen ${Math.round(minutes / 60)}h ago`;
  return `seen ${Math.round(minutes / 1440)}d ago`;
}

/** A machine's row: its ghost, the last message and when, and whether there is something unread. */
function machineRow(m) {
  const c = m.status === "online" || m.status === "checking" ? m.conv : null;
  const row = el(m.ghost ? "a" : "div", "chat-row" + (m.status === "offline" || m.status === "error" ? " stale" : c?.unread ? " unread" : ""));
  if (m.ghost) {
    row.href = link(m.host);
    if (route === m.host) row.setAttribute("aria-current", "page");
  }
  const avatar = el("span", "avatar");
  avatar.append(svg("ghost", "glyph"), el("span", "dot " + (m.status === "unknown" ? "" : m.status)));
  const top = el("span", "row-top"), bottom = el("span", "row-bottom");
  const name = el("span", "row-name", label(m.host));
  name.title = m.host;
  top.append(name, el("span", "row-time", when(c?.updatedAt)));
  const state = {
    online: "",
    checking: c ? "" : "checking…",
    offline: "offline · " + ago(m.seen),
    error: m.error?.kind === "outdated" ? "update Ghost" : m.error?.kind === "not-owner" ? "not yours" : "error",
    unknown: "",
  }[m.status];
  const workingLabel = c?.runningCount > 1 ? `${c.runningCount} working…` : "working…";
  bottom.append(el("span", "row-last" + (c?.running ? " working" : ""), state || (c?.running ? workingLabel : m.last || (c ? "No messages yet" : ""))));
  if (c?.question) bottom.append(el("span", "tag", "asks"));
  if (c?.unread) {
    const badge = el("span", "badge");
    badge.setAttribute("role", "img");
    badge.setAttribute("aria-label", "Unread");
    bottom.append(badge);
  }
  const text = el("span", "row-text");
  text.append(top, bottom);
  row.append(avatar, text);
  return row;
}

function renderHome() {
  renderBanner();
  const empty = !machines.length;
  $("first-run").hidden = !empty;
  $("add-toggle").hidden = empty;
  if (empty) $("add-form").hidden = false;
  renderAlerts().catch(() => {});
  const list = $("machines");
  // A refresh redraws the rows; a menu the owner has open stays open.
  const menu = list.querySelector("details[open]")?.dataset.host;
  list.replaceChildren();
  for (const m of machines) {
    const card = el("article", "machine");
    const tools = el("details", "tools");
    tools.dataset.host = m.host;
    tools.open = menu === m.host;
    const summary = el("summary", "", "⋯");
    summary.setAttribute("aria-label", "Menu for " + label(m.host));
    const forget = el("button", "", "Remove");
    forget.type = "button";
    forget.onclick = () => {
      if (forget.classList.contains("danger")) return forgetMachine(m.host);
      forget.classList.add("danger");
      forget.textContent = "Tap again to remove";
      setTimeout(() => { forget.classList.remove("danger"); forget.textContent = "Remove"; }, 3000);
    };
    const box = el("div");
    box.append(forget);
    tools.append(summary, box);
    card.append(machineRow(m), tools);
    if (m.error) card.append(el("p", "machine-error", m.error.message));
    list.append(card);
  }
}

/** Alerts on this device: one switch for all the owner's machines. */
const ownedHosts = () => machines.filter((m) => m.role === "owner" && m.status === "online").map((m) => m.host);
let alertsNote = "";
async function renderAlerts(note) {
  if (note !== undefined) alertsNote = note;
  const state = await push.state();
  const owned = machines.some((m) => m.role === "owner");
  $("alerts").hidden = !owned || (state === "unsupported" && !push.needsHomeScreen());
  $("alerts-toggle").hidden = state === "unsupported" || state === "blocked";
  $("alerts-toggle").textContent = state === "on" ? "Alerts on this device: on" : "Alert this device when a ghost finishes";
  $("alerts-toggle").dataset.state = state;
  $("alerts-note").textContent = alertsNote
    || (state === "blocked" ? "This browser is blocking alerts from summonghost.com. Allow notifications in its site settings."
      : state === "unsupported" ? "For alerts on an iPhone, add SummonGhost to the Home Screen and open it from there." : "");
}
if (hasAppDom) {
  $("alerts-toggle").onclick = async () => {
    const button = $("alerts-toggle");
    button.disabled = true;
    try {
      if (button.dataset.state === "on") {
        await push.disable(ownedHosts());
        await renderAlerts("Alerts are off for this device.");
      } else {
        const { taken, test } = await push.enable(ownedHosts());
        await renderAlerts(!taken.length ? "No machine took it. Update Ghost on your machines, then try again."
          : test?.delivered ? `On. ${shortName(taken[0])} just sent a test alert.`
          : `On, but the test alert from ${shortName(taken[0])} was not delivered${test?.reason ? ": " + test.reason : "."}`);
      }
    } catch (error) {
      await renderAlerts(error.message);
    } finally {
      button.disabled = false;
    }
  };

  $("add-toggle").onclick = () => {
    const form = $("add-form");
    form.hidden = !form.hidden && machines.length > 0;
    if (!form.hidden) $("add-host").focus();
  };
  $("add-form").onsubmit = (event) => {
    event.preventDefault();
    const typed = $("add-host").value;
    const host = normalizeHost(typed, machines[0] ? tailnetOf(machines[0].host) : "");
    if (!host) {
      $("add-error").textContent = typed.includes(".")
        ? "That isn't a Tailscale name. It ends in .ts.net, like laptop.tail1234.ts.net."
        : "Type the full name, like laptop.tail1234.ts.net. ghost status prints it.";
      return;
    }
    $("add-error").textContent = "";
    $("add-host").value = "";
    if (machines.length) $("add-form").hidden = true;
    const added = addMachine(host);
    refreshMachine(added);
    applyRoute();
  };
}

// ── Route ───────────────────────────────────────────────────────────────────

/** The machine whose chat is open; null on the machine list. */
let route = null;
/** A machine a link named that this browser does not list. */
let stray = null;
/** Pending `/#for-you` deep link from an immediate notification tap. */
let wantOpenForYou = false;

function pickForYouHost() {
  if (route && machineOf(route)) return route;
  return (
    machines.find((m) => m.role === "owner" && m.status === "online")?.host
    || machines.find((m) => m.role === "owner")?.host
    || machines.find((m) => m.ghost)?.host
    || machines[0]?.host
    || null
  );
}

function applyRoute() {
  if (isForYouHash(location.hash)) {
    stray = null;
    wantOpenForYou = true;
    const target = pickForYouHost();
    if (target) {
      history.replaceState(null, "", "/" + link(target));
    } else {
      document.body.dataset.view = "home";
      $("placeholder-text").textContent = machines.length ? "Pick a machine." : "Add a machine to begin.";
      renderHome();
      renderAccountSheet();
      return;
    }
  }
  if (syncAccountHash()) {
    stray = null;
    document.body.dataset.view = route ? "chat" : "home";
    $("placeholder-text").textContent = machines.length ? "Pick a machine." : "Add a machine to begin.";
    renderHome();
    renderAccountSheet();
    return;
  }
  const asked = routeHost(location.hash);
  const next = machineOf(asked) ? asked : null;
  const changed = next !== route;
  route = next;
  document.body.dataset.view = route ? "chat" : "home";
  $("placeholder-text").textContent = machines.length ? "Pick a machine." : "Add a machine to begin.";
  // A link to a machine this browser does not list stays in the address bar, and says so.
  if (asked && !next) {
    stray = asked;
    $("add-form").hidden = false;
    $("add-host").value = normalizeHost(asked) || "";
    $("add-error").textContent = `${asked} isn't one of your machines here. Add it to open its chat.`;
  } else if (stray) {
    stray = null;
    $("add-form").hidden = machines.length > 0;
    $("add-host").value = "";
    $("add-error").textContent = "";
  }
  renderHome();
  renderAccountSheet();
  if (!changed) {
    if (wantOpenForYou && route) {
      wantOpenForYou = false;
      $("for-you").open = true;
      if (owner()) loadForYou(route, null, false);
    }
    return;
  }
  openChat();
  // Back at the list: each chat's last word may have changed since it was drawn.
  if (!route) refreshAll();
}
if (hasAppDom) {
  window.addEventListener("hashchange", () => {
    const added = takeAddLink();
    applyRoute();
    if (added) refreshAll();
  });
}

// ── A machine's chat ────────────────────────────────────────────────────────

const log = $("log"), prompt = $("prompt"), earlier = $("earlier"), liveSteps = $("live-steps"), typing = $("typing"), jumpBottom = $("jump-bottom");
const drafts = createDraftStore();
let chatHost = null;
let events = null;
/** The transcript read so far: the messages from `offset` (counted from the oldest) to the newest. */
let page = { loaded: false, offset: 0, messages: [], updatedAt: null };
let lastForYouHost = null, lastForYouAt = 0;
/** The bubbles on screen, by key, so a redraw keeps an open fold and a scrolled output as they were. */
const nodes = new Map();
let readThrough = null, marking = false;
/**
 * The turn this page is streaming: `{ host, shown, messages, now, quiet }`.
 * `shown` while its bubbles are on screen; `messages` its events folded as the
 * transcript will hold them; `now` the call running, `{ text, since }`;
 * `quiet` while the ghost is writing its reply, when nothing need say it is busy.
 */
let turn = null, liveTurnSeq = 0;
let pending = [];

const errorCollector = createErrorCollector({
  canSend: () => Boolean(route && machineOf(route)?.role === "owner"),
  send: (payload) => {
    const host = route;
    if (!host) return;
    return fetch(base(host) + "/api/client-errors", {
      method: "POST",
      cache: "no-store",
      credentials: "omit",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload),
    }).catch(() => {});
  },
});

const owner = () => machineOf(route)?.role === "owner";
const conv = () => machineOf(route)?.conv;
/** The open machine's ghost, by name. */
// The ghost has no name: it is the ghost on the machine the conversation is with.
const machineName = () => { const machine = machineOf(route); return machine ? label(machine.host) : "Ghost"; };
/** Selected thread filter on multi-thread conversations (`null` = All, `"new"` = fresh aside, or lane id). */
let selectedLane = null;

function truncateThreadLabel(raw) {
  const clean = String(raw || "").trim().replace(/\s+/g, " ");
  return clean.length > 24 ? clean.slice(0, 24).trimEnd() + "…" : clean;
}

/** Ordered list of active and open parallel threads from `GET /api/conversation`. */
export function openThreadsOf(c, currentLane = null) {
  if (!c || typeof c !== "object") return [];
  const active = Array.isArray(c.activeLanes) ? c.activeLanes : [];
  const unread = Array.isArray(c.unreadLanes) ? c.unreadLanes : [];
  const open = Array.isArray(c.openLanes) ? c.openLanes : [];
  const order = [];
  const push = (id) => { if (id && !order.includes(id)) order.push(id); };
  for (const r of active) if (r?.question) push(r.lane);
  for (const u of unread) push(u?.lane);
  for (const r of active) push(r?.lane);
  for (const o of open) push(o?.lane);
  if (currentLane && currentLane !== "new") push(currentLane);
  return order.map((lane) => {
    const r = active.find((x) => x?.lane === lane);
    const u = unread.find((x) => x?.lane === lane);
    const o = open.find((x) => x?.lane === lane);
    const isRunning = !!r;
    const asking = !!r?.question;
    const isUrgent = asking || (!isRunning && !!(u || o?.unread || o?.failed));
    const title = r?.asked || o?.title || u?.title || lane;
    return {
      lane,
      label: truncateThreadLabel(title),
      working: isRunning && !asking,
      urgent: isUrgent,
    };
  });
}

const focusedLaneId = () => (selectedLane && selectedLane !== "new" ? selectedLane : null);
const turnHere = () => !!turn && turn.host === route;
/** This page's turn is here and its bubbles are on screen. */
const liveHere = () => turnHere() && turn.shown && (!focusedLaneId() || !turn.lane || turn.lane === focusedLaneId());
const runningHere = () => {
  const focus = focusedLaneId();
  if (!focus) return turnHere() || !!conv()?.running;
  if (turnHere() && (!turn.lane || turn.lane === focus)) return true;
  const active = conv()?.activeLanes;
  return Array.isArray(active) ? active.some((a) => a?.lane === focus) : false;
};
/** The ghost's live mid-turn question, while it waits for the owner's answer. */
const openQuestion = () => {
  if (!owner()) return null;
  const focus = focusedLaneId();
  if (!focus) return (turnHere() ? turn.question : conv()?.question) || null;
  if (turnHere() && turn.lane === focus && turn.question) return turn.question;
  const active = conv()?.activeLanes;
  return (Array.isArray(active) && active.find((a) => a?.lane === focus)?.question) || null;
};
/** Draft selections/inputs for the active question, keyed by question.id so redraws never reset taps. */
let questionDraft = { id: null, selections: new Map(), others: new Map(), submitting: false };
/** The reader is at the newest message, so the thread follows what arrives; scrolled up, it stays put. */
let following = true;
let pendingBottom = false;
const atBottom = () => !log || log.scrollHeight - log.scrollTop - log.clientHeight < 80;
function updateJumpButton() {
  if (!jumpBottom) return;
  const visible = Boolean(route) && !following && !atBottom();
  jumpBottom.hidden = !visible;
  if (!visible && document.activeElement === jumpBottom) log?.focus({ preventScroll: true });
}
const scrollGesture = log
  ? createScrollGesture(log, {
    onSettled: () => {
      if (pendingBottom && following) {
        pendingBottom = false;
        log.scrollTop = log.scrollHeight;
      }
      updateJumpButton();
    },
  })
  : null;
const toBottom = ({ force = false } = {}) => {
  if (!log) return;
  if (force) {
    scrollGesture?.cancel();
    pendingBottom = false;
    following = true;
    log.scrollTop = log.scrollHeight;
    updateJumpButton();
    return;
  }
  if (scrollGesture?.active) {
    pendingBottom = true;
    return;
  }
  pendingBottom = false;
  log.scrollTop = log.scrollHeight;
};
if (hasAppDom) {
  if (jumpBottom) wireJumpButton(jumpBottom, () => toBottom({ force: true }));
  // A fold opened at the bottom pushes the newest message down: the reader is where they chose to look.
  log.addEventListener("toggle", () => { following = atBottom(); updateJumpButton(); }, true);
  // The ghost's question, the queue, a growing composer and a phone's keyboard take height from the thread;
  // a scrollbar appearing only narrows it, and moves no one.
  let height = log.clientHeight;
  new ResizeObserver(() => {
    if (following && log.clientHeight !== height) toBottom();
    height = log.clientHeight;
    updateJumpButton();
  }).observe(log);
}

function show(error) {
  $("status").textContent = error?.message || String(error || "");
}

function setConnStatus(state) {
  const pill = $("conn-status");
  if (!pill) return;
  const text = state === "offline" ? "Offline" : state === "reconnecting" ? "Reconnecting…" : "";
  if (pill.textContent !== text) pill.textContent = text;
  if (state) pill.dataset.state = state;
  else delete pill.dataset.state;
}

let routeGen = 0, readAbort = null;

function openChat() {
  const nextDraft = drafts.switchHost(chatHost, route, prompt ? prompt.value : "");
  chatHost = route;
  if (prompt) prompt.value = nextDraft;
  routeGen++;
  readAbort?.abort();
  readAbort = null;
  reading = null;
  readAgain = false;
  cancelScheduledDraw();
  events?.close();
  events = null;
  setConnStatus("");
  scrollGesture?.cancel();
  pendingBottom = false;
  // A turn left behind runs on; back here, the transcript shows it.
  if (turn) turn.shown = false;
  page = { loaded: false, offset: 0, messages: [], updatedAt: null };
  lastForYouHost = null;
  lastForYouAt = 0;
  readThrough = null;
  unreadable = false;
  for (const node of nodes.values()) node.disposeCopy?.();
  nodes.clear();
  following = true;
  log.replaceChildren(earlier, liveSteps, typing);
  earlier.hidden = true;
  liveSteps.hidden = true;
  liveSteps.replaceChildren();
  questionDraft = { id: null, selections: new Map(), others: new Map(), submitting: false };
  selectedLane = null;
  if ($("lanes")) {
    $("lanes").hidden = true;
    $("lanes").dataset.sig = "";
    $("lanes").replaceChildren();
  }
  show("");
  clearTray();
  $("chat-tools").open = false;
  clearDismissToast();
  $("for-you").hidden = true;
  $("for-you").open = false;
  $("for-you").dataset.sig = "";
  $("for-you").dataset.host = "";
  $("for-you-list").replaceChildren();
  $("question").hidden = true;
  $("question-options").dataset.sig = "";
  $("queue").hidden = true;
  $("queue").dataset.sig = "";
  drawTyping();
  updateJumpButton();
  if (!route) {
    if (prompt) { prompt.style.height = "auto"; refresh(); }
    document.title = "SummonGhost";
    return;
  }
  applyRole();
  drawMeta();
  grow();
  watch();
  errorCollector.poke();
  // A machine still being asked who we are reads its conversation when it answers.
  if (machineOf(route)?.status !== "checking") loadConversation().catch(show);
}

/** Invalidations from the open machine: rev-deduplicated with keepalive watchdog and reconnect status. */
function watch() {
  events?.close();
  events = createSseWatcher({
    url: base(route) + "/api/events",
    isLoaded: () => page.loaded,
    onReload: () => loadConversation().catch((error) => {
      show(error);
      throw error;
    }),
    onForYouImmediate: () => {
      if (route && owner()) {
        $("for-you").open = true;
        loadForYou(route, null, false);
      }
    },
    onStatus: setConnStatus,
  });
}

/** What the caller may do here, once the machine has said who they are. */
function applyRole() {
  const m = machineOf(route);
  if (!m) return;
  $("composer").hidden = m.role !== "owner";
  $("readonly").hidden = m.role === "owner";
  $("readonly").textContent = m.role ? "" : "Checking who you are…";
  if (m.role === "owner") {
    grow();
    errorCollector.poke();
  }
}

let reading = null, readAgain = false, unreadable = false;
/**
 * Reads the open machine's conversation again, one read at a time: a change
 * during a read is read after it. A read that works takes back what a failed
 * one said, and no other message.
 */
function loadConversation() {
  const gen = routeGen;
  if (reading) {
    readAgain = true;
    return reading;
  }
  const controller = new AbortController();
  readAbort = controller;
  const run = (async () => {
    try {
      do {
        readAgain = false;
        await readConversation(controller.signal);
      } while (readAgain && gen === routeGen);
    } catch (error) {
      if (gen !== routeGen || controller.signal.aborted) return;
      unreadable = true;
      throw error;
    }
    if (gen === routeGen) {
      if (unreadable) show("");
      unreadable = false;
    }
  })().finally(() => {
    if (reading === run) reading = null;
    if (readAbort === controller) readAbort = null;
  });
  reading = run;
  return run;
}

/** The messages from `from` to the newest. Started over, or grown past one response, since `from` was chosen: the newest page. */
async function readTranscript(host, from, signal) {
  const t = await api(host, "/conversation/transcript?limit=2000&offset=" + from, { signal });
  if (from + t.messages.length === t.total) return { ...t, offset: from };
  const offset = newestOffset(t.total);
  return { ...(await api(host, "/conversation/transcript?limit=2000&offset=" + offset, { signal })), offset };
}

async function readConversation(signal) {
  const host = route, m = machineOf(host);
  if (!host || !m) return;
  const c = await api(host, "/conversation", { signal });
  if (route !== host || !machineOf(host)) return;
  m.conv = c;
  // The stream is drawing this page's turn; the transcript is read when it ends.
  if (!liveHere()) {
    const loadedEnd = page.offset + page.messages.length;
    const unchanged = page.loaded && c.messageCount === loadedEnd && (c.updatedAt || null) === page.updatedAt;
    if (!unchanged) {
      let nextPage = null;
      if (page.loaded && c.messageCount > loadedEnd && c.messageCount - loadedEnd <= 2000) {
        const delta = await api(host, "/conversation/transcript?limit=2000&offset=" + loadedEnd, { signal });
        if (route !== host || liveHere() || !machineOf(host)) return;
        if (loadedEnd + delta.messages.length === delta.total) {
          nextPage = { loaded: true, offset: page.offset, messages: page.messages.concat(delta.messages), updatedAt: c.updatedAt || null };
          readThrough = delta.readThrough || readThrough;
        }
      }
      if (!nextPage) {
        const from = page.loaded && c.messageCount >= page.offset ? page.offset : newestOffset(c.messageCount);
        const t = await readTranscript(host, from, signal);
        if (route !== host || liveHere() || !machineOf(host)) return;
        nextPage = { loaded: true, offset: t.offset, messages: t.messages, updatedAt: c.updatedAt || null };
        readThrough = t.readThrough || null;
      }
      page = nextPage;
      m.last = lastWords(pageThread().at(-1));
    }
    draw();
    markDisplayedRead().catch(show);
  }
  renderHome();
  drawMeta();
  if (owner() && (lastForYouHost !== host || Date.now() - lastForYouAt >= 3000)) {
    loadForYou(host, signal, false);
  }
}

/** Curated For you drawer for the open machine; hidden when it is not installed or the daemon is older. */
async function loadForYou(host, signal, force) {
  lastForYouHost = host;
  lastForYouAt = Date.now();
  try {
    const data = force
      ? await api(host, "/for-you/refresh", { method: "POST", body: {}, signal })
      : await api(host, "/for-you", { signal });
    if (route !== host) return;
    renderForYou(host, data);
  } catch (error) {
    if (route === host) {
      if (force) show(error);
      else if (owner() && error.code === "for_you_unavailable") {
        // An outage is said, not shown as nothing waiting.
        const box = $("for-you");
        box.hidden = false;
        box.dataset.sig = "";
        $("for-you-title").textContent = "For you is not running";
        $("for-you-handle-all").hidden = true;
        $("for-you-list").replaceChildren();
      } else {
        clearDismissToast();
        $("for-you").hidden = true;
        $("for-you").dataset.sig = "";
      }
    }
  }
}

let dismissToast = null;

function clearDismissToast() {
  if (dismissToast?.timer) clearTimeout(dismissToast.timer);
  dismissToast = null;
}

function showDismissToast(host, item) {
  clearDismissToast();
  const timer = setTimeout(() => {
    if (dismissToast?.id === item.id && dismissToast?.host === host) {
      dismissToast = null;
      if (route === host) loadForYou(host, null, false);
    }
  }, 6000);
  dismissToast = { host, id: item.id, title: item.title || item.id, timer };
}

function renderForYou(host, data) {
  const box = $("for-you"), list = $("for-you-list"), title = $("for-you-title");
  const activeToast = dismissToast && dismissToast.host === host ? dismissToast : null;
  const items = sortForYouItems(
    (Array.isArray(data?.items) ? data.items : []).filter((it) => !activeToast || it?.id !== activeToast.id),
  );
  const recentActions = Array.isArray(data?.recentActions) ? data.recentActions : [];
  if (!owner() || (!items.length && !recentActions.length && !activeToast)) {
    box.hidden = true;
    box.classList.remove("has-immediate");
    box.dataset.sig = "";
    box.dataset.host = "";
    list.replaceChildren();
    return;
  }
  const immediateCount = items.filter((it) => it?.immediate === true).length;
  const filtered = Number(data?.filteredCount) || 0;
  const sig = JSON.stringify({ items, recentActions, filtered, toastId: activeToast?.id || "" });
  if (!box.hidden && box.dataset.host === host && box.dataset.sig === sig) {
    if (wantOpenForYou) {
      wantOpenForYou = false;
      box.open = true;
    }
    return;
  }
  box.dataset.host = host;
  box.dataset.sig = sig;
  box.classList.toggle("has-immediate", immediateCount > 0);
  if (wantOpenForYou || immediateCount > 0) {
    if (wantOpenForYou) wantOpenForYou = false;
    box.open = true;
  }
  title.textContent = `For you · ${items.length}`
    + (immediateCount > 0 ? ` · ${immediateCount} now` : "")
    + (filtered > 0 ? ` (${filtered} filtered)` : "");
  $("for-you-handle-all").hidden = items.length === 0;
  const nodes = [];
  if (activeToast) {
    const toastRow = el("div", "fy-act-row fy-toast");
    toastRow.setAttribute("role", "status");
    const info = el("div", "fy-body");
    info.append(el("span", "fy-sub", `Dismissed · ${activeToast.title}`));
    const btns = el("div", "fy-actions");
    const undo = el("button", "fy-pill", "Undo");
    undo.type = "button";
    undo.onclick = () => {
      const targetId = activeToast.id;
      clearDismissToast();
      api(host, "/for-you/dismiss", { method: "POST", body: { id: targetId, undo: true } })
        .catch(show)
        .finally(() => loadForYou(host, null, false));
    };
    btns.append(undo);
    toastRow.append(info, btns);
    nodes.push(toastRow);
  }
  for (const item of items) {
    const isImmediate = item.immediate === true;
    const row = el("div", "fy-item" + (isImmediate ? " fy-immediate" : ""));
    const body = el("button", "fy-body");
    body.type = "button";
    const head = el("div", "fy-head");
    if (isImmediate) head.append(el("span", "tag tag-now", "Now"));
    const badge = item.kind === "inbox" || item.kind === "source" ? `${item.action} · ${item.source}` : `${item.kind} · ${item.source}`;
    head.append(el("span", "tag", badge), el("span", "fy-title", item.title || ""));
    body.append(head);
    const meta = [item.from, item.due ? `due ${item.due}` : "", item.snippet].filter(Boolean).join(" — ");
    if (meta) body.append(el("span", "fy-sub", meta));
    body.onclick = () => {
      if (!prompt.value.trim() && typeof item.id === "string" && item.id) {
        prompt.value = `Regarding For you item ${item.id}: `;
        grow();
      }
      prompt.focus();
    };
    const actions = el("div", "fy-actions");
    if (isImmediate) {
      const notUrgent = el("button", "fy-pill", "Not urgent");
      notUrgent.type = "button";
      notUrgent.setAttribute("aria-label", "Not urgent");
      notUrgent.onclick = () => {
        item.immediate = false;
        box.dataset.sig = "";
        renderForYou(host, data);
        api(host, "/for-you/act", { method: "POST", body: { id: item.id, action: "not_urgent" } })
          .catch(show)
          .finally(() => loadForYou(host, null, false));
      };
      actions.append(notUrgent);
    }
    const snooze = el("button", "fy-btn", "Zz");
    snooze.type = "button";
    snooze.setAttribute("aria-label", "Snooze 24h");
    snooze.onclick = () => {
      row.remove();
      api(host, "/for-you/snooze", { method: "POST", body: { id: item.id, hours: 24 } })
        .catch(show)
        .finally(() => loadForYou(host, null, false));
    };
    actions.append(snooze);
    const canArchive = Array.isArray(item.actions) && item.actions.includes("archive");
    if (canArchive) {
      const archive = el("button", "fy-btn", "Archive");
      archive.type = "button";
      archive.setAttribute("aria-label", "Archive in app");
      archive.onclick = () => {
        row.remove();
        api(host, "/for-you/act", { method: "POST", body: { id: item.id, action: "archive" } })
          .catch(show)
          .finally(() => loadForYou(host, null, false));
      };
      actions.append(archive);
    }
    const done = el("button", "fy-btn", "✓");
    done.type = "button";
    done.setAttribute("aria-label", "Mark done");
    done.onclick = () => {
      row.remove();
      api(host, "/for-you/done", { method: "POST", body: { id: item.id } })
        .catch(show)
        .finally(() => loadForYou(host, null, false));
    };
    actions.append(done);
    const dismiss = el("button", "fy-btn fy-dismiss", "✕");
    dismiss.type = "button";
    dismiss.setAttribute("aria-label", "Dismiss");
    dismiss.onclick = () => {
      row.remove();
      showDismissToast(host, item);
      renderForYou(host, data);
      api(host, "/for-you/dismiss", { method: "POST", body: { id: item.id } })
        .catch((err) => {
          clearDismissToast();
          show(err);
        })
        .finally(() => loadForYou(host, null, false));
    };
    actions.append(dismiss);
    if (item.open?.kind === "url" && typeof item.open.url === "string" && /^https:\/\/[^\s]+$/.test(item.open.url)) {
      const link = el("a", "fy-btn", "↗");
      link.href = item.open.url;
      link.target = "_blank";
      link.rel = "noopener noreferrer";
      link.setAttribute("aria-label", "Open link");
      actions.append(link);
    }
    row.append(body, actions);
    nodes.push(row);
  }
  if (recentActions.length) {
    const handled = el("details", "fy-handled");
    handled.append(el("summary", "", `Handled · ${recentActions.length}`));
    for (const act of recentActions) {
      const row = el("div", "fy-act-row");
      const info = el("div", "fy-body");
      const pct = Math.round((Number(act.confidence) || 0) * 100);
      const status = act.undone
        ? `Undone · ${act.source}`
        : act.dryRun
          ? `Would ${act.action} · ${act.source} · ${pct}%`
          : act.action === "done"
            ? (act.evidence ? `Auto-done · ${act.source} · ${act.evidence} · ${pct}%` : `Done · ${act.source}`)
            : `${act.action} · ${act.source} · ${pct}%`;
      info.append(el("span", "fy-title", act.title || ""), el("span", "fy-sub", status));
      const btns = el("div", "fy-actions");
      if (act.dryRun && !act.undone) {
        const apply = el("button", "fy-pill", "Apply");
        apply.type = "button";
        apply.onclick = () => api(host, "/for-you/act", { method: "POST", body: { id: act.itemId, action: act.action } })
          .catch(show)
          .finally(() => loadForYou(host, null, false));
        const keep = el("button", "fy-pill", "Keep");
        keep.type = "button";
        keep.onclick = () => api(host, "/for-you/undo", { method: "POST", body: { id: act.id } })
          .catch(show)
          .finally(() => loadForYou(host, null, false));
        btns.append(apply, keep);
      } else if (!act.dryRun && act.canUndo && !act.undone) {
        const undo = el("button", "fy-pill", "Undo");
        undo.type = "button";
        undo.onclick = () => api(host, "/for-you/undo", { method: "POST", body: { id: act.id } })
          .catch(show)
          .finally(() => loadForYou(host, null, false));
        btns.append(undo);
      }
      row.append(info, btns);
      handled.append(row);
    }
    nodes.push(handled);
  }
  list.replaceChildren(...nodes);
  box.hidden = false;
}

/** Reads the page before the oldest message shown, and keeps the reader where they were. */
let readingOlder = false;
async function loadOlder() {
  const host = route, older = olderPage(page.offset);
  if (!older || readingOlder || !page.loaded) return;
  readingOlder = true;
  try {
    const t = await api(host, `/conversation/transcript?limit=${older.limit}&offset=${older.offset}`);
    // A reload meanwhile already holds another range.
    if (route !== host || page.offset !== older.offset + older.limit || t.messages.length !== older.limit) return;
    page = { ...page, offset: older.offset, messages: t.messages.concat(page.messages) };
    const height = log.scrollHeight, top = log.scrollTop, focused = document.activeElement === earlier;
    draw();
    log.scrollTop = top + log.scrollHeight - height;
    // The keyboard reader's place is the first of the messages just read.
    if (focused) (earlier.hidden ? log.querySelector(".msg") : earlier)?.focus();
  } catch (error) {
    show(error);
  } finally {
    readingOlder = false;
  }
}
if (hasAppDom) {
  earlier.onclick = loadOlder;
  log.addEventListener("scroll", () => {
    following = atBottom();
    updateJumpButton();
    if (log.scrollTop < 200 && !earlier.hidden) loadOlder();
  }, { passive: true });
}

// ── The thread: bubbles, with a turn's working folded into them ─────────────

const attachmentUrl = (path) => base(route) + "/api/conversation/attachments/" + seg(path.slice("attachments/".length));

/** A visually hidden word for a screen reader: who is speaking. */
const who = (name) => el("span", "sr", name + ": ");

function fillOwner(node, item) {
  node.replaceChildren(who("You"));
  if (item.pics.length) {
    const pics = el("div", "pics");
    for (const path of item.pics) {
      const a = el("a");
      a.href = attachmentUrl(path);
      a.target = "_blank";
      a.rel = "noopener";
      const img = el("img");
      img.src = a.href;
      img.alt = "Attached photo";
      img.loading = "lazy";
      img.onload = () => { if (following) toBottom(); };
      img.onerror = () => a.replaceWith("Photo unavailable");
      a.append(img);
      pics.append(a);
    }
    node.append(pics);
  }
  if (item.text) node.append(el("div", "text", item.text));
}

function renderStepList(items) {
  const list = el("ul", "step-list");
  for (const item of items) {
    const li = el("li", "step-item step-" + (item.status === "in_progress" ? "active" : item.status));
    li.append(el("span", "step-glyph", item.glyph), el("span", "", item.title));
    list.append(li);
  }
  return list;
}

/** One part of a ghost's working, drawn into `node`: its reasoning, a checklist, or a tool call with output. */
function fillStep(node, step) {
  const sig = step.type + "\0" + (step.failed ? "1" : "0") + "\0" + (step.text || "") + "\0" + (step.line || "") + "\0" + (step.output || "")
    + (step.items ? "\0" + JSON.stringify(step.items) : "");
  if (node.stepSig === sig) return;
  node.stepSig = sig;
  if (step.type === "thinking") {
    node.className = "thinking";
    node.textContent = step.text;
    return;
  }
  if (step.type === "steps") {
    node.className = "tool tool-steps" + (step.failed ? " failed-call" : "");
    node.replaceChildren(el("pre", "tool-command", step.line), renderStepList(step.items));
    return;
  }
  node.className = "tool" + (step.failed ? " failed-call" : "");
  if (node.children.length !== 2 || !node.firstChild?.classList?.contains("tool-command") || !node.lastChild?.classList?.contains("tool-output")) {
    node.replaceChildren(el("pre", "tool-command"), el("pre", "tool-output"));
  }
  const [command, output] = node.children;
  command.textContent = step.line;
  // Only new output touches the element, so a reader's place in a long one holds.
  if (output.textContent !== step.output) output.textContent = step.output;
  output.hidden = !step.output;
}

/** One card: the app that holds the item, its title and what it is about, and its first words where shown whole. */
function sourceCard(card, whole) {
  const node = el("div", "source");
  const head = el("div", "source-head");
  head.append(el("span", "source-app", card.app), el("span", "source-title", card.title));
  node.append(head);
  if (card.about) node.append(el("div", "source-about", card.about));
  if (whole && card.text) node.append(el("div", "source-text", card.text));
  return node;
}

/** What the ghost looked at for an answer, under it: a card an item, and the rest folded. The items are on the machine, so a card opens nothing here. */
function fillSources(node, sources) {
  const drawn = JSON.stringify(sources || null);
  if (node.drawn === drawn) return;
  node.drawn = drawn;
  node.hidden = !sources;
  node.replaceChildren();
  if (!sources) return;
  for (const card of sources.cited) node.append(sourceCard(card, true));
  if (sources.also.length) {
    const rest = el("details", "work");
    rest.append(el("summary", "", `And ${sources.also.length} more looked at`));
    for (const card of sources.also) rest.append(sourceCard(card, false));
    node.append(rest);
  }
}

/** A ghost bubble: the working that led to its words, folded over them; nothing of a turn is left out. */
export function fillGhost(node, item, isLive = false) {
  if (!node.firstChild) {
    node.reply = el("div", "reply-to");
    node.work = el("details", "work");
    node.steps = el("div", "steps");
    node.work.append(el("summary"), node.steps);
    node.said = el("div", "said");
    node.failed = el("div", "failed");
    node.sources = el("div", "sources");
    node.foot = el("div", "msg-foot");
    node.copyBtn = el("button", "copy-btn", "Copy");
    node.copyBtn.type = "button";
    node.copyBtn.setAttribute("aria-label", "Copy answer");
    node.disposeCopy = wireCopyButton(node.copyBtn, () => node.text || "");
    node.foot.append(node.copyBtn);
    node.append(who("Ghost"), node.reply, node.work, node.said, node.sources, node.failed, node.foot);
  }
  node.reply.textContent = item.replyTo ? "↩ " + item.replyTo : "";
  node.reply.hidden = !item.replyTo;
  node.classList.toggle("bare", !item.text && !item.error);
  node.work.hidden = !item.steps.length;
  node.work.firstChild.textContent = worked(item.steps);
  item.steps.forEach((step, i) => {
    if (!node.steps.children[i]) node.steps.append(el("div"));
    fillStep(node.steps.children[i], step);
  });
  while (node.steps.children.length > item.steps.length) node.steps.lastChild.remove();
  if (node.text !== item.text) {
    node.text = item.text;
    node.said.replaceChildren(renderMarkdown(item.text, document));
  }
  node.said.hidden = !item.text;
  fillSources(node.sources, item.sources);
  node.failed.textContent = item.error ? "Failed: " + item.error : "";
  node.foot.hidden = Boolean(isLive || !item.text);
}

/** What arrived while the owner was away, or curated For you context, folded as data. */
function fillInbox(node, item) {
  const note = el("details", "work");
  const raw = item.text.split("\n").map((line) => line.trim()).filter(Boolean);
  const fyStart = raw.indexOf("<for-you>"), fyEnd = raw.lastIndexOf("</for-you>");
  if (fyStart >= 0 && fyEnd > fyStart) {
    const body = raw.slice(fyStart + 1, fyEnd);
    const more = body.at(-1)?.startsWith("and ") && body.at(-1)?.includes("filtered");
    const count = more ? body.length - 1 : body.length;
    note.append(el("summary", "", count === 1 ? "For you · 1 item" : `For you · ${count} items`), el("div", "thinking", body.join("\n")));
    node.replaceChildren(note);
    return;
  }
  const start = raw.indexOf("<inbox>"), end = raw.lastIndexOf("</inbox>");
  const body = start >= 0 && end > start ? raw.slice(start + 1, end) : raw.filter((line) => !line.startsWith("These arrived"));
  const more = body.at(-1)?.startsWith("and ") && (body.at(-1)?.includes("for-you inbox") || body.at(-1)?.includes("ghost inbox"));
  const count = more ? body.length - 1 : body.length;
  note.append(el("summary", "", count === 1 ? "1 thing arrived while you were away" : count + " things arrived while you were away"), el("div", "thinking", body.join("\n")));
  node.replaceChildren(note);
}

const fill = { owner: fillOwner, inbox: fillInbox, ghost: fillGhost };

let cachedPageMessages = null, cachedPageLane = null, cachedPageThread = [];
function pageThread() {
  if (selectedLane === "new") return [];
  const focus = focusedLaneId();
  if (cachedPageMessages !== page.messages || cachedPageLane !== focus) {
    cachedPageMessages = page.messages;
    cachedPageLane = focus;
    const msgs = focus ? page.messages.filter((m) => (m.lane || "main") === focus) : page.messages;
    cachedPageThread = thread(msgs);
  }
  return cachedPageThread;
}

let drawFrame = 0;
function cancelScheduledDraw() {
  if (!drawFrame) return;
  cancelAnimationFrame(drawFrame);
  drawFrame = 0;
}
function scheduleDraw() {
  if (drawFrame) return;
  drawFrame = requestAnimationFrame(() => {
    drawFrame = 0;
    draw();
  });
}

/**
 * Draws the thread: the transcript read so far, then this page's running
 * turn. It follows the newest message only for a reader already at the bottom.
 */
function draw() {
  cancelScheduledDraw();
  // Where the reader is now, not only where the last scroll event left them.
  const stick = following && atBottom();
  const settled = asking(pageThread(), openQuestion());
  const rawActive = conv()?.activeLanes;
  const filteredActive = focusedLaneId() && Array.isArray(rawActive) ? rawActive.filter((a) => a?.lane === focusedLaneId()) : rawActive;
  const live = selectedLane === "new"
    ? []
    : liveHere()
      ? thread((turn.prior || []).concat(turn.messages).filter((m) => !focusedLaneId() || (m.lane || turn.lane || "main") === focusedLaneId()))
      : activeBubbles(filteredActive);
  const items = settled.concat(live);
  // A turn that just ended comes back from the transcript under its own keys: what was open in it stays open.
  const ended = live.length ? [] : [...nodes].filter(([key]) => key.startsWith("live")).map(([, node]) => !!node.work?.open);
  let at = earlier;
  const kept = new Set();
  for (let index = 0; index < items.length; index++) {
    const item = items[index];
    const isLive = index >= settled.length;
    let node = nodes.get(item.key);
    if (!node) {
      node = el("div", "msg " + item.kind);
      node.tabIndex = -1;
      nodes.set(item.key, node);
    }
    if (node.item !== item || node.isLive !== isLive) {
      const drawn = JSON.stringify(item) + (isLive ? "\0live" : "");
      if (node.drawn !== drawn) {
        fill[item.kind](node, item, isLive);
        node.drawn = drawn;
      }
      node.item = item;
      node.isLive = isLive;
    }
    if (at.nextSibling !== node) at.after(node);
    at = node;
    kept.add(item.key);
  }
  for (const [key, node] of nodes) {
    if (kept.has(key)) continue;
    node.disposeCopy?.();
    node.remove();
    nodes.delete(key);
  }
  if (ended.length) {
    const shown = log.querySelectorAll(".msg");
    ended.forEach((open, i) => {
      const work = shown[shown.length - ended.length + i]?.work;
      if (open && work) work.open = true;
    });
  }
  earlier.hidden = page.offset === 0;
  const emptyNode = log.querySelector(".empty");
  if (items.length || !page.loaded) {
    emptyNode?.remove();
  } else if (!emptyNode) {
    const empty = $("empty-log").content.firstElementChild.cloneNode(true);
    empty.querySelector("span").textContent = owner() ? "Say something to your ghost." : "Nothing here yet.";
    liveSteps.before(empty);
  }
  drawTyping();
  if (stick) toBottom();
  updateJumpButton();
}

/** The ghost at work, as a messaging app shows someone typing: the live checklist, active tool, and elapsed time. */
let clock = 0, clockSince = 0;
function drawTyping() {
  const mine = liveHere() ? turn : null;
  const steps = mine?.steps;
  if (Array.isArray(steps) && steps.length) {
    const sig = JSON.stringify(steps);
    if (liveSteps.drawn !== sig) {
      liveSteps.drawn = sig;
      liveSteps.replaceChildren(renderStepList(steps));
    }
    liveSteps.hidden = false;
  } else {
    liveSteps.drawn = "";
    liveSteps.hidden = true;
  }
  typing.hidden = mine ? mine.quiet : !conv()?.running;
  if (typing.hidden) {
    if (clock) { clearInterval(clock); clock = 0; clockSince = 0; }
    return;
  }
  const activeLanes = Array.isArray(conv()?.activeLanes) ? conv().activeLanes : [];
  const activeCount = Math.max(mine ? mine.runningCount || 1 : 0, conv()?.runningCount || activeLanes.length || (conv()?.running ? 1 : 0));
  const bgDoing = !mine ? activeLanes.map((a) => a.doing).filter(Boolean).join(" · ") : "";
  const text = mine?.now?.text || bgDoing, what = $("typing-what");
  const shown = activeCount > 1 ? `${activeCount} working${text ? " · " + text : ""}` : (text || "Working");
  // Said once per change: a status that is rewritten is announced again.
  if (what.textContent !== shown) what.textContent = shown;
  what.classList.toggle("sr", !text && activeCount <= 1);
  const since = mine?.now?.since || 0;
  const tick = () => {
    const s = since ? Math.floor((Date.now() - since) / 1000) : 0;
    $("typing-for").textContent = s < 1 ? "" : s < 60 ? s + "s" : Math.floor(s / 60) + "m " + (s % 60) + "s";
  };
  if (since !== clockSince || (since && !clock)) {
    if (clock) { clearInterval(clock); clock = 0; }
    clockSince = since;
    tick();
    if (since) clock = setInterval(tick, 1000);
  }
}

function questionItemsOf(question) {
  if (Array.isArray(question?.questions) && question.questions.length) return question.questions;
  return [{
    id: "q1",
    text: question?.text || "",
    multiSelect: !!question?.multiSelect,
    allowOther: question?.allowOther !== false,
    options: Array.isArray(question?.options) ? question.options : [],
  }];
}

async function sendAnswer(host, payload) {
  if (questionDraft.submitting) return;
  questionDraft.submitting = true;
  show("");
  try {
    await api(host, "/conversation/answer", { method: "POST", body: payload });
    if (route === host) {
      prompt.value = "";
      drafts.delete(host);
      grow();
      if (turnHere()) turn.question = null;
      if (conv()) conv().question = null;
      questionDraft = { id: null, selections: new Map(), others: new Map(), submitting: false };
  selectedLane = null;
  if ($("lanes")) {
    $("lanes").hidden = true;
    $("lanes").dataset.sig = "";
    $("lanes").replaceChildren();
  }
      drawMeta();
    }
  } catch (error) {
    questionDraft.submitting = false;
    throw error;
  }
}

function renderQuestion(question) {
  const box = $("question"), textEl = $("question-text"), options = $("question-options");
  box.hidden = !question;
  if (!question) {
    questionDraft = { id: null, selections: new Map(), others: new Map(), submitting: false };
  selectedLane = null;
  if ($("lanes")) {
    $("lanes").hidden = true;
    $("lanes").dataset.sig = "";
    $("lanes").replaceChildren();
  }
    if (options.dataset.sig) {
      options.dataset.sig = "";
      options.replaceChildren();
    }
    return;
  }
  const qid = question.id || question.text;
  if (questionDraft.id !== qid) {
    questionDraft = { id: qid, selections: new Map(), others: new Map(), submitting: false };
  }
  const items = questionItemsOf(question);
  const host = route;
  // Skip rebuilding DOM when the question and chip selections did not change, so an in-progress
  // `<input class="question-other">` keeps focus across unrelated SSE updates.
  const selSig = items.map((q) => [...(questionDraft.selections.get(q.id) || [])].sort());
  const sig = JSON.stringify({ host, qid, items, selSig });
  if (options.dataset.sig === sig) return;
  options.dataset.sig = sig;
  const makeChip = (q, opt, index, multi, selectedSet, onPick) => {
    const value = typeof opt.value === "string" && opt.value ? opt.value : opt.label;
    const isSelected = selectedSet.has(value);
    const labelText = (multi ? (isSelected ? "✓ " : "○ ") : "") + opt.label;
    const cls = isSelected ? "selected" : index === 0 ? "recommended" : "";
    const button = el("button", cls, labelText);
    if (opt.description) button.append(el("small", "", opt.description));
    button.type = "button";
    if (multi) button.setAttribute("aria-pressed", String(isSelected));
    button.onclick = () => onPick(value, button, opt);
    return button;
  };

  options.replaceChildren();
  if (items.length === 1) {
    const q = items[0];
    options.className = "question-options";
    textEl.textContent = q.text;
    textEl.hidden = !q.text;
    const selectedSet = questionDraft.selections.get(q.id) || new Set();
    questionDraft.selections.set(q.id, selectedSet);
    for (const [index, opt] of (q.options || []).entries()) {
      const btn = makeChip(q, opt, index, !!q.multiSelect, selectedSet, (value) => {
        if (q.multiSelect) {
          if (selectedSet.has(value)) selectedSet.delete(value);
          else selectedSet.add(value);
          renderQuestion(question);
        } else {
          sendAnswer(host, { id: question.id, answers: { [q.id]: { selected: [value] } } }).catch(show);
        }
      });
      options.append(btn);
    }
    if (q.multiSelect) {
      const sendBtn = el("button", "question-submit", "Send answer");
      sendBtn.type = "button";
      sendBtn.onclick = () => {
        const entry = {};
        if (selectedSet.size) entry.selected = [...selectedSet];
        const typed = prompt.value.trim();
        if (typed) entry.other = typed;
        if (!entry.selected && !entry.other) return;
        sendAnswer(host, { id: question.id, answers: { [q.id]: entry } }).catch(show);
      };
      options.append(sendBtn);
    }
    return;
  }

  // Multiple questions in one `ask_question` call: stacked cards with one Submit button.
  textEl.hidden = true;
  options.className = "";
  for (const [qIndex, q] of items.entries()) {
    const group = el("div", "question-group");
    group.append(el("div", "question-group-title", `${qIndex + 1}. ${q.text}`));
    const chips = el("div", "question-options");
    const selectedSet = questionDraft.selections.get(q.id) || new Set();
    questionDraft.selections.set(q.id, selectedSet);
    for (const [index, opt] of (q.options || []).entries()) {
      const btn = makeChip(q, opt, index, !!q.multiSelect, selectedSet, (value) => {
        if (q.multiSelect) {
          if (selectedSet.has(value)) selectedSet.delete(value);
          else selectedSet.add(value);
        } else {
          selectedSet.clear();
          selectedSet.add(value);
        }
        renderQuestion(question);
      });
      chips.append(btn);
    }
    group.append(chips);
    if (q.allowOther !== false) {
      const otherInput = el("input", "question-other");
      otherInput.type = "text";
      otherInput.placeholder = "Other…";
      otherInput.value = questionDraft.others.get(q.id) || "";
      otherInput.oninput = () => questionDraft.others.set(q.id, otherInput.value);
      group.append(otherInput);
    }
    options.append(group);
  }
  const submitAll = el("button", "question-submit", "Send answers");
  submitAll.type = "button";
  submitAll.onclick = () => {
    const answers = Object.create(null);
    for (const q of items) {
      if (!q.id || q.id === "__proto__" || q.id === "constructor" || q.id === "prototype") continue;
      const entry = {};
      const sel = questionDraft.selections.get(q.id);
      if (sel?.size) entry.selected = [...sel];
      const other = (questionDraft.others.get(q.id) || "").trim();
      if (other) entry.other = other;
      if (entry.selected || entry.other) answers[q.id] = entry;
    }
    if (!Object.keys(answers).length) return;
    sendAnswer(host, { id: question.id, answers }).catch(show);
  };
  options.append(submitAll);
}

function selectThread(lane) {
  if (selectedLane === lane) return;
  selectedLane = lane;
  drawMeta();
  draw();
  toBottom({ force: true });
  if (lane && lane !== "new" && route && owner()) {
    const u = conv()?.unreadLanes?.find((x) => x?.lane === lane);
    if (u?.updatedAt) {
      api(route, "/conversation/read", { method: "PUT", body: { lane, readThrough: u.updatedAt } })
        .then(() => loadConversation())
        .catch(() => {});
    }
  }
  prompt?.focus();
}

async function closeThread(host, lane) {
  if (!host || !lane || !owner()) return;
  const threads = openThreadsOf(conv(), focusedLaneId());
  const idx = threads.findIndex((t) => t.lane === lane);
  if (turnHere() && turn.lane === lane) {
    turn.shown = false;
    turn.abort?.abort();
    turn = null;
  }
  if (selectedLane === lane) {
    const next = threads[idx + 1] || threads[idx - 1];
    selectedLane = next ? next.lane : null;
  }
  try {
    await api(host, "/conversation/lanes/close", { method: "POST", body: { lane, stop: true } });
    if (route === host) await loadConversation();
  } catch (error) {
    if (route === host) show(error);
  }
}

function rotateThread(delta) {
  const threads = openThreadsOf(conv(), focusedLaneId());
  if (threads.length < 2) return false;
  const curIdx = threads.findIndex((t) => t.lane === selectedLane);
  const nextIdx = curIdx < 0 ? (delta < 0 ? threads.length - 1 : 0) : (curIdx + delta + threads.length) % threads.length;
  selectThread(threads[nextIdx].lane);
  return true;
}

function renderLanes() {
  const bar = $("lanes");
  if (!bar) return;
  if (!owner() || !route) {
    bar.hidden = true;
    bar.dataset.sig = "";
    return;
  }
  const threads = openThreadsOf(conv(), focusedLaneId());
  if (threads.length < 2 && !selectedLane) {
    bar.hidden = true;
    bar.dataset.sig = "";
    return;
  }
  const sig = JSON.stringify({ selectedLane, threads });
  if (bar.dataset.sig === sig) return;
  bar.dataset.sig = sig;
  bar.replaceChildren();

  const allPill = el("span", "lane-pill solo" + (selectedLane === null ? " active" : ""));
  const allBtn = el("button", "lane-tab", "All");
  allBtn.type = "button";
  allBtn.setAttribute("role", "tab");
  allBtn.setAttribute("aria-selected", String(selectedLane === null));
  allBtn.onclick = () => selectThread(null);
  allPill.append(allBtn);
  bar.append(allPill);

  for (const t of threads) {
    const active = selectedLane === t.lane;
    const pill = el("span", "lane-pill" + (active ? " active" : ""));
    pill.onauxclick = (ev) => {
      if (ev.button === 1) {
        ev.preventDefault();
        closeThread(route, t.lane);
      }
    };
    const btn = el("button", "lane-tab");
    btn.type = "button";
    btn.setAttribute("role", "tab");
    btn.setAttribute("aria-selected", String(active));
    const dot = el("span", "lane-dot" + (t.urgent ? " urgent" : t.working ? " working" : ""));
    dot.setAttribute("aria-hidden", "true");
    btn.append(dot, el("span", "lane-label", t.label));
    btn.onclick = () => selectThread(t.lane);

    const closeBtn = el("button", "lane-close", "×");
    closeBtn.type = "button";
    closeBtn.title = "Close thread (Alt+W)";
    closeBtn.setAttribute("aria-label", `Close ${t.label}`);
    closeBtn.onclick = (ev) => {
      ev.stopPropagation();
      closeThread(route, t.lane);
    };
    pill.append(btn, closeBtn);
    bar.append(pill);
  }

  const newBtn = el("button", "lane-new" + (selectedLane === "new" ? " active" : ""), "+");
  newBtn.type = "button";
  newBtn.title = "New conversation (Alt+N)";
  newBtn.setAttribute("aria-label", "New conversation");
  newBtn.onclick = () => selectThread("new");
  bar.append(newBtn);
  bar.hidden = false;
}

/** The header, the ghost's open question, and what the composer offers. */
function drawMeta() {
  const m = machineOf(route);
  if (!m) return;
  const c = m.conv;
  $("chat-title").textContent = machineName();
  $("chat-sub").textContent = m.host + (m.status === "offline" ? " · offline" : "");
  const modelBtn = $("chat-model");
  if (modelBtn) {
    const badge = owner() ? formatModelBadge(m.about) : "";
    modelBtn.textContent = badge;
    modelBtn.hidden = !badge;
  }
  document.title = machineName() + " · SummonGhost";
  $("chat-tools").hidden = !owner() || !c?.messageCount;
  renderLanes();
  const question = openQuestion();
  renderQuestion(question);
  prompt.placeholder = question ? "Type something" : runningHere() ? "Message or follow up" : m.cloud ? "Message (cloud model)" : "Message";
  if (!turnHere()) {
    if (c?.running) {
      if (Array.isArray(c.activeLanes)) {
        const fg = c.activeLanes.at(-1);
        showQueue(fg?.followUp || [], fg?.steering || [], fg?.lane);
      } else {
        readQueue().catch(() => {});
      }
    } else {
      showQueue([]);
    }
  }
  drawTyping();
  refresh();
}

/** The owner's reply is read once shown while the page is visible and focused (Ghost's read contract). */
async function markDisplayedRead() {
  const host = route, m = machineOf(host), target = readThrough;
  if (!owner() || !m?.conv?.unread || !target || marking || document.visibilityState !== "visible" || !document.hasFocus()) return;
  marking = true;
  try {
    await api(host, "/conversation/read", { method: "PUT", body: { readThrough: target } });
    if (route === host && readThrough === target && m.conv) {
      m.conv.unread = false;
      renderHome();
    }
  } finally {
    marking = false;
  }
  if (route === host && readThrough && readThrough !== target) markDisplayedRead().catch(show);
}

let lastReturn = 0;
function onReturn() {
  if (document.visibilityState !== "visible") return;
  // focus and visibilitychange fire back-to-back on tab switch; skip the duplicate reload.
  const now = Date.now();
  if (now - lastReturn < 200) return;
  lastReturn = now;
  if (route) {
    events?.onVisible();
    loadConversation().catch(show);
  } else refreshAll();
}
if (hasAppDom) {
  window.addEventListener("focus", onReturn);
  document.addEventListener("visibilitychange", onReturn);
  window.addEventListener("offline", () => { events?.onOffline(); });
  window.addEventListener("online", () => {
    if (route) {
      events?.onOnline();
      loadConversation().catch(show);
    } else refreshAll();
  });

  // A menu closes when the owner goes elsewhere.
  document.addEventListener("click", (event) => {
    for (const menu of document.querySelectorAll("details.tools[open]")) if (!menu.contains(event.target)) menu.open = false;
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      for (const menu of document.querySelectorAll("details.tools[open]")) {
        menu.open = false;
        menu.querySelector("summary").focus();
      }
      return;
    }
    if (!route || !owner() || isAccountHash(location.hash) || isLegacyTrainHash(location.hash) || $("account-sheet")?.open || modelPicker?.open || restart?.open || confirmAdd?.open) return;
    if (event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
      if (event.key >= "1" && event.key <= "9") {
        const threads = openThreadsOf(conv(), focusedLaneId());
        const target = threads[Number(event.key) - 1];
        if (target) {
          event.preventDefault();
          selectThread(target.lane);
        }
        return;
      }
      if (event.key === "0") {
        event.preventDefault();
        selectThread(null);
        return;
      }
      if (event.key === "ArrowLeft" || event.key === "[") {
        if (rotateThread(-1)) event.preventDefault();
        return;
      }
      if (event.key === "ArrowRight" || event.key === "]") {
        if (rotateThread(1)) event.preventDefault();
        return;
      }
      if (event.key === "w" || event.key === "W") {
        const focus = focusedLaneId();
        if (focus) {
          event.preventDefault();
          closeThread(route, focus);
        }
        return;
      }
      if (event.key === "n" || event.key === "N") {
        event.preventDefault();
        selectThread("new");
        return;
      }
    }
    if (event.ctrlKey && !event.altKey && !event.metaKey && event.key === "Tab") {
      if (rotateThread(event.shiftKey ? -1 : 1)) event.preventDefault();
    }
  });
}

// ── Provider, multi-account, and API-key switcher ──────────────────────────

const modelPicker = $("model-picker");
let modelPickerBusy = false;
let modelCatalogHost = null;
let modelCatalog = [];

function setModelPickerNote(text) {
  const note = $("model-picker-note");
  if (note) note.textContent = text || "";
}

function renderModelCatalog() {
  const list = $("model-picker-catalog-list");
  if (!list) return;
  const host = route, m = machineOf(host);
  const chosen = m?.about?.model?.chosen || null;
  const q = ($("model-picker-filter")?.value || "").trim().toLowerCase();
  list.replaceChildren();
  let count = 0;
  for (const item of modelCatalog) {
    const id = String(item?.id || "");
    if (!id) continue;
    const name = String(item?.name || id);
    if (q && !id.toLowerCase().includes(q) && !name.toLowerCase().includes(q)) continue;
    const row = el("button", "model-row" + (chosen === id ? " active" : ""));
    row.type = "button";
    const left = el("span", "model-row-main");
    left.append(el("span", "model-row-title", name));
    if (item.auth === "api") left.append(el("span", "tag", "API"));
    row.append(left, el("span", "model-row-meta", id));
    row.onclick = () => selectModelTarget(host, id);
    list.append(row);
    if (++count >= 60) break;
  }
  if (!count) list.append(el("p", "faint", "No matching models."));
}

function renderModelPicker() {
  const host = route, m = machineOf(host);
  const list = $("model-picker-list");
  if (!host || !m || !list) return;
  const about = m.about || {};
  const chosen = about.model?.chosen || null;
  $("model-pick-auto")?.classList.toggle("active", !chosen);
  list.replaceChildren();

  const addRow = (target, title, badge, meta, active, removeAction) => {
    const wrap = el("div", "model-row-wrap");
    const btn = el("button", "model-row" + (active ? " active" : ""));
    btn.type = "button";
    const left = el("span", "model-row-main");
    left.append(el("span", "model-row-title", title));
    if (badge) left.append(el("span", "tag", badge));
    btn.append(left);
    if (meta) btn.append(el("span", "model-row-meta", meta));
    btn.onclick = () => selectModelTarget(host, target);
    wrap.append(btn);
    if (removeAction) {
      const rm = el("button", "model-row-rm", "×");
      rm.type = "button";
      rm.setAttribute("aria-label", `Remove ${title}`);
      rm.title = removeAction.title;
      rm.onclick = () => removeAccount(host, removeAction.path);
      wrap.append(rm);
    }
    list.append(wrap);
  };

  const runtimes = Array.isArray(about.runtimes) ? about.runtimes : [];
  const localRt = runtimes.find((r) => r.id === "local" && r.available === true);
  if (localRt) {
    addRow("local", "Local", null, "On machine", chosen === "local" || (!chosen && localRt.active === true), null);
  }

  const accounts = Array.isArray(about.accounts) ? about.accounts : [];
  if (accounts.length) {
    for (const a of accounts) {
      if (!a?.target) continue;
      const isApi = a.auth === "api";
      const prov = providerLabel(a.provider);
      const lbl = a.label || a.id || a.target;
      const title = isApi || lbl.toLowerCase() === prov.toLowerCase() ? lbl : `${prov} · ${lbl}`;
      const parts = [];
      if (a.plan) parts.push(a.plan);
      if (a.available !== true) parts.push(isApi ? "key missing" : "not installed");
      else if (a.signedOut) parts.push("signed out");
      else if (a.exhausted) parts.push("0% left");
      else if (typeof a.remainingPercent === "number") parts.push(`${Math.round(a.remainingPercent)}% left`);
      else if (isApi && a.defaultModel) parts.push(a.defaultModel);
      const active = chosen === a.target || (!chosen && a.active === true);
      const removeAction = isApi
        ? { path: `/accounts/api/${seg(a.id)}`, title: "Remove API key" }
        : (!a.primary && !a.omarchyManaged)
          ? { path: `/accounts/sub/${seg(a.target)}`, title: "Remove account" }
          : null;
      addRow(a.target, title, isApi ? "API" : null, parts.join(" · "), active, removeAction);
    }
  } else {
    for (const rt of runtimes) {
      if (!rt?.id || rt.id === "local" || rt.available !== true) continue;
      const meta = rt.signedOut ? "signed out" : rt.exhausted ? "0% left"
        : typeof rt.remainingPercent === "number" ? `${Math.round(rt.remainingPercent)}% left` : "";
      addRow(rt.id, providerLabel(rt.id), null, meta, chosen === rt.id || (!chosen && rt.active === true), null);
    }
  }
}

async function openModelPicker() {
  const host = route, m = machineOf(host);
  if (!host || !m || !owner() || !modelPicker) return;
  setModelPickerNote("");
  $("model-api-form").hidden = true;
  $("model-picker-catalog").hidden = true;
  $("model-pick-add-api")?.classList.remove("active");
  $("model-pick-models")?.classList.remove("active");
  renderModelPicker();
  if (!modelPicker.open) modelPicker.showModal();
  try {
    const fresh = await api(host, "/ghost", { diagnose: false });
    if (route === host) {
      m.about = fresh;
      m.cloud = fresh.model?.where === "cloud";
      drawMeta();
      renderModelPicker();
    }
  } catch (error) {
    if (route === host) setModelPickerNote(error.message);
  }
}

async function selectModelTarget(host, target) {
  if (modelPickerBusy || route !== host) return;
  modelPickerBusy = true;
  setModelPickerNote("");
  try {
    const resp = await api(host, "/ghost/model", { method: "PUT", body: { model: target } });
    const m = machineOf(host);
    if (m) {
      m.about = { ...(m.about || {}), model: resp.model, ...(Array.isArray(resp.accounts) ? { accounts: resp.accounts } : {}) };
      m.cloud = resp.model?.where === "cloud";
    }
    if (route === host) {
      drawMeta();
      modelPicker?.close();
    }
  } catch (error) {
    if (route === host) setModelPickerNote(error.message);
  } finally {
    modelPickerBusy = false;
  }
}

async function removeAccount(host, path) {
  if (modelPickerBusy || route !== host) return;
  modelPickerBusy = true;
  setModelPickerNote("");
  try {
    await api(host, path, { method: "DELETE" });
    modelCatalogHost = null;
    const fresh = await api(host, "/ghost", { diagnose: false });
    const m = machineOf(host);
    if (m) {
      m.about = fresh;
      m.cloud = fresh.model?.where === "cloud";
    }
    if (route === host) {
      drawMeta();
      renderModelPicker();
    }
  } catch (error) {
    if (route === host) setModelPickerNote(error.message);
  } finally {
    modelPickerBusy = false;
  }
}

if (hasAppDom && modelPicker) {
  $("chat-model").onclick = () => openModelPicker();
  $("model-picker-close").onclick = () => modelPicker.close();
  modelPicker.addEventListener("close", () => {
    const keyInput = $("model-api-key");
    if (keyInput) keyInput.value = "";
  });
  $("model-pick-auto").onclick = () => route && selectModelTarget(route, "default");
  $("model-pick-models").onclick = async () => {
    const box = $("model-picker-catalog");
    const open = box.hidden;
    box.hidden = !open;
    $("model-pick-models").classList.toggle("active", open);
    if (open) {
      $("model-api-form").hidden = true;
      $("model-pick-add-api").classList.remove("active");
      $("model-picker-filter").value = "";
      $("model-picker-filter").focus();
      const host = route;
      if (host && modelCatalogHost !== host) {
        setModelPickerNote("Loading models…");
        try {
          const res = await api(host, "/ghost/models");
          if (route === host) {
            modelCatalogHost = host;
            modelCatalog = Array.isArray(res.models) ? res.models : [];
            setModelPickerNote("");
            renderModelCatalog();
          }
        } catch (error) {
          if (route === host) setModelPickerNote(error.message);
        }
      } else {
        renderModelCatalog();
      }
    }
  };
  $("model-picker-filter").oninput = () => renderModelCatalog();
  $("model-pick-add-api").onclick = () => {
    const form = $("model-api-form");
    const open = form.hidden;
    form.hidden = !open;
    $("model-pick-add-api").classList.toggle("active", open);
    if (open) {
      $("model-picker-catalog").hidden = true;
      $("model-pick-models").classList.remove("active");
      setModelPickerNote("");
      $("model-api-key").focus();
    } else {
      $("model-api-key").value = "";
    }
  };
  $("model-api-provider").onchange = () => {
    const custom = $("model-api-provider").value === "custom";
    $("model-api-url-wrap").hidden = !custom;
    $("model-api-proto-wrap").hidden = !custom;
    $("model-api-url").required = custom;
  };
  $("model-api-cancel").onclick = () => {
    $("model-api-key").value = "";
    $("model-api-form").hidden = true;
    $("model-pick-add-api").classList.remove("active");
  };
  $("model-api-form").onsubmit = async (event) => {
    event.preventDefault();
    const host = route;
    if (!host || modelPickerBusy) return;
    const provider = $("model-api-provider").value;
    const apiKey = $("model-api-key").value.trim();
    if (!apiKey) return;
    const body = { provider, apiKey, verify: true };
    const labelVal = $("model-api-label").value.trim();
    if (labelVal) body.label = labelVal;
    const modelVal = $("model-api-model").value.trim();
    if (modelVal) body.defaultModel = modelVal;
    if (provider === "custom") {
      body.baseUrl = $("model-api-url").value.trim();
      body.protocol = $("model-api-proto").value;
    }
    modelPickerBusy = true;
    $("model-api-save").disabled = true;
    setModelPickerNote("Verifying key…");
    try {
      const savedApi = await api(host, "/accounts/api", { method: "POST", body });
      $("model-api-key").value = "";
      $("model-api-label").value = "";
      $("model-api-model").value = "";
      $("model-api-url").value = "";
      $("model-api-form").hidden = true;
      $("model-pick-add-api").classList.remove("active");
      modelCatalogHost = null;
      modelPickerBusy = false;
      if (savedApi?.account?.target) {
        await selectModelTarget(host, savedApi.account.target);
      } else {
        const fresh = await api(host, "/ghost", { diagnose: false });
        const m = machineOf(host);
        if (m) {
          m.about = fresh;
          m.cloud = fresh.model?.where === "cloud";
        }
        if (route === host) {
          drawMeta();
          renderModelPicker();
        }
      }
    } catch (error) {
      if (route === host) setModelPickerNote(error.message);
    } finally {
      modelPickerBusy = false;
      $("model-api-save").disabled = false;
    }
  };
}

// ── Starting over ───────────────────────────────────────────────────────────

const restart = $("restart");
if (hasAppDom) {
  $("chat-restart").onclick = () => {
    $("chat-tools").open = false;
    $("restart-title").textContent = "Start over with your ghost?";
    $("restart-text").textContent = `This conversation moves to the Trash on ${label(route)}, where it can be restored. Your next message starts a new one.`;
    restart.showModal();
  };
  $("restart-cancel").onclick = () => restart.close();
  $("restart-confirm").onclick = async () => {
    restart.close();
    const host = route;
    try {
      await api(host, "/conversation", { method: "DELETE" });
      if (route !== host) return;
      events?.resetRev();
      page = { loaded: false, offset: 0, messages: [], updatedAt: null };
      await loadConversation();
    } catch (error) { show(error); }
  };
}

// ── Photos: shrunk here, stored in the conversation when sent, named in the message ──

async function shrink(file) {
  if (!["image/jpeg", "image/png", "image/webp"].includes(file.type)) return file;
  const bitmap = await createImageBitmap(file).catch(() => null);
  if (!bitmap) return file;
  let canvas;
  try {
    const scale = Math.min(1, 2048 / Math.max(bitmap.width, bitmap.height));
    if (scale === 1 && file.size < 2e6) return file;
    canvas = document.createElement("canvas");
    canvas.width = Math.round(bitmap.width * scale);
    canvas.height = Math.round(bitmap.height * scale);
    const ctx = canvas.getContext("2d");
    if (!ctx) return file;
    ctx.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
  } finally {
    bitmap.close();
  }
  const outType = file.type === "image/jpeg" ? "image/jpeg" : "image/webp";
  return new Promise((resolve) => canvas.toBlob((blob) => resolve(blob || file), outType, 0.85));
}

function attach(file) {
  const item = { file, url: URL.createObjectURL(file), el: el("div", "thumb") };
  const img = el("img");
  img.src = item.url;
  img.alt = "";
  const remove = el("button", "", "×");
  remove.type = "button";
  remove.setAttribute("aria-label", "Remove photo");
  remove.onclick = () => drop(item);
  item.el.append(img, remove);
  $("tray").append(item.el);
  pending.push(item);
  refresh();
}
function drop(item) {
  pending = pending.filter((p) => p !== item);
  item.el.remove();
  URL.revokeObjectURL(item.url);
  refresh();
}
function clearTray() { for (const item of [...pending]) drop(item); }

/** The composer's one round button: send, or stop while a turn runs and nothing is typed. */
function refresh() {
  const typed = !!prompt.value.trim() || pending.length > 0;
  const stop = runningHere() && !typed;
  const send = $("send");
  send.classList.toggle("stop", stop);
  send.setAttribute("aria-label", stop ? "Stop" : "Send");
  send.title = send.getAttribute("aria-label");
  $("send-icon").setAttribute("href", stop ? "#i-stop" : "#i-send");
  send.disabled = !stop && (!typed || sending);
}
function grow() {
  prompt.style.height = "auto";
  if (prompt.scrollHeight > 0) prompt.style.height = prompt.scrollHeight + "px";
  refresh();
}

/** The composer's text and photos as one message; photos are uploaded now. */
async function compose(host) {
  const text = prompt.value.trim();
  const paths = await Promise.all(pending.map(async (p) => {
    const blob = await shrink(p.file);
    return (await api(host, "/conversation/attachments", { method: "POST", body: blob })).path;
  }));
  return [text, ...paths.map((path) => "![image](" + path + ")")].filter(Boolean).join("\n\n");
}

// ── Sending, queueing, stopping ─────────────────────────────────────────────

let sending = false, stopping = false;

async function submit() {
  if (sending || !route || !owner()) return;
  const typed = !!prompt.value.trim() || pending.length > 0;
  if (!typed) {
    if (runningHere()) await stop();
    return;
  }
  sending = true;
  let unlocked = false;
  const unlock = () => {
    if (unlocked) return;
    unlocked = true;
    sending = false;
    refresh();
  };
  show("");
  refresh();
  const host = route;
  try {
    const activeQuestion = openQuestion();
    if (activeQuestion && questionItemsOf(activeQuestion).length === 1 && !pending.length) {
      const q = questionItemsOf(activeQuestion)[0];
      const typedText = prompt.value.trim();
      const selectedSet = questionDraft.selections.get(q.id);
      const payload = q.multiSelect && selectedSet?.size
        ? { id: activeQuestion.id, answers: { [q.id]: { selected: [...selectedSet], ...(typedText ? { other: typedText } : {}) } } }
        : { id: activeQuestion.id, text: typedText };
      await sendAnswer(host, payload);
      return;
    }
    const message = await compose(host);
    if (route !== host) return;
    const explicitAside = selectedLane === "new" || /^\?\s+\S/.test(message);
    const pinnedLane = !explicitAside ? focusedLaneId() : null;
    const queueIfBusy = runningHere() && !explicitAside;
    const viewingLane = pinnedLane || (turnHere() && turn.lane) || page.messages.at(-1)?.lane || "main";
    const requestId = makeRequestId();
    try {
      await send(host, message, unlock, {
        aside: selectedLane === "new" ? true : undefined,
        lane: pinnedLane || undefined,
        queueIfBusy,
        viewingLane,
        requestId,
      });
    } catch (error) {
      // A turn another device started, or all parallel slots are full: fall back to queueing.
      if (error.code !== "conversation_busy" || !(await queue(host, message))) throw error;
    }
  } finally {
    unlock();
  }
}

/** Adds the composer to the running turn as its next pass; false when the turn has already ended. */
async function queue(host, message, requestId = makeRequestId()) {
  const lane = turnHere() && turn.lane ? turn.lane : undefined;
  try {
    const body = lane ? { text: message, lane, requestId } : { text: message, requestId };
    await api(host, "/conversation/queue", { method: "POST", body });
  } catch (error) {
    if (error.code === "conversation_not_streaming") return false;
    throw error;
  }
  drafts.delete(host);
  if (route === host) {
    prompt.value = "";
    grow();
    clearTray();
    if (!turnHere()) await readQueue();
  }
  return true;
}

/** What waits behind the running turn: each with Steer, which sends it into that turn now, until it is steered. */
function showQueue(followUp, steering = [], lane = turnHere() && turn.lane ? turn.lane : undefined) {
  const box = $("queue");
  const sig = JSON.stringify({ followUp, steering, lane: lane || "" });
  if (box.dataset.sig === sig) return;
  box.dataset.sig = sig;
  box.replaceChildren(...followUp.map((text) => {
    const steered = steering.includes(text);
    const chip = el("span", steered ? "steering" : "", text.split("\n")[0]);
    if (steered) return chip;
    const button = el("button", "", "Steer");
    button.type = "button";
    button.title = "Send this into the running turn now";
    button.onclick = () => steer(route, text, lane, button).catch(show);
    chip.append(button);
    return chip;
  }));
  box.hidden = !followUp.length;
}
/** Steers a queued message into the running turn; what answers may take none mid-turn, and then it stays queued. */
async function steer(host, text, lane, button) {
  button.disabled = true;
  try {
    const queued = await api(host, "/conversation/steer", { method: "POST", body: lane ? { text, lane } : { text } });
    if (route === host) showQueue(queued.followUp || [], queued.steering || [], lane);
  } catch (error) {
    if (error.code !== "cannot_steer" && error.code !== "not_queued" && error.code !== "conversation_not_streaming") {
      button.disabled = false;
      throw error;
    }
    button.textContent = "Stays queued";
    button.title = error.message;
  }
}
async function readQueue(lane) {
  const host = route;
  const activeLane = lane !== undefined ? lane : (turnHere() && turn.lane ? turn.lane : null);
  const suffix = activeLane ? "?lane=" + encodeURIComponent(activeLane) : "";
  const { followUp, steering } = await api(host, "/conversation/queue" + suffix);
  if (route === host) showQueue(followUp || [], steering || [], activeLane || undefined);
  return followUp || [];
}

/** Stops the running turn; what was queued and never ran comes back to the composer. */
async function stop() {
  if (stopping) return;
  stopping = true;
  const host = route;
  const lane = focusedLaneId() || (turnHere() && turn.lane ? turn.lane : null);
  try {
    let data = null;
    try {
      data = await api(host, "/conversation/stop", { method: "POST", body: lane ? { lane } : {} });
    } catch (error) {
      if (error.code !== "conversation_not_streaming") throw error;
    }
    const withdrawn = collectWithdrawn(data);
    if (route === host) {
      if (withdrawn.length) {
        prompt.value = prependWithdrawn(withdrawn, prompt.value);
        grow();
      }
      showQueue([]);
    } else if (withdrawn.length) {
      drafts.save(host, prependWithdrawn(withdrawn, drafts.get(host)));
    }
  } finally {
    stopping = false;
  }
}

async function send(host, message, unlock, opts = {}) {
  const previous = turnHere() ? turn : null;
  const controller = new AbortController();
  const mine = { host, shown: route === host, lane: null, runningCount: 1, prior: [], messages: [], now: null, quiet: false, question: null, steps: null, abort: controller };
  fold(mine.messages, { type: "owner_message", text: message });
  // When idle, claim the turn optimistically so a transcript read crossing the request won't show the message twice.
  if (!previous) {
    turn = mine;
    if (mine.shown) {
      toBottom({ force: true });
      draw();
    }
  }
  const body = { prompt: message, requestId: opts.requestId || makeRequestId() };
  if (opts.aside) body.aside = true;
  if (opts.lane) body.lane = opts.lane;
  if (opts.viewingLane) body.viewingLane = opts.viewingLane;
  if (opts.queueIfBusy) body.queueIfBusy = true;
  let response;
  try {
    response = await request(host, "/messages", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      signal: controller.signal,
    });
  } catch (error) {
    if (turn === mine) turn = null;
    if (route === host) draw();
    throw error;
  }
  const applyEvent = (ev) => {
    if (ev.type === "start") {
      if (typeof ev.lane === "string" && ev.lane) {
        mine.lane = ev.lane;
        if (ev.lane !== "main" && mine.messages[0]) mine.messages[0].lane = ev.lane;
        if (route === host && selectedLane === "new") selectedLane = ev.lane;
      }
      if (typeof ev.runningCount === "number" && ev.runningCount > 0) mine.runningCount = ev.runningCount;
    }
    const notice = fold(mine.messages, ev);
    if (notice) mine.now = { text: notice, since: Date.now() };
    else if (ev.type === "tool_execution_start") {
      const checklist = stepsOf(ev.toolName, ev.arguments);
      if (checklist) mine.steps = checklist;
      mine.now = { text: toolCall(ev.toolName, ev.arguments), since: Date.now() };
    } else if (ev.type === "tool_execution_end" || ev.type === "pass") mine.now = null;
    else if (ev.type === "question") {
      mine.question = ev.question || null;
      mine.now = { text: "Asking you", since: Date.now() };
      mine.quiet = false;
    } else if (ev.type === "question_answered") {
      mine.question = null;
      mine.now = null;
    }
    // Words mean the ghost is answering: no busy line needed.
    if (ev.type === "text_start" || ev.type === "text_delta") mine.quiet = true;
    else if (["pass", "thinking", "tool_execution_start", "text_end", "notice", "owner_message", "question"].includes(ev.type)) mine.quiet = false;
    if (!mine.shown) return; // Drained off screen: the transcript shows it when read again.
    if (ev.type === "queue") showQueue(ev.followUp || [], ev.steering || []);
    else if (ev.type === "start" || ev.type === "question" || ev.type === "question_answered") { drawMeta(); scheduleDraw(); }
    else scheduleDraw();
  };
  const clearComposer = () => {
    if (!opts.keepComposer) {
      drafts.delete(host);
      if (route === host) {
        prompt.value = "";
        grow();
        clearTray();
      }
    }
  };
  const iter = turnEvents(response);
  let queuedOnly = false;
  try {
    if (previous) {
      const first = await iter.next();
      if (first.done) return;
      if (first.value.type === "queued") {
        queuedOnly = true;
        clearComposer();
        if (route === host) showQueue(first.value.followUp || [], first.value.steering || [], first.value.lane);
        return;
      }
      // A new parallel lane started: keep the previous lane's bubbles visible and stream the new foreground lane.
      const seq = ++liveTurnSeq;
      mine.prior = [...(previous.prior || []), ...previous.messages.map((m, i) => ({ ...m, entryId: `prev${seq}_${i}_${m.entryId}` }))];
      previous.shown = false;
      previous.abort?.abort();
      turn = mine;
      mine.shown = route === host;
      unlock();
      clearComposer();
      if (mine.shown) {
        toBottom({ force: true });
        drawMeta();
      }
      applyEvent(first.value);
    } else {
      unlock(); // The turn is under way: the composer now sends, queues, or stops.
      clearComposer();
      if (mine.shown) drawMeta();
    }
    for await (const ev of iter) {
      if (ev.type === "queued") {
        queuedOnly = true;
        if (route === host) showQueue(ev.followUp || [], ev.steering || [], ev.lane);
        return;
      }
      applyEvent(ev);
    }
  } catch (error) {
    if (error?.name !== "AbortError" || turn === mine) throw error;
  } finally {
    cancelScheduledDraw();
    if (turn === mine) {
      turn = null;
      if (route === host) {
        if (queuedOnly) draw();
        else showQueue([]);
        refresh();
      }
    }
  }
  if (queuedOnly || (turn && turn !== mine)) return;
  if (route === host) await loadConversation();
  else {
    const m = machineOf(host);
    if (m) await readSummary(m).then(renderHome, () => {});
  }
}

if (hasAppDom) {
  prompt.oninput = grow;
  prompt.onkeydown = (event) => {
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing && !matchMedia("(pointer: coarse)").matches) {
      event.preventDefault();
      submit().catch(show);
    }
  };
  $("composer").onsubmit = (event) => { event.preventDefault(); submit().catch(show); };
  $("for-you-handle-all").onclick = (event) => {
    event.preventDefault();
    event.stopPropagation();
    if (sending || !route || !owner()) return;
    const host = route;
    $("for-you").open = false;
    sending = true;
    let unlocked = false;
    const unlock = () => {
      if (unlocked) return;
      unlocked = true;
      sending = false;
      refresh();
    };
    show("");
    refresh();
    send(host, "Handle all For you items: follow `ghost help review`.", unlock, { aside: true, keepComposer: true })
      .catch(show)
      .finally(unlock);
  };
  $("for-you-refresh").onclick = (event) => {
    event.preventDefault();
    event.stopPropagation();
    if (route && owner()) loadForYou(route, null, true);
  };
  $("camera").onclick = () => $("file").click();
  $("file").onchange = () => { for (const f of $("file").files) attach(f); $("file").value = ""; };
}

// ── Start ───────────────────────────────────────────────────────────────────

/** `#add=<host>`, the link `ghost status` prints: confirm explicitly before adding or syncing alerts to an untrusted host. */
let pendingAddHost = null;
const confirmAdd = $("confirm-add");
if (hasAppDom) {
  $("confirm-add-cancel").onclick = () => {
    pendingAddHost = null;
    confirmAdd.close();
  };
  $("confirm-add-ok").onclick = () => {
    const host = pendingAddHost;
    pendingAddHost = null;
    confirmAdd.close();
    if (!host) return;
    const added = addMachine(host);
    history.replaceState(null, "", "/" + link(host));
    applyRoute();
    refreshMachine(added);
  };
}

function takeAddLink() {
  const match = /^#add=(.+)$/.exec(location.hash);
  if (!match) return false;
  let typed = match[1];
  try { typed = decodeURIComponent(typed); } catch {}
  const host = normalizeHost(typed);
  if (!host) {
    stray = null;
    history.replaceState(null, "", "/");
    $("add-form").hidden = false;
    $("add-error").textContent = `"${typed}" isn't a Tailscale machine name.`;
    return false;
  }
  if (machineOf(host)) {
    history.replaceState(null, "", "/" + link(host));
    return host;
  }
  history.replaceState(null, "", "/");
  pendingAddHost = host;
  const otherTailnet = machines.length > 0 && tailnetOf(host) !== tailnetOf(machines[0].host);
  $("confirm-add-title").textContent = `Add ${label(host)}?`;
  $("confirm-add-text").textContent = otherTailnet
    ? `This link asks to connect to ${host}, which is on a different tailnet (${tailnetOf(host)}) than your saved machines. Only add machines you own.`
    : `Connect SummonGhost to ${host}? Only add machines you own; if alerts are on, this browser will register its alert subscription with it.`;
  confirmAdd.showModal();
  return false;
}

if (hasAppDom) {
  window.addEventListener("error", (event) => errorCollector.onErrorEvent(event));
  window.addEventListener("unhandledrejection", (event) => errorCollector.onRejectionEvent(event));
  takeAddLink();
  initAccount({ onRemoteMachines: applyRemoteMachines });
  refreshAll();
  applyRoute();

  if ("serviceWorker" in navigator) navigator.serviceWorker.register("/sw.js").catch(() => {});
}
