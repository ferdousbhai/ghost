/**
 * Ephemeral Google Cloud Compute Engine L4 GPU VM orchestration via REST API.
 * Uses pure Web Crypto RS256 Service Account JWT signing (zero npm dependencies).
 *
 * Tinker-style checkpointing & metering:
 * - Optional parent LoRA checkpoint is downloaded and merged into the base weights
 *   before training so weekly flywheel runs continue from the previous checkpoint.
 * - Reports exact tokenizer-counted `actualTokens` back to the Worker for settlement.
 * - Streams both quantized `.gguf` and compact `lora.tar.gz` checkpoint to R2.
 * - The ephemeral VM receives zero GCP IAM permissions (`serviceAccounts: []`).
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
  epochs = 3,
  hasShard = true,
  hasParentCheckpoint = false,
}) {
  const recipe = MODELS[targetModel];
  if (!recipe) throw new Error(`Unknown model recipe: ${targetModel}`);
  const q = (quantization || recipe.defaultQuant).replace(/[^A-Za-z0-9_,-]/g, "");
  const repoUrl = recipe.repoUrl;
  const repoSubdir = String(recipe.repoSubdir || "").replace(/[^A-Za-z0-9._/-]/g, "");
  const safeBase = String(baseModel || recipe.baseModel).replace(/[^A-Za-z0-9._/-]/g, "");
  const safeEpochs = Math.max(1, Math.min(5, Math.round(Number(epochs) || 3)));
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
EPOCHS=${safeEpochs}
HAS_SHARD=${hasShard ? "1" : "0"}
HAS_PARENT=${hasParentCheckpoint ? "1" : "0"}
REPO_URL=${JSON.stringify(repoUrl)}
REPO_SUBDIR=${JSON.stringify(repoSubdir)}
WORK="/opt/summonghost-run"
RECIPE_DIR="$WORK/repo\${REPO_SUBDIR:+/$REPO_SUBDIR}"
mkdir -p "$WORK/out" "$WORK/data"
DONE=0
ACTUAL_TOKENS=0

report() {
  local status="$1" pct="$2" stage="$3" err="\${4:-}" rep="\${5:-}"
  python3 - "$status" "$pct" "$stage" "$err" "$rep" "$ACTUAL_TOKENS" <<'PY' | curl -fsS -X POST \
    -H "Authorization: Bearer $RUN_TOKEN" \
    -H "Content-Type: application/json" \
    --data-binary @- \
    "$API_ORIGIN/api/training/runs/$RUN_ID/callback" >/dev/null || true
import json, sys
status, pct, stage, err, rep_path, toks = sys.argv[1:7]
payload = {"status": status, "progressPct": int(pct), "stageText": stage, "actualTokens": int(toks or 0)}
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
command -v cmake >/dev/null 2>&1 || (sudo apt-get update -qq && sudo apt-get install -y -qq cmake ninja-build build-essential libcurl4-openssl-dev)
PIP_BREAK_SYSTEM_PACKAGES=1 python3 -m pip install -q --upgrade 'transformers>=5.17' 'jinja2>=3.1.6' peft accelerate safetensors sentencepiece gguf huggingface-hub tokenizers

report "provisioning" 12 "Cloning training recipe"
git clone --depth 1 "$REPO_URL" "$WORK/repo"

if [[ "$HAS_SHARD" -eq 1 ]]; then
  report "provisioning" 18 "Downloading validated training shard"
  curl -fsSL -H "Authorization: Bearer $RUN_TOKEN" \
    "$API_ORIGIN/api/training/runs/$RUN_ID/shard" \
    -o "$WORK/custom_shard.jsonl"
fi

EFFECTIVE_BASE="$BASE_MODEL"
if [[ "$HAS_PARENT" -eq 1 ]]; then
  report "provisioning" 22 "Downloading parent LoRA checkpoint to resume from"
  mkdir -p "$WORK/parent_lora" "$WORK/merged_base"
  curl -fsSL -H "Authorization: Bearer $RUN_TOKEN" \
    "$API_ORIGIN/api/training/runs/$RUN_ID/parent-checkpoint" \
    -o "$WORK/parent_lora.tar.gz"
  tar -xzf "$WORK/parent_lora.tar.gz" -C "$WORK/parent_lora"
  python3 - "$BASE_MODEL" "$WORK/parent_lora" "$WORK/merged_base" <<'PY'
import pathlib, sys, torch, transformers
from peft import PeftModel
from transformers import AutoConfig, AutoModelForCausalLM, AutoTokenizer
base_id, lora_root, out_dir = sys.argv[1:4]
adapters = list(pathlib.Path(lora_root).rglob("adapter_config.json"))
if not adapters:
    raise RuntimeError("Parent checkpoint archive missing adapter_config.json")
lora_dir = str(adapters[0].parent)
tok = AutoTokenizer.from_pretrained(base_id)
cfg = AutoConfig.from_pretrained(base_id)
archs = list(getattr(cfg, "architectures", None) or [])
is_mm = any("ConditionalGeneration" in a for a in archs) or hasattr(cfg, "vision_config") or hasattr(cfg, "audio_config")
loader = AutoModelForCausalLM
if is_mm:
    for attr in ("AutoModelForMultimodalLM", "AutoModelForImageTextToText"):
        if hasattr(transformers, attr):
            loader = getattr(transformers, attr)
            break
model = loader.from_pretrained(base_id, dtype=torch.bfloat16, device_map="cpu", use_kernels=False)
model = PeftModel.from_pretrained(model, lora_dir).merge_and_unload()
model.save_pretrained(out_dir, safe_serialization=True)
tok.save_pretrained(out_dir)
PY
  EFFECTIVE_BASE="$WORK/merged_base"
fi

report "training" 28 "Splitting dataset and metering exact training tokens"
ACTUAL_TOKENS="$(python3 - "$WORK/custom_shard.jsonl" "$WORK/data" "$EFFECTIVE_BASE" "$EPOCHS" <<'PY'
import json, pathlib, random, sys
from transformers import AutoTokenizer
src, out_dir, base_id, epochs = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3], int(sys.argv[4])
out_dir.mkdir(parents=True, exist_ok=True)
rows = [ln.strip() for ln in src.read_text().splitlines() if ln.strip()]
rng = random.Random(42)
rng.shuffle(rows)
n_val = max(2, len(rows) // 10)
val_rows, tr_rows = rows[:n_val], rows[n_val:]
(out_dir / "val.jsonl").write_text("\\n".join(val_rows) + "\\n")
(out_dir / "train.jsonl").write_text("\\n".join(tr_rows) + "\\n")
tok = AutoTokenizer.from_pretrained(base_id)
total = 0
for ln in tr_rows:
    obj = json.loads(ln)
    if isinstance(obj.get("messages"), list):
        txt = "\\n".join(str(m.get("content", "")) for m in obj["messages"] if isinstance(m, dict))
    else:
        txt = json.dumps(obj, ensure_ascii=False)
    total += len(tok.encode(txt, add_special_tokens=False))
print(max(1000, total * epochs))
PY
)"

if [[ "${isDecision ? "1" : "0"}" -eq 1 ]]; then
  report "training" 38 "Fine-tuning Ghost Decision 0.8B ($ACTUAL_TOKENS train tokens)"
  PYTORCH_ALLOC_CONF=expandable_segments:True PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True python3 -u "$RECIPE_DIR/train.py" \
    --base-repo "$EFFECTIVE_BASE" \
    --work-dir "$RECIPE_DIR" \
    --data-dir "$WORK/data" \
    --out-dir "$WORK/out" \
    --epochs "$EPOCHS"
  GGUF="$(find "$WORK/out" -maxdepth 2 -name '*Q8_0*.gguf' | head -n 1)"
  LORA_TGZ="$(find "$WORK/out" -maxdepth 2 -name '*lora*.tar.gz' | head -n 1 || true)"
  REPORT_JSON="$(find "$WORK/out" -maxdepth 2 -name '*report*.json' | head -n 1 || true)"
else
  report "training" 38 "Fine-tuning $TARGET_MODEL LoRA ($ACTUAL_TOKENS train tokens)"
  PYTORCH_ALLOC_CONF=expandable_segments:True PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True python3 -u "$RECIPE_DIR/train.py" \
    --base-model "$EFFECTIVE_BASE" \
    --slug "$TARGET_MODEL" \
    --work-dir "$WORK/work" \
    --data-dir "$WORK/data" \
    --out-dir "$WORK/out" \
    --epochs "$EPOCHS" \
    --quants "$QUANT" \
    --skip-gguf \
    --skip-baseline-eval
  report "training" 74 "Exporting $TARGET_MODEL GGUF ($QUANT) in isolated process"
  python3 -u "$RECIPE_DIR/train.py" \
    --base-model "$EFFECTIVE_BASE" \
    --slug "$TARGET_MODEL" \
    --work-dir "$WORK/work" \
    --data-dir "$WORK/data" \
    --out-dir "$WORK/out" \
    --quants "$QUANT" \
    --export-mmproj \
    --export-only
  GGUF="$(find "$WORK/out" -maxdepth 2 -name "${targetModel}-${q}.gguf" | head -n 1)"
  if [[ -z "$GGUF" ]]; then
    GGUF="$(find "$WORK/out" -maxdepth 2 -name '*.gguf' ! -name 'mmproj-*' | head -n 1)"
  fi
  LORA_TGZ="$(find "$WORK/out" -maxdepth 2 -name '*lora*.tar.gz' | head -n 1 || true)"
  REPORT_JSON="$WORK/out/training_report.json"
fi

[[ -n "\${GGUF:-}" && -s "$GGUF" ]] || { echo "No output GGUF produced" >&2; exit 1; }
SHA="$(sha256sum "$GGUF" | awk '{print $1}')"
FNAME="$(basename "$GGUF")"

if [[ -n "\${LORA_TGZ:-}" && -s "$LORA_TGZ" ]]; then
  report "uploading" 84 "Saving LoRA checkpoint to Cloudflare R2"
  curl -fsS -X PUT \
    -H "Authorization: Bearer $RUN_TOKEN" \
    -H "Content-Type: application/gzip" \
    --upload-file "$LORA_TGZ" \
    "$API_ORIGIN/api/training/runs/$RUN_ID/checkpoint" >/dev/null || true
fi

report "uploading" 90 "Uploading $FNAME to Cloudflare R2"
curl -fsS -X PUT \
  -H "Authorization: Bearer $RUN_TOKEN" \
  -H "Content-Type: application/octet-stream" \
  -H "X-Artifact-Filename: $FNAME" \
  -H "X-Artifact-Sha256: $SHA" \
  --upload-file "$GGUF" \
  "$API_ORIGIN/api/training/runs/$RUN_ID/artifact" >/dev/null

DONE=1
report "succeeded" 100 "Training complete; GGUF and LoRA checkpoint ready" "" "\${REPORT_JSON:-}"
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
    machineType: `zones/${zone}/machineTypes/g2-standard-12`,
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
