/**
 * Pure Web Crypto primitives for SummonGhost's Cloudflare Worker.
 * Zero external dependencies; runs identically on Cloudflare Workers and Node.js.
 */

const enc = new TextEncoder();
const dec = new TextDecoder();

export function b64urlEncode(input) {
  const bytes = input instanceof Uint8Array ? input : enc.encode(String(input));
  let bin = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function b64urlDecode(str) {
  const norm = String(str).replace(/-/g, "+").replace(/_/g, "/");
  const pad = norm.length % 4 === 0 ? "" : "=".repeat(4 - (norm.length % 4));
  const bin = atob(norm + pad);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export function randomToken(byteLength = 32) {
  const bytes = new Uint8Array(byteLength);
  crypto.getRandomValues(bytes);
  return b64urlEncode(bytes);
}

export function randomHex(byteLength = 12) {
  const bytes = new Uint8Array(byteLength);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

export async function sha256Hex(input) {
  const data = input instanceof Uint8Array ? input : enc.encode(String(input));
  const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", data));
  return Array.from(hash, (b) => b.toString(16).padStart(2, "0")).join("");
}

export async function sha256Base64Url(input) {
  const data = input instanceof Uint8Array ? input : enc.encode(String(input));
  const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", data));
  return b64urlEncode(hash);
}

export function timingSafeEqual(a, b) {
  const sa = String(a || "");
  const sb = String(b || "");
  const ba = enc.encode(sa);
  const bb = enc.encode(sb);
  const len = Math.max(ba.length, bb.length);
  let diff = ba.length ^ bb.length;
  for (let i = 0; i < len; i++) {
    diff |= (ba[i] || 0) ^ (bb[i] || 0);
  }
  return diff === 0;
}

async function importHmacKey(secret) {
  return crypto.subtle.importKey(
    "raw",
    enc.encode(String(secret)),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
}

export async function signToken(secret, payload) {
  const body = b64urlEncode(JSON.stringify(payload));
  const key = await importHmacKey(secret);
  const sig = new Uint8Array(await crypto.subtle.sign("HMAC", key, enc.encode(body)));
  return `${body}.${b64urlEncode(sig)}`;
}

export async function verifyToken(secret, token, now = Date.now()) {
  if (typeof token !== "string") return null;
  const dot = token.indexOf(".");
  if (dot <= 0 || dot !== token.lastIndexOf(".")) return null;
  const body = token.slice(0, dot);
  const sig = token.slice(dot + 1);
  const key = await importHmacKey(secret);
  const expected = b64urlEncode(new Uint8Array(await crypto.subtle.sign("HMAC", key, enc.encode(body))));
  if (!timingSafeEqual(sig, expected)) return null;
  try {
    const parsed = JSON.parse(dec.decode(b64urlDecode(body)));
    if (!parsed || typeof parsed !== "object") return null;
    if (typeof parsed.exp === "number" && parsed.exp <= now) return null;
    return parsed;
  } catch {
    return null;
  }
}

export function parseCookies(header) {
  const map = new Map();
  if (!header) return map;
  for (const part of String(header).split(";")) {
    const eq = part.indexOf("=");
    if (eq <= 0) continue;
    const k = part.slice(0, eq).trim();
    const v = part.slice(eq + 1).trim();
    if (k && !map.has(k)) map.set(k, v);
  }
  return map;
}

export function cookieHeader(name, value, { maxAge, secure = true, sameSite = "Lax", path = "/" } = {}) {
  const parts = [`${name}=${value}`, `Path=${path}`, "HttpOnly", `SameSite=${sameSite}`];
  if (secure) parts.push("Secure");
  if (typeof maxAge === "number") parts.push(`Max-Age=${Math.max(0, Math.floor(maxAge))}`);
  return parts.join("; ");
}

function pemToDer(pem) {
  const body = String(pem || "")
    .replace(/\\n/g, "\n")
    .replace(/-----BEGIN [^-]+-----/g, "")
    .replace(/-----END [^-]+-----/g, "")
    .replace(/\s+/g, "");
  const bin = atob(body);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

/** Signs a short-lived RS256 OAuth2 JWT assertion for a GCP Service Account. */
export async function signGcpJwt(sa, scope, nowSec = Math.floor(Date.now() / 1000)) {
  if (!sa?.client_email || !sa?.private_key) {
    throw new Error("Invalid GCP service account JSON");
  }
  const header = b64urlEncode(JSON.stringify({ alg: "RS256", typ: "JWT" }));
  const claim = b64urlEncode(JSON.stringify({
    iss: sa.client_email,
    sub: sa.client_email,
    scope,
    aud: "https://oauth2.googleapis.com/token",
    iat: nowSec,
    exp: nowSec + 3600,
  }));
  const signingInput = `${header}.${claim}`;
  const key = await crypto.subtle.importKey(
    "pkcs8",
    pemToDer(sa.private_key),
    { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = new Uint8Array(await crypto.subtle.sign("RSASSA-PKCS1-v1_5", key, enc.encode(signingInput)));
  return `${signingInput}.${b64urlEncode(sig)}`;
}
