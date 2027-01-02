//! Hardware-aware model recommendation, cloud subscription onboarding, and
//! reversible local model setup for `ghost setup`, `ghost-bar`, the Omarchy bar
//! widget, `Ghost.app`, and the installer.
//!
//! On Linux/Omarchy, local models prefer `omarchy-local-ai` (`omarchy-models use <recipe>`)
//! when a recipe is available in the machine's catalog, falling back to a
//! SHA-256-verified direct Hugging Face download under `$XDG_DATA_HOME/ghost/models/`
//! served by a hardened loopback-only user systemd unit (`ghost-local-agent.service`
//! on `:9931`, `ghost-decision.service` on `:9932`), undone via `ghost setup --remove-local`.
//! On macOS, `ghost setup` detects `litert-lm` on `127.0.0.1:9379` and `Ghost.app`
//! `SMAppService` / `~/Library/LaunchAgents` plists instead of `omarchy-local-ai` or systemd.
use crate::client::Client;
use crate::config::{Overrides, load_config, save_decision_model};
use crate::decision_client::{list_decision_models, resolve_google_api_key};
use crate::env::{Env, var, which};
use crate::http::{Address, send_pooled_text};
use crate::local_turn::LocalBackend;
use crate::private_file::{ensure_private_dir, write_text_atomic};
use crate::process::run_command;
use crate::quota::{QuotaTracker, RuntimeKind};
use crate::xdg::{Base, base_dir};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Marker line written at the top of Ghost-managed fallback systemd user units so
/// `ghost setup --remove-local` never removes a user-authored or external unit.
pub const MANAGED_UNIT_MARKER: &str = "# Managed by ghost setup (undo: ghost setup --remove-local)";

pub const LOCAL_AGENT_UNIT: &str = "ghost-local-agent.service";
pub const LOCAL_DECISION_UNIT: &str = "ghost-decision.service";
pub const LOCAL_AGENT_PORT: u16 = 9931;
pub const LOCAL_DECISION_PORT: u16 = 9932;
pub const LITERT_LM_PORT: u16 = 9379;
pub const MACOS_GHOSTD_PLIST: &str = "com.ferdousbhai.ghostd.plist";
pub const MACOS_LITERT_PLIST: &str = "com.ferdousbhai.litert-lm.plist";

/// Host OS family used for platform-aware setup detection, planning, and execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
}

impl Platform {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") { Self::MacOs } else { Self::Linux }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOs => "macos",
        }
    }
}

const OMARCHY_LIST_TIMEOUT: Duration = Duration::from_secs(4);
const HEALTH_WAIT_TIMEOUT: Duration = Duration::from_secs(45);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const HEALTH_REQ_TIMEOUT: Duration = Duration::from_millis(800);

/// One pinned file inside a verified Hugging Face GGUF release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedFile {
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub is_mmproj: bool,
}

/// One pinned Ghost Model specification (Apache-2.0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinnedModel {
    pub id: &'static str,
    pub name: &'static str,
    pub kind: &'static str,
    pub repo: &'static str,
    pub rev: &'static str,
    pub download_gib: f64,
    pub min_ram_gib: f64,
    pub multimodal: bool,
    pub context: u64,
    pub port: u16,
    pub unit: &'static str,
    pub files: &'static [PinnedFile],
}

impl PinnedModel {
    pub fn file_url(&self, file: &PinnedFile) -> String {
        format!("https://huggingface.co/{}/resolve/{}/{}", self.repo, self.rev, file.filename)
    }

    /// True only when `rev` is a 40-hex commit SHA and every file carries a positive byte count
    /// and a 64-hex SHA-256 digest (refuses unpinned or placeholder downloads).
    pub fn has_verified_pin(&self) -> bool {
        self.rev.len() == 40
            && self.rev.bytes().all(|b| b.is_ascii_hexdigit())
            && !self.files.is_empty()
            && self.files.iter().all(|f| f.bytes > 0 && f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

/// Gemma 4 E2B local assistant (`ferdous/ghost-agent-e2b-GGUF` for Linux/llama.cpp;
/// `ferdous/ghost-agent-e2b-litertlm` on macOS Apple Neural Engine via `packages/mac/Resources/models.lock`).
pub const GHOST_AGENT_E2B: PinnedModel = PinnedModel {
    id: "ghost-agent-e2b",
    name: "Ghost Agent E2B",
    kind: "text",
    repo: "ferdous/ghost-agent-e2b-GGUF",
    rev: "9d69e34e605815ccda138dcdb00ba81cf8dfcc80",
    download_gib: 4.10,
    min_ram_gib: 7.0,
    multimodal: true,
    context: 16_384,
    port: LOCAL_AGENT_PORT,
    unit: LOCAL_AGENT_UNIT,
    files: &[
        PinnedFile {
            filename: "ghost-agent-e2b-Q4_K_M.gguf",
            bytes: 3_416_124_992,
            sha256: "50fe1277159dda4e0fe5f081b19113dbe0555c83481a542a57b19ea3b80454f8",
            is_mmproj: false,
        },
        PinnedFile {
            filename: "mmproj-ghost-agent-e2b-F16.gguf",
            bytes: 985_653_600,
            sha256: "a2188302d2496a245e610d4ad9c09464e6da838c8060bff0a6f3d3f699093cff",
            is_mmproj: true,
        },
    ],
};

pub const GHOST_DECISION_08B: PinnedModel = PinnedModel {
    id: "ghost-decision-0.8b",
    name: "Ghost Decision 0.8B",
    kind: "decision",
    repo: "ferdous/ghost-decision-0.8b-GGUF",
    rev: "538d9c86bae4a89ed9b413226da9ce9cedd714b6",
    download_gib: 0.76,
    min_ram_gib: 3.5,
    multimodal: false,
    context: 8_192,
    port: LOCAL_DECISION_PORT,
    unit: LOCAL_DECISION_UNIT,
    files: &[PinnedFile {
        filename: "ghost-decision-0.8b-Q8_0.gguf",
        bytes: 811_845_120,
        sha256: "33a2fb4ff2a17481240b97522c7e00dfc5f199da46827b277ef1ecf77f5d1fe3",
        is_mmproj: false,
    }],
};

pub fn pinned_model(id: &str) -> Option<&'static PinnedModel> {
    match id {
        "ghost-agent-e2b" => Some(&GHOST_AGENT_E2B),
        "ghost-decision-0.8b" => Some(&GHOST_DECISION_08B),
        _ => None,
    }
}

/// Hardware summary detected without mutating the machine.
#[derive(Clone, Debug, PartialEq)]
pub struct HardwareInfo {
    pub platform: Platform,
    pub ram_gib: f64,
    pub arch: String,
    pub has_gpu: bool,
    pub gpu_label: String,
    pub omarchy_models: bool,
    pub litert_lm: Option<PathBuf>,
    pub ghost_app: Option<PathBuf>,
    pub llama_server: Option<PathBuf>,
}

impl HardwareInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "platform": self.platform.as_str(),
            "ramGib": (self.ram_gib * 10.0).round() / 10.0,
            "arch": self.arch,
            "hasGpu": self.has_gpu,
            "gpuLabel": self.gpu_label,
            "omarchyModels": self.omarchy_models,
            "litertLm": self.litert_lm.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "ghostApp": self.ghost_app.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "llamaServer": self.llama_server.as_ref().map(|p| p.to_string_lossy().into_owned()),
        })
    }
}

/// One entry from `omarchy-local-ai list --json`.
#[derive(Clone, Debug, PartialEq)]
pub struct OmarchyCatalogEntry {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub installed: bool,
    pub available: bool,
    pub best: bool,
    pub active: bool,
    pub download_gib: Option<f64>,
    pub ram_gib: Option<f64>,
    pub reason: String,
}

/// How a local model will be installed and served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMethod {
    OmarchyLocalAi,
    LiteRtLm,
    DirectLlamaServer,
}

impl InstallMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OmarchyLocalAi => "omarchy-local-ai",
            Self::LiteRtLm => "litert-lm",
            Self::DirectLlamaServer => "llama-server",
        }
    }
}

/// Recommended local chat model for this machine.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalChatRecommendation {
    pub id: String,
    pub name: String,
    pub download_gib: f64,
    pub multimodal: bool,
    pub method: InstallMethod,
    pub installed: bool,
    pub reason: String,
}

fn round_gib(value: f64) -> f64 {
    let rounded = (value * 100.0).round() / 100.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

impl LocalChatRecommendation {
    pub fn summary(&self) -> String {
        let cap = if self.multimodal { "text + images" } else { "text" };
        format!("{} · {:.1} GB ({cap})", self.name, self.download_gib)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "downloadGib": round_gib(self.download_gib),
            "multimodal": self.multimodal,
            "method": self.method.as_str(),
            "installed": self.installed,
            "reason": self.reason,
            "summary": self.summary(),
        })
    }
}

/// Recommended decision model for this machine.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionRecommendation {
    pub id: String,
    pub name: String,
    pub local: bool,
    pub download_gib: f64,
    pub method: Option<InstallMethod>,
    pub reason: String,
}

impl DecisionRecommendation {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "local": self.local,
            "downloadGib": round_gib(self.download_gib),
            "method": self.method.map(InstallMethod::as_str),
            "reason": self.reason,
        })
    }
}

/// Compact zero-subprocess hint returned in `GET /api/ghost` and used by `ghost-bar`.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalHint {
    pub recipe: &'static str,
    pub name: &'static str,
    pub download_gib: f64,
    pub multimodal: bool,
    pub summary: String,
    pub command: &'static str,
}

impl LocalHint {
    pub fn to_json(&self) -> Value {
        json!({
            "recipe": self.recipe,
            "name": self.name,
            "downloadGib": self.download_gib,
            "multimodal": self.multimodal,
            "summary": self.summary,
            "command": self.command,
        })
    }
}

/// One cloud runtime's readiness snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudRuntimeStatus {
    pub runtime: RuntimeKind,
    pub installed: bool,
    pub signed_out: bool,
    pub exhausted: bool,
    pub remaining_percent: Option<u8>,
    pub tier: Option<String>,
}

impl CloudRuntimeStatus {
    pub fn ready(&self) -> bool {
        self.installed && !self.signed_out && !self.exhausted
    }

    pub fn state_label(&self) -> &'static str {
        if !self.installed {
            "not installed"
        } else if self.signed_out {
            "signed out"
        } else if self.exhausted {
            "quota exhausted"
        } else {
            "ready"
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.runtime.as_str(),
            "name": self.runtime.display_name(),
            "account": self.runtime.account_name(),
            "installed": self.installed,
            "ready": self.ready(),
            "signedOut": self.signed_out,
            "exhausted": self.exhausted,
            "remainingPercent": self.remaining_percent,
            "tier": self.tier,
            "status": self.state_label(),
        })
    }
}

/// Complete setup status snapshot for `ghost setup --status [--json]`.
#[derive(Clone, Debug)]
pub struct SetupStatus {
    pub hardware: HardwareInfo,
    pub catalog: Vec<OmarchyCatalogEntry>,
    pub daemon_running: bool,
    pub remote_ghost: Option<String>,
    pub local_chat_models: Vec<String>,
    pub litert_lm_running: bool,
    pub local_decision_models: Vec<String>,
    pub decision_configured: Option<String>,
    pub has_google_api_key: bool,
    pub cloud: Vec<CloudRuntimeStatus>,
    pub managed_agent_unit: bool,
    pub managed_decision_unit: bool,
    pub macos_ghostd_agent: bool,
    pub macos_litert_agent: bool,
    pub recommended_chat: Option<LocalChatRecommendation>,
    pub recommended_decision: DecisionRecommendation,
}

impl SetupStatus {
    pub fn has_conversational_model(&self) -> bool {
        self.remote_ghost.is_some() || !self.local_chat_models.is_empty() || self.cloud.iter().any(CloudRuntimeStatus::ready)
    }

    pub fn has_decision_model(&self) -> bool {
        !self.local_decision_models.is_empty() || (self.decision_configured.is_some() && self.has_google_api_key)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ready": self.has_conversational_model(),
            "decisionReady": self.has_decision_model(),
            "daemonRunning": self.daemon_running,
            "remoteGhost": self.remote_ghost,
            "hardware": self.hardware.to_json(),
            "localChatModels": self.local_chat_models,
            "litertLmRunning": self.litert_lm_running,
            "localDecisionModels": self.local_decision_models,
            "decisionModel": self.decision_configured,
            "hasGoogleApiKey": self.has_google_api_key,
            "cloud": self.cloud.iter().map(CloudRuntimeStatus::to_json).collect::<Vec<_>>(),
            "managedUnits": {
                "agent": self.managed_agent_unit,
                "decision": self.managed_decision_unit,
            },
            "launchAgents": {
                "ghostd": self.macos_ghostd_agent,
                "litertLm": self.macos_litert_agent,
            },
            "recommended": {
                "chat": self.recommended_chat.as_ref().map(LocalChatRecommendation::to_json),
                "decision": self.recommended_decision.to_json(),
            },
        })
    }
}

/// Requested setup actions (from CLI flags or interactive wizard).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupRequest {
    pub cloud: Vec<RuntimeKind>,
    pub install_local_chat: bool,
    /// `None` or `"auto"` / `"best"` uses the hardware recommendation; otherwise a specific recipe id.
    pub local_model_override: Option<String>,
    /// `None` leaves decision model untouched; `Some("local" | "google" | "none")`.
    pub decision: Option<String>,
    pub remove_local: bool,
    pub ensure_daemon: bool,
}

/// One concrete step in a setup plan.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanStep {
    CloudSignIn { runtime: RuntimeKind, command: String },
    InstallLocalChat { id: String, name: String, download_gib: f64, method: InstallMethod, command: String },
    InstallLocalDecision { id: String, name: String, download_gib: f64, method: InstallMethod, command: String },
    ConfigureGoogleDecision { has_api_key: bool },
    EnsureDaemon { platform: Platform },
    RemoveManagedUnit { unit: String },
    RemoveManagedModelsDir { path: PathBuf },
    RemoveOmarchyRecipe { id: String },
}

impl PlanStep {
    pub fn download_gib(&self) -> f64 {
        match self {
            Self::InstallLocalChat { download_gib, .. } | Self::InstallLocalDecision { download_gib, .. } => *download_gib,
            _ => 0.0,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::CloudSignIn { runtime, command } => {
                format!("Sign in with {} (`{command}`)", runtime.account_name().unwrap_or(runtime.display_name()))
            }
            Self::InstallLocalChat { name, download_gib, method, command, .. } => match method {
                InstallMethod::OmarchyLocalAi => format!("Install {name} ({download_gib:.1} GB via `{command}`)"),
                InstallMethod::LiteRtLm => {
                    format!("Set up {name} ({download_gib:.1} GB via LiteRT-LM on 127.0.0.1:{LITERT_LM_PORT}: `{command}`)")
                }
                InstallMethod::DirectLlamaServer if command.contains(LOCAL_AGENT_UNIT) => {
                    format!("Download {name} ({download_gib:.1} GB, SHA-256 verified) and start `{LOCAL_AGENT_UNIT}` on 127.0.0.1:{LOCAL_AGENT_PORT}")
                }
                InstallMethod::DirectLlamaServer => {
                    format!("Download {name} ({download_gib:.1} GB, SHA-256 verified) for loopback `llama-server` on 127.0.0.1:{LOCAL_AGENT_PORT}")
                }
            },
            Self::InstallLocalDecision { name, download_gib, method, command, .. } => match method {
                InstallMethod::OmarchyLocalAi => format!("Install {name} ({download_gib:.1} GB via `{command}`)"),
                InstallMethod::LiteRtLm => format!("Set up {name} ({download_gib:.1} GB via `{command}`)"),
                InstallMethod::DirectLlamaServer if command.contains(LOCAL_DECISION_UNIT) => {
                    format!(
                        "Download {name} ({download_gib:.1} GB, SHA-256 verified) and start `{LOCAL_DECISION_UNIT}` on 127.0.0.1:{LOCAL_DECISION_PORT}"
                    )
                }
                InstallMethod::DirectLlamaServer => {
                    format!("Download {name} ({download_gib:.1} GB, SHA-256 verified) for loopback `llama-server` on 127.0.0.1:{LOCAL_DECISION_PORT}")
                }
            },
            Self::ConfigureGoogleDecision { has_api_key } => {
                if *has_api_key {
                    "Configure cloud decision model `google/gemini-decision-2`".to_string()
                } else {
                    "Configure cloud decision model `google/gemini-decision-2` (requires GEMINI_API_KEY)".to_string()
                }
            }
            Self::EnsureDaemon { platform: Platform::MacOs } => {
                format!("Start `ghostd` via Ghost.app Settings (SMAppService) or LaunchAgent `{MACOS_GHOSTD_PLIST}`")
            }
            Self::EnsureDaemon { platform: Platform::Linux } => "Enable and start `ghostd.service`".to_string(),
            Self::RemoveManagedUnit { unit } => format!("Stop and remove Ghost-managed `{unit}`"),
            Self::RemoveManagedModelsDir { path } => format!("Delete downloaded weights in {}", path.display()),
            Self::RemoveOmarchyRecipe { id } => format!("Remove Omarchy recipe `{id}` (`omarchy models remove {id}`)"),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::CloudSignIn { runtime, command } => {
                json!({ "kind": "cloud_sign_in", "runtime": runtime.as_str(), "command": command, "description": self.describe() })
            }
            Self::InstallLocalChat { id, name, download_gib, method, command } => json!({
                "kind": "install_local_chat",
                "id": id,
                "name": name,
                "downloadGib": round_gib(*download_gib),
                "method": method.as_str(),
                "command": command,
                "description": self.describe(),
            }),
            Self::InstallLocalDecision { id, name, download_gib, method, command } => json!({
                "kind": "install_local_decision",
                "id": id,
                "name": name,
                "downloadGib": round_gib(*download_gib),
                "method": method.as_str(),
                "command": command,
                "description": self.describe(),
            }),
            Self::ConfigureGoogleDecision { has_api_key } => json!({
                "kind": "configure_google_decision",
                "model": "google/gemini-decision-2",
                "hasApiKey": has_api_key,
                "description": self.describe(),
            }),
            Self::EnsureDaemon { platform } => {
                let unit = match platform {
                    Platform::Linux => "ghostd.service",
                    Platform::MacOs => MACOS_GHOSTD_PLIST,
                };
                json!({ "kind": "ensure_daemon", "unit": unit, "description": self.describe() })
            }
            Self::RemoveManagedUnit { unit } => json!({ "kind": "remove_managed_unit", "unit": unit, "description": self.describe() }),
            Self::RemoveManagedModelsDir { path } => {
                json!({ "kind": "remove_managed_models_dir", "path": path.to_string_lossy(), "description": self.describe() })
            }
            Self::RemoveOmarchyRecipe { id } => json!({ "kind": "remove_omarchy_recipe", "id": id, "description": self.describe() }),
        }
    }
}

/// Previewable, deterministic setup plan.
#[derive(Clone, Debug, PartialEq)]
pub struct SetupPlan {
    pub steps: Vec<PlanStep>,
    pub notes: Vec<String>,
    pub total_download_gib: f64,
    pub undo: Option<String>,
}

impl SetupPlan {
    pub fn to_json(&self) -> Value {
        json!({
            "steps": self.steps.iter().map(PlanStep::to_json).collect::<Vec<_>>(),
            "notes": self.notes,
            "totalDownloadGib": round_gib(self.total_download_gib),
            "undo": self.undo,
        })
    }
}

/// Outcome of executing a `SetupPlan`.
#[derive(Clone, Debug, Default)]
pub struct SetupOutcome {
    pub completed: Vec<String>,
    pub skipped: Vec<String>,
    pub next_steps: Vec<String>,
}

impl SetupOutcome {
    pub fn to_json(&self) -> Value {
        json!({
            "completed": self.completed,
            "skipped": self.skipped,
            "nextSteps": self.next_steps,
        })
    }
}

// ── Hardware & catalog probing ──────────────────────────────────────────

pub fn parse_meminfo_gib(meminfo: &str) -> f64 {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:")
            && let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok())
        {
            return kb as f64 / (1024.0 * 1024.0);
        }
    }
    0.0
}

fn detect_ram_gib() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            return parse_meminfo_gib(&text);
        }
        0.0
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("sysctl").args(["-n", "hw.memsize"]).output()
            && out.status.success()
            && let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>()
        {
            return bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        }
        0.0
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        0.0
    }
}

fn detect_gpu() -> (bool, String) {
    #[cfg(target_os = "macos")]
    {
        (true, "Apple Silicon".to_string())
    }
    #[cfg(target_os = "linux")]
    {
        let has_nvidia = Path::new("/dev/nvidia0").exists();
        if has_nvidia {
            return (true, "NVIDIA".to_string());
        }
        let has_render = std::fs::read_dir("/dev/dri")
            .ok()
            .is_some_and(|entries| entries.flatten().any(|e| e.file_name().to_string_lossy().starts_with("renderD")));
        if !has_render {
            return (false, "CPU".to_string());
        }
        if let Ok(compat) = std::fs::read("/proc/device-tree/compatible") {
            let lowered = String::from_utf8_lossy(&compat).to_ascii_lowercase();
            if lowered.contains("apple,") {
                return (true, "Apple Silicon".to_string());
            }
        }
        if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("card") || name.contains('-') {
                    continue;
                }
                if let Ok(uevent) = std::fs::read_to_string(entry.path().join("device/uevent")) {
                    let lower = uevent.to_ascii_lowercase();
                    if lower.contains("driver=nvidia") {
                        return (true, "NVIDIA".to_string());
                    }
                    if lower.contains("driver=amdgpu") {
                        return (true, "AMD".to_string());
                    }
                    if lower.contains("driver=apple") || lower.contains("driver=asahi") {
                        return (true, "Apple Silicon".to_string());
                    }
                    if lower.contains("driver=i915") || lower.contains("driver=xe") {
                        return (true, "Intel".to_string());
                    }
                }
            }
        }
        (true, "GPU".to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (false, "CPU".to_string())
    }
}

pub fn find_llama_server(env: &Env, home: &Path) -> Option<PathBuf> {
    if let Some(found) = which("llama-server", env) {
        return Some(found);
    }
    let data = base_dir(env, Base::Data, home).join("ghost");
    [data.join("local-ai/runtime/llama-server"), data.join("decision/runtime/llama-server")].into_iter().find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

pub fn find_litert_lm(env: &Env, platform: Platform) -> Option<PathBuf> {
    if let Some(found) = which("litert-lm", env) {
        return Some(found);
    }
    if platform == Platform::MacOs {
        return ["/opt/homebrew/bin/litert-lm", "/usr/local/bin/litert-lm"].into_iter().map(PathBuf::from).find(|candidate| is_executable(candidate));
    }
    None
}

pub fn find_ghost_app(home: &Path, platform: Platform) -> Option<PathBuf> {
    if platform != Platform::MacOs {
        return None;
    }
    [home.join("Applications/Ghost.app"), PathBuf::from("/Applications/Ghost.app")]
        .into_iter()
        .find(|candidate| candidate.join("Contents/Info.plist").is_file())
}

pub fn macos_launch_agent_installed(home: &Path, ghost_app: Option<&Path>, plist_name: &str) -> bool {
    home.join("Library/LaunchAgents").join(plist_name).is_file()
        || ghost_app.is_some_and(|app| app.join("Contents/Library/LaunchAgents").join(plist_name).is_file())
}

pub fn probe_hardware(env: &Env, home: &Path) -> HardwareInfo {
    let platform = Platform::current();
    let (has_gpu, gpu_label) = detect_gpu();
    HardwareInfo {
        platform,
        ram_gib: detect_ram_gib(),
        arch: std::env::consts::ARCH.to_string(),
        has_gpu,
        gpu_label,
        omarchy_models: platform == Platform::Linux && (which("omarchy-models", env).is_some() || which("omarchy-local-ai", env).is_some()),
        litert_lm: find_litert_lm(env, platform),
        ghost_app: find_ghost_app(home, platform),
        llama_server: find_llama_server(env, home),
    }
}

/// Fast zero-subprocess local recommendation hint for a given `HardwareInfo`.
pub fn local_hint_for_hardware(hw: &HardwareInfo) -> Option<LocalHint> {
    if hw.ram_gib < GHOST_AGENT_E2B.min_ram_gib {
        return None;
    }
    let model = &GHOST_AGENT_E2B;
    let cap = if model.multimodal { "text + images" } else { "text" };
    Some(LocalHint {
        recipe: model.id,
        name: model.name,
        download_gib: model.download_gib,
        multimodal: model.multimodal,
        summary: format!("{} · {:.1} GB ({cap})", model.name, model.download_gib),
        command: "ghost setup --local",
    })
}

/// Cached zero-subprocess hint for `GET /api/ghost` and `ghost-bar`.
pub fn fast_local_hint() -> Option<LocalHint> {
    static CACHED_HW: OnceLock<(f64, bool, String)> = OnceLock::new();
    let (ram_gib, has_gpu, gpu_label) = CACHED_HW.get_or_init(|| {
        let (gpu, label) = detect_gpu();
        (detect_ram_gib(), gpu, label)
    });
    let platform = Platform::current();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let env = Env::new();
    let hw = HardwareInfo {
        platform,
        ram_gib: *ram_gib,
        arch: std::env::consts::ARCH.to_string(),
        has_gpu: *has_gpu,
        gpu_label: gpu_label.clone(),
        omarchy_models: false,
        litert_lm: find_litert_lm(&env, platform),
        ghost_app: find_ghost_app(&home, platform),
        llama_server: None,
    };
    local_hint_for_hardware(&hw)
}

pub fn parse_omarchy_catalog(json_text: &str) -> Vec<OmarchyCatalogEntry> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let id = item["id"].as_str()?.trim().to_string();
            let kind = item["kind"].as_str()?.trim().to_string();
            if id.is_empty() || kind.is_empty() {
                return None;
            }
            Some(OmarchyCatalogEntry {
                name: item["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&id).to_string(),
                id,
                kind,
                installed: item["installed"] == true,
                available: item["available"] == true,
                best: item["best"] == true,
                active: item["active"] == true,
                download_gib: item["download_gib"].as_f64(),
                ram_gib: item["ram_gib"].as_f64(),
                reason: item["reason"].as_str().unwrap_or("").trim().to_string(),
            })
        })
        .collect()
}

pub fn probe_omarchy_catalog(env: &Env) -> Vec<OmarchyCatalogEntry> {
    let binary = if which("omarchy-local-ai", env).is_some() {
        "omarchy-local-ai"
    } else if which("omarchy-models", env).is_some() {
        "omarchy-models"
    } else {
        return Vec::new();
    };
    let Ok(res) = run_command(binary, &["list", "--json"], env, OMARCHY_LIST_TIMEOUT) else {
        return Vec::new();
    };
    if res.code != 0 {
        return Vec::new();
    }
    parse_omarchy_catalog(&res.stdout)
}

fn find_cloud_binary(runtime: RuntimeKind, env: &Env) -> bool {
    let (override_var, binary) = match runtime {
        RuntimeKind::Agy => ("GHOST_AGENT", "agy"),
        RuntimeKind::Claude => ("GHOST_CLAUDE", "claude"),
        RuntimeKind::Codex => ("GHOST_CODEX", "codex"),
        RuntimeKind::Local => return false,
    };
    if let Some(explicit) = var(env, override_var) {
        return Path::new(explicit).is_file() || which(explicit, env).is_some();
    }
    which(binary, env).is_some()
}

pub fn systemd_user_dir(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("systemd/user")
}

pub fn managed_models_dir(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Data, home).join("ghost/models")
}

pub fn is_managed_unit_present(env: &Env, home: &Path, unit_name: &str) -> bool {
    let path = systemd_user_dir(env, home).join(unit_name);
    std::fs::read_to_string(path).is_ok_and(|text| text.contains(MANAGED_UNIT_MARKER))
}

/// Recommend the best local conversational model for `(hw, catalog)`.
pub fn recommend_chat(hw: &HardwareInfo, catalog: &[OmarchyCatalogEntry]) -> Option<LocalChatRecommendation> {
    // 1. On macOS with LiteRT-LM or Ghost.app present, recommend Gemma 4 E2B on ANE/GPU via LiteRT-LM (:9379).
    if hw.platform == Platform::MacOs && (hw.litert_lm.is_some() || hw.ghost_app.is_some()) && hw.ram_gib >= GHOST_AGENT_E2B.min_ram_gib {
        return Some(LocalChatRecommendation {
            id: GHOST_AGENT_E2B.id.to_string(),
            name: GHOST_AGENT_E2B.name.to_string(),
            download_gib: GHOST_AGENT_E2B.download_gib,
            multimodal: GHOST_AGENT_E2B.multimodal,
            method: InstallMethod::LiteRtLm,
            installed: false,
            reason: format!("Gemma 4 E2B via LiteRT-LM on 127.0.0.1:{LITERT_LM_PORT} (Apple Neural Engine / GPU)"),
        });
    }

    // 2. On Linux, if `omarchy-local-ai` ships a dedicated GPU best text model for this machine
    //    (e.g. Strix Halo, RTX, Arc, GB10), prefer it directly.
    if hw.platform == Platform::Linux
        && let Some(best) = catalog.iter().find(|e| e.kind == "text" && e.best && e.available && !e.id.starts_with("ghost-agent-"))
    {
        return Some(LocalChatRecommendation {
            id: best.id.clone(),
            name: best.name.clone(),
            download_gib: best.download_gib.unwrap_or(0.0),
            multimodal: false,
            method: InstallMethod::OmarchyLocalAi,
            installed: best.installed,
            reason: format!("Best GPU text model in omarchy-local-ai for {:.0} GB RAM", hw.ram_gib),
        });
    }

    // 3. Otherwise recommend the single multimodal Gemma 4 E2B assistant on >= 7 GiB RAM
    //    (< 7 GiB -> cloud or tailnet ghost only).
    if hw.ram_gib < GHOST_AGENT_E2B.min_ram_gib {
        return None;
    }
    let picked = &GHOST_AGENT_E2B;
    let cat_entry = (hw.platform == Platform::Linux).then(|| catalog.iter().find(|e| e.id == picked.id && e.available)).flatten();
    let method = if cat_entry.is_some() { InstallMethod::OmarchyLocalAi } else { InstallMethod::DirectLlamaServer };
    let installed = cat_entry.is_some_and(|e| e.installed);
    let reason = format!("Multimodal Gemma 4 E2B assistant tuned for {:.0} GB RAM", hw.ram_gib);
    Some(LocalChatRecommendation {
        id: picked.id.to_string(),
        name: picked.name.to_string(),
        download_gib: picked.download_gib,
        multimodal: picked.multimodal,
        method,
        installed,
        reason,
    })
}

/// Recommend the best decision model for `(hw, catalog, has_google_api_key)`.
pub fn recommend_decision(hw: &HardwareInfo, catalog: &[OmarchyCatalogEntry], has_google_api_key: bool) -> DecisionRecommendation {
    if hw.ram_gib >= GHOST_DECISION_08B.min_ram_gib {
        let cat_entry = (hw.platform == Platform::Linux).then(|| catalog.iter().find(|e| e.id == GHOST_DECISION_08B.id && e.available)).flatten();
        let method = if cat_entry.is_some() { InstallMethod::OmarchyLocalAi } else { InstallMethod::DirectLlamaServer };
        return DecisionRecommendation {
            id: GHOST_DECISION_08B.id.to_string(),
            name: GHOST_DECISION_08B.name.to_string(),
            local: true,
            download_gib: GHOST_DECISION_08B.download_gib,
            method: Some(method),
            reason: "Private on-device CPU routing and injection veto".to_string(),
        };
    }
    DecisionRecommendation {
        id: "google/gemini-decision-2".to_string(),
        name: "Gemini Decision 2".to_string(),
        local: false,
        download_gib: 0.0,
        method: None,
        reason: if has_google_api_key {
            "Cloud decision model (GEMINI_API_KEY found, zero download)".to_string()
        } else {
            "Low RAM for local weights; cloud option needs GEMINI_API_KEY".to_string()
        },
    }
}

/// Probe hardware, catalog, runtimes, decision models, and daemon readiness.
pub fn probe_setup(env: &Env, home: &Path) -> SetupStatus {
    let hardware = probe_hardware(env, home);
    let catalog = if hardware.platform == Platform::Linux { probe_omarchy_catalog(env) } else { Vec::new() };
    let config = load_config(&Overrides::default(), env, home).ok();
    let remote_ghost = config.as_ref().and_then(|c| c.ghost.as_ref().map(|g| g.machine().to_string()));
    let decision_configured = config.as_ref().and_then(|c| c.decision_model.clone());
    let has_google_api_key = resolve_google_api_key(env, home).is_some();

    let listed_local = LocalBackend::new(env.clone(), home.to_path_buf()).list_models();
    let litert_lm_running = listed_local.iter().any(|m| m.id.starts_with("litert-lm/"));
    let local_chat_models: Vec<String> = listed_local.into_iter().map(|m| m.name).collect();
    let local_decision_models: Vec<String> =
        list_decision_models(env, home, &[]).into_iter().filter(|m| m.local).map(|m| format!("{}/{}", m.provider, m.model)).collect();

    let quota = QuotaTracker::new(env.clone(), home.to_path_buf());
    let cloud: Vec<CloudRuntimeStatus> = [RuntimeKind::Agy, RuntimeKind::Claude, RuntimeKind::Codex]
        .into_iter()
        .map(|rt| {
            let installed = find_cloud_binary(rt, env);
            let q = quota.status(rt);
            CloudRuntimeStatus {
                runtime: rt,
                installed,
                signed_out: q.signed_out,
                exhausted: q.exhausted,
                remaining_percent: q.remaining_percent,
                tier: q.tier,
            }
        })
        .collect();

    let daemon_running =
        Client::local(env, home).ok().is_some_and(|mut c| c.request("GET", "/api/status", None, Some(Duration::from_millis(800))).is_ok());
    let managed_agent_unit = hardware.platform == Platform::Linux && is_managed_unit_present(env, home, LOCAL_AGENT_UNIT);
    let managed_decision_unit = hardware.platform == Platform::Linux && is_managed_unit_present(env, home, LOCAL_DECISION_UNIT);
    let macos_ghostd_agent =
        hardware.platform == Platform::MacOs && macos_launch_agent_installed(home, hardware.ghost_app.as_deref(), MACOS_GHOSTD_PLIST);
    let macos_litert_agent =
        hardware.platform == Platform::MacOs && macos_launch_agent_installed(home, hardware.ghost_app.as_deref(), MACOS_LITERT_PLIST);

    let recommended_chat = recommend_chat(&hardware, &catalog);
    let recommended_decision = recommend_decision(&hardware, &catalog, has_google_api_key);

    SetupStatus {
        hardware,
        catalog,
        daemon_running,
        remote_ghost,
        local_chat_models,
        litert_lm_running,
        local_decision_models,
        decision_configured,
        has_google_api_key,
        cloud,
        managed_agent_unit,
        managed_decision_unit,
        macos_ghostd_agent,
        macos_litert_agent,
        recommended_chat,
        recommended_decision,
    }
}

// ── Plan generation ─────────────────────────────────────────────────────

fn omarchy_use_command(env: &Env, recipe: &str) -> String {
    if which("omarchy", env).is_some() { format!("omarchy models use {recipe}") } else { format!("omarchy-local-ai use {recipe}") }
}

fn direct_command_label(platform: Platform, id: &str, unit: &str, port: u16) -> String {
    match platform {
        Platform::Linux => format!("download {id} + start {unit}"),
        Platform::MacOs => format!("download {id} + run loopback llama-server on 127.0.0.1:{port}"),
    }
}

fn litert_serve_command() -> String {
    format!("litert-lm serve --host 127.0.0.1 --port {LITERT_LM_PORT}")
}

fn cloud_sign_in_command(platform: Platform, rt: RuntimeKind) -> String {
    match platform {
        Platform::Linux => rt.sign_in_command().unwrap_or_else(|| format!("omarchy agent account add {}", rt.as_str())),
        Platform::MacOs => match rt {
            RuntimeKind::Agy => "agy".to_string(),
            RuntimeKind::Claude => "claude".to_string(),
            RuntimeKind::Codex => "codex".to_string(),
            RuntimeKind::Local => String::new(),
        },
    }
}

fn resolve_local_chat_step(status: &SetupStatus, env: &Env, override_id: Option<&str>) -> Result<Option<PlanStep>, String> {
    let platform = status.hardware.platform;
    let explicit = override_id.map(str::trim).filter(|s| !s.is_empty() && *s != "auto" && *s != "best");
    if let Some(recipe) = explicit {
        if platform == Platform::Linux
            && let Some(cat) = status.catalog.iter().find(|e| e.id == recipe && e.kind == "text")
        {
            if !cat.available {
                return Err(format!(
                    "Recipe `{recipe}` is not available on this machine ({}).",
                    if cat.reason.is_empty() { "hardware unsupported" } else { &cat.reason }
                ));
            }
            return Ok(Some(PlanStep::InstallLocalChat {
                id: cat.id.clone(),
                name: cat.name.clone(),
                download_gib: cat.download_gib.unwrap_or(0.0),
                method: InstallMethod::OmarchyLocalAi,
                command: omarchy_use_command(env, &cat.id),
            }));
        }
        if let Some(pinned) = pinned_model(recipe).filter(|m| m.kind == "text") {
            if platform == Platform::MacOs
                && pinned.id == GHOST_AGENT_E2B.id
                && (status.hardware.litert_lm.is_some() || status.hardware.ghost_app.is_some())
            {
                return Ok(Some(PlanStep::InstallLocalChat {
                    id: pinned.id.to_string(),
                    name: pinned.name.to_string(),
                    download_gib: pinned.download_gib,
                    method: InstallMethod::LiteRtLm,
                    command: litert_serve_command(),
                }));
            }
            return Ok(Some(PlanStep::InstallLocalChat {
                id: pinned.id.to_string(),
                name: pinned.name.to_string(),
                download_gib: pinned.download_gib,
                method: InstallMethod::DirectLlamaServer,
                command: direct_command_label(platform, pinned.id, LOCAL_AGENT_UNIT, LOCAL_AGENT_PORT),
            }));
        }
        let hint = if platform == Platform::MacOs {
            "Use `auto` or `ghost-agent-e2b`."
        } else {
            "Use `auto`, `ghost-agent-e2b`, or an `omarchy models list` id."
        };
        return Err(format!("Unknown local model `{recipe}`. {hint}"));
    }

    let Some(rec) = &status.recommended_chat else {
        return Ok(None);
    };
    let command = match rec.method {
        InstallMethod::OmarchyLocalAi => omarchy_use_command(env, &rec.id),
        InstallMethod::LiteRtLm => litert_serve_command(),
        InstallMethod::DirectLlamaServer => direct_command_label(platform, &rec.id, LOCAL_AGENT_UNIT, LOCAL_AGENT_PORT),
    };
    Ok(Some(PlanStep::InstallLocalChat { id: rec.id.clone(), name: rec.name.clone(), download_gib: rec.download_gib, method: rec.method, command }))
}

/// Build an explicit, previewable setup plan with zero side effects.
pub fn build_plan(status: &SetupStatus, req: &SetupRequest, env: &Env, home: &Path) -> Result<SetupPlan, String> {
    let platform = status.hardware.platform;
    let mut steps = Vec::new();
    let mut notes = Vec::new();
    let mut used_direct_fallback = false;
    let mut used_litert_lm = false;
    let mut installed_omarchy_ids: Vec<String> = Vec::new();

    if req.remove_local {
        if status.managed_agent_unit {
            steps.push(PlanStep::RemoveManagedUnit { unit: LOCAL_AGENT_UNIT.to_string() });
        }
        if status.managed_decision_unit {
            steps.push(PlanStep::RemoveManagedUnit { unit: LOCAL_DECISION_UNIT.to_string() });
        }
        let models_dir = managed_models_dir(env, home);
        if models_dir.exists() {
            steps.push(PlanStep::RemoveManagedModelsDir { path: models_dir });
        }
        if platform == Platform::Linux {
            for id in ["ghost-agent-e2b", "ghost-decision-0.8b"] {
                if status.catalog.iter().any(|e| e.id == id && e.installed) {
                    steps.push(PlanStep::RemoveOmarchyRecipe { id: id.to_string() });
                }
            }
        } else if status.macos_litert_agent {
            notes.push(
                "To stop LiteRT-LM on macOS, unregister it in Ghost.app Settings or run `launchctl bootout gui/$(id -u)/com.ferdousbhai.litert-lm`."
                    .to_string(),
            );
        }
        if steps.is_empty() && notes.is_empty() {
            notes.push("No Ghost-managed local models or units found.".to_string());
        }
        return Ok(SetupPlan { steps, notes, total_download_gib: 0.0, undo: None });
    }

    for &rt in &req.cloud {
        if !rt.is_cloud() {
            continue;
        }
        let already_ready = status.cloud.iter().any(|c| c.runtime == rt && c.ready());
        if already_ready {
            notes.push(format!("{} is already signed in.", rt.display_name()));
            continue;
        }
        let command = cloud_sign_in_command(platform, rt);
        steps.push(PlanStep::CloudSignIn { runtime: rt, command });
    }

    if req.install_local_chat {
        let explicit = req.local_model_override.as_deref().filter(|s| !s.is_empty() && *s != "auto" && *s != "best");
        if explicit.is_none() && !status.local_chat_models.is_empty() {
            notes.push(format!("Local chat model already ready ({}).", status.local_chat_models.join(", ")));
        } else {
            match resolve_local_chat_step(status, env, req.local_model_override.as_deref())? {
                Some(step) => {
                    if let PlanStep::InstallLocalChat { id, method, .. } = &step {
                        match method {
                            InstallMethod::DirectLlamaServer => {
                                used_direct_fallback = true;
                                if pinned_model(id).is_some_and(|p| !p.has_verified_pin()) {
                                    notes.push(format!(
                                        "Direct download for `{id}` awaits its pinned Hugging Face SHA-256; install via `omarchy-local-ai` or LiteRT-LM on macOS."
                                    ));
                                }
                            }
                            InstallMethod::OmarchyLocalAi => installed_omarchy_ids.push(id.clone()),
                            InstallMethod::LiteRtLm => used_litert_lm = true,
                        }
                    }
                    steps.push(step);
                }
                None => {
                    notes.push(format!("Skipped local chat model ({:.1} GB RAM is below the 7 GB minimum).", status.hardware.ram_gib));
                }
            }
        }
    }

    if let Some(decision) = req.decision.as_deref() {
        match decision {
            "none" | "skip" => {}
            "google" => {
                steps.push(PlanStep::ConfigureGoogleDecision { has_api_key: status.has_google_api_key });
            }
            "local" => {
                if !status.local_decision_models.is_empty() {
                    notes.push(format!("Local decision model already ready ({}).", status.local_decision_models.join(", ")));
                } else if status.hardware.ram_gib < GHOST_DECISION_08B.min_ram_gib {
                    notes.push(format!(
                        "Skipped local decision model ({:.1} GB RAM is below 3.5 GB); use `--decision google` instead.",
                        status.hardware.ram_gib
                    ));
                } else {
                    let in_catalog = platform == Platform::Linux && status.catalog.iter().any(|e| e.id == GHOST_DECISION_08B.id && e.available);
                    let method = if in_catalog { InstallMethod::OmarchyLocalAi } else { InstallMethod::DirectLlamaServer };
                    let command = if method == InstallMethod::OmarchyLocalAi {
                        installed_omarchy_ids.push(GHOST_DECISION_08B.id.to_string());
                        omarchy_use_command(env, GHOST_DECISION_08B.id)
                    } else {
                        used_direct_fallback = true;
                        direct_command_label(platform, GHOST_DECISION_08B.id, LOCAL_DECISION_UNIT, LOCAL_DECISION_PORT)
                    };
                    steps.push(PlanStep::InstallLocalDecision {
                        id: GHOST_DECISION_08B.id.to_string(),
                        name: GHOST_DECISION_08B.name.to_string(),
                        download_gib: GHOST_DECISION_08B.download_gib,
                        method,
                        command,
                    });
                }
            }
            other => return Err(format!("Unknown --decision value `{other}` (expected local, google, or none).")),
        }
    }

    if req.ensure_daemon && !status.daemon_running && status.remote_ghost.is_none() {
        steps.push(PlanStep::EnsureDaemon { platform });
    }

    let total_download_gib: f64 = steps.iter().fold(0.0, |acc, step| acc + step.download_gib());
    let undo = if used_direct_fallback {
        Some("ghost setup --remove-local".to_string())
    } else if !installed_omarchy_ids.is_empty() {
        Some(installed_omarchy_ids.iter().map(|id| format!("omarchy models remove {id}")).collect::<Vec<_>>().join(" && "))
    } else if used_litert_lm {
        Some("launchctl bootout gui/$(id -u)/com.ferdousbhai.litert-lm".to_string())
    } else {
        None
    };

    Ok(SetupPlan { steps, notes, total_download_gib, undo })
}

// ── Direct fallback helpers (SHA-256, systemd unit, health poll) ────────

/// Streaming pure-Rust SHA-256 hex digest of a file on disk.
pub fn file_sha256_hex(path: &Path) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("Read error on {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok((total, hex))
}

/// Verify an existing file matches its exact pinned byte count and SHA-256 digest.
pub fn verify_pinned_file(path: &Path, expected: &PinnedFile) -> Result<(), String> {
    let (size, hex) = file_sha256_hex(path)?;
    if size != expected.bytes {
        return Err(format!("{} size mismatch: got {size} bytes, expected {}", expected.filename, expected.bytes));
    }
    if !hex.eq_ignore_ascii_case(expected.sha256) {
        return Err(format!("{} SHA-256 mismatch: got {hex}, expected {}", expected.filename, expected.sha256));
    }
    Ok(())
}

fn quote_systemd_arg(arg: &str) -> String {
    if arg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '+')) {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Verification result for a personal `ghost-decision-0.8b` `--lora` GGUF overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecisionLoraCheck {
    Active { gguf_path: PathBuf, sha256: String, base_revision: String, run_id: Option<String> },
    Absent,
    DetachedBaseUpdated { adapter_base_revision: String, current_base_revision: String },
    InvalidChecksum { reason: String },
}

impl DecisionLoraCheck {
    pub fn active_path(&self) -> Option<&Path> {
        match self {
            Self::Active { gguf_path, .. } => Some(gguf_path.as_path()),
            _ => None,
        }
    }
}

/// Candidate adapter directories for standalone `:9932` `ghost-decision-0.8b`:
/// checks `$XDG_DATA_HOME/ghost-decision/adapters` first, then falls back to
/// `$XDG_STATE_HOME/omarchy/agent-local/adapters/ghost-decision-0.8b`.
pub fn decision_adapter_dirs(env: &Env, home: &Path) -> [PathBuf; 2] {
    [
        base_dir(env, Base::Data, home).join("ghost-decision/adapters"),
        base_dir(env, Base::State, home).join("omarchy/agent-local/adapters/ghost-decision-0.8b"),
    ]
}

/// Verify an optional `active.gguf` + `active.json` LoRA overlay against `expected_base_rev`
/// (`GHOST_DECISION_08B.rev`). Auto-detaches cleanly when `base_revision` changed or `sha256` / GGUF
/// magic is invalid so `llama-server` always boots safely on the locked base weights.
pub fn resolve_verified_decision_lora(env: &Env, home: &Path, expected_base_rev: &str) -> DecisionLoraCheck {
    let dirs = decision_adapter_dirs(env, home);
    let Some(dir) = dirs.iter().find(|d| d.join("active.gguf").exists() || d.join("active.json").exists()) else {
        return DecisionLoraCheck::Absent;
    };
    let gguf_path = dir.join("active.gguf");
    let meta_path = dir.join("active.json");
    if !gguf_path.is_file() {
        return DecisionLoraCheck::Absent;
    }
    let Ok(meta_raw) = std::fs::read_to_string(&meta_path) else {
        return DecisionLoraCheck::InvalidChecksum { reason: "active.json missing".to_string() };
    };
    let Ok(meta) = serde_json::from_str::<Value>(&meta_raw) else {
        return DecisionLoraCheck::InvalidChecksum { reason: "active.json is not valid JSON".to_string() };
    };
    let base_rev = meta.get("base_revision").or_else(|| meta.get("baseRevision")).and_then(Value::as_str).map(str::trim).unwrap_or("");
    if !base_rev.is_empty() && !expected_base_rev.is_empty() && !base_rev.eq_ignore_ascii_case(expected_base_rev) {
        return DecisionLoraCheck::DetachedBaseUpdated {
            adapter_base_revision: base_rev.to_string(),
            current_base_revision: expected_base_rev.to_string(),
        };
    }

    let mut header = [0u8; 4];
    let has_gguf_magic = File::open(&gguf_path).and_then(|mut f| f.read_exact(&mut header)).is_ok() && &header == b"GGUF";
    if !has_gguf_magic {
        return DecisionLoraCheck::InvalidChecksum { reason: "active.gguf missing GGUF header magic".to_string() };
    }

    let Ok((size, actual_sha)) = file_sha256_hex(&gguf_path) else {
        return DecisionLoraCheck::InvalidChecksum { reason: "cannot hash active.gguf".to_string() };
    };
    if size <= 4 {
        return DecisionLoraCheck::InvalidChecksum { reason: "active.gguf is empty".to_string() };
    }
    let expected_sha = meta.get("sha256").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if !expected_sha.is_empty() && !actual_sha.eq_ignore_ascii_case(expected_sha) {
        return DecisionLoraCheck::InvalidChecksum { reason: format!("SHA-256 mismatch: got {actual_sha}, expected {expected_sha}") };
    }
    let resolved = std::fs::canonicalize(&gguf_path).unwrap_or(gguf_path);
    let run_id =
        meta.get("run_id").or_else(|| meta.get("runId")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    DecisionLoraCheck::Active {
        gguf_path: resolved,
        sha256: actual_sha,
        base_revision: if base_rev.is_empty() { expected_base_rev.to_string() } else { base_rev.to_string() },
        run_id,
    }
}

/// Render a hardened loopback-only user systemd unit for a pinned Ghost Model.
pub fn render_systemd_unit(model: &PinnedModel, llama_server: &Path, model_dir: &Path, has_gpu: bool) -> String {
    render_systemd_unit_with_lora(model, llama_server, model_dir, has_gpu, None)
}

/// Render a hardened loopback-only user systemd unit for a pinned Ghost Model with an optional verified `--lora` path.
pub fn render_systemd_unit_with_lora(model: &PinnedModel, llama_server: &Path, model_dir: &Path, has_gpu: bool, lora_path: Option<&Path>) -> String {
    let gguf = model.files.iter().find(|f| !f.is_mmproj).expect("pinned model has GGUF");
    let mmproj = model.files.iter().find(|f| f.is_mmproj);
    let gguf_path = model_dir.join(gguf.filename);

    let mut args: Vec<String> = vec![
        llama_server.to_string_lossy().into_owned(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        model.port.to_string(),
        "-m".into(),
        gguf_path.to_string_lossy().into_owned(),
        "--alias".into(),
        model.id.to_string(),
        "-c".into(),
        model.context.to_string(),
        "--no-webui".into(),
    ];

    if model.kind == "decision" {
        args.extend(["-ngl".into(), "0".into(), "-t".into(), "6".into()]);
        if let Some(lora) = lora_path {
            args.extend(["--lora".into(), lora.to_string_lossy().into_owned()]);
        }
    } else {
        // Keep Gemma 4 default thinking enabled (`--jinja`, never `--reasoning-budget 0`).
        let ngl = if has_gpu { "99" } else { "0" };
        args.extend([
            "--jinja".into(),
            "--flash-attn".into(),
            "on".into(),
            "--parallel".into(),
            "1".into(),
            "--cache-type-k".into(),
            "q8_0".into(),
            "--cache-type-v".into(),
            "q8_0".into(),
            "-ngl".into(),
            ngl.into(),
        ]);
        if let Some(proj) = mmproj {
            args.extend(["--mmproj".into(), model_dir.join(proj.filename).to_string_lossy().into_owned()]);
        }
    }

    let exec_start = args.iter().map(|a| quote_systemd_arg(a)).collect::<Vec<_>>().join(" ");
    let syslog = model.unit.strip_suffix(".service").unwrap_or(model.id);
    let memory_line = if model.kind == "decision" { "MemoryHigh=2G\n" } else { "" };

    format!(
        "{MANAGED_UNIT_MARKER}\n\
         [Unit]\n\
         Description=Ghost local {} ({})\n\
         Documentation=https://huggingface.co/{}\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         SyslogIdentifier={syslog}\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         TimeoutStopSec=10s\n\
         PrivateTmp=yes\n\
         NoNewPrivileges=yes\n\
         ProtectSystem=strict\n\
         ProtectKernelTunables=yes\n\
         ProtectKernelModules=yes\n\
         ProtectControlGroups=yes\n\
         RestrictSUIDSGID=yes\n\
         LockPersonality=yes\n\
         {memory_line}\
         Nice=5\n\
         UMask=0077\n\
         Slice=session.slice\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        if model.kind == "decision" { "decision model" } else { "assistant" },
        model.name,
        model.repo,
    )
}

fn loopback_port_responds(port: u16) -> bool {
    send_pooled_text(Address::Named { host: "127.0.0.1", port, tls: false }, "GET", "/health", &[], None, Some(HEALTH_REQ_TIMEOUT), None, 64 * 1024)
        .is_ok_and(|(status, _, _)| (200..300).contains(&status))
}

fn wait_for_loopback_health(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if loopback_port_responds(port) {
            return true;
        }
        std::thread::sleep(HEALTH_POLL_INTERVAL);
    }
    false
}

fn download_verified_file(model: &PinnedModel, file: &PinnedFile, dest_dir: &Path, env: &Env, show_progress: bool) -> Result<PathBuf, String> {
    ensure_private_dir(dest_dir).map_err(|e| format!("Cannot create {}: {e}", dest_dir.display()))?;
    let dest = dest_dir.join(file.filename);
    if dest.exists() {
        if verify_pinned_file(&dest, file).is_ok() {
            return Ok(dest);
        }
        let _ = std::fs::remove_file(&dest);
    }
    let part = dest_dir.join(format!("{}.part", file.filename));
    let url = model.file_url(file);
    let mut cmd = Command::new("curl");
    cmd.env_clear().envs(env).arg("-fL").args(["--retry", "3", "--retry-delay", "2", "-C", "-"]);
    if show_progress {
        cmd.arg("--progress-bar").stdin(Stdio::null()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        cmd.arg("-sS").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    }
    cmd.arg("-o").arg(&part).arg(&url);
    let status = cmd.status().map_err(|e| format!("Failed to start curl: {e}"))?;
    if !status.success() {
        return Err(format!("Failed to download {} (curl exit {}).", file.filename, status.code().unwrap_or(1)));
    }
    verify_pinned_file(&part, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })?;
    let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&part, &dest).map_err(|e| format!("Cannot move verified {} into place: {e}", file.filename))?;
    Ok(dest)
}

fn run_interactive_or_captured(binary: &str, args: &[&str], env: &Env, interactive: bool) -> Result<(), String> {
    let mut cmd = Command::new(binary);
    cmd.args(args).env_clear().envs(env);
    if interactive {
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("Failed to run {binary}: {e}"))?;
        if status.success() { Ok(()) } else { Err(format!("{binary} exited with status {}.", status.code().unwrap_or(1))) }
    } else {
        let out = cmd.stdin(Stdio::null()).output().map_err(|e| format!("Failed to run {binary}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if detail.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { detail };
            Err(format!("{binary} failed (exit {}): {detail}", out.status.code().unwrap_or(1)))
        }
    }
}

fn install_direct_pinned(
    model: &PinnedModel,
    status: &SetupStatus,
    env: &Env,
    home: &Path,
    interactive: bool,
    out: &mut dyn Write,
) -> Result<Option<String>, String> {
    if !model.has_verified_pin() {
        return Err(format!(
            "`{}` does not have a pinned release SHA-256 yet; install via `omarchy models use {}` or LiteRT-LM on macOS.",
            model.id, model.id
        ));
    }

    let model_dir = managed_models_dir(env, home).join(model.id);

    if status.hardware.platform == Platform::MacOs {
        for file in model.files {
            if interactive {
                let _ = writeln!(out, "Downloading {} ({:.2} GB)...", file.filename, file.bytes as f64 / (1024.0 * 1024.0 * 1024.0));
                let _ = out.flush();
            }
            download_verified_file(model, file, &model_dir, env, interactive)?;
        }
        let gguf = model.files.iter().find(|f| !f.is_mmproj).expect("pinned model has GGUF");
        let bin = status.hardware.llama_server.as_deref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "llama-server".to_string());
        let mut cmd = format!(
            "{bin} --host 127.0.0.1 --port {} -m {} --alias {} -c {} --no-webui",
            model.port,
            quote_systemd_arg(&model_dir.join(gguf.filename).to_string_lossy()),
            model.id,
            model.context
        );
        if model.kind == "decision" {
            cmd.push_str(" -ngl 0 -t 6");
            let lora_check = resolve_verified_decision_lora(env, home, model.rev);
            if let Some(lora) = lora_check.active_path() {
                cmd.push_str(&format!(" --lora {}", quote_systemd_arg(&lora.to_string_lossy())));
            }
        } else {
            cmd.push_str(" --jinja --flash-attn on --parallel 1 --cache-type-k q8_0 --cache-type-v q8_0 -ngl 99");
            if let Some(proj) = model.files.iter().find(|f| f.is_mmproj) {
                cmd.push_str(&format!(" --mmproj {}", quote_systemd_arg(&model_dir.join(proj.filename).to_string_lossy())));
            }
        }
        return Ok(Some(format!("Start loopback server: {cmd}")));
    }

    let unit_dir = systemd_user_dir(env, home);
    let unit_path = unit_dir.join(model.unit);
    let managed = is_managed_unit_present(env, home, model.unit);
    if unit_path.exists() && !managed {
        return Err(format!(
            "{} already exists and is not managed by `ghost setup`. Leave it as-is or remove it before reinstalling.",
            unit_path.display()
        ));
    }
    if !managed && loopback_port_responds(model.port) {
        return Err(format!(
            "Another local server is already listening on 127.0.0.1:{}. Stop it first or install via `omarchy models use {}`.",
            model.port, model.id
        ));
    }
    let Some(llama_server) = status.hardware.llama_server.as_deref() else {
        let hint = if model.kind == "decision" {
            "Install llama.cpp with System One support, update `omarchy-local-ai` (`omarchy models use ghost-decision-0.8b`), or use cloud `--decision google`."
        } else {
            "Install `llama-server` (llama.cpp) or update `omarchy-local-ai` so `omarchy models use` can run this recipe."
        };
        return Err(format!("No `llama-server` binary found for direct fallback. {hint}"));
    };

    for file in model.files {
        if interactive {
            let _ = writeln!(out, "Downloading {} ({:.2} GB)...", file.filename, file.bytes as f64 / (1024.0 * 1024.0 * 1024.0));
            let _ = out.flush();
        }
        download_verified_file(model, file, &model_dir, env, interactive)?;
    }

    ensure_private_dir(&unit_dir).map_err(|e| format!("Cannot create {}: {e}", unit_dir.display()))?;
    let lora_check = (model.kind == "decision").then(|| resolve_verified_decision_lora(env, home, model.rev));
    let lora_path = lora_check.as_ref().and_then(DecisionLoraCheck::active_path);
    let unit_text = render_systemd_unit_with_lora(model, llama_server, &model_dir, status.hardware.has_gpu, lora_path);
    write_text_atomic(&unit_path, &unit_text).map_err(|e| format!("Cannot write {}: {e}", unit_path.display()))?;

    if which("systemctl", env).is_some() {
        run_interactive_or_captured("systemctl", &["--user", "daemon-reload"], env, false)?;
        run_interactive_or_captured("systemctl", &["--user", "enable", "--now", model.unit], env, false)?;
        if interactive {
            let _ = writeln!(out, "Waiting for {} on 127.0.0.1:{}...", model.name, model.port);
            let _ = out.flush();
        }
        if !wait_for_loopback_health(model.port, HEALTH_WAIT_TIMEOUT) {
            return Err(format!(
                "Started {}, but 127.0.0.1:{} did not become healthy in time. Check `journalctl --user -u {} -n 40`.",
                model.unit, model.port, model.unit
            ));
        }
    }
    Ok(None)
}

fn try_bootstrap_macos_launch_agent(env: &Env, home: &Path, plist_name: &str) -> bool {
    let plist_path = home.join("Library/LaunchAgents").join(plist_name);
    if !plist_path.is_file() || which("launchctl", env).is_none() {
        return false;
    }
    let domain = format!("gui/{}", unsafe { libc::geteuid() });
    let plist_str = plist_path.to_string_lossy();
    run_interactive_or_captured("launchctl", &["bootstrap", &domain, &plist_str], env, false).is_ok()
}

fn should_reload_omarchy_decision_status(raw_status: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(raw_status) else {
        return false;
    };
    let Some(unit) = parsed.get("models").and_then(|m| m.get(GHOST_DECISION_08B.id)).and_then(|entry| entry.get("unit")).and_then(Value::as_str)
    else {
        return false;
    };
    let unit = unit.trim();
    !unit.is_empty() && !matches!(unit, "inactive" | "installing" | "removing")
}

/// Reload the local `ghost-decision-0.8b` server after an adapter install or undo.
/// Never touches host services during tests or when `GHOST_LEARN_SKIP_RELOAD=1` is set.
pub fn reload_decision_runtime(env: &Env, home: &Path) {
    if cfg!(test) || matches!(var(env, "GHOST_LEARN_SKIP_RELOAD").map(str::trim), Some("1" | "true")) {
        return;
    }
    if is_managed_unit_present(env, home, LOCAL_DECISION_UNIT)
        && let Some(llama_server) = find_llama_server(env, home)
    {
        let model_dir = managed_models_dir(env, home).join(GHOST_DECISION_08B.id);
        let lora_check = resolve_verified_decision_lora(env, home, GHOST_DECISION_08B.rev);
        let unit_text = render_systemd_unit_with_lora(&GHOST_DECISION_08B, &llama_server, &model_dir, false, lora_check.active_path());
        let unit_path = systemd_user_dir(env, home).join(LOCAL_DECISION_UNIT);
        if write_text_atomic(&unit_path, &unit_text).is_ok() && which("systemctl", env).is_some() {
            let _ = run_command("systemctl", &["--user", "daemon-reload"], env, Duration::from_secs(10));
            let _ = run_command("systemctl", &["--user", "restart", LOCAL_DECISION_UNIT], env, Duration::from_secs(15));
            let _ = wait_for_loopback_health(LOCAL_DECISION_PORT, Duration::from_secs(10));
        }
        return;
    }
    let status_file = base_dir(env, Base::State, home).join("omarchy/agent-local/status.json");
    if let Ok(raw) = std::fs::read_to_string(&status_file)
        && should_reload_omarchy_decision_status(&raw)
    {
        let bin = if which("omarchy-local-ai", env).is_some() {
            Some("omarchy-local-ai")
        } else if which("omarchy-models", env).is_some() {
            Some("omarchy-models")
        } else {
            None
        };
        if let Some(binary) = bin {
            let ok = run_command(binary, &["restart", GHOST_DECISION_08B.id], env, Duration::from_secs(20)).is_ok_and(|r| r.code == 0);
            if !ok {
                let _ = run_command(binary, &["start", GHOST_DECISION_08B.id], env, Duration::from_secs(20));
            }
        }
    }
}

/// Remove ONLY Ghost-managed fallback systemd units and downloaded weights under `$XDG_DATA_HOME/ghost/models/`.
pub fn remove_local_managed(env: &Env, home: &Path, unit_name: &str) -> Result<bool, String> {
    let unit_path = systemd_user_dir(env, home).join(unit_name);
    if !is_managed_unit_present(env, home, unit_name) {
        return Ok(false);
    }
    if which("systemctl", env).is_some() {
        let _ = run_command("systemctl", &["--user", "disable", "--now", unit_name], env, Duration::from_secs(10));
    }
    std::fs::remove_file(&unit_path).map_err(|e| format!("Cannot remove {}: {e}", unit_path.display()))?;
    if which("systemctl", env).is_some() {
        let _ = run_command("systemctl", &["--user", "daemon-reload"], env, Duration::from_secs(10));
    }
    Ok(true)
}

/// Execute a previously previewed `SetupPlan`.
pub fn execute_plan(
    plan: &SetupPlan,
    status: &SetupStatus,
    env: &Env,
    home: &Path,
    interactive: bool,
    out: &mut dyn Write,
) -> Result<SetupOutcome, String> {
    let mut outcome = SetupOutcome::default();
    let omarchy_bin = if which("omarchy-models", env).is_some() { "omarchy-models" } else { "omarchy-local-ai" };

    for step in &plan.steps {
        match step {
            PlanStep::CloudSignIn { runtime, command } => {
                if !interactive {
                    outcome.skipped.push(format!("{} login needs a terminal: `{command}`", runtime.display_name()));
                    outcome.next_steps.push(command.clone());
                    continue;
                }
                let agent = runtime.usage_agent().unwrap_or(runtime.as_str());
                if status.hardware.platform == Platform::Linux && which("omarchy", env).is_some() {
                    let _ = writeln!(out, "\nSigning in with {}...", runtime.account_name().unwrap_or(runtime.display_name()));
                    let _ = out.flush();
                    run_interactive_or_captured("omarchy", &["agent", "account", "add", agent], env, true)?;
                    outcome.completed.push(format!("Signed in with {}", runtime.account_name().unwrap_or(runtime.display_name())));
                } else {
                    outcome.skipped.push(format!("Run `{command}` in a terminal to sign in with {}.", runtime.display_name()));
                    outcome.next_steps.push(command.clone());
                }
            }
            PlanStep::InstallLocalChat { id, name, method, command, .. } => match method {
                InstallMethod::OmarchyLocalAi => {
                    if interactive {
                        let _ = writeln!(out, "\nInstalling {name} via omarchy-local-ai...");
                        let _ = out.flush();
                    }
                    run_interactive_or_captured(omarchy_bin, &["use", id], env, interactive)?;
                    outcome.completed.push(format!("Installed {name} ({id}) via omarchy-local-ai"));
                }
                InstallMethod::LiteRtLm => {
                    if status.litert_lm_running {
                        outcome.completed.push(format!("LiteRT-LM already serving on 127.0.0.1:{LITERT_LM_PORT}"));
                    } else if try_bootstrap_macos_launch_agent(env, home, MACOS_LITERT_PLIST) {
                        outcome.completed.push(format!("Bootstrapped {MACOS_LITERT_PLIST} for {name} on 127.0.0.1:{LITERT_LM_PORT}"));
                    } else {
                        outcome.skipped.push(format!("LiteRT-LM for {name} needs Ghost.app Settings (SMAppService) or manual start."));
                        if status.hardware.litert_lm.is_none() {
                            outcome.next_steps.push(
                                "Install `litert-lm` and copy `Ghost.app/Contents/Resources/litert-lm.config.json` to `~/.litert-lm/config.json`."
                                    .to_string(),
                            );
                        }
                        outcome.next_steps.push(format!("Enable LiteRT-LM ANE Server in Ghost.app Settings (SMAppService) or run: {command}"));
                    }
                }
                InstallMethod::DirectLlamaServer => {
                    let pinned = pinned_model(id).ok_or_else(|| format!("No pinned download metadata for `{id}`."))?;
                    if let Some(next_cmd) = install_direct_pinned(pinned, status, env, home, interactive, out)? {
                        outcome
                            .completed
                            .push(format!("Downloaded verified {name} weights under {}", managed_models_dir(env, home).join(id).display()));
                        outcome.next_steps.push(next_cmd);
                    } else {
                        outcome.completed.push(format!("Installed {name} ({LOCAL_AGENT_UNIT} on 127.0.0.1:{LOCAL_AGENT_PORT})"));
                    }
                }
            },
            PlanStep::InstallLocalDecision { id, name, method, .. } => match method {
                InstallMethod::OmarchyLocalAi => {
                    if interactive {
                        let _ = writeln!(out, "\nInstalling {name} via omarchy-local-ai...");
                        let _ = out.flush();
                    }
                    run_interactive_or_captured(omarchy_bin, &["use", id], env, interactive)?;
                    let _ = save_decision_model(env, home, None);
                    outcome.completed.push(format!("Installed {name} ({id}) via omarchy-local-ai"));
                }
                InstallMethod::LiteRtLm | InstallMethod::DirectLlamaServer => {
                    if let Some(next_cmd) = install_direct_pinned(&GHOST_DECISION_08B, status, env, home, interactive, out)? {
                        let _ = save_decision_model(env, home, None);
                        outcome
                            .completed
                            .push(format!("Downloaded verified {name} weights under {}", managed_models_dir(env, home).join(id).display()));
                        outcome.next_steps.push(next_cmd);
                    } else {
                        let _ = save_decision_model(env, home, None);
                        outcome.completed.push(format!("Installed {name} ({LOCAL_DECISION_UNIT} on 127.0.0.1:{LOCAL_DECISION_PORT})"));
                    }
                }
            },
            PlanStep::ConfigureGoogleDecision { has_api_key } => {
                save_decision_model(env, home, Some("google/gemini-decision-2"))?;
                outcome.completed.push("Configured decision model: google/gemini-decision-2".to_string());
                if !has_api_key {
                    let key_path = base_dir(env, Base::Config, home).join("ghost/gemini-api-key");
                    outcome.next_steps.push(format!("Save your Gemini API key (mode 0600) to {} or set GEMINI_API_KEY.", key_path.display()));
                }
            }
            PlanStep::EnsureDaemon { platform } => match platform {
                Platform::Linux => {
                    if which("systemctl", env).is_some() {
                        let _ = run_command("systemctl", &["--user", "daemon-reload"], env, Duration::from_secs(10));
                        if run_interactive_or_captured("systemctl", &["--user", "enable", "--now", "ghostd.service"], env, false).is_ok() {
                            outcome.completed.push("Started ghostd.service".to_string());
                        } else {
                            outcome.next_steps.push("Start the daemon: systemctl --user enable --now ghostd.service".to_string());
                        }
                    }
                }
                Platform::MacOs => {
                    if try_bootstrap_macos_launch_agent(env, home, MACOS_GHOSTD_PLIST) {
                        outcome.completed.push(format!("Bootstrapped {MACOS_GHOSTD_PLIST}"));
                    } else {
                        outcome.next_steps.push(format!(
                            "Enable Ghost Daemon (ghostd) in Ghost.app Settings (SMAppService) or bootstrap ~/Library/LaunchAgents/{MACOS_GHOSTD_PLIST}."
                        ));
                    }
                }
            },
            PlanStep::RemoveManagedUnit { unit } => {
                if remove_local_managed(env, home, unit)? {
                    outcome.completed.push(format!("Removed {unit}"));
                }
            }
            PlanStep::RemoveManagedModelsDir { path } => {
                if path.exists() {
                    std::fs::remove_dir_all(path).map_err(|e| format!("Cannot remove {}: {e}", path.display()))?;
                    outcome.completed.push(format!("Removed {}", path.display()));
                }
            }
            PlanStep::RemoveOmarchyRecipe { id } => {
                run_interactive_or_captured(omarchy_bin, &["remove", id], env, interactive)?;
                outcome.completed.push(format!("Removed Omarchy recipe {id}"));
            }
        }
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(ram_gib: f64, has_gpu: bool, omarchy_models: bool) -> HardwareInfo {
        HardwareInfo {
            platform: Platform::Linux,
            ram_gib,
            arch: "x86_64".into(),
            has_gpu,
            gpu_label: if has_gpu { "GPU".into() } else { "CPU".into() },
            omarchy_models,
            litert_lm: None,
            ghost_app: None,
            llama_server: Some(PathBuf::from("/usr/bin/llama-server")),
        }
    }

    fn mac_hw(ram_gib: f64, litert_lm: bool, ghost_app: bool) -> HardwareInfo {
        HardwareInfo {
            platform: Platform::MacOs,
            ram_gib,
            arch: "aarch64".into(),
            has_gpu: true,
            gpu_label: "Apple Silicon".into(),
            omarchy_models: false,
            litert_lm: litert_lm.then(|| PathBuf::from("/opt/homebrew/bin/litert-lm")),
            ghost_app: ghost_app.then(|| PathBuf::from("/Applications/Ghost.app")),
            llama_server: Some(PathBuf::from("/opt/homebrew/bin/llama-server")),
        }
    }

    fn cat_entry(id: &str, kind: &str, name: &str, available: bool, best: bool, installed: bool, download_gib: f64) -> OmarchyCatalogEntry {
        OmarchyCatalogEntry {
            id: id.into(),
            kind: kind.into(),
            name: name.into(),
            installed,
            available,
            best,
            active: false,
            download_gib: Some(download_gib),
            ram_gib: Some(download_gib + 2.0),
            reason: String::new(),
        }
    }

    #[test]
    fn parses_linux_meminfo_accurately() {
        let sample = "MemTotal:       65710080 kB\nMemFree:        123456 kB\n";
        let gib = parse_meminfo_gib(sample);
        assert!((gib - 62.666).abs() < 0.01, "got {gib}");
        assert_eq!(parse_meminfo_gib("NoMemTotalHere\n"), 0.0);
    }

    #[test]
    fn pinned_lineup_is_gemma4_e2b_only_and_guards_unpinned_downloads() {
        assert!(pinned_model("ghost-agent-4b").is_none(), "Qwen3-4B is retired");
        assert!(pinned_model("ghost-agent-e4b").is_none(), "Gemma 4 E4B is retired");
        assert!(GHOST_AGENT_E2B.has_verified_pin());
        assert!(GHOST_DECISION_08B.has_verified_pin());
        assert_eq!(pinned_model("ghost-agent-e2b").map(|m| m.repo), Some("ferdous/ghost-agent-e2b-GGUF"));
        // Unpinned models are still refused safely instead of fetching unverified weights.
        let unpinned = PinnedModel { rev: "", files: &[], ..GHOST_AGENT_E2B };
        assert!(!unpinned.has_verified_pin());
    }

    #[test]
    fn recommends_models_across_every_hardware_tier_on_linux_and_macos() {
        // 1. 128 GB Strix Halo / RTX with omarchy-local-ai GPU best -> picks GPU best via omarchy-local-ai.
        let gpu_catalog = vec![
            cat_entry("inkling-2-mini", "text", "Inkling 2 Mini", true, true, false, 18.5),
            cat_entry("ghost-agent-e2b", "text", "Ghost Agent E2B", true, false, false, 4.10),
            cat_entry("ghost-decision-0.8b", "decision", "Ghost Decision 0.8B", true, true, false, 0.76),
        ];
        let rec = recommend_chat(&hw(128.0, true, true), &gpu_catalog).unwrap();
        assert_eq!((rec.id.as_str(), rec.method), ("inkling-2-mini", InstallMethod::OmarchyLocalAi));
        let dec = recommend_decision(&hw(128.0, true, true), &gpu_catalog, false);
        assert_eq!((dec.id.as_str(), dec.method), ("ghost-decision-0.8b", Some(InstallMethod::OmarchyLocalAi)));

        // 2. 64 GB / 16 GB Linux WITH ghost-agent-e2b in omarchy-local-ai -> picks E2B via omarchy-local-ai.
        let ghost_catalog = vec![
            cat_entry("ghost-agent-e2b", "text", "Ghost Agent E2B", true, true, false, 4.10),
            cat_entry("ghost-decision-0.8b", "decision", "Ghost Decision 0.8B", true, true, false, 0.76),
        ];
        let rec = recommend_chat(&hw(64.0, true, true), &ghost_catalog).unwrap();
        assert_eq!((rec.id.as_str(), rec.multimodal, rec.method), ("ghost-agent-e2b", true, InstallMethod::OmarchyLocalAi));

        // 3. 16 GB Linux WITHOUT ghost-agent-e2b in omarchy-local-ai -> falls back cleanly to direct llama-server.
        let rec = recommend_chat(&hw(16.0, false, true), &[]).unwrap();
        assert_eq!((rec.id.as_str(), rec.multimodal, rec.method), ("ghost-agent-e2b", true, InstallMethod::DirectLlamaServer));
        let dec = recommend_decision(&hw(16.0, false, true), &[], false);
        assert_eq!((dec.id.as_str(), dec.method), ("ghost-decision-0.8b", Some(InstallMethod::DirectLlamaServer)));

        // 4. 8 GB Linux -> picks Gemma 4 E2B (4.10 GiB).
        let rec = recommend_chat(&hw(8.0, false, true), &ghost_catalog).unwrap();
        assert_eq!((rec.id.as_str(), rec.multimodal, rec.method), ("ghost-agent-e2b", true, InstallMethod::OmarchyLocalAi));

        // 5. 4 GB VM -> skips local chat (cloud/tailnet only), still fits 0.8B CPU decision model.
        assert!(recommend_chat(&hw(4.0, false, false), &[]).is_none());
        let dec = recommend_decision(&hw(4.0, false, false), &[], false);
        assert_eq!((dec.id.as_str(), dec.local), ("ghost-decision-0.8b", true));

        // 6. 2 GB tiny box -> recommends cloud Gemini Decision 2.
        let dec = recommend_decision(&hw(2.0, false, false), &[], true);
        assert_eq!((dec.id.as_str(), dec.local, dec.method), ("google/gemini-decision-2", false, None));

        // 7. Apple Silicon macOS with LiteRT-LM or Ghost.app -> picks Gemma 4 E2B via LiteRT-LM (:9379), never omarchy-local-ai.
        let mac_rec = recommend_chat(&mac_hw(32.0, true, true), &ghost_catalog).unwrap();
        assert_eq!((mac_rec.id.as_str(), mac_rec.multimodal, mac_rec.method), ("ghost-agent-e2b", true, InstallMethod::LiteRtLm));
        let mac_dec = recommend_decision(&mac_hw(32.0, true, true), &ghost_catalog, false);
        assert_eq!((mac_dec.id.as_str(), mac_dec.method), ("ghost-decision-0.8b", Some(InstallMethod::DirectLlamaServer)));

        // 8. Apple Silicon macOS without LiteRT-LM / Ghost.app -> falls back to direct llama-server E2B on >=7 GB.
        let mac_llama = recommend_chat(&mac_hw(32.0, false, false), &[]).unwrap();
        assert_eq!((mac_llama.id.as_str(), mac_llama.method), ("ghost-agent-e2b", InstallMethod::DirectLlamaServer));
    }

    #[test]
    fn fast_local_hint_formats_each_tier() {
        let large = local_hint_for_hardware(&hw(16.0, true, false)).unwrap();
        assert_eq!(large.recipe, "ghost-agent-e2b");
        assert_eq!(large.summary, "Ghost Agent E2B · 4.1 GB (text + images)");
        assert_eq!(large.command, "ghost setup --local");

        let small = local_hint_for_hardware(&hw(8.0, false, false)).unwrap();
        assert_eq!(small.recipe, "ghost-agent-e2b");
        assert_eq!(small.summary, "Ghost Agent E2B · 4.1 GB (text + images)");

        let mac = local_hint_for_hardware(&mac_hw(32.0, true, false)).unwrap();
        assert_eq!(mac.recipe, "ghost-agent-e2b");

        assert!(local_hint_for_hardware(&hw(4.0, false, false)).is_none());
    }

    #[test]
    fn verifies_sha256_and_rejects_mismatch() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-sha-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.bin");
        std::fs::write(&path, b"hello ghost\n").unwrap();
        let (size, hex) = file_sha256_hex(&path).unwrap();
        assert_eq!(size, 12);

        let good = PinnedFile { filename: "sample.bin", bytes: 12, sha256: Box::leak(hex.clone().into_boxed_str()), is_mmproj: false };
        assert!(verify_pinned_file(&path, &good).is_ok());

        let bad_hash = PinnedFile {
            filename: "sample.bin",
            bytes: 12,
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            is_mmproj: false,
        };
        assert!(verify_pinned_file(&path, &bad_hash).unwrap_err().contains("SHA-256 mismatch"));

        let bad_size = PinnedFile { filename: "sample.bin", bytes: 99, sha256: good.sha256, is_mmproj: false };
        assert!(verify_pinned_file(&path, &bad_size).unwrap_err().contains("size mismatch"));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn renders_hardened_systemd_units_for_e2b_cpu_and_decision() {
        let dir = Path::new("/home/u/.local/share/ghost/models/ghost-agent-e2b");
        let bin = Path::new("/usr/bin/llama-server");

        let e2b_gpu_unit = render_systemd_unit(&GHOST_AGENT_E2B, bin, dir, true);
        assert!(e2b_gpu_unit.starts_with(MANAGED_UNIT_MARKER));
        assert!(e2b_gpu_unit.contains("--host 127.0.0.1 --port 9931"));
        assert!(e2b_gpu_unit.contains("--jinja"));
        assert!(e2b_gpu_unit.contains("--mmproj /home/u/.local/share/ghost/models/ghost-agent-e2b/mmproj-ghost-agent-e2b-F16.gguf"));
        assert!(e2b_gpu_unit.contains("-ngl 99"));
        assert!(e2b_gpu_unit.contains("--no-webui"));
        assert!(e2b_gpu_unit.contains("ProtectSystem=strict"));
        assert!(!e2b_gpu_unit.contains("--reasoning-budget"), "Gemma 4 thinking stays enabled");

        let e2b_cpu_sample = PinnedModel {
            files: &[PinnedFile {
                filename: "ghost-agent-e2b-Q4_K_M.gguf",
                bytes: 3_416_124_992,
                sha256: "0000000000000000000000000000000000000000000000000000000000000000",
                is_mmproj: false,
            }],
            ..GHOST_AGENT_E2B
        };
        let e2b_cpu_unit = render_systemd_unit(&e2b_cpu_sample, bin, dir, false);
        assert!(e2b_cpu_unit.contains("-ngl 0"));
        assert!(!e2b_cpu_unit.contains("--mmproj"));

        let dec_unit = render_systemd_unit(&GHOST_DECISION_08B, bin, Path::new("/home/u/.local/share/ghost/models/ghost-decision-0.8b"), true);
        assert!(dec_unit.contains("--host 127.0.0.1 --port 9932"));
        assert!(dec_unit.contains("-ngl 0"));
        assert!(dec_unit.contains("-c 8192"));
        assert!(dec_unit.contains("MemoryHigh=2G"));
    }

    #[test]
    fn remove_local_managed_never_touches_unmanaged_units_or_conversations() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-rm-{}", crate::random::uuid()));
        let unit_dir = dir.join(".config/systemd/user");
        let conv_dir = dir.join(".local/share/ghost/conversation");
        let models_dir = dir.join(".local/share/ghost/models/ghost-agent-e2b");
        std::fs::create_dir_all(&unit_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::create_dir_all(&models_dir).unwrap();
        std::fs::write(conv_dir.join(".conversation.jsonl"), "{}\n").unwrap();
        std::fs::write(models_dir.join("weights.gguf"), "x").unwrap();

        // Unmanaged unit is never removed.
        let unmanaged = unit_dir.join(LOCAL_DECISION_UNIT);
        std::fs::write(&unmanaged, "[Unit]\nDescription=Hand-written\n").unwrap();
        // Managed unit IS removed.
        let managed = unit_dir.join(LOCAL_AGENT_UNIT);
        std::fs::write(&managed, format!("{MANAGED_UNIT_MARKER}\n[Unit]\nDescription=Managed\n")).unwrap();

        let env = Env::new();
        assert!(!is_managed_unit_present(&env, &dir, LOCAL_DECISION_UNIT));
        assert!(is_managed_unit_present(&env, &dir, LOCAL_AGENT_UNIT));

        assert!(!remove_local_managed(&env, &dir, LOCAL_DECISION_UNIT).unwrap());
        assert!(unmanaged.exists(), "unmanaged unit stays intact");

        assert!(remove_local_managed(&env, &dir, LOCAL_AGENT_UNIT).unwrap());
        assert!(!managed.exists(), "managed unit removed");
        assert!(conv_dir.join(".conversation.jsonl").exists(), "conversation untouched");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn builds_plans_for_mixed_local_cloud_and_macos_flows() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-plan-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = Env::new();
        let hardware = hw(16.0, true, false);
        let status = SetupStatus {
            hardware: hardware.clone(),
            catalog: vec![],
            daemon_running: false,
            remote_ghost: None,
            local_chat_models: vec![],
            litert_lm_running: false,
            local_decision_models: vec![],
            decision_configured: None,
            has_google_api_key: false,
            cloud: vec![
                CloudRuntimeStatus {
                    runtime: RuntimeKind::Agy,
                    installed: true,
                    signed_out: false,
                    exhausted: false,
                    remaining_percent: Some(90),
                    tier: Some("Pro".into()),
                },
                CloudRuntimeStatus {
                    runtime: RuntimeKind::Claude,
                    installed: false,
                    signed_out: false,
                    exhausted: false,
                    remaining_percent: None,
                    tier: None,
                },
            ],
            managed_agent_unit: false,
            managed_decision_unit: false,
            macos_ghostd_agent: false,
            macos_litert_agent: false,
            recommended_chat: recommend_chat(&hardware, &[]),
            recommended_decision: recommend_decision(&hardware, &[], false),
        };

        let plan = build_plan(
            &status,
            &SetupRequest {
                cloud: vec![RuntimeKind::Agy, RuntimeKind::Claude],
                install_local_chat: true,
                local_model_override: None,
                decision: Some("local".into()),
                remove_local: false,
                ensure_daemon: true,
            },
            &env,
            &dir,
        )
        .unwrap();

        // Agy already ready -> skipped with note; Claude sign-in + E2B + 0.8B + daemon planned.
        assert!(plan.notes.iter().any(|n| n.contains("Gemini is already signed in")));
        assert_eq!(plan.steps.len(), 4);
        assert!(matches!(&plan.steps[0], PlanStep::CloudSignIn { runtime: RuntimeKind::Claude, .. }));
        assert!(matches!(&plan.steps[1], PlanStep::InstallLocalChat { id, method: InstallMethod::DirectLlamaServer, .. } if id == "ghost-agent-e2b"));
        assert!(
            matches!(&plan.steps[2], PlanStep::InstallLocalDecision { id, method: InstallMethod::DirectLlamaServer, .. } if id == "ghost-decision-0.8b")
        );
        assert!(matches!(&plan.steps[3], PlanStep::EnsureDaemon { platform: Platform::Linux }));
        assert!((plan.total_download_gib - (4.10 + 0.76)).abs() < 0.01);
        assert_eq!(plan.undo.as_deref(), Some("ghost setup --remove-local"));

        // macOS plan uses LiteRT-LM (:9379), Ghost.app LaunchAgent, and native CLI sign-in (never systemd/omarchy).
        let m_hw = mac_hw(32.0, true, true);
        let m_status = SetupStatus {
            hardware: m_hw.clone(),
            macos_ghostd_agent: true,
            macos_litert_agent: true,
            recommended_chat: recommend_chat(&m_hw, &[]),
            recommended_decision: recommend_decision(&m_hw, &[], false),
            ..status
        };
        let m_plan = build_plan(
            &m_status,
            &SetupRequest {
                cloud: vec![RuntimeKind::Claude],
                install_local_chat: true,
                local_model_override: None,
                decision: Some("google".into()),
                remove_local: false,
                ensure_daemon: true,
            },
            &env,
            &dir,
        )
        .unwrap();
        assert!(matches!(&m_plan.steps[0], PlanStep::CloudSignIn { runtime: RuntimeKind::Claude, command } if command == "claude"));
        assert!(matches!(&m_plan.steps[1], PlanStep::InstallLocalChat { id, method: InstallMethod::LiteRtLm, .. } if id == "ghost-agent-e2b"));
        assert!(matches!(&m_plan.steps[3], PlanStep::EnsureDaemon { platform: Platform::MacOs }));
        assert!(!m_plan.steps.iter().any(|s| s.describe().contains("ghostd.service") || s.describe().contains("omarchy")));
        assert!(m_plan.undo.as_deref().is_some_and(|u| u.contains("launchctl bootout")));

        // Detecting LaunchAgents in ~/Library/LaunchAgents or Ghost.app/Contents/Library/LaunchAgents works offline.
        let la_dir = dir.join("Library/LaunchAgents");
        std::fs::create_dir_all(&la_dir).unwrap();
        std::fs::write(la_dir.join(MACOS_GHOSTD_PLIST), "<plist/>").unwrap();
        assert!(macos_launch_agent_installed(&dir, None, MACOS_GHOSTD_PLIST));
        assert!(!macos_launch_agent_installed(&dir, None, MACOS_LITERT_PLIST));

        let fake_app = dir.join("Applications/Ghost.app");
        std::fs::create_dir_all(fake_app.join("Contents/Library/LaunchAgents")).unwrap();
        std::fs::write(fake_app.join("Contents/Info.plist"), "<plist/>").unwrap();
        std::fs::write(fake_app.join("Contents/Library/LaunchAgents").join(MACOS_LITERT_PLIST), "<plist/>").unwrap();
        assert_eq!(find_ghost_app(&dir, Platform::MacOs).as_deref(), Some(fake_app.as_path()));
        assert!(macos_launch_agent_installed(&dir, Some(&fake_app), MACOS_LITERT_PLIST));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn standalone_decision_lora_verifies_sha256_and_base_revision_and_auto_detaches_on_mismatch() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-lora-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = Env::new();
        env.insert("XDG_DATA_HOME".into(), dir.join("data").display().to_string());
        env.insert("XDG_STATE_HOME".into(), dir.join("state").display().to_string());

        assert_eq!(resolve_verified_decision_lora(&env, &dir, GHOST_DECISION_08B.rev), DecisionLoraCheck::Absent);

        // 1. Valid fallback `$XDG_STATE_HOME/omarchy/agent-local/adapters/ghost-decision-0.8b/active.gguf`.
        let omarchy_dir = dir.join("state/omarchy/agent-local/adapters/ghost-decision-0.8b");
        std::fs::create_dir_all(&omarchy_dir).unwrap();
        let gguf_bytes = b"GGUF\x03\x00\x00\x00personal-decision-lora-payload";
        let omarchy_gguf = omarchy_dir.join("active.gguf");
        std::fs::write(&omarchy_gguf, gguf_bytes).unwrap();
        let (_, sha) = file_sha256_hex(&omarchy_gguf).unwrap();
        std::fs::write(
            omarchy_dir.join("active.json"),
            json!({ "sha256": sha, "base_revision": GHOST_DECISION_08B.rev, "run_id": "run_omarchy_1" }).to_string(),
        )
        .unwrap();

        let check = resolve_verified_decision_lora(&env, &dir, GHOST_DECISION_08B.rev);
        let active_path = check.active_path().expect("valid fallback adapter must activate");
        let unit = render_systemd_unit_with_lora(
            &GHOST_DECISION_08B,
            Path::new("/usr/bin/llama-server"),
            Path::new("/home/u/.local/share/ghost/models/ghost-decision-0.8b"),
            false,
            Some(active_path),
        );
        assert!(unit.contains(&format!("--lora {}", active_path.display())), "{unit}");

        // 2. Primary `$XDG_DATA_HOME/ghost-decision/adapters/active.gguf` takes precedence when present.
        let primary_dir = dir.join("data/ghost-decision/adapters");
        std::fs::create_dir_all(&primary_dir).unwrap();
        let primary_gguf = primary_dir.join("active.gguf");
        std::fs::write(&primary_gguf, gguf_bytes).unwrap();
        std::fs::write(
            primary_dir.join("active.json"),
            json!({ "sha256": sha, "base_revision": GHOST_DECISION_08B.rev, "run_id": "run_primary_1" }).to_string(),
        )
        .unwrap();
        match resolve_verified_decision_lora(&env, &dir, GHOST_DECISION_08B.rev) {
            DecisionLoraCheck::Active { run_id, .. } => assert_eq!(run_id.as_deref(), Some("run_primary_1")),
            other => panic!("expected primary Active, got {other:?}"),
        }

        // 3. Base revision bump auto-detaches cleanly (`--lora` omitted).
        assert!(matches!(
            resolve_verified_decision_lora(&env, &dir, "1111111111111111111111111111111111111111"),
            DecisionLoraCheck::DetachedBaseUpdated { .. }
        ));

        // 4. Checksum mismatch auto-detaches cleanly.
        std::fs::write(primary_dir.join("active.gguf"), b"GGUF\x03\x00\x00\x00tampered").unwrap();
        assert!(matches!(resolve_verified_decision_lora(&env, &dir, GHOST_DECISION_08B.rev), DecisionLoraCheck::InvalidChecksum { .. }));

        // 5. Omarchy `status.json` reload guard skips `inactive` / `installing` / `removing` / absent recipes.
        assert!(!should_reload_omarchy_decision_status("{}"));
        assert!(!should_reload_omarchy_decision_status(r#"{"models":{"ghost-decision-0.8b":{"unit":"inactive"}}}"#));
        assert!(!should_reload_omarchy_decision_status(r#"{"models":{"ghost-decision-0.8b":{"unit":"installing"}}}"#));
        assert!(!should_reload_omarchy_decision_status(r#"{"models":{"ghost-decision-0.8b":{"unit":"removing"}}}"#));
        assert!(should_reload_omarchy_decision_status(r#"{"models":{"ghost-decision-0.8b":{"unit":"active"}}}"#));
        assert!(should_reload_omarchy_decision_status(r#"{"models":{"ghost-decision-0.8b":{"unit":"failed"}}}"#));

        std::fs::remove_dir_all(dir).unwrap();
    }
}
