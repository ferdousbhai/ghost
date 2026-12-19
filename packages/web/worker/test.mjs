/**
 * Zero-dependency unit and contract tests for packages/web/worker/*.js.
 * Runs via `node --test packages/web/worker/test.mjs`.
 */
import assert from "node:assert/strict";
import test from "node:test";
import { OAUTH_COOKIE, SESSION_COOKIE } from "./auth.js";
import { sha256Hex, signGcpJwt, signToken, timingSafeEqual, verifyToken } from "./crypto.js";
import { handleRequest } from "./index.js";
import { normalizeHost, sanitizeMachinesPayload, validateTrainingShard } from "./validate.js";

/** Minimal in-memory D1 + R2 mock covering the exact SQL queries used by the Worker. */
function makeEnv(extra = {}) {
  const users = new Map();
  const usersBySub = new Map();
  const sessions = new Map();
  const userMachines = new Map();
  const runs = new Map();
  const events = [];
  let eventSeq = 0;
  const r2 = new Map();

  const execSql = (sql, params) => {
    const q = sql.replace(/\s+/g, " ").trim();
    if (q.startsWith("SELECT u.id, u.email, u.name, s.expires_at FROM sessions s")) {
      const s = sessions.get(params[0]);
      if (!s || s.expires_at <= params[1]) return null;
      const u = users.get(s.user_id);
      return u ? { id: u.id, email: u.email, name: u.name, expires_at: s.expires_at } : null;
    }
    if (q.startsWith("SELECT id FROM users WHERE google_sub")) {
      const u = usersBySub.get(params[0]);
      return u ? { id: u.id } : null;
    }
    if (q.startsWith("INSERT INTO users")) {
      const u = { id: params[0], google_sub: params[1], email: params[2], name: params[3], created_at: params[4], updated_at: params[5] };
      users.set(u.id, u);
      usersBySub.set(u.google_sub, u);
      return { success: true };
    }
    if (q.startsWith("UPDATE users SET")) {
      const u = users.get(params[3]);
      if (u) { u.email = params[0]; u.name = params[1]; u.updated_at = params[2]; }
      return { success: true };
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
        gcp_project: params[7], gcp_zone: params[8], gcp_vm_name: "",
        status: params[9], progress_pct: params[10], stage_text: params[11],
        shard_key: params[12], shard_rows: params[13], shard_bytes: params[14],
        artifact_key: "", artifact_bytes: 0, artifact_sha256: "", artifact_filename: "",
        report_json: "", error_text: "", run_token_hash: params[15],
        created_at: params[16], updated_at: params[16], finished_at: null,
      };
      runs.set(row.id, row);
      return { success: true };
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
    if (q.startsWith("UPDATE training_runs SET status = ?1, progress_pct = ?2")) {
      const r = runs.get(params[7]);
      if (r) {
        r.status = params[0]; r.progress_pct = params[1]; r.stage_text = params[2];
        r.error_text = params[3]; r.report_json = params[4]; r.updated_at = params[5]; r.finished_at = params[6];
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
    GCP_PROJECT: "gen-lang-client-0701601401",
    GCP_ZONE: "asia-southeast1-b",
    CLOUD_TRAIN_ALLOWLIST: "owner@example.com",
    _store: { users, sessions, userMachines, runs, events, r2 },
    ...extra,
  };
}

function makeChatMlShard(n = 20) {
  return Array.from({ length: n }, (_, i) => JSON.stringify({
    messages: [
      { role: "system", content: "You are Ghost." },
      { role: "user", content: `Check synthetic reminder ${i}` },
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
  const pair = await crypto.subtle.generateKey(
    { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
    true,
    ["sign", "verify"],
  );
  const pkcs8 = new Uint8Array(await crypto.subtle.exportKey("pkcs8", pair.privateKey));
  let b64 = "";
  for (let i = 0; i < pkcs8.length; i += 0x8000) b64 += String.fromCharCode(...pkcs8.subarray(i, i + 0x8000));
  const pem = `-----BEGIN PRIVATE KEY-----\n${btoa(b64)}\n-----END PRIVATE KEY-----`;
  const jwt = await signGcpJwt({ client_email: "trainer@proj.iam.gserviceaccount.com", private_key: pem }, "https://www.googleapis.com/auth/compute");
  assert.equal(jwt.split(".").length, 3);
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

  assert.equal(validateTrainingShard(makeChatMlShard(20), "ghost-agent-4b").ok, true);
  const secretLeak = JSON.stringify({ messages: [{ role: "user", content: "key AIzaSyA12345678901234567890123456789012345" }, { role: "assistant", content: "ok" }] });
  assert.equal(validateTrainingShard(secretLeak, "ghost-agent-4b").ok, false);
  const emailLeak = JSON.stringify({ messages: [{ role: "user", content: "mail realperson@gmail.com" }, { role: "assistant", content: "ok" }] });
  assert.equal(validateTrainingShard(emailLeak, "ghost-agent-4b").ok, false);
  const safeExample = JSON.stringify({ messages: [{ role: "user", content: "mail dana@example.com" }, { role: "assistant", content: "ok" }] });
  assert.equal(validateTrainingShard(safeExample, "ghost-agent-4b").ok, true);
});

test("full Google OAuth PKCE flow, session cookie, machine sync, CSRF, and logout", async () => {
  const env = makeEnv();
  // Signed-out /api/me returns user: null
  const me0 = await (await handleRequest(new Request("https://summonghost.com/api/me"), env)).json();
  assert.equal(me0.user, null);
  assert.equal(me0.authConfigured, true);

  // Start Google OAuth
  const startRes = await handleRequest(new Request("https://summonghost.com/auth/google?next=/%23/train"), env);
  assert.equal(startRes.status, 302);
  const loc = new URL(startRes.headers.get("location"));
  assert.equal(loc.origin, "https://accounts.google.com");
  assert.equal(loc.searchParams.get("code_challenge_method"), "S256");
  const oauthCookie = extractCookie(startRes, OAUTH_COOKIE);
  const state = loc.searchParams.get("state");
  assert.ok(oauthCookie && state);

  // Mock Google token + userinfo endpoints
  const mockFetch = async (url) => {
    if (String(url).includes("oauth2.googleapis.com/token")) {
      return new Response(JSON.stringify({ access_token: "ya29.test" }), { status: 200 });
    }
    if (String(url).includes("openidconnect.googleapis.com/v1/userinfo")) {
      return new Response(JSON.stringify({ sub: "google-sub-1", email: "owner@example.com", email_verified: true, name: "Owner" }), { status: 200 });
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
  assert.ok(sessionCookie.length > 20);
  // Session token is hashed at rest in D1
  assert.equal(env._store.sessions.has(sessionCookie), false);
  assert.equal(env._store.sessions.has(await sha256Hex(sessionCookie)), true);

  // Cross-origin PUT must be rejected by CSRF Origin guard
  const csrfRes = await handleRequest(
    new Request("https://summonghost.com/api/account/machines", {
      method: "PUT",
      headers: {
        cookie: `${SESSION_COOKIE}=${sessionCookie}`,
        origin: "https://evil.example",
        "content-type": "application/json",
      },
      body: JSON.stringify({ machines: [{ host: "desk.tail1234.ts.net", role: "owner", ghost: "ghost", seen: 10 }], forgotten: [] }),
    }),
    env,
  );
  assert.equal(csrfRes.status, 403);

  // Same-origin PUT persists machines cleanly
  const putRes = await handleRequest(
    new Request("https://summonghost.com/api/account/machines", {
      method: "PUT",
      headers: {
        cookie: `${SESSION_COOKIE}=${sessionCookie}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({ machines: [{ host: "desk.tail1234.ts.net", role: "owner", ghost: "ghost", seen: 42 }], forgotten: ["old.tail1234.ts.net"] }),
    }),
    env,
  );
  assert.equal(putRes.status, 200);

  const getRes = await handleRequest(
    new Request("https://summonghost.com/api/account/machines", {
      headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}` },
    }),
    env,
  );
  const saved = await getRes.json();
  assert.equal(saved.machines.length, 1);
  assert.equal(saved.machines[0].host, "desk.tail1234.ts.net");
  assert.deepEqual(saved.forgotten, ["old.tail1234.ts.net"]);

  // Logout destroys session
  const logoutRes = await handleRequest(
    new Request("https://summonghost.com/auth/logout", {
      method: "POST",
      headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}`, origin: "https://summonghost.com" },
    }),
    env,
  );
  assert.equal(logoutRes.status, 200);
  const after = await handleRequest(
    new Request("https://summonghost.com/api/account/machines", {
      headers: { cookie: `${SESSION_COOKIE}=${sessionCookie}` },
    }),
    env,
  );
  assert.equal(after.status, 401);
});

test("training run lifecycle: create (CLI mode), VM shard pull, artifact upload, callback, download, delete", async () => {
  const env = makeEnv();
  // Seed a signed-in user + session directly
  const rawSess = "sess_token_0123456789abcdefghijklmnopqrstuvwxyz";
  env._store.users.set("usr_1", { id: "usr_1", google_sub: "sub1", email: "user@example.com", name: "User" });
  env._store.sessions.set(await sha256Hex(rawSess), { id_hash: await sha256Hex(rawSess), user_id: "usr_1", expires_at: Date.now() + 60_000 });

  // Create run with scrubbed 20-row ChatML shard (user@example.com not on allowlist -> ready_for_cli with one-time token)
  const createRes = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: {
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({
        targetModel: "ghost-agent-4b",
        quantization: "Q4_K_M",
        gpuTier: "l4-spot",
        gcpZone: "asia-southeast1-b",
        label: "Personal v1",
        shardText: makeChatMlShard(20),
      }),
    }),
    env,
  );
  assert.equal(createRes.status, 201);
  const created = await createRes.json();
  assert.equal(created.run.status, "ready_for_cli");
  assert.equal(created.run.shardRows, 20);
  const tokenMatch = /Authorization: Bearer ([A-Za-z0-9_-]+)/.exec(created.cliCommand);
  assert.ok(tokenMatch, "CLI command carries one-time run token");
  const runId = created.run.id;
  const runToken = tokenMatch[1];

  // Wrong token cannot pull shard
  const badShard = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${runId}/shard`, {
      headers: { authorization: "Bearer wrong_token_01234567890123456789012345" },
    }),
    env,
  );
  assert.equal(badShard.status, 401);

  // Valid run token pulls shard
  const shardRes = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${runId}/shard`, {
      headers: { authorization: `Bearer ${runToken}` },
    }),
    env,
  );
  assert.equal(shardRes.status, 200);
  assert.equal((await shardRes.text()).trim().split("\n").length, 20);

  // VM streams GGUF artifact to R2
  const fakeGguf = new Uint8Array([0x47, 0x47, 0x55, 0x46, 0x03, 0x00, 0x00, 0x00]);
  const putArt = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${runId}/artifact`, {
      method: "PUT",
      headers: {
        authorization: `Bearer ${runToken}`,
        "x-artifact-filename": "ghost-agent-4b-Q4_K_M.gguf",
        "x-artifact-sha256": "a".repeat(64),
      },
      body: fakeGguf,
    }),
    env,
  );
  assert.equal(putArt.status, 200);

  // VM posts final eval report callback
  const cb = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${runId}/callback`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${runToken}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        status: "succeeded",
        progressPct: 100,
        stageText: "Done",
        report: { eval40: { passed: 38, total: 40 } },
      }),
    }),
    env,
  );
  assert.equal(cb.status, 200);

  // Owner downloads GGUF stream
  const dl = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${runId}/download`, {
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}` },
    }),
    env,
  );
  assert.equal(dl.status, 200);
  assert.equal(dl.headers.get("content-disposition"), 'attachment; filename="ghost-agent-4b-Q4_K_M.gguf"');
  assert.equal((await dl.arrayBuffer()).byteLength, fakeGguf.byteLength);

  // Owner deletes run -> removes D1 row and R2 objects
  const del = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${runId}`, {
      method: "DELETE",
      headers: { cookie: `${SESSION_COOKIE}=${rawSess}`, origin: "https://summonghost.com" },
    }),
    env,
  );
  assert.equal(del.status, 200);
  assert.equal(env._store.r2.size, 0);
});

test("allowlisted user launches isolated GCP L4 Spot VM and terminal callback deletes VM", async () => {
  const pair = await crypto.subtle.generateKey(
    { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
    true,
    ["sign", "verify"],
  );
  const pkcs8 = new Uint8Array(await crypto.subtle.exportKey("pkcs8", pair.privateKey));
  let b64 = "";
  for (let i = 0; i < pkcs8.length; i += 0x8000) b64 += String.fromCharCode(...pkcs8.subarray(i, i + 0x8000));
  const saJson = JSON.stringify({
    client_email: "summonghost-trainer@gen-lang-client-0701601401.iam.gserviceaccount.com",
    private_key: `-----BEGIN PRIVATE KEY-----\n${btoa(b64)}\n-----END PRIVATE KEY-----`,
  });

  const env = makeEnv({ GCP_SERVICE_ACCOUNT_JSON: saJson });
  const rawSess = "owner_session_token_0123456789abcdefghijklmnop";
  env._store.users.set("usr_owner", { id: "usr_owner", google_sub: "sub-owner", email: "owner@example.com", name: "Owner" });
  env._store.sessions.set(await sha256Hex(rawSess), { id_hash: await sha256Hex(rawSess), user_id: "usr_owner", expires_at: Date.now() + 60_000 });

  const calls = [];
  let capturedStartup = "";
  const mockFetch = async (url, init = {}) => {
    calls.push({ url: String(url), method: init.method || "GET" });
    if (String(url).includes("oauth2.googleapis.com/token")) {
      return new Response(JSON.stringify({ access_token: "ya29.gcp-test" }), { status: 200 });
    }
    if (String(url).includes("/instances") && init.method === "POST") {
      const payload = JSON.parse(init.body);
      assert.deepEqual(payload.serviceAccounts, [], "ephemeral VM must receive zero GCP IAM permissions");
      assert.equal(payload.scheduling.provisioningModel, "SPOT");
      assert.equal(payload.scheduling.maxRunDuration.seconds, "10800");
      capturedStartup = payload.metadata.items.find((i) => i.key === "startup-script")?.value || "";
      return new Response(JSON.stringify({ name: "op-1" }), { status: 200 });
    }
    if (String(url).includes("/instances/sg-") && init.method === "DELETE") {
      return new Response(JSON.stringify({ name: "op-del" }), { status: 200 });
    }
    throw new Error("unexpected GCP fetch: " + url);
  };

  const createRes = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: {
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({
        targetModel: "ghost-agent-4b",
        quantization: "Q4_K_M",
        gpuTier: "l4-spot",
        gcpZone: "asia-southeast1-b",
        shardText: makeChatMlShard(20),
      }),
    }),
    env,
    {},
    mockFetch,
  );
  assert.equal(createRes.status, 201);
  const { run } = await createRes.json();
  assert.equal(run.status, "provisioning");
  assert.ok(run.gcpVmName.startsWith("sg-"));
  const runToken = /RUN_TOKEN="([^"]+)"/.exec(capturedStartup)?.[1];
  assert.ok(runToken, "startup script carries scoped run token");

  // Second concurrent run is blocked by per-user active VM limit
  const dupRes = await handleRequest(
    new Request("https://summonghost.com/api/training/runs", {
      method: "POST",
      headers: {
        cookie: `${SESSION_COOKIE}=${rawSess}`,
        origin: "https://summonghost.com",
        "content-type": "application/json",
      },
      body: JSON.stringify({
        targetModel: "ghost-agent-4b",
        quantization: "Q4_K_M",
        shardText: makeChatMlShard(20),
      }),
    }),
    env,
    {},
    mockFetch,
  );
  assert.equal(dupRes.status, 409);

  // Terminal callback triggers immediate VM deletion
  const waitPromises = [];
  const cbRes = await handleRequest(
    new Request(`https://summonghost.com/api/training/runs/${run.id}/callback`, {
      method: "POST",
      headers: { authorization: `Bearer ${runToken}`, "content-type": "application/json" },
      body: JSON.stringify({ status: "succeeded", progressPct: 100, stageText: "Done" }),
    }),
    env,
    { waitUntil: (p) => waitPromises.push(p) },
    mockFetch,
  );
  assert.equal(cbRes.status, 200);
  await Promise.all(waitPromises);
  assert.ok(calls.some((c) => c.method === "DELETE" && c.url.includes(`/instances/${run.gcpVmName}`)), "VM deleted automatically on succeeded callback");
});
