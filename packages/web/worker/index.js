/**
 * SummonGhost Cloudflare Worker entrypoint.
 *
 * Serves static assets for all page routes (logged-out Tailscale chat never hits
 * this script) and handles optional Google OAuth, synced machine lists, and
 * Google Cloud Ghost training runs under /auth/* and /api/*.
 */
import {
  apiError,
  getSessionUser,
  handleAuthCallback,
  handleAuthGoogle,
  handleAuthLogout,
  handleMe,
} from "./auth.js";
import { handleGetMachines, handlePutMachines } from "./machines.js";
import {
  handleCancelRun,
  handleCreateRun,
  handleDeleteRun,
  handleDownloadArtifact,
  handleGetRun,
  handleListRuns,
  handleVmCallback,
  handleVmGetShard,
  handleVmPutArtifact,
} from "./training.js";

const RUN_ID_RE = /^run_[0-9a-f]{12,32}$/;

async function routeApi(request, env, ctx, fetchImpl = fetch) {
  const url = new URL(request.url);
  const path = url.pathname;
  const method = request.method.toUpperCase();

  // Auth routes
  if (path === "/auth/google" && method === "GET") return handleAuthGoogle(request, env);
  if (path === "/auth/google/callback" && method === "GET") return handleAuthCallback(request, env, fetchImpl);
  if (path === "/auth/logout" && method === "POST") return handleAuthLogout(request, env);

  // Current account & capability probe (works both signed in and signed out)
  if (path === "/api/me" && method === "GET") return handleMe(request, env);

  // Ephemeral GCP VM run-token-authenticated endpoints
  const vmMatch = /^\/api\/training\/runs\/([^/]+)\/(shard|callback|artifact)$/.exec(path);
  if (vmMatch) {
    const [, runId, action] = vmMatch;
    if (!RUN_ID_RE.test(runId)) return apiError(400, "invalid_id", "Invalid training run id.");
    if (action === "shard" && method === "GET") return handleVmGetShard(runId, request, env);
    if (action === "callback" && method === "POST") return handleVmCallback(runId, request, env, ctx, fetchImpl);
    if (action === "artifact" && method === "PUT") return handleVmPutArtifact(runId, request, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  // Session-authenticated account endpoints
  const user = await getSessionUser(request, env);
  if (!user) return apiError(401, "unauthorized", "Sign in with Google to use this feature.");

  if (path === "/api/account/machines") {
    if (method === "GET") return handleGetMachines(user, env);
    if (method === "PUT") return handlePutMachines(request, user, env);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  if (path === "/api/training/runs") {
    if (method === "GET") return handleListRuns(user, env, fetchImpl);
    if (method === "POST") return handleCreateRun(request, user, env, fetchImpl);
    return apiError(405, "method_not_allowed", "Method not allowed.");
  }

  const runMatch = /^\/api\/training\/runs\/([^/]+)(?:\/(cancel|download))?$/.exec(path);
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
  return new Response("Not found", { status: 404 });
}

export default {
  async fetch(request, env, ctx) {
    return handleRequest(request, env, ctx, fetch);
  },
};
