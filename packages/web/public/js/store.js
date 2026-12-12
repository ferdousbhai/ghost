/**
 * The machine list, kept in this browser only. Storage can be missing or
 * refuse (private windows, blocked site data); the app then works for the
 * visit and forgets when closed.
 */
import { normalizeHost } from "./net.js";

const KEY = "summonghost.machines.v1";

const hosts = (value) => (Array.isArray(value) ? value.map((v) => (typeof v === "string" ? normalizeHost(v) : null)).filter(Boolean) : []);

/** `{ machines, forgotten }`: the saved machines, and hosts removed by hand that discovery must not bring back. */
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
    return { machines, forgotten: hosts(saved.forgotten) };
  } catch {
    return { machines: [], forgotten: [] };
  }
}

/** False when this browser would not keep it. */
export function save(machines, forgotten) {
  try {
    const kept = machines.map(({ host, role, ghost, seen }) => ({ host, role, ghost, seen }));
    localStorage.setItem(KEY, JSON.stringify({ machines: kept, forgotten }));
    return true;
  } catch {
    return false;
  }
}
