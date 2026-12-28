/**
 * Optional Google OAuth 2.0 (Authorization Code + PKCE S256), D1 sessions,
 * and dual Cookie / `SG_API_KEY` authentication.
 * Signed-out visitors never hit auth and keep zero server state.
 */
import { isStripeConfigured } from "./billing.js";
import {
  cookieHeader,
  parseCookies,
  randomHex,
  randomToken,
  sha256Base64Url,
  sha256Hex,
  signToken,
  timingSafeEqual,
  verifyToken,
} from "./crypto.js";
import { getApiKeyUser } from "./keys.js";
import {
  ALLOWED_GCP_ZONES,
  GPU_TIERS,
  MAX_TOPUP_CENTS,
  MIN_TOPUP_CENTS,
  MODELS,
  QUICK_TOPUP_DOLLARS,
} from "./validate.js";

export const OAUTH_COOKIE = "__Host-sg_oauth";
export const SESSION_COOKIE = "__Host-sg_session";
export const SESSION_TTL_MS = 30 * 24 * 60 * 60 * 1000;
const OAUTH_TTL_MS = 10 * 60 * 1000;

export function isAuthConfigured(env) {
  return Boolean(env?.GOOGLE_CLIENT_ID && env?.GOOGLE_CLIENT_SECRET && env?.SESSION_SECRET);
}

export function isGcpConfigured(env) {
  return Boolean(env?.GCP_SERVICE_ACCOUNT_JSON && env?.GCP_PROJECT && env?.GCP_ZONE);
}

/** Owner/house accounts listed in HOUSE_CREDIT_EMAILS train on house billing and can grant credits. */
export function isHouseUser(env, user) {
  if (!user?.email) return false;
  const raw = String(env?.HOUSE_CREDIT_EMAILS || "").trim();
  if (!raw) return false;
  const email = user.email.toLowerCase();
  return raw.split(",").map((s) => s.trim().toLowerCase()).filter(Boolean).includes(email);
}

export const SECURITY_HEADERS = {
  "x-content-type-options": "nosniff",
  "referrer-policy": "no-referrer",
  "x-frame-options": "DENY",
  "permissions-policy": "camera=(), geolocation=(), microphone=(), payment=(), usb=()",
  "content-security-policy": "default-src 'none'; frame-ancestors 'none'",
};

export function json(data, status = 200, extraHeaders = {}) {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "content-type": "application/json; charset=utf-8",
      "cache-control": "no-store",
      ...SECURITY_HEADERS,
      ...extraHeaders,
    },
  });
}

export function apiError(status, code, message, extra = null) {
  const payload = { error: { code, message } };
  if (extra && typeof extra === "object") Object.assign(payload, extra);
  return json(payload, status);
}

/** CSRF defense for cookie-authenticated mutations: exact same-origin Origin header required. */
export function assertSameOrigin(request) {
  const origin = request.headers.get("origin");
  const expected = new URL(request.url).origin;
  if (!origin || origin !== expected) {
    return apiError(403, "forbidden_origin", "Cross-origin state-changing request refused.");
  }
  return null;
}

/** Enforces Origin CSRF guard for browser cookie sessions, while permitting Bearer SG_API_KEY CLI calls. */
export function assertSameOriginIfCookie(request, user) {
  if (user?.authMethod === "api_key") return null;
  return assertSameOrigin(request);
}

export async function getSessionUser(request, env, now = Date.now()) {
  if (!env?.DB) return null;
  const cookies = parseCookies(request.headers.get("cookie"));
  const raw = cookies.get(SESSION_COOKIE);
  if (!raw || raw.length < 24 || raw.length > 128) return null;
  const idHash = await sha256Hex(raw);
  const row = await env.DB.prepare(
    `SELECT u.id, u.email, u.name, u.credit_cents, s.expires_at
     FROM sessions s
     JOIN users u ON u.id = s.user_id
     WHERE s.id_hash = ?1 AND s.expires_at > ?2`,
  ).bind(idHash, now).first();
  if (!row) return null;
  return {
    id: row.id,
    email: row.email,
    name: row.name || "",
    creditCents: Number(row.credit_cents) || 0,
    authMethod: "cookie",
  };
}

export async function authenticateUser(request, env, now = Date.now()) {
  const fromCookie = await getSessionUser(request, env, now);
  if (fromCookie) return fromCookie;
  return getApiKeyUser(request, env, now);
}

function safeReturnTo(raw) {
  if (raw === "/#/train" || raw === "/" || raw === "/#/") return raw;
  return "/#/train";
}

function redirect(location, cookies = []) {
  const headers = new Headers({
    location,
    "cache-control": "no-store",
    ...SECURITY_HEADERS,
  });
  for (const c of cookies) headers.append("set-cookie", c);
  return new Response(null, { status: 302, headers });
}

export async function handleAuthGoogle(request, env) {
  const url = new URL(request.url);
  const returnTo = safeReturnTo(url.searchParams.get("next"));
  if (!isAuthConfigured(env)) {
    return redirect("/#/train?auth=unconfigured");
  }
  const state = randomToken(24);
  const verifier = randomToken(32);
  const challenge = await sha256Base64Url(verifier);
  const signed = await signToken(env.SESSION_SECRET, {
    state,
    verifier,
    returnTo,
    exp: Date.now() + OAUTH_TTL_MS,
  });
  const redirectUri = `${url.origin}/auth/google/callback`;
  const authUrl = new URL("https://accounts.google.com/o/oauth2/v2/auth");
  authUrl.searchParams.set("client_id", env.GOOGLE_CLIENT_ID);
  authUrl.searchParams.set("redirect_uri", redirectUri);
  authUrl.searchParams.set("response_type", "code");
  authUrl.searchParams.set("scope", "openid email profile");
  authUrl.searchParams.set("state", state);
  authUrl.searchParams.set("code_challenge", challenge);
  authUrl.searchParams.set("code_challenge_method", "S256");
  authUrl.searchParams.set("prompt", "select_account");
  const secure = url.protocol === "https:";
  return redirect(authUrl.toString(), [
    cookieHeader(OAUTH_COOKIE, signed, { maxAge: OAUTH_TTL_MS / 1000, secure }),
  ]);
}

export async function handleAuthCallback(request, env, fetchImpl = fetch) {
  const url = new URL(request.url);
  const secure = url.protocol === "https:";
  const clearOauth = cookieHeader(OAUTH_COOKIE, "", { maxAge: 0, secure });

  if (!isAuthConfigured(env)) {
    return redirect("/#/train?auth=unconfigured", [clearOauth]);
  }
  if (url.searchParams.get("error")) {
    return redirect("/#/train?auth=cancelled", [clearOauth]);
  }
  const code = url.searchParams.get("code") || "";
  const state = url.searchParams.get("state") || "";
  const cookies = parseCookies(request.headers.get("cookie"));
  const saved = await verifyToken(env.SESSION_SECRET, cookies.get(OAUTH_COOKIE));
  if (!code || !state || !saved || !timingSafeEqual(state, saved.state)) {
    return redirect("/#/train?auth=invalid_state", [clearOauth]);
  }

  const redirectUri = `${url.origin}/auth/google/callback`;
  const tokenRes = await fetchImpl("https://oauth2.googleapis.com/token", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      code,
      client_id: env.GOOGLE_CLIENT_ID,
      client_secret: env.GOOGLE_CLIENT_SECRET,
      redirect_uri: redirectUri,
      grant_type: "authorization_code",
      code_verifier: saved.verifier,
    }),
  });
  if (!tokenRes.ok) {
    return redirect("/#/train?auth=token_failed", [clearOauth]);
  }
  const tokenData = await tokenRes.json().catch(() => null);
  const accessToken = tokenData?.access_token;
  if (!accessToken) {
    return redirect("/#/train?auth=token_failed", [clearOauth]);
  }

  const infoRes = await fetchImpl("https://openidconnect.googleapis.com/v1/userinfo", {
    headers: { authorization: `Bearer ${accessToken}` },
  });
  if (!infoRes.ok) {
    return redirect("/#/train?auth=profile_failed", [clearOauth]);
  }
  const profile = await infoRes.json().catch(() => null);
  if (!profile?.sub || !profile?.email || profile.email_verified !== true) {
    return redirect("/#/train?auth=unverified_email", [clearOauth]);
  }

  const now = Date.now();
  const email = String(profile.email).trim().toLowerCase();
  const name = String(profile.name || "").trim().slice(0, 120);
  const existing = await env.DB.prepare("SELECT id FROM users WHERE google_sub = ?1")
    .bind(String(profile.sub))
    .first();
  let userId;
  if (existing?.id) {
    userId = existing.id;
    await env.DB.prepare("UPDATE users SET email = ?1, name = ?2, updated_at = ?3 WHERE id = ?4")
      .bind(email, name, now, userId)
      .run();
  } else {
    userId = "usr_" + randomHex(12);
    // Zero free starter credit: all hosted compute and storage are prepaid.
    await env.DB.prepare(
      "INSERT INTO users (id, google_sub, email, name, credit_cents, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
    ).bind(userId, String(profile.sub), email, name, now, now).run();
  }

  const rawSession = randomToken(32);
  const sessionHash = await sha256Hex(rawSession);
  await env.DB.batch([
    env.DB.prepare("DELETE FROM sessions WHERE expires_at <= ?1").bind(now),
    env.DB.prepare(
      "INSERT INTO sessions (id_hash, user_id, expires_at, created_at) VALUES (?1, ?2, ?3, ?4)",
    ).bind(sessionHash, userId, now + SESSION_TTL_MS, now),
  ]);

  return redirect(safeReturnTo(saved.returnTo), [
    clearOauth,
    cookieHeader(SESSION_COOKIE, rawSession, { maxAge: SESSION_TTL_MS / 1000, secure }),
  ]);
}

export async function handleAuthLogout(request, env) {
  const csrf = assertSameOrigin(request);
  if (csrf) return csrf;
  const cookies = parseCookies(request.headers.get("cookie"));
  const raw = cookies.get(SESSION_COOKIE);
  if (raw && env?.DB) {
    const idHash = await sha256Hex(raw);
    await env.DB.prepare("DELETE FROM sessions WHERE id_hash = ?1").bind(idHash).run();
  }
  const secure = new URL(request.url).protocol === "https:";
  return json(
    { ok: true },
    200,
    { "set-cookie": cookieHeader(SESSION_COOKIE, "", { maxAge: 0, secure }) },
  );
}

export async function handleMe(request, env) {
  const user = await authenticateUser(request, env);
  const house = isHouseUser(env, user);
  return json({
    user: user ? { id: user.id, email: user.email, name: user.name } : null,
    creditCents: user ? user.creditCents : 0,
    isHouse: house,
    authConfigured: isAuthConfigured(env),
    gcpConfigured: isGcpConfigured(env),
    stripeConfigured: isStripeConfigured(env),
    gcpProject: env?.GCP_PROJECT || "",
    gcpZone: env?.GCP_ZONE || "asia-southeast1-b",
    allowedZones: ALLOWED_GCP_ZONES,
    models: Object.values(MODELS),
    gpuTiers: Object.values(GPU_TIERS),
    minTopupCents: MIN_TOPUP_CENTS,
    maxTopupCents: MAX_TOPUP_CENTS,
    quickTopupDollars: QUICK_TOPUP_DOLLARS,
  });
}
