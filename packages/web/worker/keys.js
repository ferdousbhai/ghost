/**
 * Tinker-style API keys (`sg_live_...`) so local Ghost / for-you / training
 * scripts can authenticate to SummonGhost without browser cookies.
 * Keys are stored as SHA-256 hashes only; raw keys are returned once on creation.
 */
import { apiError, assertSameOriginIfCookie, json } from "./auth.js";
import { randomHex, randomToken, sha256Hex } from "./crypto.js";

const MAX_KEYS_PER_USER = 10;
const KEY_PREFIX = "sg_live_";

export async function getApiKeyUser(request, env, now = Date.now()) {
  if (!env?.DB) return null;
  const auth = request.headers.get("authorization") || "";
  const match = /^Bearer\s+(sg_live_[A-Za-z0-9_-]{24,96})$/.exec(auth);
  if (!match) return null;
  const keyHash = await sha256Hex(match[1]);
  const row = await env.DB.prepare(
    `SELECT k.id AS key_id, u.id, u.email, u.name, u.credit_cents
     FROM api_keys k
     JOIN users u ON u.id = k.user_id
     WHERE k.key_hash = ?1`,
  ).bind(keyHash).first();
  if (!row) return null;
  await env.DB.prepare("UPDATE api_keys SET last_used_at = ?1 WHERE id = ?2")
    .bind(now, row.key_id)
    .run()
    .catch(() => {});
  return {
    id: row.id,
    email: row.email,
    name: row.name || "",
    creditCents: Number(row.credit_cents) || 0,
    authMethod: "api_key",
  };
}

export async function handleListKeys(user, env) {
  const res = await env.DB.prepare(
    "SELECT id, name, prefix, last_used_at, created_at FROM api_keys WHERE user_id = ?1 ORDER BY created_at DESC",
  ).bind(user.id).all();
  const keys = (res?.results || []).map((k) => ({
    id: k.id,
    name: k.name,
    prefix: k.prefix,
    lastUsedAt: k.last_used_at || null,
    createdAt: k.created_at,
  }));
  return json({ keys });
}

export async function handleCreateKey(request, user, env) {
  const csrf = assertSameOriginIfCookie(request, user);
  if (csrf) return csrf;
  let body = {};
  try { body = await request.json(); } catch {}
  const name = String(body?.name || "CLI key").trim().slice(0, 60) || "CLI key";

  const countRow = await env.DB.prepare(
    "SELECT COUNT(*) AS cnt FROM api_keys WHERE user_id = ?1",
  ).bind(user.id).first();
  if ((Number(countRow?.cnt) || 0) >= MAX_KEYS_PER_USER) {
    return apiError(400, "key_limit", `At most ${MAX_KEYS_PER_USER} active API keys per account. Revoke an old key first.`);
  }

  const id = "key_" + randomHex(8);
  const rawKey = KEY_PREFIX + randomToken(32);
  const prefix = rawKey.slice(0, 16) + "...";
  const keyHash = await sha256Hex(rawKey);
  const now = Date.now();

  await env.DB.prepare(
    "INSERT INTO api_keys (id, user_id, name, prefix, key_hash, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
  ).bind(id, user.id, name, prefix, keyHash, now).run();

  return json({
    key: { id, name, prefix, createdAt: now },
    secret: rawKey,
  }, 201);
}

export async function handleDeleteKey(keyId, request, user, env) {
  const csrf = assertSameOriginIfCookie(request, user);
  if (csrf) return csrf;
  const res = await env.DB.prepare(
    "DELETE FROM api_keys WHERE id = ?1 AND user_id = ?2",
  ).bind(keyId, user.id).run();
  if (!res?.meta?.changes) {
    return apiError(404, "not_found", "API key not found.");
  }
  return json({ ok: true });
}
