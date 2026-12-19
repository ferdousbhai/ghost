/**
 * Ephemeral Google Cloud Compute Engine L4 GPU VM orchestration via REST API.
 * Uses pure Web Crypto RS256 Service Account JWT signing (zero npm dependencies).
 *
 * Security boundary:
 * - The ephemeral VM receives NO GCP IAM service account (`serviceAccounts: []`).
 * - It only holds a one-time run-scoped bearer token to pull its own shard, post
 *   progress/eval metrics, and stream the finished GGUF back to R2.
 * - The Worker deletes the VM immediately on terminal callback or user cancel, and
 *   GCP enforces a hard 3-hour `maxRunDuration` safety ceiling.
 */
import { signGcpJwt } from "./crypto.js";
import { GPU_TIERS, MODELS } from "./validate.js";

const COMPUTE_SCOPE = "https://www.googleapis.com/auth/compute";
const TOKEN_URL = "https://oauth2.googleapis.com/token";
const DEEP_LEARNING_IMAGE =
  "projects/deeplearning-platform-release/global/images/family/pytorch-2-9-cu129-ubuntu-2404-nvidia-580";

function parseServiceAccount(env) {
  if (!env?.GCP_SERVICE_ACCOUNT_JSON) {
    throw new Error("GCP_SERVICE_ACCOUNT_JSON secret is not configured.");
  }
  const sa = typeof env.GCP_SERVICE_ACCOUNT_JSON === "string"
    ? JSON.parse(env.GCP_SERVICE_ACCOUNT_JSON)
    : env.GCP_SERVICE_ACCOUNT_JSON;
  if (!sa?.client_email || !sa?.private_key) {
    throw new Error("GCP_SERVICE_ACCOUNT_JSON is missing client_email or private_key.");
  }
  return sa;
}

export async function getGcpAccessToken(env, fetchImpl = fetch) {
  const sa = parseServiceAccount(env);
  const assertion = await signGcpJwt(sa, COMPUTE_SCOPE);
  const res = await fetchImpl(TOKEN_URL, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "urn:ietf:params:oauth:grant-type:jwt-bearer",
      assertion,
    }),
  });
  if (!res.ok) {
    const detail = await res.text().catch(() => "");
    throw new Error(`GCP OAuth token exchange failed (${res.status}): ${detail.slice(0, 240)}`);
  }
  const data = await res.json();
  if (!data?.access_token) throw new Error("GCP OAuth response missing access_token.");
  return data.access_token;
}

/** Builds a self-contained startup script for an isolated ephemeral GCP L4 VM. */
export function buildStartupScript({
  apiOrigin,
  runId,
  runToken,
  targetModel,
  baseModel,
  quantization,
  hasShard,
}) {
  const recipe = MODELS[targetModel];
  if (!recipe) throw new Error(`Unknown model recipe: ${targetModel}`);
  const q = (quantization || recipe.defaultQuant).replace(/[^A-Za-z0-9_,-]/g, "");
  const repoUrl = recipe.repoUrl;
  const safeBase = String(baseModel || recipe.baseModel).replace(/[^A-Za-z0-9._/-]/g, "");
  const isDecision = targetModel === "ghost-decision-0.8b";

  return `#!/usr/bin/env bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
LOG="/var/log/summonghost-train.log"
exec > >(tee -a "$LOG") 2>&1

API_ORIGIN=${JSON.stringify(apiOrigin)}
RUN_ID=${JSON.stringify(runId)}
RUN_TOKEN=${JSON.stringify(runToken)}
TARGET_MODEL=${JSON.stringify(targetModel)}
BASE_MODEL=${JSON.stringify(safeBase)}
QUANT=${JSON.stringify(q)}
HAS_SHARD=${hasShard ? "1" : "0"}
REPO_URL=${JSON.stringify(repoUrl)}
WORK="/opt/summonghost-run"
mkdir -p "$WORK/out" "$WORK/data"
DONE=0

report() {
  local status="$1" pct="$2" stage="$3" err="\${4:-}" rep="\${5:-}"
  python3 - "$status" "$pct" "$stage" "$err" "$rep" <<'PY' | curl -fsS -X POST \
    -H "Authorization: Bearer $RUN_TOKEN" \
    -H "Content-Type: application/json" \
    --data-binary @- \
    "$API_ORIGIN/api/training/runs/$RUN_ID/callback" >/dev/null || true
import json, sys
status, pct, stage, err, rep_path = sys.argv[1:6]
payload = {"status": status, "progressPct": int(pct), "stageText": stage}
if err:
    payload["error"] = err[-1500:]
if rep_path:
    try:
        payload["report"] = json.load(open(rep_path))
    except Exception:
        pass
print(json.dumps(payload))
PY
}

on_exit() {
  local rc=$?
  if [[ "$DONE" -eq 0 ]]; then
    local tail_err
    tail_err="$(tail -n 30 "$LOG" 2>/dev/null || true)"
    report "failed" 0 "Training stopped with exit code $rc" "$tail_err"
  fi
}
trap on_exit EXIT

report "provisioning" 5 "VM booted; verifying L4 GPU and Python environment"
nvidia-smi --query-gpu=name,memory.total --format=csv,noheader || true
python3 -m pip install -q --upgrade 'transformers>=4.52' peft accelerate safetensors sentencepiece gguf huggingface-hub tokenizers

report "provisioning" 12 "Cloning training recipe"
git clone --depth 1 "$REPO_URL" "$WORK/repo"

if [[ "$HAS_SHARD" -eq 1 ]]; then
  report "provisioning" 18 "Downloading validated training shard"
  curl -fsSL -H "Authorization: Bearer $RUN_TOKEN" \
    "$API_ORIGIN/api/training/runs/$RUN_ID/shard" \
    -o "$WORK/custom_shard.jsonl"
fi

if [[ "${isDecision ? "1" : "0"}" -eq 1 ]]; then
  report "training" 25 "Preparing Ghost Decision train/val split"
  python3 - "$WORK/custom_shard.jsonl" "$WORK/data" <<'PY'
import pathlib, random, sys
src = pathlib.Path(sys.argv[1])
out = pathlib.Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)
rows = [ln.strip() for ln in src.read_text().splitlines() if ln.strip()]
rng = random.Random(42)
rng.shuffle(rows)
n_val = max(2, len(rows) // 10)
(out / "val.jsonl").write_text("\\n".join(rows[:n_val]) + "\\n")
(out / "train.jsonl").write_text("\\n".join(rows[n_val:]) + "\\n")
PY
  report "training" 35 "Fine-tuning Ghost Decision 0.8B on NVIDIA L4"
  PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True python3 -u "$WORK/repo/train.py" \
    --base-repo "$BASE_MODEL" \
    --work-dir "$WORK/repo" \
    --data-dir "$WORK/data" \
    --out-dir "$WORK/out"
  GGUF="$(find "$WORK/out" -maxdepth 2 -name '*Q8_0*.gguf' | head -n 1)"
  REPORT_JSON="$(find "$WORK/out" -maxdepth 2 -name '*report*.json' | head -n 1 || true)"
else
  report "training" 25 "Splitting custom ChatML shard (90/10 train/val)"
  python3 - "$WORK/custom_shard.jsonl" "$WORK/data" <<'PY'
import pathlib, random, sys
src = pathlib.Path(sys.argv[1])
out = pathlib.Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)
rows = [ln.strip() for ln in src.read_text().splitlines() if ln.strip()]
rng = random.Random(42)
rng.shuffle(rows)
n_val = max(2, len(rows) // 10)
(out / "val.jsonl").write_text("\\n".join(rows[:n_val]) + "\\n")
(out / "train.jsonl").write_text("\\n".join(rows[n_val:]) + "\\n")
PY
  report "training" 35 "Fine-tuning Ghost Agent 4B LoRA on NVIDIA L4"
  PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True python3 -u "$WORK/repo/train.py" \
    --base-model "$BASE_MODEL" \
    --slug "ghost-agent-4b" \
    --work-dir "$WORK/work" \
    --data-dir "$WORK/data" \
    --out-dir "$WORK/out" \
    --quants "$QUANT"
  GGUF="$(find "$WORK/out" -maxdepth 2 -name "ghost-agent-4b-${q}.gguf" | head -n 1)"
  if [[ -z "$GGUF" ]]; then
    GGUF="$(find "$WORK/out" -maxdepth 2 -name '*.gguf' | head -n 1)"
  fi
  REPORT_JSON="$WORK/out/training_report.json"
fi

[[ -n "\${GGUF:-}" && -s "$GGUF" ]] || { echo "No output GGUF produced" >&2; exit 1; }
SHA="$(sha256sum "$GGUF" | awk '{print $1}')"
FNAME="$(basename "$GGUF")"

report "uploading" 88 "Uploading $FNAME to Cloudflare R2"
curl -fsS -X PUT \
  -H "Authorization: Bearer $RUN_TOKEN" \
  -H "Content-Type: application/octet-stream" \
  -H "X-Artifact-Filename: $FNAME" \
  -H "X-Artifact-Sha256: $SHA" \
  --upload-file "$GGUF" \
  "$API_ORIGIN/api/training/runs/$RUN_ID/artifact" >/dev/null

DONE=1
report "succeeded" 100 "Training complete; GGUF ready to download" "" "\${REPORT_JSON:-}"
`;
}

export async function launchTrainingVm(env, spec, fetchImpl = fetch) {
  const project = spec.gcpProject || env.GCP_PROJECT;
  const zone = spec.gcpZone || env.GCP_ZONE || "asia-southeast1-b";
  if (!project || !zone) throw new Error("GCP_PROJECT and GCP_ZONE must be configured.");
  const tier = GPU_TIERS[spec.gpuTier] || GPU_TIERS["l4-spot"];
  const vmName = `sg-${spec.runId.replace(/^run_/, "").slice(0, 14).toLowerCase()}`;
  const startupScript = buildStartupScript(spec);
  const accessToken = await getGcpAccessToken(env, fetchImpl);

  const scheduling = {
    onHostMaintenance: "TERMINATE",
    automaticRestart: false,
    provisioningModel: tier.spot ? "SPOT" : "STANDARD",
    maxRunDuration: { seconds: "10800" },
  };
  if (tier.spot) {
    scheduling.instanceTerminationAction = "DELETE";
  }

  const body = {
    name: vmName,
    machineType: `zones/${zone}/machineTypes/g2-standard-4`,
    guestAccelerators: [
      {
        acceleratorType: `zones/${zone}/acceleratorTypes/nvidia-l4`,
        acceleratorCount: 1,
      },
    ],
    scheduling,
    disks: [
      {
        boot: true,
        autoDelete: true,
        initializeParams: {
          sourceImage: DEEP_LEARNING_IMAGE,
          diskSizeGb: "120",
          diskType: `zones/${zone}/diskTypes/pd-balanced`,
        },
      },
    ],
    networkInterfaces: [
      {
        network: "global/networks/default",
        accessConfigs: [{ name: "External NAT", type: "ONE_TO_ONE_NAT" }],
      },
    ],
    serviceAccounts: [],
    labels: {
      app: "summonghost",
      model: spec.targetModel.replace(/[^a-z0-9_-]/g, "-").slice(0, 60),
    },
    metadata: {
      items: [
        { key: "install-nvidia-driver", value: "True" },
        { key: "startup-script", value: startupScript },
      ],
    },
  };

  const url = `https://compute.googleapis.com/compute/v1/projects/${encodeURIComponent(project)}/zones/${encodeURIComponent(zone)}/instances`;
  const res = await fetchImpl(url, {
    method: "POST",
    headers: {
      authorization: `Bearer ${accessToken}`,
      "content-type": "application/json",
    },
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    const detail = await res.text().catch(() => "");
    let msg = `GCP VM create failed (${res.status})`;
    try {
      const parsed = JSON.parse(detail);
      if (parsed?.error?.message) msg = parsed.error.message;
    } catch {}
    throw new Error(msg);
  }
  return { project, zone, vmName };
}

export async function getTrainingVmStatus(env, project, zone, vmName, fetchImpl = fetch) {
  if (!project || !zone || !vmName) return "NOT_FOUND";
  const accessToken = await getGcpAccessToken(env, fetchImpl);
  const url = `https://compute.googleapis.com/compute/v1/projects/${encodeURIComponent(project)}/zones/${encodeURIComponent(zone)}/instances/${encodeURIComponent(vmName)}`;
  const res = await fetchImpl(url, {
    headers: { authorization: `Bearer ${accessToken}` },
  });
  if (res.status === 404) return "NOT_FOUND";
  if (!res.ok) throw new Error(`GCP VM status check failed (${res.status})`);
  const data = await res.json();
  return data?.status || "UNKNOWN";
}

export async function deleteTrainingVm(env, project, zone, vmName, fetchImpl = fetch) {
  if (!project || !zone || !vmName) return false;
  const accessToken = await getGcpAccessToken(env, fetchImpl);
  const url = `https://compute.googleapis.com/compute/v1/projects/${encodeURIComponent(project)}/zones/${encodeURIComponent(zone)}/instances/${encodeURIComponent(vmName)}`;
  const res = await fetchImpl(url, {
    method: "DELETE",
    headers: { authorization: `Bearer ${accessToken}` },
  });
  if (res.status === 404) return true;
  if (!res.ok) {
    const detail = await res.text().catch(() => "");
    throw new Error(`GCP VM delete failed (${res.status}): ${detail.slice(0, 200)}`);
  }
  return true;
}
