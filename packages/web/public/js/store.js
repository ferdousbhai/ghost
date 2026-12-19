/**
 * The machine list, kept in this browser and optionally synced to the user's
 * SummonGhost account when signed in with Google. Storage can be missing or
 * refuse (private windows, blocked site data); the app then works for the
 * visit and forgets when closed. Conversation text never lives here.
 */
import { normalizeHost } from "./net.js";

const KEY = "summonghost.machines.v1";

const hosts = (value) => (Array.isArray(value) ? value.map((v) => (typeof v === "string" ? normalizeHost(v) : null)).filter(Boolean) : []);

/** `{ machines, forgotten, updatedAt }`: saved machines and manually removed hosts. */
export function load() {
  try {
    const saved = JSON.parse(localStorage.getItem(KEY) || "{}");
    const machines = (Array.isArray(saved.machines) ? saved.machines : [])
      .map((m) => {
        const host = m && typeof m.host === "string" ? normalizeHost(m.host) : null;
        if (!host) return null;
        return {
          host,
          role: typeof m.role === "string" ? m.role : null,
          ghost: typeof m.ghost === "string" ? m.ghost : null,
          seen: typeof m.seen === "number" ? m.seen : 0,
        };
      })
      .filter(Boolean);
    const updatedAt = typeof saved.updatedAt === "number" && Number.isFinite(saved.updatedAt) ? saved.updatedAt : 0;
    return { machines, forgotten: hosts(saved.forgotten), updatedAt };
  } catch {
    return { machines: [], forgotten: [], updatedAt: 0 };
  }
}

/** False when this browser would not keep it. */
export function save(machines, forgotten, updatedAt = Date.now()) {
  try {
    const kept = machines.map(({ host, role, ghost, seen }) => ({ host, role, ghost, seen }));
    localStorage.setItem(KEY, JSON.stringify({ machines: kept, forgotten, updatedAt }));
    return true;
  } catch {
    return false;
  }
}

/**
 * Deterministic merge between local browser state and server-saved state.
 * Keeps newer metadata per host, adds machines saved on other devices, and
 * honors removals from whichever side was updated more recently.
 */
export function mergeMachines(local, remote) {
  const localUpdated = Number(local?.updatedAt) || 0;
  const remoteUpdated = Number(remote?.updatedAt) || 0;
  const localForgotten = new Set(hosts(local?.forgotten));
  const remoteForgotten = new Set(hosts(remote?.forgotten));
  const byHost = new Map();

  const ingest = (list, blocked) => {
    for (const item of Array.isArray(list) ? list : []) {
      const host = item && typeof item.host === "string" ? normalizeHost(item.host) : null;
      if (!host || blocked.has(host)) continue;
      const prev = byHost.get(host);
      const role = item.role === "owner" || item.role === "guest" ? item.role : null;
      const ghost = typeof item.ghost === "string" ? item.ghost : null;
      const seen = typeof item.seen === "number" && Number.isFinite(item.seen) ? item.seen : 0;
      if (!prev) {
        byHost.set(host, { host, role, ghost, seen });
      } else {
        byHost.set(host, {
          host,
          role: seen >= prev.seen ? (role || prev.role) : (prev.role || role),
          ghost: seen >= prev.seen ? (ghost || prev.ghost) : (prev.ghost || ghost),
          seen: Math.max(prev.seen, seen),
        });
      }
    }
  };

  // A newer remote removal drops a stale local copy; a newer local removal drops a stale remote copy.
  ingest(local?.machines, remoteUpdated > localUpdated ? remoteForgotten : new Set());
  ingest(remote?.machines, localUpdated >= remoteUpdated ? localForgotten : new Set());

  const forgotten = [...new Set([...localForgotten, ...remoteForgotten])].filter((h) => !byHost.has(h));
  return {
    machines: [...byHost.values()],
    forgotten,
    updatedAt: Math.max(localUpdated, remoteUpdated),
  };
}
