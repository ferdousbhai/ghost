/**
 * Zero-dependency unit and contract tests for packages/web/worker/*.js.
 * Runs via `node --test packages/web/worker/test.mjs`.
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { OAUTH_COOKIE, SESSION_COOKIE } from "./auth.js";
import { verifyStripeSignature } from "./billing.js";
import { sha256Hex, signGcpJwt, signToken, timingSafeEqual, verifyToken } from "./crypto.js";
import { handleRequest } from "./index.js";
import {
  computeFinalCharge,
  estimateRunQuote,
  MAX_TOPUP_CENTS,
  MIN_TOPUP_CENTS,
  normalizeHost,
  parseTopupCents,
  QUICK_TOPUP_DOLLARS,
  sanitizeMachinesPayload,
  validateTrainingShard,
} from "./validate.js";

/** Minimal in-memory D1 + R2 mock covering the exact SQL queries used by the Worker. */
function makeEnv(extra = {}) {
  const users = new Map();
  const usersBySub = new Map();
  const sessions = new Map();
  const apiKeys = new Map();
  const ledger = [];
  const ledgerByExt = new Set();
  const userMachines = new Map();
  const runs = new Map();
  const events = [];
  let eventSeq = 0;
  const r2 = new Map();

  const execSql = (sql, params) => {
    const q = sql.replace(/\s+/g, " ").trim();
    if (q.startsWith("SELECT u.id, u.email, u.name, u.credit_cents, s.expires_at FROM sessions s")) {
      const s = sessions.get(params[0]);
      if (!s || s.expires_at <= params[1]) return null;
      const u = users.get(s.user_id);
      return u ? { id: u.id, email: u.email, name: u.name, credit_cents: u.credit_cents, expires_at: s.expires_at } : null;
    }
    if (q.startsWith("SELECT k.id AS key_id, u.id, u.email, u.name, u.credit_cents FROM api_keys k")) {
      const k = [...apiKeys.values()].find((x) => x.key_hash === params[0]);
      if (!k) return null;
      const u = users.get(k.user_id);
      return u ? { key_id: k.id, id: u.id, email: u.email, name: u.name, credit_cents: u.credit_cents } : null;
    }
    if (q.startsWith("UPDATE api_keys SET last_used_at")) {
      const k = apiKeys.get(params[1]);
      if (k) k.last_used_at = params[0];
      return { success: true, meta: { changes: k ? 1 : 0 } };
    }
    if (q.startsWith("SELECT id, name, prefix, last_used_at, created_at FROM api_keys")) {
      return { results: [...apiKeys.values()].filter((k) => k.user_id === params[0]).sort((a, b) => b.created_at - a.created_at) };
    }
    if (q.startsWith("SELECT COUNT(*) AS cnt FROM api_keys")) {
      const cnt = [...apiKeys.values()].filter((k) => k.user_id === params[0]).length;
      return { cnt };
    }
    if (q.startsWith("INSERT INTO api_keys")) {
      apiKeys.set(params[0], { id: params[0], user_id: params[1], name: params[2], prefix: params[3], key_hash: params[4], last_used_at: null, created_at: params[5] });
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("DELETE FROM api_keys WHERE id = ?1 AND user_id = ?2")) {
      const k = apiKeys.get(params[0]);
      const ok = Boolean(k && k.user_id === params[1]);
      if (ok) apiKeys.delete(params[0]);
      return { success: true, meta: { changes: ok ? 1 : 0 } };
    }
    if (q.startsWith("SELECT credit_cents FROM users WHERE id = ?1")) {
      const u = users.get(params[0]);
      return u ? { credit_cents: u.credit_cents } : null;
    }
    if (q.startsWith("SELECT id, email FROM users WHERE email = ?1")) {
      const u = [...users.values()].find((x) => x.email === params[0]);
      return u ? { id: u.id, email: u.email } : null;
    }
    if (q.startsWith("SELECT id FROM users WHERE id = ?1")) {
      const u = users.get(params[0]);
      return u ? { id: u.id } : null;
    }
    if (q.startsWith("SELECT id FROM users WHERE google_sub")) {
      const u = usersBySub.get(params[0]);
      return u ? { id: u.id } : null;
    }
    if (q.startsWith("INSERT INTO users")) {
      const u = { id: params[0], google_sub: params[1], email: params[2], name: params[3], credit_cents: 0, created_at: params[4], updated_at: params[5] };
      users.set(u.id, u);
      usersBySub.set(u.google_sub, u);
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("UPDATE users SET email")) {
      const u = users.get(params[3]);
      if (u) { u.email = params[0]; u.name = params[1]; u.updated_at = params[2]; }
      return { success: true, meta: { changes: u ? 1 : 0 } };
    }
    if (q.startsWith("UPDATE users SET credit_cents = credit_cents - ?1")) {
      const u = users.get(params[2]);
      if (!u || u.credit_cents < params[0]) return { success: true, meta: { changes: 0 } };
      u.credit_cents -= params[0];
      u.updated_at = params[1];
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("UPDATE users SET credit_cents = credit_cents + ?1")) {
      const u = users.get(params[2]);
      if (!u) return { success: true, meta: { changes: 0 } };
      u.credit_cents += params[0];
      u.updated_at = params[1];
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("SELECT id FROM credit_ledger WHERE external_ref = ?1")) {
      return ledgerByExt.has(params[0]) ? { id: "dup" } : null;
    }
    if (q.startsWith("INSERT INTO credit_ledger (id, user_id, kind, amount_cents, balance_after_cents, run_id, note, created_at)")) {
      ledger.push({ id: params[0], user_id: params[1], kind: params[2], amount_cents: params[3], balance_after_cents: params[4], run_id: params[5], external_ref: null, note: params[6], created_at: params[7] });
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("INSERT INTO credit_ledger (id, user_id, kind, amount_cents, balance_after_cents, run_id, external_ref, note, created_at)")) {
      if (params[5] && ledgerByExt.has(params[5])) throw new Error("UNIQUE constraint failed: credit_ledger.external_ref");
      if (params[5]) ledgerByExt.add(params[5]);
      ledger.push({ id: params[0], user_id: params[1], kind: params[2], amount_cents: params[3], balance_after_cents: params[4], run_id: "", external_ref: params[5], note: params[6], created_at: params[7] });
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("SELECT id, kind, amount_cents, balance_after_cents, run_id, note, created_at FROM credit_ledger")) {
      return { results: ledger.filter((l) => l.user_id === params[0]).slice(-30).reverse() };
    }
    if (q.startsWith("DELETE FROM sessions WHERE expires_at")) {
      for (const [k, s] of sessions) if (s.expires_at <= params[0]) sessions.delete(k);
      return { success: true };
    }
    if (q.startsWith("INSERT INTO sessions")) {
      sessions.set(params[0], { id_hash: params[0], user_id: params[1], expires_at: params[2], created_at: params[3] });
      return { success: true };
    }
    if (q.startsWith("DELETE FROM sessions WHERE id_hash")) {
      sessions.delete(params[0]);
      return { success: true };
    }
    if (q.startsWith("SELECT machines_json, forgotten_json, updated_at FROM user_machines")) {
      return userMachines.get(params[0]) || null;
    }
    if (q.startsWith("INSERT INTO user_machines")) {
      userMachines.set(params[0], { user_id: params[0], machines_json: params[1], forgotten_json: params[2], updated_at: params[3] });
      return { success: true };
    }
    if (q.startsWith("SELECT id, target_model, checkpoint_key FROM training_runs WHERE id = ?1 AND user_id = ?2")) {
      const r = runs.get(params[0]);
      return r && r.user_id === params[1] ? { id: r.id, target_model: r.target_model, checkpoint_key: r.checkpoint_key } : null;
    }
    if (q.startsWith("SELECT checkpoint_key, target_model FROM training_runs WHERE id = ?1 AND user_id = ?2")) {
      const r = runs.get(params[0]);
      return r && r.user_id === params[1] ? { checkpoint_key: r.checkpoint_key, target_model: r.target_model } : null;
    }
    if (q.startsWith("SELECT checkpoint_key FROM training_runs WHERE id = ?1 AND user_id = ?2")) {
      const r = runs.get(params[0]);
      return r && r.user_id === params[1] ? { checkpoint_key: r.checkpoint_key } : null;
    }
    if (q.startsWith("SELECT id FROM training_runs WHERE user_id = ?1 AND status IN")) {
      for (const r of runs.values()) {
        if (r.user_id === params[0] && ["queued", "provisioning", "training", "evaluating", "uploading"].includes(r.status)) {
          return { id: r.id };
        }
      }
      return null;
    }
    if (q.startsWith("INSERT INTO training_runs")) {
      const row = {
        id: params[0], user_id: params[1], label: params[2], target_model: params[3],
        base_model: params[4], quantization: params[5], gpu_tier: params[6],
        epochs: params[7], parent_run_id: params[8],
        gcp_project: params[9], gcp_zone: params[10], gcp_vm_name: "",
        status: "provisioning", progress_pct: 2, stage_text: params[11],
        shard_key: params[12], shard_rows: params[13], shard_bytes: params[14],
        estimated_tokens: params[15], actual_tokens: 0, rate_cents_per_m: params[16],
        reserved_cents: params[17], billed_cents: 0, is_house: params[18], settled_at: null,
        artifact_key: "", artifact_bytes: 0, artifact_sha256: "", artifact_filename: "",
        checkpoint_key: "", checkpoint_bytes: 0,
        report_json: "", error_text: "", run_token_hash: params[19],
        created_at: params[20], updated_at: params[20], finished_at: null,
      };
      runs.set(row.id, row);
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("UPDATE training_runs SET settled_at = ?1")) {
      const r = runs.get(params[3]);
      if (!r || r.settled_at !== null) return { success: true, meta: { changes: 0 } };
      r.settled_at = params[0];
      r.billed_cents = params[1];
      if (params[2] > r.actual_tokens) r.actual_tokens = params[2];
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("UPDATE training_runs SET gcp_project")) {
      const r = runs.get(params[4]);
      if (r) { r.gcp_project = params[0]; r.gcp_zone = params[1]; r.gcp_vm_name = params[2]; r.updated_at = params[3]; }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET status = 'cancelled'")) {
      const r = runs.get(params[1]);
      if (r) { r.status = "cancelled"; r.stage_text = "Cancelled"; r.updated_at = params[0]; r.finished_at = params[0]; }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET status = 'failed', stage_text = 'VM launch failed'")) {
      const r = runs.get(params[2]);
      if (r) { r.status = "failed"; r.stage_text = "VM launch failed"; r.error_text = params[0]; r.shard_key = ""; r.updated_at = params[1]; r.finished_at = params[1]; }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET status = ?1, progress_pct = ?2, actual_tokens = ?3")) {
      const r = runs.get(params[8]);
      if (r) {
        r.status = params[0]; r.progress_pct = params[1]; r.actual_tokens = params[2]; r.stage_text = params[3];
        r.error_text = params[4]; r.report_json = params[5]; r.updated_at = params[6]; r.finished_at = params[7];
      }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET artifact_key = ?1")) {
      const r = runs.get(params[5]);
      if (r) {
        r.artifact_key = params[0]; r.artifact_filename = params[1];
        r.artifact_bytes = params[2]; r.artifact_sha256 = params[3]; r.updated_at = params[4];
      }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET checkpoint_key = ?1")) {
      const r = runs.get(params[3]);
      if (r) { r.checkpoint_key = params[0]; r.checkpoint_bytes = params[1]; r.updated_at = params[2]; }
      return { success: true };
    }
    if (q.startsWith("SELECT * FROM training_runs WHERE id = ?1 AND user_id = ?2")) {
      const r = runs.get(params[0]);
      return r && r.user_id === params[1] ? { ...r } : null;
    }
    if (q.startsWith("SELECT * FROM training_runs WHERE id = ?1")) {
      const r = runs.get(params[0]);
      return r ? { ...r } : null;
    }
    if (q.startsWith("SELECT artifact_key, artifact_filename FROM training_runs")) {
      const r = runs.get(params[0]);
      return r && r.user_id === params[1] ? { artifact_key: r.artifact_key, artifact_filename: r.artifact_filename } : null;
    }
    if (q.startsWith("SELECT * FROM training_runs WHERE user_id = ?1 ORDER BY")) {
      const list = [...runs.values()].filter((r) => r.user_id === params[0]).sort((a, b) => b.created_at - a.created_at);
      return { results: list.map((r) => ({ ...r })) };
    }
    if (q.startsWith("DELETE FROM training_runs WHERE id = ?1 AND user_id = ?2")) {
      const r = runs.get(params[0]);
      if (r && r.user_id === params[1]) runs.delete(params[0]);
      return { success: true };
    }
    if (q.startsWith("INSERT INTO training_events")) {
      events.push({ id: ++eventSeq, run_id: params[0], level: params[1], message: params[2], created_at: params[3] });
      return { success: true };
    }
    if (q.startsWith("SELECT id, level, message, created_at FROM training_events")) {
      return { results: events.filter((e) => e.run_id === params[0]).slice(-50).reverse() };
    }
    throw new Error("Unhandled mock SQL: " + q);
  };

  const DB = {
    prepare(sql) {
      let params = [];
      return {
        bind(...args) { params = args; return this; },
        async first() { return execSql(sql, params); },
        async all() { return execSql(sql, params); },
        async run() { return execSql(sql, params); },
        _exec() { return execSql(sql, params); },
      };
    },
    async batch(stmts) {
      return stmts.map((s) => s._exec());
    },
  };

  const TRAINING_BUCKET = {
    async put(key, value) {
      const bytes = typeof value === "string"
        ? new TextEncoder().encode(value)
        : new Uint8Array(await new Response(value).arrayBuffer());
      r2.set(key, bytes);
      return { key, size: bytes.byteLength };
    },
    async get(key) {
      const bytes = r2.get(key);
      if (!bytes) return null;
      return { size: bytes.byteLength, body: new Response(bytes).body };
    },
    async delete(key) {
      r2.delete(key);
    },
  };

  return {
    DB,
    TRAINING_BUCKET,
    ASSETS: { fetch: async () => new Response("static-asset", { status: 200 }) },
    SESSION_SECRET: "test-session-secret-0123456789abcdef",
    GOOGLE_CLIENT_ID: "test-client-id.apps.googleusercontent.com",
    GOOGLE_CLIENT_SECRET: "test-client-secret",
    STRIPE_SECRET_KEY: "sk_test_fake",
    STRIPE_WEBHOOK_SECRET: "whsec_test_secret_12345",
    GCP_PROJECT: "gen-lang-client-0701601401",
    GCP_ZONE: "asia-southeast1-b",
    HOUSE_CREDIT_EMAILS: "owner@example.com",
    _store: { users, sessions, apiKeys, ledger, userMachines, runs, events, r2 },
    ...extra,
  };
}

async function makeFakeSaJson() {
  const pair = await crypto.subtle.generateKey(
    { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
    true,
    ["sign", "verify"],
  );
  const pkcs8 = new Uint8Array(await crypto.subtle.exportKey("pkcs8", pair.privateKey));
  let bin = "";
  for (let i = 0; i < pkcs8.length; i += 0x8000) bin += String.fromCharCode(...pkcs8.subarray(i, i + 0x8000));
  return JSON.stringify({
    client_email: "summonghost-trainer@gen-lang-client-0701601401.iam.gserviceaccount.com",
    private_key: `-----BEGIN PRIVATE KEY-----\n${btoa(bin)}\n-----END PRIVATE KEY-----`,
  });
}

async function signStripeHeader(secret, rawBody, ts = Math.floor(Date.now() / 1000)) {
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey("raw", enc.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const sig = new Uint8Array(await crypto.subtle.sign("HMAC", key, enc.encode(`${ts}.${rawBody}`)));
  const hex = Array.from(sig, (b) => b.toString(16).padStart(2, "0")).join("");
  return `t=${ts},v1=${hex}`;
}

function makeChatMlShard(n = 20, pad = "") {
  return Array.from({ length: n }, (_, i) => JSON.stringify({
    messages: [
      { role: "system", content: "You are Ghost." },
      { role: "user", content: `Check synthetic reminder ${i} ${pad}` },
      { role: "assistant", content: `Done checking synthetic reminder ${i}.` },
    ],
  })).join("\n");
}

function extractCookie(res, name) {
  const list = typeof res.headers.getSetCookie === "function"
    ? res.headers.getSetCookie()
    : [res.headers.get("set-cookie") || ""];
  for (const h of list) {
    const m = new RegExp(`^${name}=([^;]*)`).exec(h);
    if (m) return m[1];
  }
  return "";
}

test("crypto tokens sign, verify, expire, and compare timing-safely", async () => {
  const tok = await signToken("secret-key", { state: "abc", exp: Date.now() + 60_000 });
  const ok = await verifyToken("secret-key", tok);
  assert.equal(ok?.state, "abc");
  assert.equal(await verifyToken("wrong-key", tok), null);
  const expired = await signToken("secret-key", { state: "old", exp: Date.now() - 10 });
  assert.equal(await verifyToken("secret-key", expired), null);
  assert.equal(timingSafeEqual("abc", "abc"), true);
  assert.equal(timingSafeEqual("abc", "abd"), false);
  assert.equal(timingSafeEqual("abc", "ab"), false);
});

test("RS256 GCP JWT signs a real PKCS#8 RSA key cleanly", async () => {
  const sa = JSON.parse(await makeFakeSaJson());
  const jwt = await signGcpJwt(sa, "https://www.googleapis.com/auth/compute");
  assert.equal(jwt.split(".").length, 3);
});

test("90%-margin token quotes and settlement charge rules hold under all outcomes", () => {
  const q08 = estimateRunQuote({ targetModel: "ghost-decision-0.8b", gpuTier: "l4-spot", shardBytes: 500_000, epochs: 3 });
  assert.equal(q08.rateCentsPerM, 150);
  assert.equal(q08.reservedCents, 150); // hits $1.50 minimum
  const qE2b = estimateRunQuote({ targetModel: "ghost-agent-e2b", gpuTier: "l4-spot", shardBytes: 3_000_000, epochs: 3 });
  assert.equal(qE2b.rateCentsPerM, 350);
  assert.ok(qE2b.reservedCents > 350);
  const qStd = estimateRunQuote({ targetModel: "ghost-agent-e2b", gpuTier: "l4-standard", shardBytes: 100_000, epochs: 3 });
  assert.equal(qStd.rateCentsPerM, 525);
  assert.equal(qStd.reservedCents, 525);

  // Settlement rules
  assert.equal(computeFinalCharge({ actualTokens: 1_500_000, rateCentsPerM: 400, minCents: 400, reservedCents: 1000, outcome: "succeeded", vmBooted: true }), 600);
  assert.equal(computeFinalCharge({ actualTokens: 5_000_000, rateCentsPerM: 400, minCents: 400, reservedCents: 1000, outcome: "succeeded", vmBooted: true }), 1000);
  assert.equal(computeFinalCharge({ actualTokens: 0, rateCentsPerM: 400, minCents: 400, reservedCents: 1000, outcome: "launch_failed", vmBooted: false }), 0);
  assert.equal(computeFinalCharge({ actualTokens: 500_000, rateCentsPerM: 400, minCents: 400, reservedCents: 1000, outcome: "preempted", vmBooted: true }), 0);
  assert.equal(computeFinalCharge({ actualTokens: 0, rateCentsPerM: 400, minCents: 400, reservedCents: 1000, outcome: "cancelled", vmBooted: true }), 25);
  assert.equal(computeFinalCharge({ actualTokens: 0, rateCentsPerM: 400, minCents: 400, reservedCents: 1000, outcome: "cancelled", vmBooted: false }), 0);
});

test("hostname and shard validators block non-tailnet hosts and unredacted secrets/PII", () => {
  assert.equal(normalizeHost("desk.tail1234.ts.net"), "desk.tail1234.ts.net");
  assert.equal(normalizeHost("evil.example.com"), null);
  const cleaned = sanitizeMachinesPayload({
    machines: [
      { host: "desk.tail1234.ts.net", role: "owner", ghost: "ghost", seen: 1234, extra: "drop" },
      { host: "evil.com", role: "owner", ghost: "ghost", seen: 1 },
    ],
    forgotten: ["old.tail1234.ts.net", "desk.tail1234.ts.net", "bad"],
  });
  assert.equal(cleaned.ok, true);
  assert.deepEqual(cleaned.machines, [{ host: "desk.tail1234.ts.net", role: "owner", ghost: "ghost", seen: 1234 }]);
  assert.deepEqual(cleaned.forgotten, ["old.tail1234.ts.net"]);

  assert.equal(validateTrainingShard(makeChatMlShard(20), "ghost-agent-e2b").ok, true);
  const secretLeak = JSON.stringify({ messages: [{ role: "user", content: "key AIzaSyA12345678901234567890123456789012345" }, { role: "assistant", content: "ok" }] });
  assert.equal(validateTrainingShard(secretLeak, "ghost-agent-e2b").ok, false);
  const emailLeak = JSON.stringify({ messages: [{ role: "user", content: "mail realperson@gmail.com" }, { role: "assistant", content: "ok" }] });
  assert.equal(validateTrainingShard(emailLeak, "ghost-agent-e2b").ok, false);
  const safeExample = JSON.stringify({ messages: [{ role: "user", content: "mail dana@example.com" }, { role: "assistant", content: "ok" }] });
  assert.equal(validateTrainingShard(safeExample, "ghost-agent-e2b").ok, true);
});

test("Google OAuth signup grants $0 free credit, syncs machines, enforces CSRF, and logs out", async () => {
  const env = makeEnv();
  const startRes = await handleRequest(new Request("https://summonghost.com/auth/google?next=/%23/train"), env);
  assert.equal(startRes.status, 302);
  const loc = new URL(startRes.headers.get("location"));
  const oauthCookie = extractCookie(startRes, OAUTH_COOKIE);
  const state = loc.searchParams.get("state");

  const mockFetch = async (url) => {
    if (String(url).includes("oauth2.googleapis.com/token")) return new Response(JSON.stringify({ access_token: "ya29.test" }), { status: 200 });
    if (String(url).includes("openidconnect.googleapis.com/v1/userinfo")) {
      return new Response(JSON.stringify({ sub: "google-sub-1", email: "buyer@example.com", email_verified: true, name: "Buyer" }), { status: 200 });
    }
    throw new Error("unexpected fetch: " + url);
  };

  const cbRes = await handleRequest(
    new Request(`https://summonghost.com/auth/google/callback?code=code123&state=${encodeURIComponent(state)}`, {
      headers: { cookie: `${OAUTH_COOKIE}=${oauthCookie}` },
    }),
    env,
    {},
    mockFetch,
  );
  assert.equal(cbRes.status, 302);
  const sessionCookie = extractCookie(cbRes, SESSION_COOKIE);
  assert.equal(env._store.sessions.has(await sha256Hex(sessionCookie)), true);

  // New user starts with strictly $0 free credit
  const me = await (await handleRequest(new Request("https://summonghost.com/api/me", { headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}` } }), env)).json();
  assert.equal(me.creditCents, 0);
  assert.equal(me.isHouse, false);

  // Cross-origin PUT blocked
  const csrfRes = await handleRequest(
    new Request("https://summonghost.com/api/account/machines", {
      method: "PUT",
      headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}`, origin: "https://evil.example", "content-type": "application/json" },
      body: JSON.stringify({ machines: [], forgotten: [] }),
    }),
    env,
  );
  assert.equal(csrfRes.status, 403);

  // Same-origin machine sync works
  const putRes = await handleRequest(
    new Request("https://summonghost.com/api/account/machines", {
      method: "PUT",
      headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ machines: [{ host: "desk.tail1234.ts.net", role: "owner", ghost: "ghost", seen: 42 }], forgotten: ["old.tail1234.ts.net"] }),
    }),
    env,
  );
  assert.equal(putRes.status, 200);

  // Logout destroys session
  await handleRequest(
    new Request("https://summonghost.com/auth/logout", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}`, origin: "https://summonghost.com" },
    }),
    env,
  );
  const after = await handleRequest(new Request("https://summonghost.com/api/account/machines", { headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}` } }), env);
  assert.equal(after.status, 401);
});

test("custom top-up validation, GET /api/billing bounds, Stripe Checkout dynamic unit_amount, and exact amount_cents webhook", async () => {
  assert.equal(MIN_TOPUP_CENTS, 500);
  assert.equal(MAX_TOPUP_CENTS, 50000);
  assert.deepEqual(QUICK_TOPUP_DOLLARS, [5, 20, 50]);

  assert.deepEqual(parseTopupCents({ amountDollars: 5 }), { ok: true, amountCents: 500 });
  assert.deepEqual(parseTopupCents({ amountDollars: 17 }), { ok: true, amountCents: 1700 });
  assert.deepEqual(parseTopupCents({ amountDollars: 500 }), { ok: true, amountCents: 50000 });
  assert.deepEqual(parseTopupCents({ amountCents: 2500 }), { ok: true, amountCents: 2500 });
  assert.deepEqual(parseTopupCents({ packId: "pack_10" }), { ok: true, amountCents: 1000 });
  assert.equal(parseTopupCents({ amountDollars: 4 }).ok, false);
  assert.equal(parseTopupCents({ amountDollars: 501 }).ok, false);
  assert.equal(parseTopupCents({ amountDollars: 12.5 }).ok, false);
  assert.equal(parseTopupCents({ amountDollars: Number.NaN }).ok, false);
  assert.equal(parseTopupCents({ amountCents: 499 }).ok, false);
  assert.equal(parseTopupCents({ amountCents: 50001 }).ok, false);
  assert.equal(parseTopupCents({ amountCents: 1000.5 }).ok, false);
  assert.equal(parseTopupCents({ packId: "pack_999" }).ok, false);

  const env = makeEnv();
  const rawSess = "topup_session_0123456789abcdefghijklmnopqrstuvwxyz";
  env._store.users.set("usr_topup", { id: "usr_topup", google_sub: "sub-topup", email: "topup@example.com", name: "Topup", credit_cents: 0 });
  env._store.sessions.set(await sha256Hex(rawSess), { id_hash: await sha256Hex(rawSess), user_id: "usr_topup", expires_at: Date.now() + 60_000 });

  const billingRes = await handleRequest(
    new Request("https://summonghost.com/api/billing", { headers: { cookie: `${SESSION_COOKIE}=${rawSess}` } }),
    env,
  );
  assert.equal(billingRes.status, 200);
  const billingData = await billingRes.json();
  assert.equal(billingData.minTopupCents, 500);
  assert.equal(billingData.maxTopupCents, 50000);
  assert.deepEqual(billingData.quickTopupDollars, [5, 20, 50]);

  const meRes = await handleRequest(
    new Request("https://summonghost.com/api/me", { headers: { cookie: `${SESSION_COOKIE}=${rawSess}` } }),
    env,
  );
  const meData = await meRes.json();
  assert.equal(meData.minTopupCents, 500);
  assert.equal(meData.maxTopupCents, 50000);
  assert.deepEqual(meData.quickTopupDollars, [5, 20, 50]);

  // Valid custom amounts: $5, $17, $500, plus integer amountCents and legacy packId
  for (const [payload, expectedCents, expectedLabel] of [
    [{ amountDollars: 5 }, 500, "$5"],
    [{ amountDollars: 17 }, 1700, "$17"],
    [{ amountDollars: 500 }, 50000, "$500"],
    [{ amountCents: 1700 }, 1700, "$17"],
    [{ packId: "pack_25" }, 2500, "$25"],
  ]) {
    let seenBody = null;
    const res = await handleRequest(
      new Request("https://summonghost.com/api/billing/checkout", {
        method: "POST",
        headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
        body: JSON.stringify(payload),
      }),
      env,
      {},
      async (url, init) => {
        assert.ok(String(url).includes("api.stripe.com/v1/checkout/sessions"));
        seenBody = new URLSearchParams(init.body.toString());
        return new Response(JSON.stringify({ id: `cs_${expectedCents}`, url: `https://checkout.stripe.com/c/pay/cs_${expectedCents}` }), { status: 200 });
      },
    );
    assert.equal(res.status, 200, `accepted ${JSON.stringify(payload)}`);
    const data = await res.json();
    assert.equal(data.amountCents, expectedCents);
    assert.equal(seenBody.get("line_items[0][price_data][unit_amount]"), String(expectedCents));
    assert.equal(seenBody.get("line_items[0][price_data][product_data][name]"), `Ghost Training Credits (${expectedLabel})`);
    assert.equal(seenBody.get("metadata[user_id]"), "usr_topup");
    assert.equal(seenBody.get("metadata[amount_cents]"), String(expectedCents));
    assert.equal(seenBody.get("payment_intent_data[metadata][user_id]"), "usr_topup");
    assert.equal(seenBody.get("payment_intent_data[metadata][amount_cents]"), String(expectedCents));
  }

  // Invalid amounts rejected with 400 before calling Stripe
  for (const badBody of [
    JSON.stringify({ amountDollars: 4 }),
    JSON.stringify({ amountDollars: 501 }),
    JSON.stringify({ amountDollars: 12.5 }),
    JSON.stringify({ amountDollars: "NaN" }),
    JSON.stringify({ amountDollars: null }),
    JSON.stringify({ amountCents: 400 }),
    JSON.stringify({ amountCents: 50001 }),
    JSON.stringify({ amountCents: 1700.5 }),
    JSON.stringify({ amountDollars: 10, amountCents: 2000 }),
    JSON.stringify({ packId: "pack_unknown" }),
    JSON.stringify({}),
    "not-json",
  ]) {
    const res = await handleRequest(
      new Request("https://summonghost.com/api/billing/checkout", {
        method: "POST",
        headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
        body: badBody,
      }),
      env,
      {},
      async () => { throw new Error("Stripe must not be called for invalid checkout amount"); },
    );
    assert.equal(res.status, 400, `rejected ${badBody}`);
  }

  // Webhook credits exact metadata.amount_cents (e.g. $17 = 1700 cents) idempotently
  const whPayload = JSON.stringify({
    id: "evt_custom_17",
    type: "checkout.session.completed",
    data: { object: { id: "cs_custom_17", payment_status: "paid", client_reference_id: "usr_topup", metadata: { user_id: "usr_topup", amount_cents: "1700" } } },
  });
  const sig = await signStripeHeader(env.STRIPE_WEBHOOK_SECRET, whPayload);
  for (let i = 0; i < 2; i++) {
    const whRes = await handleRequest(
      new Request("https://summonghost.com/api/billing/webhook", {
        method: "POST",
        headers: { "stripe-signature": sig },
        body: whPayload,
      }),
      env,
    );
    assert.equal(whRes.status, 200);
  }
  assert.equal(env._store.users.get("usr_topup").credit_cents, 1700);
  assert.equal(env._store.ledger.at(-1).note, "Stripe credit top-up ($17)");
});

test("zero-free-compute gate, Stripe Checkout + idempotent webhook, SG_API_KEY, reserve/settle, and LoRA checkpoint resume", async () => {
  const saJson = await makeFakeSaJson();
  const env = makeEnv({ GCP_SERVICE_ACCOUNT_JSON: saJson });
  const rawSess = "buyer_session_0123456789abcdefghijklmnopqrstuvwxyz";
  env._store.users.set("usr_buyer", { id: "usr_buyer", google_sub: "sub-buyer", email: "buyer@example.com", name: "Buyer", credit_cents: 0 });
  env._store.sessions.set(await sha256Hex(rawSess), { id_hash: await sha256Hex(rawSess), user_id: "usr_buyer", expires_at: Date.now() + 60_000 });

  // 1. $0 balance user CANNOT train or store shards in R2 -> 402 payment_required
  const denied = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-agent-e2b", quantization: "Q4_K_M", gpuTier: "l4-spot", shardText: makeChatMlShard(20) }),
    }),
    env,
  );
  assert.equal(denied.status, 402);
  const deniedBody = await denied.json();
  assert.equal(deniedBody.error.code, "insufficient_credits");
  assert.equal(env._store.r2.size, 0, "zero R2 writes for unpaid request");

  // 2. User creates Stripe Checkout session for custom $10 top-up
  const checkoutRes = await handleRequest(
    new Request("https://summonghost.com/api/billing/checkout", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ amountDollars: 10 }),
    }),
    env,
    {},
    async (url, init) => {
      assert.ok(String(url).includes("api.stripe.com/v1/checkout/sessions"));
      assert.equal(init.method, "POST");
      const params = new URLSearchParams(init.body.toString());
      assert.equal(params.get("line_items[0][price_data][unit_amount]"), "1000");
      assert.equal(params.get("metadata[amount_cents]"), "1000");
      return new Response(JSON.stringify({ id: "cs_test_123", url: "https://checkout.stripe.com/c/pay/cs_test_123" }), { status: 200 });
    },
  );
  assert.equal(checkoutRes.status, 200);
  assert.ok((await checkoutRes.json()).url.startsWith("https://checkout.stripe.com/"));

  // 3. Stripe webhook credits $10.00 (1000 cents) and ignores invalid sigs & duplicate deliveries
  const webhookPayload = JSON.stringify({
    id: "evt_1",
    type: "checkout.session.completed",
    data: { object: { id: "cs_test_123", payment_status: "paid", client_reference_id: "usr_buyer", metadata: { user_id: "usr_buyer", amount_cents: "1000" } } },
  });
  const badSigRes = await handleRequest(
    new Request("https://summonghost.com/api/billing/webhook", {
      method: "POST",
      headers: { "stripe-signature": "t=1,v1=deadbeef" },
      body: webhookPayload,
    }),
    env,
  );
  assert.equal(badSigRes.status, 400);

  const validSig = await signStripeHeader(env.STRIPE_WEBHOOK_SECRET, webhookPayload);
  assert.equal(await verifyStripeSignature(env.STRIPE_WEBHOOK_SECRET, validSig, webhookPayload), true);
  for (let i = 0; i < 2; i++) {
    const whRes = await handleRequest(
      new Request("https://summonghost.com/api/billing/webhook", {
        method: "POST",
        headers: { "stripe-signature": validSig },
        body: webhookPayload,
      }),
      env,
    );
    assert.equal(whRes.status, 200);
  }
  assert.equal(env._store.users.get("usr_buyer").credit_cents, 1000, "idempotent webhook credits $10 exactly once");

  // 4. Mint SG_API_KEY and launch paid run purely via Bearer sg_live_... (no cookie, no Origin!)
  const keyRes = await handleRequest(
    new Request("https://summonghost.com/api/keys", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ name: "laptop-cli" }),
    }),
    env,
  );
  assert.equal(keyRes.status, 201);
  const { key: keyMeta, secret: apiKey } = await keyRes.json();
  assert.ok(apiKey.startsWith("sg_live_"));

  const gcpCalls = [];
  let startup1 = "";
  let startup2 = "";
  const mockGcp = async (url, init = {}) => {
    gcpCalls.push({ url: String(url), method: init.method || "GET" });
    if (String(url).includes("oauth2.googleapis.com/token")) return new Response(JSON.stringify({ access_token: "ya29.gcp" }), { status: 200 });
    if (String(url).includes("/instances") && init.method === "POST") {
      const payload = JSON.parse(init.body);
      assert.deepEqual(payload.serviceAccounts, []);
      assert.ok(payload.machineType.endsWith("/g2-standard-12"));
      const s = payload.metadata.items.find((i) => i.key === "startup-script")?.value || "";
      if (!startup1) startup1 = s;
      else startup2 = s;
      return new Response(JSON.stringify({ name: "op-create" }), { status: 200 });
    }
    if (String(url).includes("/instances/sg-") && init.method === "DELETE") return new Response(JSON.stringify({ name: "op-del" }), { status: 200 });
    throw new Error("unexpected GCP call: " + url);
  };

  // Large padded shard so estimated reserve > $3.50 minimum -> verify exact token refund on settle!
  const bigShard = makeChatMlShard(300, "synthetic training content ".repeat(200));
  const run1Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { authorization: `Bearer ${apiKey}`, "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-agent-e2b", quantization: "Q4_K_M", gpuTier: "l4-spot", epochs: 3, shardText: bigShard }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(run1Res.status, 201);
  const { run: run1, quote: q1 } = await run1Res.json();
  assert.ok(q1.reservedCents > 350, "reserve scales above $3.50 min for larger shard");
  assert.equal(env._store.users.get("usr_buyer").credit_cents, 1000 - q1.reservedCents);
  const runToken1 = /RUN_TOKEN="([^"]+)"/.exec(startup1)?.[1];
  assert.ok(runToken1);
  assert.ok(startup1.includes('REPO_URL="https://github.com/ferdousbhai/ghost-models.git"'));
  assert.ok(startup1.includes('REPO_SUBDIR="agent"'));
  assert.ok(startup1.includes('"$RECIPE_DIR/train.py"'));
  assert.ok(startup1.includes("PIP_BREAK_SYSTEM_PACKAGES=1"));
  assert.ok(startup1.includes("'transformers>=5.17' 'jinja2>=3.1.6'"));
  assert.ok(startup1.includes("--skip-gguf"));
  assert.ok(startup1.includes("--export-only"));

  // VM uploads LoRA checkpoint + GGUF artifact + posts terminal callback with actualTokens = 1_000_000 ($3.50)
  const fakeLora = new Uint8Array([0x1f, 0x8b, 0x08, 0x00, 0xaa, 0xbb]);
  const putCkpt = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run1.id}/checkpoint`, {
      method: "PUT",
      headers: { authorization: `Bearer ${runToken1}` },
      body: fakeLora,
    }),
    env,
  );
  assert.equal(putCkpt.status, 200);

  const fakeGguf = new Uint8Array([0x47, 0x47, 0x55, 0x46, 0x03, 0x00]);
  const putArt = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run1.id}/artifact`, {
      method: "PUT",
      headers: { authorization: `Bearer ${runToken1}`, "x-artifact-filename": "ghost-agent-e2b-Q4_K_M.gguf", "x-artifact-sha256": "b".repeat(64) },
      body: fakeGguf,
    }),
    env,
  );
  assert.equal(putArt.status, 200);

  const waits = [];
  const cb1 = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run1.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${runToken1}`, "content-type": "application/json" },
      body: JSON.stringify({ status: "succeeded", progressPct: 100, actualTokens: 1_000_000, stageText: "Done", report: { eval40: { passed: 39, total: 40 } } }),
    }),
    env,
    { waitUntil: (p) => waits.push(p) },
    mockGcp,
  );
  assert.equal(cb1.status, 200);
  await Promise.all(waits);
  // Billed exactly $3.50 (350 cents) -> balance is now $6.50 (650 cents) and VM was deleted!
  assert.equal(env._store.users.get("usr_buyer").credit_cents, 650);
  assert.ok(gcpCalls.some((c) => c.method === "DELETE" && c.url.includes(run1.gcpVmName)));

  // User downloads both GGUF and LoRA checkpoint via SG_API_KEY
  const dlGguf = await handleRequest(new Request(`https://summonghost.com/api/training/runs/${run1.id}/download`, { headers: { authorization: `Bearer ${apiKey}` } }), env);
  assert.equal(dlGguf.status, 200);
  assert.equal((await dlGguf.arrayBuffer()).byteLength, fakeGguf.byteLength);
  const dlCkpt = await handleRequest(new Request(`https://summonghost.com/api/training/runs/${run1.id}/checkpoint`, { headers: { authorization: `Bearer ${apiKey}` } }), env);
  assert.equal(dlCkpt.status, 200);
  assert.equal((await dlCkpt.arrayBuffer()).byteLength, fakeLora.byteLength);

  // 5. Second run resumes from run1's LoRA checkpoint (`parentRunId`) and VM pulls parent-checkpoint
  const run2Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { authorization: `Bearer ${apiKey}`, "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-agent-e2b", quantization: "Q4_K_M", gpuTier: "l4-spot", parentRunId: run1.id, shardText: makeChatMlShard(20) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(run2Res.status, 201);
  const { run: run2 } = await run2Res.json();
  assert.equal(run2.parentRunId, run1.id);
  const runToken2 = /RUN_TOKEN="([^"]+)"/.exec(startup2)?.[1];
  const pullParent = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run2.id}/parent-checkpoint`, { headers: { authorization: `Bearer ${runToken2}` } }),
    env,
  );
  assert.equal(pullParent.status, 200);
  assert.equal((await pullParent.arrayBuffer()).byteLength, fakeLora.byteLength);

  // Cancel run2 after boot (progress=10) -> charges $0.25 boot fee, refunds $3.25!
  await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run2.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${runToken2}`, "content-type": "application/json" },
      body: JSON.stringify({ status: "provisioning", progressPct: 10, stageText: "Booted" }),
    }),
    env,
  );
  const cancelRes = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run2.id}/cancel`, {
      method: "POST",
      headers: { authorization: `Bearer ${apiKey}` },
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(cancelRes.status, 200);
  // Was $6.50, reserved $3.50 -> $3.00, refunded $3.25 -> $6.25 (625 cents)!
  assert.equal(env._store.users.get("usr_buyer").credit_cents, 625);

  // Revoking API key blocks further calls
  const revoke = await handleRequest(
    new Request(`https://summonghost.com/api/keys/${keyMeta.id}`, {
      method: "DELETE",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com" },
    }),
    env,
  );
  assert.equal(revoke.status, 200);
  const blocked = await handleRequest(new Request("https://summonghost.com/api/billing", { headers: { authorization: `Bearer ${apiKey}` } }), env);
  assert.equal(blocked.status, 401);

  // Regular user cannot call /api/admin/credits
  const nonAdmin = await handleRequest(
    new Request("https://summonghost.com/api/admin/credits", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ email: "buyer@example.com", amountCents: 5000 }),
    }),
    env,
  );
  assert.equal(nonAdmin.status, 403);
});

test("security headers, Cache-Control, static _headers, and spoofed X-Forwarded-* immunity", async () => {
  const env = makeEnv({
    GCP_SERVICE_ACCOUNT_JSON: await makeFakeSaJson(),
  });

  const assertSecurityHeaders = (res, expectedCache) => {
    assert.equal(res.headers.get("cache-control"), expectedCache);
    assert.equal(res.headers.get("x-content-type-options"), "nosniff");
    assert.equal(res.headers.get("referrer-policy"), "no-referrer");
    assert.equal(res.headers.get("x-frame-options"), "DENY");
    assert.match(res.headers.get("permissions-policy") || "", /camera=\(\)/);
    assert.match(res.headers.get("content-security-policy") || "", /frame-ancestors 'none'/);
  };

  // JSON endpoint + fallback 404 emit full security headers and no-store cache control.
  const meRes = await handleRequest(new Request("https://summonghost.com/api/me"), env);
  assert.equal(meRes.status, 200);
  assertSecurityHeaders(meRes, "no-store");

  const missRes = await handleRequest(new Request("https://summonghost.com/nope"), { ...env, ASSETS: null });
  assert.equal(missRes.status, 404);
  assertSecurityHeaders(missRes, "no-store");

  // Spoofed X-Forwarded-Host / X-Forwarded-Proto are never trusted in OAuth redirects, Stripe return URLs, or GCP VM callbacks.
  const spoofedHeaders = {
    "x-forwarded-host": "evil.example",
    "x-forwarded-proto": "http",
  };
  const authStart = await handleRequest(
    new Request("https://summonghost.com/auth/google?next=%2F%23%2Ftrain", { headers: spoofedHeaders }),
    env,
  );
  assert.equal(authStart.status, 302);
  assertSecurityHeaders(authStart, "no-store");
  const googleUrl = new URL(authStart.headers.get("location"));
  assert.equal(googleUrl.searchParams.get("redirect_uri"), "https://summonghost.com/auth/google/callback");
  assert.ok(!googleUrl.toString().includes("evil.example"));

  // Authenticated house user: Stripe checkout and training VM startup script ignore spoofed forwarded headers.
  const now = Date.now();
  env._store.users.set("usr_sec", {
    id: "usr_sec",
    google_sub: "sub_sec",
    email: "owner@example.com",
    name: "Owner",
    credit_cents: 0,
    created_at: now,
    updated_at: now,
  });
  const rawSess = "sess_sec_headers_test_0123456789abcd";
  env._store.sessions.set(await sha256Hex(rawSess), {
    id_hash: await sha256Hex(rawSess),
    user_id: "usr_sec",
    expires_at: now + 60_000,
    created_at: now,
  });

  let stripeBody = "";
  const checkoutRes = await handleRequest(
    new Request("https://summonghost.com/api/billing/checkout", {
      method: "POST",
      headers: {
        ...spoofedHeaders,
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({ amountDollars: 10 }),
    }),
    env,
    {},
    async (url, init) => {
      assert.ok(String(url).includes("/checkout/sessions"));
      stripeBody = init.body.toString();
      return new Response(JSON.stringify({ id: "cs_sec", url: "https://checkout.stripe.com/pay/cs_sec" }), { status: 200 });
    },
  );
  assert.equal(checkoutRes.status, 200);
  assertSecurityHeaders(checkoutRes, "no-store");
  assert.ok(stripeBody.includes(encodeURIComponent("https://summonghost.com/#/train?billing=success")));
  assert.ok(!stripeBody.includes("evil.example"));

  let vmStartup = "";
  const runRes = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: {
        ...spoofedHeaders,
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({ targetModel: "ghost-decision-0.8b", shardText: makeChatMlShard(10) }),
    }),
    env,
    {},
    async (url, init) => {
      if (String(url).includes("oauth2.googleapis.com/token")) {
        return new Response(JSON.stringify({ access_token: "gcp_sec_tok" }), { status: 200 });
      }
      const parsed = JSON.parse(init.body);
      vmStartup = parsed.metadata.items.find((i) => i.key === "startup-script")?.value || "";
      return new Response(JSON.stringify({ name: "op-sec" }), { status: 200 });
    },
  );
  assert.equal(runRes.status, 201);
  assertSecurityHeaders(runRes, "no-store");
  assert.ok(vmStartup.includes('API_ORIGIN="https://summonghost.com"'));
  assert.ok(!vmStartup.includes("evil.example"));

  // Artifact and checkpoint downloads carry private no-store + security headers.
  const { run } = await runRes.json();
  const runRow = env._store.runs.get(run.id);
  runRow.artifact_key = `artifacts/usr_sec/${run.id}/m.gguf`;
  runRow.artifact_filename = "m.gguf";
  runRow.checkpoint_key = `checkpoints/usr_sec/${run.id}/lora.tar.gz`;
  env._store.r2.set(runRow.artifact_key, new Uint8Array([1, 2, 3]));
  env._store.r2.set(runRow.checkpoint_key, new Uint8Array([4, 5]));

  const dlArtifact = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run.id}/download`, {
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}` },
    }),
    env,
  );
  assert.equal(dlArtifact.status, 200);
  assertSecurityHeaders(dlArtifact, "private, no-store");

  const dlCheckpoint = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run.id}/checkpoint`, {
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}` },
    }),
    env,
  );
  assert.equal(dlCheckpoint.status, 200);
  assertSecurityHeaders(dlCheckpoint, "private, no-store");

  // Static _headers policy retains CSP frame-ancestors, Permissions-Policy, X-Frame-Options, and cache rules.
  const headersFile = readFileSync(new URL("../public/_headers", import.meta.url), "utf8");
  assert.match(headersFile, /Content-Security-Policy:.*frame-ancestors 'none'/);
  assert.match(headersFile, /Permissions-Policy:\s*camera=\(\)/);
  assert.match(headersFile, /X-Frame-Options:\s*DENY/);
  assert.match(headersFile, /Referrer-Policy:\s*no-referrer/);
  assert.match(headersFile, /X-Content-Type-Options:\s*nosniff/);
  assert.match(headersFile, /\/sw\.js[\s\S]*Cache-Control:\s*no-cache/);
  assert.match(headersFile, /\/og-card\.png[\s\S]*Cache-Control:\s*public,\s*max-age=86400/);
});
