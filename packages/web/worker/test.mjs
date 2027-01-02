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
import { buildStartupScript } from "./gcp.js";
import { handleRequest } from "./index.js";
import {
  computeFinalCharge,
  CREDIT_RUN_PRICE_CENTS,
  DECISION_ARTIFACT_FILENAME,
  estimateRunQuote,
  FIRST_AWAKENING_MIN_ROWS,
  LOCKED_BASE_REVISION,
  MAX_TOPUP_CENTS,
  MIN_TOPUP_CENTS,
  MODELS,
  normalizeHost,
  parseTopupCents,
  QUICK_TOPUP_DOLLARS,
  sanitizeMachinesPayload,
  sanitizeMemorySummary,
  validateTrainingShard,
} from "./validate.js";

function defaultUserRow(overrides = {}) {
  const now = Date.now();
  return {
    id: "usr_default",
    google_sub: "sub_default",
    email: "user@gmail.com",
    name: "User",
    credit_cents: 0,
    first_awakening_used: 0,
    stripe_customer_id: "",
    stripe_subscription_id: "",
    subscription_plan: "",
    subscription_status: "",
    subscription_period_end: 0,
    update_overnight: 1,
    memory_summary_json: "{}",
    created_at: now,
    updated_at: now,
    ...overrides,
  };
}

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

  const putUser = (u) => {
    const full = defaultUserRow(u);
    users.set(full.id, full);
    if (full.google_sub) usersBySub.set(full.google_sub, full);
    return full;
  };

  const execSql = (sql, params) => {
    const q = sql.replace(/\s+/g, " ").trim();
    if (q.startsWith("ALTER TABLE ")) {
      return { success: true };
    }
    if (q.startsWith("SELECT u.*, s.expires_at FROM sessions s")) {
      const s = sessions.get(params[0]);
      if (!s || s.expires_at <= params[1]) return null;
      const u = users.get(s.user_id);
      return u ? { ...defaultUserRow(u), expires_at: s.expires_at } : null;
    }
    if (q.startsWith("SELECT k.id AS key_id, u.* FROM api_keys k")) {
      const k = [...apiKeys.values()].find((x) => x.key_hash === params[0]);
      if (!k) return null;
      const u = users.get(k.user_id);
      return u ? { ...defaultUserRow(u), key_id: k.id } : null;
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
    if (q.startsWith("SELECT * FROM users WHERE id = ?1")) {
      const u = users.get(params[0]);
      return u ? { ...defaultUserRow(u) } : null;
    }
    if (q.startsWith("SELECT * FROM users WHERE stripe_subscription_id = ?1")) {
      const u = [...users.values()].find((x) => x.stripe_subscription_id === params[0]);
      return u ? { ...defaultUserRow(u) } : null;
    }
    if (q.startsWith("SELECT * FROM users WHERE stripe_customer_id = ?1")) {
      const u = [...users.values()].find((x) => x.stripe_customer_id === params[0]);
      return u ? { ...defaultUserRow(u) } : null;
    }
    if (q.startsWith("SELECT * FROM users WHERE email = ?1")) {
      const u = [...users.values()].find((x) => x.email === params[0]);
      return u ? { ...defaultUserRow(u) } : null;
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
      putUser({
        id: params[0],
        google_sub: params[1],
        email: params[2],
        name: params[3],
        credit_cents: 0,
        created_at: params[4],
        updated_at: params[5],
      });
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("UPDATE users SET email")) {
      const u = users.get(params[3]);
      if (u) { u.email = params[0]; u.name = params[1]; u.updated_at = params[2]; }
      return { success: true, meta: { changes: u ? 1 : 0 } };
    }
    if (q.startsWith("UPDATE users SET first_awakening_used = 1")) {
      const u = users.get(params[1]);
      if (u) { u.first_awakening_used = 1; u.updated_at = params[0]; }
      return { success: true, meta: { changes: u ? 1 : 0 } };
    }
    if (q.startsWith("UPDATE users SET update_overnight = ?1, memory_summary_json = ?2")) {
      const u = users.get(params[3]);
      if (u) {
        u.update_overnight = params[0];
        u.memory_summary_json = params[1];
        u.updated_at = params[2];
      }
      return { success: true, meta: { changes: u ? 1 : 0 } };
    }
    if (q.startsWith("UPDATE users SET stripe_customer_id = ?1")) {
      const u = users.get(params[6]);
      if (u) {
        u.stripe_customer_id = params[0];
        u.stripe_subscription_id = params[1];
        u.subscription_plan = params[2];
        u.subscription_status = params[3];
        u.subscription_period_end = params[4];
        u.updated_at = params[5];
      }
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
      ledger.push({ id: params[0], user_id: params[1], kind: "reserve", amount_cents: params[2], balance_after_cents: params[3], run_id: params[4], external_ref: null, note: params[5], created_at: params[6] });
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
    if (q.startsWith("SELECT checkpoint_key, target_model FROM training_runs WHERE id = ?1 AND user_id = ?2")) {
      const r = runs.get(params[0]);
      return r && r.user_id === params[1] ? { checkpoint_key: r.checkpoint_key, target_model: r.target_model } : null;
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
        id: params[0],
        user_id: params[1],
        label: params[2],
        target_model: params[3],
        base_model: params[4],
        base_revision: params[5],
        quantization: params[6],
        gpu_tier: params[7],
        epochs: params[8],
        parent_run_id: "",
        gcp_project: params[9],
        gcp_zone: params[10],
        gcp_vm_name: "",
        status: "provisioning",
        progress_pct: 2,
        stage_text: params[11],
        shard_key: params[12],
        shard_rows: params[13],
        distinct_rows: params[14],
        shard_bytes: params[15],
        estimated_tokens: params[16],
        actual_tokens: 0,
        rate_cents_per_m: params[17],
        reserved_cents: params[18],
        billed_cents: 0,
        billing_mode: params[19],
        is_house: params[20],
        settled_at: null,
        promotion_passed: null,
        artifact_key: "",
        artifact_bytes: 0,
        artifact_sha256: "",
        artifact_filename: "",
        checkpoint_key: "",
        checkpoint_bytes: 0,
        report_json: "",
        error_text: "",
        run_token_hash: params[21],
        created_at: params[22],
        updated_at: params[22],
        finished_at: null,
      };
      runs.set(row.id, row);
      return { success: true, meta: { changes: 1 } };
    }
    if (q.startsWith("UPDATE training_runs SET shard_key = '' WHERE id = ?1")) {
      const r = runs.get(params[0]);
      if (r) r.shard_key = "";
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET artifact_key = '', checkpoint_key = '' WHERE id = ?1")) {
      const r = runs.get(params[0]);
      if (r) { r.artifact_key = ""; r.checkpoint_key = ""; }
      return { success: true };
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
      if (r) {
        r.status = "cancelled";
        r.promotion_passed = 0;
        r.shard_key = "";
        r.stage_text = "Cancelled";
        r.updated_at = params[0];
        r.finished_at = params[0];
      }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET status = 'failed', promotion_passed = 0, stage_text = 'Launch failed'")) {
      const r = runs.get(params[2]);
      if (r) {
        r.status = "failed";
        r.promotion_passed = 0;
        r.stage_text = "Launch failed";
        r.error_text = params[0];
        r.shard_key = "";
        r.updated_at = params[1];
        r.finished_at = params[1];
      }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET status = ?1, promotion_passed = 0, shard_key = ''")) {
      const r = runs.get(params[4]);
      if (r && r.status === params[5]) {
        r.status = params[0];
        r.promotion_passed = 0;
        r.shard_key = "";
        r.stage_text = params[1];
        r.error_text = params[2];
        r.updated_at = params[3];
        r.finished_at = params[3];
      }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET status = ?1, progress_pct = ?2, actual_tokens = ?3")) {
      const r = runs.get(params[12]);
      if (r) {
        r.status = params[0];
        r.progress_pct = params[1];
        r.actual_tokens = params[2];
        r.stage_text = params[3];
        r.error_text = params[4];
        r.report_json = params[5];
        r.base_revision = params[6];
        r.promotion_passed = params[7];
        if (params[8] === 1) r.shard_key = "";
        if (params[9] === 1) r.artifact_key = "";
        r.updated_at = params[10];
        r.finished_at = params[11];
      }
      return { success: true };
    }
    if (q.startsWith("UPDATE training_runs SET artifact_key = ?1")) {
      const r = runs.get(params[5]);
      if (r) {
        r.artifact_key = params[0];
        r.artifact_filename = params[1];
        r.artifact_bytes = params[2];
        r.artifact_sha256 = params[3];
        r.updated_at = params[4];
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
    _store: { users, putUser, sessions, apiKeys, ledger, userMachines, runs, events, r2 },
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

/** Generates `n` distinct canonical System One `ghost-decision-0.8b` rows (with real non-example emails). */
function makeDecisionShard(n = 25) {
  return Array.from({ length: n }, (_, i) => JSON.stringify({
    id: `ov_${i}`,
    track: "ambient",
    task: "ambient",
    state: {
      source: "cloudmail",
      from: `sender${i}@gmail.com`,
      title: `Flight receipt #${1000 + i}`,
      snippet: `Itinerary confirmation ${i}`,
    },
    questions: {
      keep: { type: "bool", text: "Keep in For you?" },
      action: { type: "choice", options: ["handle", "dismiss", "archive"] },
      priority: { type: "score", scale: 5 },
    },
    targets: {
      keep: { false: 0.05, true: 0.95 },
      action: { handle: 0.9, dismiss: 0.05, archive: 0.05 },
      priority: [0.0, 0.05, 0.15, 0.5, 0.3],
    },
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

test("MODELS exposes ONLY ghost-decision-0.8b, outcome-gated $1.50 fallback pricing, and CLI installHint", () => {
  assert.deepEqual(Object.keys(MODELS), ["ghost-decision-0.8b"]);
  assert.equal(MODELS["ghost-agent-e2b"], undefined);

  const m = MODELS["ghost-decision-0.8b"];
  assert.equal(m.baseRevision, LOCKED_BASE_REVISION);
  assert.equal(m.baseRevision, "538d9c86bae4a89ed9b413226da9ce9cedd714b6");
  assert.equal(m.artifactFilename, DECISION_ARTIFACT_FILENAME);
  assert.equal(m.artifactFilename, "ghost-decision-0.8b-lora.gguf");
  assert.equal(m.creditPriceCents, 150);
  assert.equal(m.installHint, "for-you learn --now   # or: ghost learn --now");
  assert.ok(!m.installHint.includes("mv "));

  assert.throws(() => estimateRunQuote({ targetModel: "ghost-agent-e2b", shardBytes: 1000 }));
  const q = estimateRunQuote({ targetModel: "ghost-decision-0.8b", shardBytes: 500_000, epochs: 3 });
  assert.equal(q.reservedCents, CREDIT_RUN_PRICE_CENTS);
  assert.equal(q.reservedCents, 150);

  // Outcome-gated credit settlement: $1.50 ONLY on succeeded, $0 on every failure/gate/preempt/cancel outcome!
  assert.equal(computeFinalCharge({ minCents: 150, reservedCents: 150, outcome: "succeeded" }), 150);
  for (const outcome of ["failed", "failed_gate", "preempted", "launch_failed", "cancelled"]) {
    assert.equal(computeFinalCharge({ minCents: 150, reservedCents: 150, outcome }), 0, `0 charge on ${outcome}`);
  }
});

test("validateTrainingShard accepts canonical + for-you + lanes rows, allows real emails, blocks raw secrets, rejects ChatML/Array-questions, and counts distinctRows", () => {
  // 1. Canonical System One rows (state object OR string, questions dict, targets dict) with real non-example emails
  const canonicalRes = validateTrainingShard([
    JSON.stringify({
      state: { from: "billing@stripe.com", title: "Invoice paid" },
      questions: { keep: { type: "bool" } },
      targets: { keep: { false: 0.1, true: 0.9 } },
    }),
    JSON.stringify({
      state: "user: Check my tax spreadsheet locally",
      questions: { route: { type: "choice", options: ["local", "cloud"] } },
      targets: { route: { local: 0.98, cloud: 0.02 } },
    }),
  ].join("\n"), "ghost-decision-0.8b");
  assert.equal(canonicalRes.ok, true);
  assert.equal(canonicalRes.rows, 2);
  assert.equal(canonicalRes.distinctRows, 2);

  // 2. for-you override rows (ambient, relevance, dedup, tool_veto via task or track)
  const forYouRows = ["ambient", "relevance", "dedup", "tool_veto"].map((kind, i) => JSON.stringify({
    [i % 2 === 0 ? "task" : "track"]: kind,
    state: { from: `person${i}@proton.me`, subject: `Topic ${i}` },
    targets: { keep: { false: 0.2, true: 0.8 } },
  })).join("\n");
  const fyRes = validateTrainingShard(forYouRows, "ghost-decision-0.8b");
  assert.equal(fyRes.ok, true);
  assert.equal(fyRes.distinctRows, 4);

  // 2b. 7-question ambient rows with "immediate" (type: "noul" / "bool"), starts_in_minutes, and owner_outcome: "urgent" | "not_urgent"
  const immediate7QRows = [
    JSON.stringify({
      id: "ov_imm_courier",
      task: "ambient",
      track: "ambient",
      source: "wacli",
      kind: "message",
      label_source: "override",
      owner_outcome: "urgent",
      at: 1700000010000,
      state: {
        source: "wacli",
        from: "+62812345678",
        title: "Courier outside gate",
        snippet: "Package delivery at your front door, trying to reach you now",
      },
      questions: {
        needs_attention: { type: "bool", instructions: "Show in For you?" },
        immediate: { type: "noul", instructions: "Interrupt right now?" },
        action: { type: "choice", criteria: { handle: "Reply", fyi: "FYI", dismiss: "Hide", archive: "Archive", junk: "Spam" } },
        auto_clear: { type: "bool", instructions: "Auto-archive?" },
        loss_risk: { type: "bool", instructions: "Loss risk?" },
        block_sender: { type: "bool", instructions: "Block?" },
        priority: { type: "score", criteria: ["noise", "low", "normal", "high", "urgent"] },
      },
      targets: {
        needs_attention: { false: 0.02, true: 0.98 },
        immediate: { false: 0.04, true: 0.96 },
        action: { archive: 0.02, dismiss: 0.02, fyi: 0.02, handle: 0.92, junk: 0.02 },
        auto_clear: { false: 0.99, true: 0.01 },
        loss_risk: { false: 0.04, true: 0.96 },
        block_sender: { false: 0.99, true: 0.01 },
        priority: [0.0, 0.01, 0.04, 0.25, 0.70],
      },
    }),
    JSON.stringify({
      id: "ov_imm_meeting",
      task: "ambient",
      track: "ambient",
      source: "icloud",
      kind: "calendar",
      label_source: "override",
      owner_outcome: "urgent",
      at: 1700000020000,
      state: {
        source: "icloud",
        kind: "calendar",
        title: "Architecture review with team",
        starts_in_minutes: 10,
      },
      questions: {
        needs_attention: { type: "bool", instructions: "Show in For you?" },
        immediate: { type: "noul", instructions: "Interrupt right now?" },
        action: { type: "choice", criteria: { handle: "Reply", fyi: "FYI", dismiss: "Hide", archive: "Archive", junk: "Spam" } },
        auto_clear: { type: "bool", instructions: "Auto-archive?" },
        loss_risk: { type: "bool", instructions: "Loss risk?" },
        block_sender: { type: "bool", instructions: "Block?" },
        priority: { type: "score", criteria: ["noise", "low", "normal", "high", "urgent"] },
      },
      targets: {
        needs_attention: { false: 0.02, true: 0.98 },
        immediate: { false: 0.04, true: 0.96 },
        action: { archive: 0.02, dismiss: 0.02, fyi: 0.92, handle: 0.02, junk: 0.02 },
        auto_clear: { false: 0.99, true: 0.01 },
        loss_risk: { false: 0.05, true: 0.95 },
        block_sender: { false: 0.99, true: 0.01 },
        priority: [0.0, 0.01, 0.05, 0.24, 0.70],
      },
    }),
    JSON.stringify({
      id: "ov_not_urgent_ship",
      task: "ambient",
      track: "ambient",
      source: "cloudmail",
      kind: "mail",
      label_source: "override",
      owner_outcome: "not_urgent",
      at: 1700000030000,
      state: {
        source: "cloudmail",
        from: "ship-confirm@shop.com",
        title: "Your order shipped — arriving Thursday",
      },
      questions: {
        needs_attention: { type: "bool", instructions: "Show in For you?" },
        immediate: { type: "noul", instructions: "Interrupt right now?" },
        action: { type: "choice", criteria: { handle: "Reply", fyi: "FYI", dismiss: "Hide", archive: "Archive", junk: "Spam" } },
        auto_clear: { type: "bool", instructions: "Auto-archive?" },
        loss_risk: { type: "bool", instructions: "Loss risk?" },
        block_sender: { type: "bool", instructions: "Block?" },
        priority: { type: "score", criteria: ["noise", "low", "normal", "high", "urgent"] },
      },
      targets: {
        needs_attention: { false: 0.12, true: 0.88 },
        immediate: { false: 0.97, true: 0.03 },
        action: { archive: 0.02, dismiss: 0.02, fyi: 0.92, handle: 0.02, junk: 0.02 },
        auto_clear: { false: 0.98, true: 0.02 },
        loss_risk: { false: 0.10, true: 0.90 },
        block_sender: { false: 0.99, true: 0.01 },
        priority: [0.02, 0.18, 0.60, 0.18, 0.02],
      },
    }),
  ].join("\n");
  const imm7Res = validateTrainingShard(immediate7QRows, "ghost-decision-0.8b");
  assert.equal(imm7Res.ok, true);
  assert.equal(imm7Res.rows, 3);
  assert.equal(imm7Res.distinctRows, 3);

  // 3. ghost lanes override rows (task or track === "lanes", prompt, candidates Array, targets dict)
  const lanesRows = [
    JSON.stringify({
      task: "lanes",
      prompt: "Summarize ~/Documents/Notes/Taxes.md",
      candidates: ["main", "aside-1"],
      targets: { lane: { main: 0.9, "aside-1": 0.1 }, route: { local: 0.97, cloud: 0.03 } },
    }),
    JSON.stringify({
      track: "lanes",
      prompt: "Check CI status",
      candidates: ["main"],
      targets: { lane: { main: 1.0 }, route: { local: 0.1, cloud: 0.9 } },
    }),
  ].join("\n");
  const lanesRes = validateTrainingShard(lanesRows, "ghost-decision-0.8b");
  assert.equal(lanesRes.ok, true);
  assert.equal(lanesRes.distinctRows, 2);

  // 4. Rejects ghost-agent-e2b targetModel, ChatML messages-only rows, and Array questions
  assert.equal(validateTrainingShard(makeDecisionShard(5), "ghost-agent-e2b").ok, false);
  const chatMl = JSON.stringify({
    messages: [{ role: "user", content: "hi" }, { role: "assistant", content: "hello" }],
  });
  assert.equal(validateTrainingShard(chatMl, "ghost-decision-0.8b").ok, false);

  const arrayQuestions = JSON.stringify({
    state: "some state",
    questions: ["keep"],
    targets: { keep: { false: 0.1, true: 0.9 } },
  });
  assert.equal(validateTrainingShard(arrayQuestions, "ghost-decision-0.8b").ok, false);

  const arrayQuestionsWithTask = JSON.stringify({
    task: "ambient",
    state: { title: "hi" },
    questions: ["keep"],
    targets: { keep: { false: 0.1, true: 0.9 } },
  });
  assert.equal(validateTrainingShard(arrayQuestionsWithTask, "ghost-decision-0.8b").ok, false);

  // 5. Blocks raw API keys, sg_live_..., Stripe/OpenAI/Anthropic keys, AIza..., and PRIVATE KEY blocks
  for (const secret of [
    ["AIzaSy", "A12345678901234567890123456789012345"].join(""),
    ["sk", "proj", "abcdefghijklmnopqrstuvwxyz012345"].join("-"),
    ["sk", "ant", "abcdefghijklmnopqrstuvwxyz012345"].join("-"),
    ["sk", "live", "abcdefghijklmnopqrstuvwxyz"].join("_"),
    ["sg", "live", "abcdefghijklmnopqrstuvwxyz012345"].join("_"),
    ["ghp", "abcdefghijklmnopqrstuvwxyz0123456789"].join("_"),
    ["AKIA", "1234567890ABCDEF"].join(""),
    ["-----BEGIN RSA", "PRIVATE KEY-----"].join(" "),
  ]) {
    const leaky = JSON.stringify({
      task: "ambient",
      state: { snippet: `leaked ${secret}` },
      targets: { keep: { false: 0.5, true: 0.5 } },
    });
    assert.equal(validateTrainingShard(leaky, "ghost-decision-0.8b").ok, false, `must block ${secret.slice(0, 12)}`);
  }

  // 6. Deduplicates identical content (even with forged distinct IDs) and duplicate IDs
  const forgedDupes = Array.from({ length: 30 }, (_, i) => JSON.stringify({
    id: `fake_unique_${i}`,
    task: "ambient",
    state: { title: "Identical row" },
    targets: { keep: { false: 0.1, true: 0.9 } },
  })).join("\n");
  const dupContentCheck = validateTrainingShard(forgedDupes, "ghost-decision-0.8b");
  assert.equal(dupContentCheck.ok, true);
  assert.equal(dupContentCheck.rows, 30);
  assert.equal(dupContentCheck.distinctRows, 1);

  const dupIds = Array.from({ length: 25 }, (_, i) => JSON.stringify({
    id: "same_id",
    task: "ambient",
    state: { title: `Different title ${i}` },
    targets: { keep: { false: 0.1, true: 0.9 } },
  })).join("\n");
  const dupIdCheck = validateTrainingShard(dupIds, "ghost-decision-0.8b");
  assert.equal(dupIdCheck.ok, true);
  assert.equal(dupIdCheck.distinctRows, 1);
});

test("gcp.js buildStartupScript trains fresh r=8 LoRA with offline base replay, --lora-only --gpu-eval --promote-gate, and exit-2 failed_gate", () => {
  assert.throws(() => buildStartupScript({
    apiOrigin: "https://summonghost.com",
    runId: "run_1234567890abcdef",
    runToken: "tok_123456789012345678901234",
    targetModel: "ghost-agent-e2b",
  }));

  const script = buildStartupScript({
    apiOrigin: "https://summonghost.com",
    runId: "run_1234567890abcdef",
    runToken: "tok_123456789012345678901234",
    targetModel: "ghost-decision-0.8b",
    epochs: 3,
  });

  assert.ok(!script.includes("parent_lora"), "zero parent_lora chain-merging");
  assert.ok(script.includes('"$RECIPE_DIR/build_hosted_dataset.py"'));
  assert.ok(script.includes('--extra-shard "$WORK/custom_shard.jsonl"'));
  assert.ok(script.includes('--out-dir "$WORK/data"'));
  assert.ok(script.includes('"$RECIPE_DIR/train.py"'));
  assert.ok(script.includes("--lora-only"));
  assert.ok(script.includes("--gpu-eval"));
  assert.ok(script.includes("--promote-gate"));
  assert.ok(script.includes('if [[ "$TRAIN_RC" -eq 2 ]]; then'));
  assert.ok(script.includes('report "failed_gate"'));
  assert.ok(script.includes('ARTIFACT_FILENAME="ghost-decision-0.8b-lora.gguf"'));
});

test("Earned First Awakening (>=25 distinct rows), failed_gate preservation + R2 shard deletion, and 402 subscription_required afterwards", async () => {
  const env = makeEnv({ GCP_SERVICE_ACCOUNT_JSON: await makeFakeSaJson() });
  const rawSess = "awakening_session_0123456789abcdefghijklmnop";
  env._store.putUser({ id: "usr_new", google_sub: "sub-new", email: "newuser@gmail.com", name: "New", credit_cents: 0 });
  env._store.sessions.set(await sha256Hex(rawSess), {
    id_hash: await sha256Hex(rawSess),
    user_id: "usr_new",
    expires_at: Date.now() + 60_000,
  });

  // 0. Requesting ghost-agent-e2b returns 400
  const badModelRes = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-agent-e2b", shardText: makeDecisionShard(25) }),
    }),
    env,
  );
  assert.equal(badModelRes.status, 400);

  // 1. < 25 distinct rows (24 rows) with $0 balance -> 402 subscription_required and zero R2 writes
  const under25 = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-decision-0.8b", shardText: makeDecisionShard(FIRST_AWAKENING_MIN_ROWS - 1) }),
    }),
    env,
  );
  assert.equal(under25.status, 402);
  const under25Body = await under25.json();
  assert.equal(under25Body.code, "subscription_required");
  assert.equal(under25Body.error, "Subscribe to For you memory ($5/mo or $49/yr) after your first free update.");
  assert.equal(env._store.r2.size, 0);

  // Forged overrideCount: 25 with < 20 distinct rows (e.g. 19 rows) still rejected with 402
  const forgedCount = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-decision-0.8b", overrideCount: 25, shardText: makeDecisionShard(19) }),
    }),
    env,
  );
  assert.equal(forgedCount.status, 402);

  let latestStartup = "";
  const mockGcp = async (url, init = {}) => {
    if (String(url).includes("oauth2.googleapis.com/token")) {
      return new Response(JSON.stringify({ access_token: "ya29.gcp" }), { status: 200 });
    }
    if (String(url).includes("/instances") && init.method === "POST") {
      const payload = JSON.parse(init.body);
      latestStartup = payload.metadata.items.find((i) => i.key === "startup-script")?.value || "";
      return new Response(JSON.stringify({ name: "op-create" }), { status: 200 });
    }
    if (String(url).includes("/instances/sg-") && init.method === "DELETE") {
      return new Response(JSON.stringify({ name: "op-del" }), { status: 200 });
    }
    throw new Error("unexpected GCP call: " + url);
  };

  // 2. 25 distinct rows -> unlocks free First Awakening ($0 card required!)
  const wake1Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ targetModel: "ghost-decision-0.8b", shardText: makeDecisionShard(25) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(wake1Res.status, 201);
  const wake1Data = await wake1Res.json();
  assert.equal(wake1Data.billingMode, "first_awakening");
  const run1 = wake1Data.run;
  const runToken1 = /RUN_TOKEN="([^"]+)"/.exec(latestStartup)?.[1];
  const shardKey1 = `shards/usr_new/${run1.id}.jsonl`;
  assert.equal(env._store.r2.has(shardKey1), true, "input shard staged while run is active");

  // 3. First attempt fails promote.py safety gate: test status: "succeeded" + report: { promotion: { promote: false } }
  //    coercing to "failed_gate" (promotionPassed: false, $0 charge, first_awakening_used stays 0, shard + unverified artifact purged!)
  const unverifiedArtKey = `artifacts/usr_new/${run1.id}/${DECISION_ARTIFACT_FILENAME}`;
  const putUnverified = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run1.id}/artifact`, {
      method: "PUT",
      headers: {
        authorization: `Bearer ${runToken1}`,
        "x-artifact-filename": DECISION_ARTIFACT_FILENAME,
        "x-artifact-sha256": "f".repeat(64),
      },
      body: new Uint8Array([0x47, 0x47, 0x55, 0x46, 0x00]),
    }),
    env,
  );
  assert.equal(putUnverified.status, 200);
  assert.equal(env._store.r2.has(unverifiedArtKey), true);

  const cbFailGate = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run1.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${runToken1}`, "content-type": "application/json" },
      body: JSON.stringify({
        status: "succeeded",
        progressPct: 100,
        stageText: "Gate rejected regression",
        error: "ECE 0.049 > 0.035",
        report: { base_revision: LOCKED_BASE_REVISION, promotion: { promote: false, reason: "ece_regression" } },
      }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(cbFailGate.status, 200);
  assert.equal(env._store.r2.has(shardKey1), false, "R2 shard deleted immediately on coerced failed_gate");
  assert.equal(env._store.r2.has(unverifiedArtKey), false, "unverified R2 artifact purged immediately on coerced failed_gate");
  assert.equal(env._store.users.get("usr_new").first_awakening_used, 0, "first_awakening_used preserved when gate fails");

  const run1After = (await (await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run1.id}`, { headers: { cookie: `${SESSION_COOKIE}=${rawSess}` } }),
    env,
  )).json()).run;
  assert.equal(run1After.status, "failed_gate");
  assert.equal(run1After.promotionPassed, false);
  assert.equal(run1After.billedCents, 0);
  assert.equal(run1After.hasShard, false);
  assert.equal(run1After.hasArtifact, false);
  assert.equal(run1After.baseRevision, LOCKED_BASE_REVISION);

  // 4. Retry First Awakening -> succeeds, uploads ghost-decision-0.8b-lora.gguf, deletes R2 shard, marks first_awakening_used = 1!
  const wake2Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ shardText: makeDecisionShard(26) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(wake2Res.status, 201);
  const run2 = (await wake2Res.json()).run;
  const runToken2 = /RUN_TOKEN="([^"]+)"/.exec(latestStartup)?.[1];
  const shardKey2 = `shards/usr_new/${run2.id}.jsonl`;
  assert.equal(env._store.r2.has(shardKey2), true);

  const fakeLoraBytes = new Uint8Array([0x47, 0x47, 0x55, 0x46, 0x03, 0x00, 0x11, 0x22]);
  const expectedSha = "a".repeat(64);
  const putArt = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run2.id}/artifact`, {
      method: "PUT",
      headers: {
        authorization: `Bearer ${runToken2}`,
        "x-artifact-filename": DECISION_ARTIFACT_FILENAME,
        "x-artifact-sha256": expectedSha,
      },
      body: fakeLoraBytes,
    }),
    env,
  );
  assert.equal(putArt.status, 200);

  const cbOk = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run2.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${runToken2}`, "content-type": "application/json" },
      body: JSON.stringify({
        status: "succeeded",
        progressPct: 100,
        stageText: "Verified memory update ready",
        report: { base_revision: LOCKED_BASE_REVISION, promotion: { promoted: true, veto_passed: 50 } },
      }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(cbOk.status, 200);
  assert.equal(env._store.r2.has(shardKey2), false, "R2 shard deleted immediately on succeeded");
  assert.equal(env._store.users.get("usr_new").first_awakening_used, 1, "first_awakening_used marked 1 on succeeded");

  const run2After = (await (await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run2.id}`, { headers: { cookie: `${SESSION_COOKIE}=${rawSess}` } }),
    env,
  )).json()).run;
  assert.equal(run2After.status, "succeeded");
  assert.equal(run2After.promotionPassed, true);
  assert.equal(run2After.baseRevision, LOCKED_BASE_REVISION);
  assert.equal(run2After.artifactSha256, expectedSha);
  assert.equal(run2After.artifactBytes, fakeLoraBytes.byteLength);
  assert.equal(run2After.artifactFilename, "ghost-decision-0.8b-lora.gguf");
  assert.equal(run2After.hasShard, false);

  // 5. Third run without subscription or credits -> 402 subscription_required
  const wake3Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ shardText: makeDecisionShard(30) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(wake3Res.status, 402);
  const wake3Body = await wake3Res.json();
  assert.equal(wake3Body.code, "subscription_required");
});

test("Stripe $5/mo & $49/yr subscription checkout + stripe-webhook events + 8/30d cap + legacy $1.50 outcome-gated credit fallback", async () => {
  const env = makeEnv({ GCP_SERVICE_ACCOUNT_JSON: await makeFakeSaJson() });
  const rawSess = "sub_session_0123456789abcdefghijklmnopqrstuvwxyz";
  env._store.putUser({
    id: "usr_sub",
    google_sub: "sub-stripe",
    email: "sub@gmail.com",
    name: "Subscriber",
    credit_cents: 0,
    first_awakening_used: 1,
  });
  env._store.sessions.set(await sha256Hex(rawSess), {
    id_hash: await sha256Hex(rawSess),
    user_id: "usr_sub",
    expires_at: Date.now() + 60_000,
  });

  // 1. Validate POST /api/billing/subscribe for monthly ($5/mo) and annual ($49/yr) + reject invalid plan
  for (const [plan, cents, interval] of [
    ["monthly", 500, "month"],
    ["annual", 4900, "year"],
  ]) {
    let seenParams = null;
    const subRes = await handleRequest(
      new Request("https://summonghost.com/api/billing/subscribe", {
        method: "POST",
        headers: {
          cookie: `${SESSION_COOKIE}=${rawSess}`,
          origin: "https://summonghost.com",
          "x-forwarded-host": "evil.example",
          "x-forwarded-proto": "http",
          "content-type": "application/json",
        },
        body: JSON.stringify({ plan }),
      }),
      env,
      {},
      async (url, init) => {
        assert.ok(String(url).includes("api.stripe.com/v1/checkout/sessions"));
        seenParams = new URLSearchParams(init.body.toString());
        return new Response(JSON.stringify({ id: `cs_sub_${plan}`, url: `https://checkout.stripe.com/pay/cs_sub_${plan}` }), { status: 200 });
      },
    );
    assert.equal(subRes.status, 200);
    const subData = await subRes.json();
    assert.equal(subData.plan, plan);
    assert.equal(subData.amountCents, cents);
    assert.equal(seenParams.get("mode"), "subscription");
    assert.equal(seenParams.get("line_items[0][price_data][unit_amount]"), String(cents));
    assert.equal(seenParams.get("line_items[0][price_data][recurring][interval]"), interval);
    assert.equal(seenParams.get("success_url"), "https://summonghost.com/#account?billing=success");
    assert.ok(!seenParams.toString().includes("evil.example"));
  }

  const badPlan = await handleRequest(
    new Request("https://summonghost.com/api/billing/subscribe", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ plan: "weekly" }),
    }),
    env,
  );
  assert.equal(badPlan.status, 400);

  // 2. Webhook lifecycle at /api/billing/stripe-webhook: checkout.session.completed -> invoice.paid -> updated -> deleted
  const sendWebhook = async (eventObj) => {
    const raw = JSON.stringify(eventObj);
    const sig = await signStripeHeader(env.STRIPE_WEBHOOK_SECRET, raw);
    const res = await handleRequest(
      new Request("https://summonghost.com/api/billing/stripe-webhook", {
        method: "POST",
        headers: { "stripe-signature": sig },
        body: raw,
      }),
      env,
    );
    assert.equal(res.status, 200);
  };

  const periodEndSec = Math.floor(Date.now() / 1000) + 30 * 86400;
  await sendWebhook({
    id: "evt_sub_checkout",
    type: "checkout.session.completed",
    data: {
      object: {
        id: "cs_sub_annual",
        mode: "subscription",
        payment_status: "paid",
        customer: "cus_abc123",
        subscription: "sub_xyz789",
        client_reference_id: "usr_sub",
        metadata: { user_id: "usr_sub", plan: "annual" },
      },
    },
  });
  let u = env._store.users.get("usr_sub");
  assert.equal(u.stripe_customer_id, "cus_abc123");
  assert.equal(u.stripe_subscription_id, "sub_xyz789");
  assert.equal(u.subscription_plan, "annual");
  assert.equal(u.subscription_status, "active");
  assert.ok(u.subscription_period_end > Date.now());

  // invoice.paid updates period end idempotently via customer/subscription lookup
  const nextYearSec = Math.floor(Date.now() / 1000) + 365 * 86400;
  await sendWebhook({
    id: "evt_inv_paid",
    type: "invoice.paid",
    data: {
      object: {
        id: "in_1",
        customer: "cus_abc123",
        subscription: "sub_xyz789",
        lines: { data: [{ period: { end: nextYearSec }, price: { recurring: { interval: "year" } } }] },
      },
    },
  });
  assert.equal(env._store.users.get("usr_sub").subscription_period_end, nextYearSec * 1000);

  // customer.subscription.updated switches plan/status
  await sendWebhook({
    id: "evt_sub_upd",
    type: "customer.subscription.updated",
    data: {
      object: {
        id: "sub_xyz789",
        customer: "cus_abc123",
        status: "trialing",
        current_period_end: periodEndSec,
        items: { data: [{ price: { recurring: { interval: "month" }, unit_amount: 500 } }] },
      },
    },
  });
  u = env._store.users.get("usr_sub");
  assert.equal(u.subscription_status, "trialing");
  assert.equal(u.subscription_plan, "monthly");

  // Active subscriber can launch runs (`billingMode: "subscription"`), up to 8 promoted runs per rolling 30d
  let latestStartup = "";
  const mockGcp = async (url, init = {}) => {
    if (String(url).includes("oauth2.googleapis.com/token")) return new Response(JSON.stringify({ access_token: "ya29.gcp" }), { status: 200 });
    if (String(url).includes("/instances") && init.method === "POST") {
      const payload = JSON.parse(init.body);
      latestStartup = payload.metadata.items.find((i) => i.key === "startup-script")?.value || "";
      return new Response(JSON.stringify({ name: "op-create" }), { status: 200 });
    }
    return new Response(JSON.stringify({ name: "op-del" }), { status: 200 });
  };

  for (let i = 0; i < 8; i++) {
    const res = await handleRequest(
      new Request("https://summonghost.com/api/training/runs", {
        method: "POST",
        headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
        body: JSON.stringify({ shardText: makeDecisionShard(5) }),
      }),
      env,
      {},
      mockGcp,
    );
    assert.equal(res.status, 201);
    const created = await res.json();
    assert.equal(created.billingMode, "subscription");
    const tok = /RUN_TOKEN="([^"]+)"/.exec(latestStartup)?.[1];
    await handleRequest(
      new Request(`https://summonghost.com/api/training/runs/${created.run.id}/callback`, {
        method: "POST",
        headers: { authorization: `Bearer ${tok}`, "content-type": "application/json" },
        body: JSON.stringify({ status: "succeeded", progressPct: 100, stageText: "Done" }),
      }),
      env,
      {},
      mockGcp,
    );
  }
  const ninthRes = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ shardText: makeDecisionShard(5) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(ninthRes.status, 429);

  // customer.subscription.deleted deactivates subscription
  await sendWebhook({
    id: "evt_sub_del",
    type: "customer.subscription.deleted",
    data: { object: { id: "sub_xyz789", customer: "cus_abc123", ended_at: Math.floor(Date.now() / 1000) } },
  });
  assert.equal(env._store.users.get("usr_sub").subscription_status, "canceled");

  const afterCancel = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ shardText: makeDecisionShard(25) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(afterCancel.status, 402);

  // 3. Legacy prepaid credit fallback ($1.50 = 150 cents): 100% refund on failed_gate/cancel, charged ONLY on succeeded!
  env._store.users.get("usr_sub").credit_cents = 150;
  const credRun1Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ shardText: makeDecisionShard(5) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(credRun1Res.status, 201);
  const credRun1 = (await credRun1Res.json()).run;
  assert.equal(env._store.users.get("usr_sub").credit_cents, 0, "150 cents reserved");
  const credTok1 = /RUN_TOKEN="([^"]+)"/.exec(latestStartup)?.[1];

  await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${credRun1.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${credTok1}`, "content-type": "application/json" },
      body: JSON.stringify({ status: "failed_gate", progressPct: 100, stageText: "Gate failed" }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(env._store.users.get("usr_sub").credit_cents, 150, "100% refunded ($0 charged) on failed_gate");

  const credRun2Res = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ shardText: makeDecisionShard(5) }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(credRun2Res.status, 201);
  const credRun2 = (await credRun2Res.json()).run;
  const credTok2 = /RUN_TOKEN="([^"]+)"/.exec(latestStartup)?.[1];
  await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${credRun2.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${credTok2}`, "content-type": "application/json" },
      body: JSON.stringify({ status: "succeeded", progressPct: 100, stageText: "Promoted" }),
    }),
    env,
    {},
    mockGcp,
  );
  assert.equal(env._store.users.get("usr_sub").credit_cents, 0, "150 cents charged on succeeded");
});

test("/api/account/memory works with Cookie (CSRF-checked) & Bearer sg_live_..., sanitizes receipts, and prunes R2 to 10 recent promoted adapters", async () => {
  const env = makeEnv({ GCP_SERVICE_ACCOUNT_JSON: await makeFakeSaJson() });
  const rawSess = "mem_session_0123456789abcdefghijklmnopqrstuvwxyz";
  env._store.putUser({
    id: "usr_owner",
    google_sub: "sub-owner",
    email: "owner@example.com",
    name: "Owner",
  });
  env._store.sessions.set(await sha256Hex(rawSess), {
    id_hash: await sha256Hex(rawSess),
    user_id: "usr_owner",
    expires_at: Date.now() + 60_000,
  });

  // Mint SG_API_KEY
  const keyRes = await handleRequest(
    new Request("https://summonghost.com/api/keys", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ name: "for-you-cli" }),
    }),
    env,
  );
  assert.equal(keyRes.status, 201);
  const { secret: apiKey } = await keyRes.json();

  // Cross-origin cookie PUT /api/account/memory is refused (403)
  const csrfBlocked = await handleRequest(
    new Request("https://summonghost.com/api/account/memory", {
      method: "PUT",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://evil.example", "content-type": "application/json" },
      body: JSON.stringify({ updateOvernight: false }),
    }),
    env,
  );
  assert.equal(csrfBlocked.status, 403);

  // Headless CLI PUT /api/account/memory via Bearer sg_live_... WITHOUT Origin header succeeds!
  const putCli = await handleRequest(
    new Request("https://summonghost.com/api/account/memory", {
      method: "PUT",
      headers: { authorization: `Bearer ${apiKey}`, "content-type": "application/json" },
      body: JSON.stringify({
        summary: {
          pendingOverrides: 3,
          lastUpdatedAt: 1700000000000,
          activeRunId: "run_active123456",
          previousRunId: "run_prev123456",
          scoreBefore: 15,
          scoreAfter: 21,
          examTotal: 23,
          receipts: [
            "Keeps Stripe and airline receipts in For you",
            "Clears promo updates from 3 senders you dismissed",
            "Routes private finance questions locally",
            "Fourth receipt must be dropped",
          ],
        },
      }),
    }),
    env,
  );
  assert.equal(putCli.status, 200);
  const mem1 = await putCli.json();
  assert.equal(mem1.updateOvernight, true);
  assert.equal(mem1.summary.scoreBefore, 15);
  assert.equal(mem1.summary.scoreAfter, 21);
  assert.equal(mem1.summary.examTotal, 23);
  assert.equal(mem1.summary.previousRunId, "run_prev123456");
  assert.equal(mem1.summary.receipts.length, 3);

  // Browser cookie toggle updateOvernight: false preserves device-reported summary!
  const toggleRes = await handleRequest(
    new Request("https://summonghost.com/api/account/memory", {
      method: "PUT",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com", "content-type": "application/json" },
      body: JSON.stringify({ updateOvernight: false }),
    }),
    env,
  );
  assert.equal(toggleRes.status, 200);
  const mem2 = await toggleRes.json();
  assert.equal(mem2.updateOvernight, false);
  assert.equal(mem2.summary.scoreAfter, 21);
  assert.equal(mem2.summary.receipts.length, 3);

  // Sanitizer truncates receipt strings to <= 140 chars
  const longSummary = sanitizeMemorySummary({ receipts: ["x".repeat(200)] });
  assert.equal(longSummary.receipts[0].length, 140);

  // Complete 12 promoted runs and verify R2 retains strictly the 10 most recent lora.gguf artifacts (and 0 shards!)
  let latestStartup = "";
  const mockGcp = async (url, init = {}) => {
    if (String(url).includes("oauth2.googleapis.com/token")) return new Response(JSON.stringify({ access_token: "ya29.gcp" }), { status: 200 });
    if (String(url).includes("/instances") && init.method === "POST") {
      const payload = JSON.parse(init.body);
      latestStartup = payload.metadata.items.find((i) => i.key === "startup-script")?.value || "";
      return new Response(JSON.stringify({ name: "op-create" }), { status: 200 });
    }
    return new Response(JSON.stringify({ name: "op-del" }), { status: 200 });
  };

  const completedIds = [];
  for (let i = 0; i < 12; i++) {
    const createRes = await handleRequest(
      new Request("https://summonghost.com/api/training/runs", {
        method: "POST",
        headers: { authorization: `Bearer ${apiKey}`, "content-type": "application/json" },
        body: JSON.stringify({ label: `rev-${i}`, shardText: makeDecisionShard(5) }),
      }),
      env,
      {},
      mockGcp,
    );
    assert.equal(createRes.status, 201);
    const { run } = await createRes.json();
    // Monotonic created_at so oldest -> newest ordering is deterministic
    env._store.runs.get(run.id).created_at = 1_700_000_000_000 + i * 1000;
    const tok = /RUN_TOKEN="([^"]+)"/.exec(latestStartup)?.[1];
    await handleRequest(
      new Request(`https://summonghost.com/api/training/runs/${run.id}/artifact`, {
        method: "PUT",
        headers: {
          authorization: `Bearer ${tok}`,
          "x-artifact-filename": DECISION_ARTIFACT_FILENAME,
          "x-artifact-sha256": String(i % 10).repeat(64),
        },
        body: new Uint8Array([0x47, 0x47, 0x55, 0x46, i]),
      }),
      env,
    );
    await handleRequest(
      new Request(`https://summonghost.com/api/training/runs/${run.id}/callback`, {
        method: "POST",
        headers: { authorization: `Bearer ${tok}`, "content-type": "application/json" },
        body: JSON.stringify({ status: "succeeded", progressPct: 100, stageText: "Done" }),
      }),
      env,
      {},
      mockGcp,
    );
    completedIds.push(run.id);
  }

  const remainingKeys = [...env._store.r2.keys()];
  assert.equal(remainingKeys.filter((k) => k.startsWith("shards/")).length, 0, "zero input shards remain in R2");
  assert.equal(remainingKeys.filter((k) => k.startsWith("artifacts/")).length, 10, "strictly 10 newest promoted adapters retained");
  assert.equal(remainingKeys.some((k) => k.includes(completedIds[0])), false, "oldest run #0 pruned from R2");
  assert.equal(remainingKeys.some((k) => k.includes(completedIds[1])), false, "second-oldest run #1 pruned from R2");
  assert.equal(remainingKeys.some((k) => k.includes(completedIds[11])), true, "newest run #11 retained in R2");

  const mem3 = await (await handleRequest(
    new Request("https://summonghost.com/api/account/memory", { headers: { authorization: `Bearer ${apiKey}` } }),
    env,
  )).json();
  assert.equal(mem3.recentRuns.length, 10);
  assert.equal(mem3.recentRuns[0].id, completedIds[11]);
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
  assert.equal(cbRes.headers.get("location"), "/#account", "legacy /#/train returnTo redirects cleanly to /#account");
  const sessionCookie = extractCookie(cbRes, SESSION_COOKIE);
  assert.equal(env._store.sessions.has(await sha256Hex(sessionCookie)), true);

  const me = await (await handleRequest(new Request("https://summonghost.com/api/me", { headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}` } }), env)).json();
  assert.equal(me.creditCents, 0);
  assert.equal(me.firstAwakeningUsed, false);
  assert.equal(me.subscriptionActive, false);
  assert.equal(me.isHouse, false);

  const cleaned = sanitizeMachinesPayload({
    machines: [
      { host: "desk.tail1234.ts.net", role: "owner", ghost: "ghost", seen: 1234, extra: "drop" },
      { host: "evil.com", role: "owner", ghost: "ghost", seen: 1 },
    ],
    forgotten: ["old.tail1234.ts.net", "desk.tail1234.ts.net", "bad"],
  });
  assert.equal(cleaned.ok, true);
  assert.equal(normalizeHost("desk.tail1234.ts.net"), "desk.tail1234.ts.net");
  assert.equal(normalizeHost("evil.example.com"), null);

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

  // Legacy top-up parsing still works cleanly
  assert.equal(MIN_TOPUP_CENTS, 500);
  assert.equal(MAX_TOPUP_CENTS, 50000);
  assert.deepEqual(QUICK_TOPUP_DOLLARS, [5, 20, 50]);
  assert.deepEqual(parseTopupCents({ amountDollars: 10 }), { ok: true, amountCents: 1000 });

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

test("security headers, Cache-Control, static _headers, PUBLIC_ORIGIN, and spoofed X-Forwarded-* immunity", async () => {
  const env = makeEnv({
    GCP_SERVICE_ACCOUNT_JSON: await makeFakeSaJson(),
    PUBLIC_ORIGIN: "https://summonghost.com",
  });

  const assertSecurityHeaders = (res, expectedCache) => {
    assert.equal(res.headers.get("cache-control"), expectedCache);
    assert.equal(res.headers.get("x-content-type-options"), "nosniff");
    assert.equal(res.headers.get("referrer-policy"), "no-referrer");
    assert.equal(res.headers.get("x-frame-options"), "DENY");
    assert.match(res.headers.get("permissions-policy") || "", /camera=\(\)/);
    assert.match(res.headers.get("content-security-policy") || "", /frame-ancestors 'none'/);
  };

  const meRes = await handleRequest(new Request("https://summonghost.com/api/me"), env);
  assert.equal(meRes.status, 200);
  assertSecurityHeaders(meRes, "no-store");

  const missRes = await handleRequest(new Request("https://summonghost.com/nope"), { ...env, ASSETS: null });
  assert.equal(missRes.status, 404);
  assertSecurityHeaders(missRes, "no-store");

  const spoofedHeaders = {
    "x-forwarded-host": "evil.example",
    "x-forwarded-proto": "http",
  };
  const authStart = await handleRequest(
    new Request("https://internal.worker.invalid/auth/google?next=%2F%23account", { headers: spoofedHeaders }),
    env,
  );
  assert.equal(authStart.status, 302);
  assertSecurityHeaders(authStart, "no-store");
  const googleUrl = new URL(authStart.headers.get("location"));
  assert.equal(googleUrl.searchParams.get("redirect_uri"), "https://summonghost.com/auth/google/callback");
  assert.ok(!googleUrl.toString().includes("evil.example"));

  const now = Date.now();
  env._store.putUser({
    id: "usr_sec",
    google_sub: "sub_sec",
    email: "owner@example.com",
    name: "Owner",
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

  let subStripeBody = "";
  const subscribeRes = await handleRequest(
    new Request("https://internal.worker.invalid/api/billing/subscribe", {
      method: "POST",
      headers: {
        ...spoofedHeaders,
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({ plan: "monthly" }),
    }),
    env,
    {},
    async (url, init) => {
      assert.ok(String(url).includes("/checkout/sessions"));
      subStripeBody = init.body.toString();
      return new Response(JSON.stringify({ id: "cs_sec", url: "https://checkout.stripe.com/pay/cs_sec" }), { status: 200 });
    },
  );
  assert.equal(subscribeRes.status, 200);
  assertSecurityHeaders(subscribeRes, "no-store");
  assert.ok(subStripeBody.includes(encodeURIComponent("https://summonghost.com/#account?billing=success")));
  assert.ok(!subStripeBody.includes("evil.example"));
  assert.ok(!subStripeBody.includes("internal.worker.invalid"));

  let vmStartup = "";
  const runRes = await handleRequest(
    new Request("https://internal.worker.invalid/api/training/runs", {
      method: "POST",
      headers: {
        ...spoofedHeaders,
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({ targetModel: "ghost-decision-0.8b", shardText: makeDecisionShard(10) }),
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

  const { run } = await runRes.json();
  const runRow = env._store.runs.get(run.id);
  runRow.artifact_key = `artifacts/usr_sec/${run.id}/${DECISION_ARTIFACT_FILENAME}`;
  runRow.artifact_filename = DECISION_ARTIFACT_FILENAME;
  env._store.r2.set(runRow.artifact_key, new Uint8Array([1, 2, 3]));

  const dlArtifact = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run.id}/download`, {
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}` },
    }),
    env,
  );
  assert.equal(dlArtifact.status, 200);
  assertSecurityHeaders(dlArtifact, "private, no-store");
  assert.equal(
    dlArtifact.headers.get("content-disposition"),
    `attachment; filename="${DECISION_ARTIFACT_FILENAME}"`,
  );
  assert.equal(await verifyStripeSignature(env.STRIPE_WEBHOOK_SECRET, "t=1,v1=bad", "{}"), false);

  const headersFile = readFileSync(new URL("../public/_headers", import.meta.url), "utf8");
  assert.match(headersFile, /Content-Security-Policy:.*frame-ancestors 'none'/);
  assert.match(headersFile, /Permissions-Policy:\s*camera=\(\)/);
  assert.match(headersFile, /X-Frame-Options:\s*DENY/);
  assert.match(headersFile, /Referrer-Policy:\s*no-referrer/);
  assert.match(headersFile, /X-Content-Type-Options:\s*nosniff/);
  assert.match(headersFile, /\/sw\.js[\s\S]*Cache-Control:\s*no-cache/);
  assert.match(headersFile, /\/og-card\.png[\s\S]*Cache-Control:\s*public,\s*max-age=86400/);
});
