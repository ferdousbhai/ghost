/**
 * SummonGhost Cloudflare Worker entrypoint.
 *
 * Serves static assets for all page routes (logged-out Tailscale chat never hits
 * this script) and handles optional Google OAuth, synced machine lists, For you
 * memory state (`/api/account/memory`), Stripe subscription + outcome-gated
 * billing, `SG_API_KEY` CLI auth, and Ghost Decision 0.8B consolidation runs.
 */
import {
  apiError,
  authenticateUser,
  ensureSchema,
  handleAuthCallback,
  handleAuthGoogle,
  handleAuthLogout,
  handleMe,
  SECURITY_HEADERS,
} from "./auth.js";
import {
  handleAdminGrantCredits,
  handleCreateCheckout,
  handleCreateSubscription,
  handleGetBilling,
  handleStripeWebhook,
} from "./billing.js";
import { handleCreateKey, handleDeleteKey, handleListKeys } from "./keys.js";
import { handleGetMachines, handlePutMachines } from "./machines.js";
import { handleGetMemory, handlePutMemory } from "./memory.js";
import {
  handleCancelRun,
  handleCreateRun,
  handleDeleteRun,
  handleDownloadArtifact,
  handleDownloadCheckpoint,
  handleGetRun,
  handleListRuns,
  handleVmCallback,
  handleVmGetShard,
  handleVmPutArtifact,
  handleVmPutCheckpoint,
} from "./training.js";

const RUN_ID_RE = /^run_[0-9a-f]{12,32}$/;
const KEY_ID_RE = /^key_[0-9a-f]{10,32}$/;

async function routeApi(request, env, ctx, fetchImpl = fetch) {
  await ensureSchema(env);
  const url = new URL(request.url);
  const path = url.pathname;
  const method = request.method.toUpperCase();

  // Auth routes
  if (path === "/auth/google" && method === "GET") return handleAuthGoogle(request, env);
  if (path === "/auth/google/callback" && method === "GET") return handleAuthCallback(request, env, fetchImpl);
  if (path === "/auth/logout" && method === "POST") return handleAuthLogout(request, env);

  // Stripe webhook (verified via Stripe-Signature HMAC-SHA256; accepts both canonical paths)
  if ((path === "/api/billing/stripe-webhook" || path === "/api/billing/webhook") && method === "POST") {
    return handleStripeWebhook(request, env);
  }

  // Current account & capability probe (works signed out, cookie, or SG_API_KEY)
  if (path === "/api/me" && method === "GET") return handleMe(request, env);

  // Ephemeral GCP VM run-token-authenticated endpoints
  const vmMatch = /^\/api\/training\/runs\/([^/]+)\/(shard|callback|artifact|checkpoint)$/.exec(path);
  if (vmMatch) {
    const [, runId, action] = vmMatch;
    if (!RUN_ID_RE.test(runId)) return apiError(400, "invalid_id", "Invalid training run id.");
    if (action === "shard" && method === "GET") return handleVmGetShard(runId, request, env);
    if (action === "callback" && method === "POST") return handleVmCallback(runId, request, env, ctx, fetchImpl);
    if (action === "artifact" && method === "PUT") return handleVmPutArtifact(runId, request, env);
    if (action === "checkpoint" && method === "PUT") return handleVmPutCheckpoint(runId, request, env);
    // GET /checkpoint falls through to authenticated user download below!
    if (!(action === "checkpoint" && method === "GET")) {
      return apiError(405, "method_not_allowed", "Method not allowed.");
    }
  }

  // Session-cookie or SG_API_KEY authenticated endpoints
  const user = await authenticateUser(request, env);
  if (!user) return apiError(401, "unauthorized", "Sign in with Google or pass Authorization: Bearer sg_live_...");

  if (path === "/api/account/machines") {
    if (method === "GET") return handleGetMachines(user, env);
    if (method === "PUT") return handlePutMachines(request, user, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  if (path === "/api/account/memory") {
    if (method === "GET") return handleGetMemory(user, env);
    if (method === "PUT") return handlePutMemory(request, user, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  if (path === "/api/billing" && method === "GET") return handleGetBilling(user, env);
  if (path === "/api/billing/subscribe" && method === "POST") return handleCreateSubscription(request, user, env, fetchImpl);
  if (path === "/api/billing/checkout" && method === "POST") return handleCreateCheckout(request, user, env, fetchImpl);
  if (path === "/api/admin/credits" && method === "POST") return handleAdminGrantCredits(request, user, env);

  if (path === "/api/keys") {
    if (method === "GET") return handleListKeys(user, env);
    if (method === "POST") return handleCreateKey(request, user, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }
  const keyMatch = /^\/api\/keys\/([^/]+)$/.exec(path);
  if (keyMatch) {
    if (!KEY_ID_RE.test(keyMatch[1])) return apiError(400, "invalid_id", "Invalid API key id.");
    if (method === "DELETE") return handleDeleteKey(keyMatch[1], request, user, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  if (path === "/api/training/runs") {
    if (method === "GET") return handleListRuns(user, env, fetchImpl);
    if (method === "POST") return handleCreateRun(request, user, env, fetchImpl);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  const runMatch = /^\/api\/training\/runs\/([^/]+)(?:\/(cancel|download|checkpoint))?$/.exec(path);
  if (runMatch) {
    const [, runId, sub] = runMatch;
    if (!RUN_ID_RE.test(runId)) return apiError(400, "invalid_id", "Invalid training run id.");
    if (!sub) {
      if (method === "GET") return handleGetRun(runId, user, env, fetchImpl);
      if (method === "DELETE") return handleDeleteRun(runId, request, user, env, fetchImpl);
      return apiError(405, "method_not_allowed", "Method not allowed.");
    }
    if (sub === "cancel" && method === "POST") return handleCancelRun(runId, request, user, env, fetchImpl);
    if (sub === "download" && method === "GET") return handleDownloadArtifact(runId, user, env);
    if (sub === "checkpoint" && method === "GET") return handleDownloadCheckpoint(runId, user, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  return apiError(404, "not_found", "Not found.");
}

export async function handleRequest(request, env, ctx, fetchImpl = fetch) {
  const { pathname } = new URL(request.url);
  if (pathname.startsWith("/api/") || pathname.startsWith("/auth/")) {
    try {
      return await routeApi(request, env, ctx, fetchImpl);
    } catch {
      return apiError(500, "internal_error", "Unexpected server error.");
    }
  }
  if (env?.ASSETS?.fetch) {
    return env.ASSETS.fetch(request);
  }
  return new Response("Not found", {
    status: 404,
    headers: {
      "content-type": "text/plain; charset=utf-8",
      "cache-control": "no-store",
      ...SECURITY_HEADERS,
    },
  });
}

export default {
  async fetch(request, env, ctx) {
    return handleRequest(request, env, ctx, fetch);
  },
};
