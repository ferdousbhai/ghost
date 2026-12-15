/**
 * One machine's conversation as a messaging thread, worked out apart from the
 * page so it can be checked on its own (check.html): the route, the bubbles a
 * transcript makes, the last of them while the ghost's question is open, a
 * running turn folded into the same shape, the pages of a long transcript, and
 * the time on a machine's row.
 */
import { stepsOf, toolCall, toolKind } from "./tool-call.js";

/** The machine a hash names, `#/<host>`; null for the machine list. */
export function routeHost(hash) {
  const first = String(hash || "").replace(/^#\/?/, "").split("/")[0];
  try { return decodeURIComponent(first) || null; } catch { return null; }
}
export const link = (host) => "#/" + (host ? encodeURIComponent(host) : "");

/** An attachment line, `![image](attachments/<file>)`, gives its path; any other line gives null. */
export function attachmentOf(line) {
  const m = /^!\[[^\]]*\]\((attachments\/[^\s)]+)\)$/.exec(line.trim());
  return m ? m[1] : null;
}

const words = (parts) => parts.filter((p) => p.type === "text" && p.text?.trim()).map((p) => p.text).join("\n\n");

/** The app a card's item is held by, in the owner's words; an app not known is its command's name. */
const APPS = {
  files: "File", recall: "File", cloudmail: "Mail", wacli: "WhatsApp", tgcli: "Telegram", sigcli: "Signal", lastbook: "Lastbook",
};
/** An item of `icloud` is held by the app before the colon of its id: `notes:Groceries.md` by Notes. */
const ICLOUD = {
  mail: "Mail", calendar: "Calendar", contacts: "Contacts", notes: "Notes", reminders: "Reminders", photos: "Photos",
  findmy: "Find My", drive: "iCloud Drive",
};
const appOf = (source) => {
  if (source.app === "icloud") {
    const kind = String(source.id ?? "").split(":")[0];
    return Object.hasOwn(ICLOUD, kind) ? ICLOUD[kind] : "iCloud";
  }
  return Object.hasOwn(APPS, source.app) ? APPS[source.app] : source.app;
};

/** A card of one item the ghost looked at: `{ app, title, about, text }`; null for a value that is not one. */
export function card(source, locale) {
  if (typeof source?.title !== "string" || typeof source?.app !== "string") return null;
  const day = Number.isFinite(source.at) ? new Date(source.at).toLocaleDateString(locale, { day: "numeric", month: "short", year: "numeric" }) : "";
  const about = [typeof source.from === "string" ? source.from : "", day].filter(Boolean).join(" · ");
  return { app: appOf(source), title: source.title, about, text: typeof source.text === "string" ? source.text : "" };
}
const cards = (list, locale) => (Array.isArray(list) ? list : []).map((source) => card(source, locale)).filter(Boolean);

/** What the ghost did that is not what it said: a part of its working, or null for words. */
function stepOf(part) {
  if (part.type === "thinking" || part.type === "handoff") return part.text?.trim() ? { type: part.type, text: part.text.trim() } : null;
  if (part.type === "notice") {
    const text = typeof part.text === "string" ? part.text.trim() : "";
    if (!text) return null;
    const step = { type: "notice", line: text, output: (part.detail || "").trimEnd() };
    if (part.failed) step.failed = true;
    return step;
  }
  if (part.type !== "toolCall") return null;
  const kind = toolKind(part.name);
  if (kind === "steps") {
    const items = stepsOf(part.name, part.arguments);
    if (items) {
      const step = { type: "steps", line: toolCall(part.name, part.arguments), items };
      if (part.failed) step.failed = true;
      if (part.running) step.running = true;
      return step;
    }
  }
  const step = { type: "call", kind, asks: kind === "ask", line: toolCall(part.name, part.arguments), output: (part.output || "").trimEnd() };
  if (part.failed) step.failed = true;
  if (part.running) step.running = true;
  return step;
}

/**
 * Transcript messages as the bubbles a messaging thread shows, oldest first:
 *
 *   { kind: "owner", key, text, pics }     the owner's words and the photos sent with them
 *   { kind: "ghost", key, steps, text }    what the ghost said, under the working that led to it
 *                                          (`error` on a failed turn; `sources` where it looked at
 *                                          the owner's items for it: `{ cited, also }`, a card each)
 *   { kind: "hook", key, text }            what a stop hook told the ghost to go on with
 *   { kind: "inbox", key, text }           what arrived while the owner was away, as the ghost was handed it
 *
 * A ghost bubble closes at its words: working after them opens the next, so
 * each reply sits under exactly the reasoning and commands that came before it.
 */
const laneOf = (m) => (typeof m?.lane === "string" && m.lane ? m.lane : "main");
const replySnippet = (text) => {
  const first = String(text || "").split("\n").map((line) => line.trim()).find(Boolean) || "";
  return first.length > 80 ? first.slice(0, 79) + "…" : first;
};

export function thread(messages) {
  const items = [];
  const lastOwnerByLane = new Map();
  let prevLane = null;
  for (const m of messages) {
    const parts = m.content || [];
    if (m.role === "user") {
      const lines = words(parts).split("\n");
      const text = lines.filter((line) => !attachmentOf(line)).join("\n").trim(), pics = lines.map(attachmentOf).filter(Boolean);
      if (text || pics.length) {
        const lane = laneOf(m);
        items.push({ kind: "owner", key: m.entryId, text, pics });
        lastOwnerByLane.set(lane, replySnippet(text) || (pics.length ? "Photo" : ""));
        prevLane = lane;
      }
    } else if (m.role === "hook") {
      if (words(parts).trim()) items.push({ kind: "hook", key: m.entryId + ".hook", text: words(parts).trim() });
    } else if (m.role === "inbox") {
      if (words(parts).trim()) items.push({ kind: "inbox", key: m.entryId + ".inbox", text: words(parts).trim() });
    } else if (m.role === "assistant") {
      const lane = laneOf(m);
      const replyTo = prevLane !== null && prevLane !== lane ? lastOwnerByLane.get(lane) || "" : "";
      let bubble = null, n = 0;
      const open = () => {
        bubble = { kind: "ghost", key: m.entryId + "." + n++, steps: [], text: "" };
        if (n === 1 && replyTo) bubble.replyTo = replyTo;
        items.push(bubble);
      };
      for (const part of parts) {
        const step = stepOf(part);
        if (step) {
          if (!bubble || bubble.text) open();
          bubble.steps.push(step);
        } else if (part.type === "text" && part.text?.trim()) {
          if (!bubble) open();
          bubble.text += (bubble.text ? "\n\n" : "") + part.text;
        } else if (part.type === "sources" && bubble) {
          // What it looked at belongs under the answer it gave: the last words of the turn.
          const cited = cards(part.cited), also = cards(part.also);
          if (cited.length) bubble.sources = { cited, also };
        }
      }
      if (m.errorMessage) {
        if (!bubble) open();
        bubble.error = m.errorMessage;
      }
      if (bubble) prevLane = lane;
    }
  }
  return items;
}

/** What the ghost said without its question's numbered answers under it: only that exact ending is taken off. */
export function withoutAnswers(said, offered) {
  const line = (option, index) => `${index + 1}. ${option.label}${option.description ? `: ${option.description}` : ""}`;
  const numbered = offered.map(line).join("\n"), text = said.trimEnd();
  return numbered && text.endsWith(numbered) ? text.slice(0, -numbered.length).trimEnd() : said;
}

/**
 * The thread while `question` is open: its answers are buttons, so the last bubble does not list them too.
 * An answered question keeps its list: that is the record.
 */
export function asking(items, question) {
  const last = items.at(-1);
  if (!question?.options?.length || last?.kind !== "ghost") return items;
  return items.slice(0, -1).concat({ ...last, text: withoutAnswers(last.text, question.options) });
}

/** In-flight ghost bubbles from `GET /api/conversation` `activeLanes` when this page is not streaming the turn itself. */
export function activeBubbles(activeLanes) {
  if (!Array.isArray(activeLanes)) return [];
  const out = [];
  for (const lane of activeLanes) {
    if (!lane || typeof lane !== "object") continue;
    const laneId = typeof lane.lane === "string" && lane.lane ? lane.lane : String(out.length);
    const drafts = Array.isArray(lane.drafts) ? lane.drafts : (lane.draft && typeof lane.draft === "object" ? [lane.draft] : []);
    const cited = drafts
      .filter((d) => d && typeof d.app === "string" && typeof d.title === "string" && typeof d.text === "string" && d.text.trim())
      .map((d) => card({ app: d.app, id: d.id, title: `Draft · ${d.title}`, text: d.text }))
      .filter(Boolean);
    const replyTo = typeof lane.asked === "string" && lane.asked.trim() ? replySnippet(lane.asked) : "";
    const hasQuestionContext = typeof lane.questionSaid === "string" && lane.questionSaid.trim();
    if (!hasQuestionContext && Array.isArray(lane.parts) && lane.parts.length) {
      const built = thread([{ role: "assistant", entryId: "active:" + laneId, lane: laneId, content: lane.parts }]);
      if (built.length) {
        if (replyTo) built[0].replyTo = replyTo;
        if (cited.length) built.at(-1).sources = { cited, also: [] };
        out.push(...built);
        continue;
      }
    }
    const text = hasQuestionContext
      ? lane.questionSaid.trim()
      : (typeof lane.said === "string" ? lane.said.trim() : "");
    if (!text && !cited.length) continue;
    const bubble = {
      kind: "ghost",
      key: "active:" + laneId,
      steps: [],
      text,
    };
    if (replyTo) bubble.replyTo = replyTo;
    if (cited.length) bubble.sources = { cited, also: [] };
    out.push(bubble);
  }
  return out;
}

/** The folded line over a bubble's working: "Thought, read 2 files, ran 3 commands, 1 failed". */
export function worked(steps) {
  if (steps.length && steps.every((s) => s.type === "notice")) {
    return steps.map((s) => s.line).join(" · ");
  }
  const calls = steps.filter((s) => s.type === "call" && !s.asks);
  const failed = steps.filter((s) => (s.type === "call" || s.type === "steps" || s.type === "notice") && s.failed).length;
  const count = (kind) => calls.filter((s) => (s.kind || "bash") === kind).length;
  const bash = count("bash"), read = count("read"), edit = count("edit"), search = count("search");
  const subagent = count("subagent"), task = count("task"), other = count("tool");
  const did = [];
  if (steps.some((s) => s.type === "handoff")) did.push("wrote a handoff note");
  if (steps.some((s) => s.type === "thinking")) did.push("thought");
  if (steps.some((s) => s.type === "steps")) did.push("planned steps");
  if (read) did.push(read === 1 ? "read 1 file" : `read ${read} files`);
  if (edit) did.push(edit === 1 ? "edited 1 file" : `edited ${edit} files`);
  if (search) did.push(search === 1 ? "searched the web" : `searched the web ${search} times`);
  if (bash) did.push(bash === 1 ? "ran 1 command" : `ran ${bash} commands`);
  if (subagent) did.push(subagent === 1 ? "ran 1 subagent" : `ran ${subagent} subagents`);
  if (task) did.push(task === 1 ? "1 background task" : `${task} background tasks`);
  if (other) did.push(other === 1 ? "used 1 tool" : `used ${other} tools`);
  for (const n of steps.filter((s) => s.type === "notice")) did.push(n.line);
  if (failed) did.push(`${failed} failed`);
  if (steps.some((s) => s.asks)) did.push("asked you");
  const line = did.join(", ");
  return line.charAt(0).toUpperCase() + line.slice(1);
}

/**
 * Folds one turn-wire event into `messages`, in the shape the transcript will
 * give the turn once it is logged, so a running turn and a finished one draw
 * alike. Returns the daemon's notice when the event is one ("Loading the local
 * model…"): that is not reasoning, and is not kept.
 */
export function fold(messages, ev) {
  const add = (role, content) => messages.push({ role, entryId: "live" + messages.length, content });
  const said = () => {
    if (messages.at(-1)?.role !== "assistant") add("assistant", []);
    return messages.at(-1).content;
  };
  const call = () => {
    for (let i = messages.length - 1; i >= 0; i--) {
      const parts = messages[i].content;
      for (let j = parts.length - 1; j >= 0; j--) {
        if (parts[j].type === "toolCall" && parts[j].id === ev.id) return parts[j];
      }
    }
    return undefined;
  };
  if (ev.type === "pass") {
    if (messages.at(-1)?.role === "assistant" && messages.at(-1).content.length) add("assistant", []);
  } else if (ev.type === "owner_message") {
    add("user", [{ type: "text", text: ev.text }]);
  } else if (ev.type === "session_stop_continued") {
    if (typeof ev.reason === "string" && ev.reason.trim()) add("hook", [{ type: "text", text: ev.reason }]);
  } else if (ev.type === "thinking") {
    if (typeof ev.delta !== "string") return null;
    // A notice is told from reasoning by its words alone, and is never part of it.
    const trimmed = ev.delta.trimStart();
    if (["Loading the local model", "Retrying", "Handing off"].some((start) => trimmed.startsWith(start)) || trimmed.includes("quota reached; switching to ")) return ev.delta.trim();
    const parts = said(), last = parts.at(-1);
    if (last?.type === "thinking") last.text += ev.delta;
    else parts.push({ type: "thinking", text: ev.delta.trimStart() });
  } else if (ev.type === "text_start") {
    said().push({ type: "text", text: "" });
  } else if (ev.type === "text_delta") {
    if (typeof ev.delta !== "string") return null;
    const parts = said();
    if (parts.at(-1)?.type !== "text") parts.push({ type: "text", text: "" });
    parts.at(-1).text += ev.delta;
  } else if (ev.type === "tool_execution_start") {
    said().push({ type: "toolCall", id: ev.id, name: ev.toolName, arguments: ev.arguments, running: true });
  } else if (ev.type === "tool_execution_update" || ev.type === "tool_execution_end") {
    // What it has printed lately while it runs, then all of it.
    const part = call(), ended = ev.type === "tool_execution_end";
    if (!part) return null;
    part.output = (ended ? ev.output ?? ev.summary : ev.summary) || "";
    if (ended) {
      delete part.running;
      if (ev.isError) part.failed = true;
    }
  } else if (ev.type === "notice") {
    if (typeof ev.text === "string" && ev.text.trim()) {
      const part = { type: "notice", text: ev.text.trim() };
      if (typeof ev.detail === "string" && ev.detail.trim()) part.detail = ev.detail;
      if (ev.failed) part.failed = true;
      said().push(part);
    }
  } else if (ev.type === "sources") {
    said().push({ type: "sources", cited: ev.cited, also: ev.also });
  } else if (ev.type === "error" && ev.reason !== "aborted") {
    said();
    messages.at(-1).errorMessage = ev.errorMessage || ev.reason;
  }
  return null;
}

/** How many messages the thread reads at a time. */
export const PAGE = 30;
/** Where the newest page of `total` messages starts, counted from the oldest. */
export const newestOffset = (total, size = PAGE) => Math.max(0, total - size);
/** The page before the one starting at `offset`, `{ offset, limit }`; null at the oldest message. */
export const olderPage = (offset, size = PAGE) => (offset > 0 ? { offset: Math.max(0, offset - size), limit: Math.min(size, offset) } : null);

/** A time as a chat list shows it: the hour today, then "Yesterday", the weekday, the date. Empty for none. */
export function when(time, now = Date.now(), locale) {
  const then = new Date(time || NaN);
  if (Number.isNaN(then.getTime())) return "";
  const midnight = (date) => new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
  const days = Math.round((midnight(new Date(now)) - midnight(then)) / 86400000);
  if (days <= 0) return then.toLocaleTimeString(locale, { hour: "numeric", minute: "2-digit" });
  if (days === 1) return "Yesterday";
  if (days < 7) return then.toLocaleDateString(locale, { weekday: "long" });
  return then.toLocaleDateString(locale, { dateStyle: "short" });
}

/**
 * A turn's events, each once and in order, from the one response that carries
 * the turn. Its last is `done` or `error`; a response that ends without one broke.
 */
export async function* turnEvents(response) {
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    let index;
    while ((index = buffer.indexOf("\n\n")) >= 0) {
      const frame = buffer.slice(0, index);
      buffer = buffer.slice(index + 2);
      const line = frame.split("\n").find((l) => l.startsWith("data: "));
      if (line) yield JSON.parse(line.slice(6));
    }
  }
}
