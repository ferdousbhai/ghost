/**
 * Optional cloud sync for the signed-in user's Tailscale machine list.
 * Stores only normalized .ts.net hostnames and metadata (never conversations or push keys).
 */
import { apiError, assertSameOriginIfCookie, json } from "./auth.js";
import { sanitizeMachinesPayload } from "./validate.js";

export async function handleGetMachines(user, env) {
  const row = await env.DB.prepare(
    "SELECT machines_json, forgotten_json, updated_at FROM user_machines WHERE user_id = ?1",
  ).bind(user.id).first();
  if (!row) {
    return json({ machines: [], forgotten: [], updatedAt: 0 });
  }
  let machines = [];
  let forgotten = [];
  try { machines = JSON.parse(row.machines_json); } catch {}
  try { forgotten = JSON.parse(row.forgotten_json); } catch {}
  return json({ machines, forgotten, updatedAt: row.updated_at || 0 });
}

export async function handlePutMachines(request, user, env) {
  const csrf = assertSameOriginIfCookie(request, user, env);
  if (csrf) return csrf;
  let body;
  try {
    body = await request.json();
  } catch {
    return apiError(400, "invalid_json", "Request body must be valid JSON.");
  }
  const checked = sanitizeMachinesPayload(body);
  if (!checked.ok) {
    return apiError(400, "invalid_machines", checked.error);
  }
  const now = Date.now();
  await env.DB.prepare(
    `INSERT INTO user_machines (user_id, machines_json, forgotten_json, updated_at)
     VALUES (?1, ?2, ?3, ?4)
     ON CONFLICT(user_id) DO UPDATE SET
       machines_json = excluded.machines_json,
       forgotten_json = excluded.forgotten_json,
       updated_at = excluded.updated_at`,
  ).bind(user.id, JSON.stringify(checked.machines), JSON.stringify(checked.forgotten), now).run();
  return json({ machines: checked.machines, forgotten: checked.forgotten, updatedAt: now });
}
