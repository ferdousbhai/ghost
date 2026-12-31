//! Multi-account registry and private API-key store for Ghost.
//!
//! - **Subscription accounts (`auth = "sub"`)**: on Omarchy, reads Omarchy's
//!   existing per-provider account registries under
//!   `$XDG_STATE_HOME/omarchy/agents/accounts/<provider>.json` directly (zero
//!   duplicate sign-ins, never mutates Omarchy's active terminal account). On
//!   non-Omarchy/macOS hosts, also reads Ghost-managed subscription accounts
//!   from `$XDG_CONFIG_HOME/ghost/accounts.json` (`subAccounts[]`).
//! - **API-key accounts (`auth = "api"`)**: metadata lives in
//!   `$XDG_CONFIG_HOME/ghost/accounts.json` (`apiAccounts[]`, mode `0600`),
//!   while secret keys live exclusively in `$XDG_CONFIG_HOME/ghost/keys/<id>`
//!   (mode `0600`) or an explicitly named environment variable. Raw keys never
//!   enter JSON responses, logs, or `state.json`.
use crate::decision_client::{ParsedUrl, resolve_google_api_key};
use crate::env::{Env, var};
use crate::private_file::{ensure_private_dir, read_text, write_json_atomic, write_text_atomic};
use crate::quota::RuntimeKind;
use crate::xdg::{Base, base_dir};
use serde_json::{Map, Value, json};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ACCOUNTS_WRITE_LOCK: Mutex<()> = Mutex::new(());

const MAX_REGISTRY_BYTES: u64 = 1_048_576;

/// Reserved slugs that cannot be used as an account id because they name
/// built-in routing keywords or subcommands.
const RESERVED_IDS: &[&str] = &["default", "local", "none", "add", "remove", "list", "use", "next", "order", "api", "sub", "all"];

/// Wire protocol spoken by a pure-Rust API-key account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ApiProtocol {
    OpenAi,
    Anthropic,
}

impl ApiProtocol {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-compatible" | "openai_compatible" => Some(Self::OpenAi),
            "anthropic" | "anthropic-messages" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
}

/// Built-in API-key provider defaults so adding Anthropic, OpenAI, Gemini,
/// OpenRouter, DeepSeek, Fireworks, or a custom OpenAI/Anthropic-compatible
/// endpoint takes one command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiProviderPreset {
    pub provider: &'static str,
    pub default_id: &'static str,
    pub label: &'static str,
    pub protocol: ApiProtocol,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub default_context: u64,
    pub default_env_var: Option<&'static str>,
}

pub const API_PRESETS: &[ApiProviderPreset] = &[
    ApiProviderPreset {
        provider: "anthropic",
        default_id: "anthropic",
        label: "Anthropic API",
        protocol: ApiProtocol::Anthropic,
        base_url: "https://api.anthropic.com/v1",
        default_model: "claude-sonnet-4-6",
        default_context: 200_000,
        default_env_var: Some("ANTHROPIC_API_KEY"),
    },
    ApiProviderPreset {
        provider: "openai",
        default_id: "openai",
        label: "OpenAI API",
        protocol: ApiProtocol::OpenAi,
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-5.4",
        default_context: 256_000,
        default_env_var: Some("OPENAI_API_KEY"),
    },
    ApiProviderPreset {
        provider: "gemini",
        default_id: "gemini",
        label: "Gemini API",
        protocol: ApiProtocol::OpenAi,
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-pro",
        default_context: 1_000_000,
        default_env_var: Some("GEMINI_API_KEY"),
    },
    ApiProviderPreset {
        provider: "openrouter",
        default_id: "openrouter",
        label: "OpenRouter",
        protocol: ApiProtocol::OpenAi,
        base_url: "https://openrouter.ai/api/v1",
        default_model: "anthropic/claude-sonnet-4.6",
        default_context: 200_000,
        default_env_var: Some("OPENROUTER_API_KEY"),
    },
    ApiProviderPreset {
        provider: "deepseek",
        default_id: "deepseek",
        label: "DeepSeek",
        protocol: ApiProtocol::OpenAi,
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        default_context: 128_000,
        default_env_var: Some("DEEPSEEK_API_KEY"),
    },
    ApiProviderPreset {
        provider: "fireworks",
        default_id: "fireworks",
        label: "Fireworks",
        protocol: ApiProtocol::OpenAi,
        base_url: "https://api.fireworks.ai/inference/v1",
        default_model: "accounts/fireworks/models/deepseek-v3p1",
        default_context: 128_000,
        default_env_var: Some("FIREWORKS_API_KEY"),
    },
    ApiProviderPreset {
        provider: "custom",
        default_id: "custom",
        label: "Custom API",
        protocol: ApiProtocol::OpenAi,
        base_url: "",
        default_model: "",
        default_context: 128_000,
        default_env_var: None,
    },
];

/// Look up a built-in API provider preset by canonical name or common alias.
pub fn api_preset(raw: &str) -> Option<&'static ApiProviderPreset> {
    let lower = raw.trim().to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "codex" | "chatgpt" => "openai",
        "gemini" | "google" | "agy" => "gemini",
        "openrouter" => "openrouter",
        "deepseek" => "deepseek",
        "fireworks" => "fireworks",
        "custom" | "openai-compatible" => "custom",
        _ => return None,
    };
    API_PRESETS.iter().find(|p| p.provider == canonical)
}

/// Whether `raw` is a valid account slug (`[a-z0-9][a-z0-9._-]{0,47}`, no `..`, not reserved).
pub fn is_valid_account_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    if !bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')) {
        return false;
    }
    if raw.contains("..") || RESERVED_IDS.contains(&raw) {
        return false;
    }
    true
}

/// Normalize an arbitrary label into a valid lowercase slug (falling back to `"account"`).
pub fn slugify_account_id(label: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in label.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 40 {
        out.truncate(40);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if is_valid_account_id(&out) {
        out
    } else if out.is_empty() {
        "account".to_string()
    } else {
        format!("acct-{out}")
    }
}

/// One discovered subscription account (from Omarchy's account registry, Ghost's
/// own non-Omarchy store, or the CLI's implicit primary login).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubAccount {
    pub runtime: RuntimeKind,
    pub id: String,
    pub label: String,
    pub primary: bool,
    pub omarchy_active: bool,
    pub omarchy_managed: bool,
    pub email: Option<String>,
    pub plan: Option<String>,
    /// Explicit CLI config home (`CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `AGY_DIR`), or
    /// `None` when this account's active login lives in the CLI's default primary directory.
    pub config_dir: Option<PathBuf>,
}

impl SubAccount {
    /// Canonical target string accepted by `ghost model` and `modelOrder`
    /// (e.g. `"claude@summonghost"`).
    pub fn target(&self) -> String {
        format!("{}@{}", self.runtime.as_str(), self.id)
    }
}

/// One configured pure-Rust API-key account (metadata only; key is resolved separately).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiAccount {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub protocol: ApiProtocol,
    pub base_url: String,
    pub default_model: Option<String>,
    pub context: Option<u64>,
    pub env_var: Option<String>,
}

impl ApiAccount {
    /// Canonical target string accepted by `ghost model` and `modelOrder`
    /// (e.g. `"api:anthropic"`).
    pub fn target(&self) -> String {
        format!("api:{}", self.id)
    }

    pub fn effective_context(&self) -> u64 {
        self.context.filter(|n| *n >= 1_024).or_else(|| api_preset(&self.provider).map(|p| p.default_context)).unwrap_or(128_000)
    }
}

/// Input payload for creating or updating an API-key account.
#[derive(Clone, Debug)]
pub struct SaveApiAccountInput {
    pub id: Option<String>,
    pub label: String,
    pub provider: String,
    pub protocol: Option<ApiProtocol>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub context: Option<u64>,
    pub env_var: Option<String>,
    pub api_key: Option<String>,
}

/// Unified switchable account summary surfaced on `GET /api/ghost`, `GET /api/accounts`, and `state.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSummary {
    pub target: String,
    pub id: String,
    pub provider: String,
    pub label: String,
    pub auth: &'static str, // "sub" | "api"
    pub protocol: Option<&'static str>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub primary: bool,
    pub omarchy_managed: bool,
    pub available: bool,
    pub active: bool,
    pub exhausted: bool,
    pub signed_out: bool,
    pub remaining_percent: Option<u8>,
    pub resets_at: Option<String>,
}

impl AccountSummary {
    pub fn ready(&self) -> bool {
        self.available && !self.exhausted && !self.signed_out
    }

    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("target".to_string(), json!(self.target));
        obj.insert("id".to_string(), json!(self.id));
        obj.insert("provider".to_string(), json!(self.provider));
        obj.insert("label".to_string(), json!(self.label));
        obj.insert("auth".to_string(), json!(self.auth));
        obj.insert("available".to_string(), json!(self.available));
        obj.insert("active".to_string(), json!(self.active));
        obj.insert("exhausted".to_string(), json!(self.exhausted));
        obj.insert("signedOut".to_string(), json!(self.signed_out));
        if let Some(proto) = self.protocol {
            obj.insert("protocol".to_string(), json!(proto));
        }
        if let Some(url) = &self.base_url {
            obj.insert("baseUrl".to_string(), json!(url));
        }
        if let Some(model) = &self.default_model {
            obj.insert("defaultModel".to_string(), json!(model));
        }
        if let Some(email) = &self.email {
            obj.insert("email".to_string(), json!(email));
        }
        if let Some(plan) = &self.plan {
            obj.insert("plan".to_string(), json!(plan));
        }
        if self.auth == "sub" {
            obj.insert("primary".to_string(), json!(self.primary));
            obj.insert("omarchyManaged".to_string(), json!(self.omarchy_managed));
        }
        if let Some(pct) = self.remaining_percent {
            obj.insert("remainingPercent".to_string(), json!(pct));
        }
        if let Some(resets) = &self.resets_at {
            obj.insert("resetsAt".to_string(), json!(resets));
        }
        Value::Object(obj)
    }
}

/// `$XDG_CONFIG_HOME/ghost/accounts.json`
pub fn accounts_file(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("ghost").join("accounts.json")
}

/// `$XDG_CONFIG_HOME/ghost/keys/<id>`
pub fn api_key_file(env: &Env, home: &Path, id: &str) -> PathBuf {
    base_dir(env, Base::Config, home).join("ghost").join("keys").join(id)
}

/// `$XDG_DATA_HOME/ghost/accounts/<runtime>/<id>` (Ghost-managed subscription homes on non-Omarchy hosts).
pub fn ghost_sub_home(env: &Env, home: &Path, runtime: RuntimeKind, id: &str) -> PathBuf {
    base_dir(env, Base::Data, home).join("ghost").join("accounts").join(runtime.as_str()).join(id)
}

fn omarchy_accounts_dir(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::State, home).join("omarchy").join("agents").join("accounts")
}

fn read_json_bounded(path: &Path) -> Option<Value> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_REGISTRY_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_REGISTRY_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn clean_opt_str(val: &Value) -> Option<String> {
    val.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn valid_secret(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !trimmed.chars().any(char::is_control)).then(|| trimmed.to_string())
}

fn valid_env_var_name(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

/// Stored Ghost-managed accounts file (`apiAccounts` + optional `subAccounts` for non-Omarchy/macOS).
#[derive(Clone, Debug, Default)]
struct StoredAccountsDoc {
    api_accounts: Vec<ApiAccount>,
    sub_accounts: Vec<StoredSubAccount>,
    /// An entry did not read and is not listed here; writing this back would delete it.
    skipped: bool,
}

#[derive(Clone, Debug)]
struct StoredSubAccount {
    runtime: RuntimeKind,
    id: String,
    label: String,
    home: PathBuf,
    email: Option<String>,
    plan: Option<String>,
}

fn read_stored_accounts(env: &Env, home: &Path) -> Result<StoredAccountsDoc, String> {
    let path = accounts_file(env, home);
    let Some(text) = read_text(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))? else {
        return Ok(StoredAccountsDoc::default());
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
    let mut doc = StoredAccountsDoc::default();
    if let Some(arr) = parsed["apiAccounts"].as_array() {
        for item in arr {
            let Some(id) = clean_opt_str(&item["id"]).filter(|s| is_valid_account_id(s)) else {
                doc.skipped = true;
                continue;
            };
            let Some(provider) = clean_opt_str(&item["provider"]) else {
                doc.skipped = true;
                continue;
            };
            let Some(protocol) = item["protocol"].as_str().and_then(ApiProtocol::parse) else {
                doc.skipped = true;
                continue;
            };
            let Some(base_url) = clean_opt_str(&item["baseUrl"]).filter(|u| ParsedUrl::parse(u).is_ok()) else {
                doc.skipped = true;
                continue;
            };
            let label = clean_opt_str(&item["label"]).unwrap_or_else(|| id.clone());
            let default_model = clean_opt_str(&item["defaultModel"]);
            let context = item["context"].as_u64().filter(|n| *n >= 1_024);
            let env_var = clean_opt_str(&item["envVar"]).filter(|v| valid_env_var_name(v));
            if doc.api_accounts.iter().any(|a| a.id == id) {
                continue;
            }
            doc.api_accounts.push(ApiAccount { id, label, provider, protocol, base_url, default_model, context, env_var });
        }
    }
    if let Some(arr) = parsed["subAccounts"].as_array() {
        for item in arr {
            let Some(runtime) = item["runtime"].as_str().and_then(RuntimeKind::parse).filter(|r| r.is_cloud()) else {
                doc.skipped = true;
                continue;
            };
            let Some(id) = clean_opt_str(&item["id"]).filter(|s| is_valid_account_id(s)) else {
                doc.skipped = true;
                continue;
            };
            let Some(home_str) = clean_opt_str(&item["home"]) else {
                doc.skipped = true;
                continue;
            };
            let label = clean_opt_str(&item["label"]).unwrap_or_else(|| id.clone());
            let email = clean_opt_str(&item["email"]);
            let plan = clean_opt_str(&item["plan"]);
            if doc.sub_accounts.iter().any(|s| s.runtime == runtime && s.id == id) {
                continue;
            }
            doc.sub_accounts.push(StoredSubAccount { runtime, id, label, home: PathBuf::from(home_str), email, plan });
        }
    }
    Ok(doc)
}

/// The stored accounts, to be changed and written back; an error when part of the file would be lost by that.
fn accounts_to_change(env: &Env, home: &Path) -> Result<StoredAccountsDoc, String> {
    let doc = read_stored_accounts(env, home)?;
    if doc.skipped {
        return Err(format!("{} holds an account that does not read. Repair or remove that entry first.", accounts_file(env, home).display()));
    }
    Ok(doc)
}

/// What is wrong with the accounts file, if anything: accounts missing from the lists are in it.
pub fn accounts_problem(env: &Env, home: &Path) -> Option<String> {
    accounts_to_change(env, home).err()
}

fn write_stored_accounts(env: &Env, home: &Path, doc: &StoredAccountsDoc) -> Result<(), String> {
    let path = accounts_file(env, home);
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    let api_json: Vec<Value> = doc
        .api_accounts
        .iter()
        .map(|a| {
            let mut obj = Map::new();
            obj.insert("id".to_string(), json!(a.id));
            obj.insert("label".to_string(), json!(a.label));
            obj.insert("provider".to_string(), json!(a.provider));
            obj.insert("protocol".to_string(), json!(a.protocol.as_str()));
            obj.insert("baseUrl".to_string(), json!(a.base_url));
            if let Some(m) = &a.default_model {
                obj.insert("defaultModel".to_string(), json!(m));
            }
            if let Some(ctx) = a.context {
                obj.insert("context".to_string(), json!(ctx));
            }
            if let Some(ev) = &a.env_var {
                obj.insert("envVar".to_string(), json!(ev));
            }
            Value::Object(obj)
        })
        .collect();
    let sub_json: Vec<Value> = doc
        .sub_accounts
        .iter()
        .map(|s| {
            let mut obj = Map::new();
            obj.insert("runtime".to_string(), json!(s.runtime.as_str()));
            obj.insert("id".to_string(), json!(s.id));
            obj.insert("label".to_string(), json!(s.label));
            obj.insert("home".to_string(), json!(s.home.to_string_lossy()));
            if let Some(email) = &s.email {
                obj.insert("email".to_string(), json!(email));
            }
            if let Some(plan) = &s.plan {
                obj.insert("plan".to_string(), json!(plan));
            }
            Value::Object(obj)
        })
        .collect();
    let mut root = Map::new();
    root.insert("apiAccounts".to_string(), Value::Array(api_json));
    if !sub_json.is_empty() {
        root.insert("subAccounts".to_string(), Value::Array(sub_json));
    }
    write_json_atomic(&path, &Value::Object(root)).map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

/// List all configured pure-Rust API-key accounts.
pub fn list_api_accounts(env: &Env, home: &Path) -> Vec<ApiAccount> {
    read_stored_accounts(env, home).unwrap_or_default().api_accounts
}

/// Look up one configured API-key account by id.
pub fn find_api_account(env: &Env, home: &Path, id: &str) -> Option<ApiAccount> {
    list_api_accounts(env, home).into_iter().find(|a| a.id == id)
}

/// Resolve the secret API key for `account` (private key file first, then configured `env_var`,
/// then `GEMINI_API_KEY` / `~/.config/ghost/gemini-api-key` for Gemini accounts).
pub fn resolve_api_key(env: &Env, home: &Path, account: &ApiAccount) -> Option<String> {
    let key_path = api_key_file(env, home, &account.id);
    if let Ok(Some(text)) = read_text(&key_path)
        && let Some(key) = valid_secret(&text)
    {
        return Some(key);
    }
    if let Some(ev) = &account.env_var
        && let Some(val) = var(env, ev).and_then(valid_secret)
    {
        return Some(val);
    }
    if account.provider == "gemini" {
        return resolve_google_api_key(env, home);
    }
    None
}

/// Whether `account` currently has a usable API key configured.
pub fn api_account_has_key(env: &Env, home: &Path, account: &ApiAccount) -> bool {
    resolve_api_key(env, home, account).is_some()
}

/// Add or update an API-key account, atomically writing its metadata (`0600`) and secret key file (`0600`).
pub fn save_api_account(env: &Env, home: &Path, input: SaveApiAccountInput) -> Result<ApiAccount, String> {
    let _guard = ACCOUNTS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let preset = api_preset(&input.provider);
    let provider = preset.map(|p| p.provider.to_string()).unwrap_or_else(|| {
        let p = slugify_account_id(&input.provider);
        if p.is_empty() { "custom".to_string() } else { p }
    });
    let protocol = input.protocol.or_else(|| preset.map(|p| p.protocol)).unwrap_or(ApiProtocol::OpenAi);
    let base_url = input
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| preset.map(|p| p.base_url.to_string()).filter(|s| !s.is_empty()))
        .ok_or_else(|| "Custom API providers require a --base-url (https://...).".to_string())?;
    let trimmed_url = base_url.trim_end_matches('/').to_string();
    let parsed_url = ParsedUrl::parse(&trimmed_url)?;
    if !parsed_url.tls && !parsed_url.is_loopback() {
        return Err(format!("Refusing plaintext HTTP for non-loopback endpoint \"{trimmed_url}\"; use https://."));
    }

    let label = {
        let l = input.label.trim();
        if !l.is_empty() {
            l.chars().take(64).collect::<String>()
        } else if let Some(p) = preset {
            p.label.to_string()
        } else {
            provider.clone()
        }
    };

    let mut doc = accounts_to_change(env, home)?;
    let id = match input.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => {
            if !is_valid_account_id(explicit) {
                return Err(format!(
                    "Invalid account id \"{explicit}\" (use 1–48 lowercase letters, digits, '-', '_', '.'; reserved keywords disallowed)."
                ));
            }
            explicit.to_string()
        }
        None => {
            let base = if input.label.trim().is_empty() {
                preset.map(|p| p.default_id.to_string()).unwrap_or_else(|| slugify_account_id(&provider))
            } else {
                slugify_account_id(&label)
            };
            if doc.api_accounts.iter().any(|a| a.id == base) {
                let mut n = 2usize;
                loop {
                    let cand = format!("{base}-{n}");
                    if !doc.api_accounts.iter().any(|a| a.id == cand) && is_valid_account_id(&cand) {
                        break cand;
                    }
                    n += 1;
                }
            } else {
                base
            }
        }
    };

    let default_model = input
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| preset.map(|p| p.default_model.to_string()).filter(|s| !s.is_empty()));
    let env_var = match input.env_var.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(ev) => {
            if !valid_env_var_name(ev) {
                return Err(format!("Invalid environment variable name \"{ev}\"."));
            }
            Some(ev.to_string())
        }
        None => None,
    };
    let context = input.context.filter(|n| *n >= 1_024);

    let key_clean = match input.api_key.as_deref() {
        Some(raw) => Some(valid_secret(raw).ok_or_else(|| "API key cannot be empty or contain control characters.".to_string())?),
        None => None,
    };

    let existing = doc.api_accounts.iter().find(|a| a.id == id).cloned();
    let account = ApiAccount {
        id: id.clone(),
        label,
        provider,
        protocol,
        base_url: trimmed_url,
        default_model: default_model.or_else(|| existing.as_ref().and_then(|e| e.default_model.clone())),
        context: context.or_else(|| existing.as_ref().and_then(|e| e.context)),
        env_var: env_var.or_else(|| existing.as_ref().and_then(|e| e.env_var.clone())),
    };

    // Write secret key file first (mode 0600) if provided, else verify a key is already reachable.
    if let Some(secret) = key_clean {
        let key_path = api_key_file(env, home, &id);
        if let Some(parent) = key_path.parent() {
            ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
        }
        write_text_atomic(&key_path, &format!("{secret}\n")).map_err(|e| format!("Cannot write key file: {e}"))?;
    } else if !api_account_has_key(env, home, &account) {
        return Err("Provide an API key (via --key-stdin, --key-file, --key-env, or prompt).".to_string());
    }

    if let Some(slot) = doc.api_accounts.iter_mut().find(|a| a.id == id) {
        *slot = account.clone();
    } else {
        doc.api_accounts.push(account.clone());
    }
    write_stored_accounts(env, home, &doc)?;
    Ok(account)
}

/// Remove a configured API-key account and delete its private key file.
pub fn remove_api_account(env: &Env, home: &Path, id: &str) -> Result<bool, String> {
    if !is_valid_account_id(id) {
        return Err(format!("Invalid account id \"{id}\"."));
    }
    let _guard = ACCOUNTS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut doc = accounts_to_change(env, home)?;
    let before = doc.api_accounts.len();
    doc.api_accounts.retain(|a| a.id != id);
    let key_path = api_key_file(env, home, id);
    let removed_key = match std::fs::remove_file(&key_path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(format!("Cannot remove key file {}: {err}", key_path.display())),
    };
    if doc.api_accounts.len() != before {
        write_stored_accounts(env, home, &doc)?;
        return Ok(true);
    }
    Ok(removed_key)
}

pub struct SaveSubAccountInput<'a> {
    pub runtime: RuntimeKind,
    pub id: &'a str,
    pub label: &'a str,
    pub account_home: &'a Path,
    pub email: Option<String>,
    pub plan: Option<String>,
}

/// Save a Ghost-managed subscription account (for non-Omarchy/macOS hosts where Omarchy's registry is absent).
pub fn save_ghost_sub_account(env: &Env, home: &Path, input: SaveSubAccountInput<'_>) -> Result<SubAccount, String> {
    let SaveSubAccountInput { runtime, id, label, account_home, email, plan } = input;
    if !runtime.is_cloud() {
        return Err("Subscription accounts only apply to cloud runtimes (agy, claude, codex).".to_string());
    }
    if !is_valid_account_id(id) {
        return Err(format!("Invalid account id \"{id}\"."));
    }
    let _guard = ACCOUNTS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut doc = accounts_to_change(env, home)?;
    let clean_label = if label.trim().is_empty() { id.to_string() } else { label.trim().chars().take(64).collect() };
    let record = StoredSubAccount {
        runtime,
        id: id.to_string(),
        label: clean_label.clone(),
        home: account_home.to_path_buf(),
        email: email.clone(),
        plan: plan.clone(),
    };
    if let Some(slot) = doc.sub_accounts.iter_mut().find(|s| s.runtime == runtime && s.id == id) {
        *slot = record;
    } else {
        doc.sub_accounts.push(record);
    }
    write_stored_accounts(env, home, &doc)?;
    Ok(SubAccount {
        runtime,
        id: id.to_string(),
        label: clean_label,
        primary: false,
        omarchy_active: false,
        omarchy_managed: false,
        email,
        plan,
        config_dir: Some(account_home.to_path_buf()),
    })
}

/// Remove a Ghost-managed non-Omarchy subscription account (metadata + private account home).
pub fn remove_ghost_sub_account(env: &Env, home: &Path, runtime: RuntimeKind, id: &str) -> Result<bool, String> {
    if !is_valid_account_id(id) {
        return Err(format!("Invalid account id \"{id}\"."));
    }
    let _guard = ACCOUNTS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut doc = accounts_to_change(env, home)?;
    let Some(pos) = doc.sub_accounts.iter().position(|s| s.runtime == runtime && s.id == id) else {
        return Ok(false);
    };
    let removed = doc.sub_accounts.remove(pos);
    write_stored_accounts(env, home, &doc)?;
    let expected_root = base_dir(env, Base::Data, home).join("ghost").join("accounts");
    if removed.home.starts_with(&expected_root) && removed.home.exists() {
        let _ = std::fs::remove_dir_all(&removed.home);
    }
    Ok(true)
}

/// Prepare a Ghost-managed non-Omarchy account home with symlinks to shared non-credential
/// settings/skills in `~/.claude` or `~/.codex`, mirroring Omarchy's multi-account layout.
pub fn prepare_ghost_sub_home(env: &Env, home: &Path, runtime: RuntimeKind, id: &str) -> Result<PathBuf, String> {
    if !is_valid_account_id(id) {
        return Err(format!("Invalid account id \"{id}\"."));
    }
    let target = ghost_sub_home(env, home, runtime, id);
    ensure_private_dir(&target).map_err(|e| format!("Cannot create {}: {e}", target.display()))?;
    let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700));
    let (primary, shared_dirs, shared_files): (PathBuf, &[&str], &[&str]) = match runtime {
        RuntimeKind::Claude => (
            home.join(".claude"),
            &["projects", "skills", "agents", "commands", "plugins", "hooks", "themes", "todos", "plans"],
            &["settings.json", "CLAUDE.md", "history.jsonl", "keybindings.json"],
        ),
        RuntimeKind::Codex => (
            home.join(".codex"),
            &["sessions", "archived_sessions", "prompts", "skills", "rules", "plugins"],
            &["config.toml", "AGENTS.md", "history.jsonl", "hooks.json"],
        ),
        RuntimeKind::Agy | RuntimeKind::Local => return Ok(target),
    };
    let _ = std::fs::create_dir_all(&primary);
    for dir in shared_dirs {
        let src = primary.join(dir);
        let dst = target.join(dir);
        if !dst.exists() && dst.symlink_metadata().is_err() {
            let _ = std::fs::create_dir_all(&src);
            let _ = std::os::unix::fs::symlink(&src, &dst);
        }
    }
    for file in shared_files {
        let src = primary.join(file);
        let dst = target.join(file);
        if !dst.exists() && dst.symlink_metadata().is_err() {
            let _ = std::os::unix::fs::symlink(&src, &dst);
        }
    }
    Ok(target)
}

/// Read Omarchy's per-provider account registry (`$XDG_STATE_HOME/omarchy/agents/accounts/<provider>.json`),
/// resolving each account's live credentials directory without mutating Omarchy's active selection.
fn omarchy_sub_accounts(env: &Env, home: &Path, runtime: RuntimeKind) -> Vec<SubAccount> {
    let Some(provider) = runtime.usage_agent() else { return Vec::new() };
    let reg_path = omarchy_accounts_dir(env, home).join(format!("{provider}.json"));
    let Some(doc) = read_json_bounded(&reg_path) else { return Vec::new() };
    let Some(list) = doc["accounts"].as_array() else { return Vec::new() };
    let active_id = clean_opt_str(&doc["active"]).unwrap_or_else(|| "main".to_string());
    let seated_id = clean_opt_str(&doc["seated"]);
    let primary_dir = home.join(format!(".{provider}"));
    let accounts_root = omarchy_accounts_dir(env, home);

    let mut out = Vec::new();
    for entry in list {
        let Some(id) = clean_opt_str(&entry["id"]) else { continue };
        let label = clean_opt_str(&entry["label"]).unwrap_or_else(|| id.clone());
        let primary = entry["primary"].as_bool().unwrap_or(false);
        let email = clean_opt_str(&entry["email"]);
        let plan = clean_opt_str(&entry["plan"]);
        let omarchy_active = id == active_id;

        let config_dir = if runtime == RuntimeKind::Claude {
            // Omarchy seats the active Claude login in `~/.claude` and parks every other account in its store home.
            // `entry["login"]` holds the exact directory where this account's `.credentials.json` lives right now.
            let login_path = clean_opt_str(&entry["login"]).map(PathBuf::from).unwrap_or_else(|| {
                let is_seated = seated_id.as_deref().map_or(primary, |s| s == id);
                if is_seated {
                    primary_dir.clone()
                } else if primary {
                    accounts_root.join("claude").join(".primary")
                } else {
                    clean_opt_str(&entry["home"]).map(PathBuf::from).unwrap_or_else(|| accounts_root.join("claude").join(&id))
                }
            });
            if login_path == primary_dir { None } else { Some(login_path) }
        } else {
            // Codex and others keep primary in `~/.<provider>` and added accounts in `entry["home"]`.
            if primary { None } else { clean_opt_str(&entry["home"]).map(PathBuf::from).filter(|p| *p != primary_dir) }
        };

        out.push(SubAccount { runtime, id, label, primary, omarchy_active, omarchy_managed: true, email, plan, config_dir });
    }
    out
}

/// Discover all subscription accounts for `runtime` (Omarchy's registry when present, plus
/// any Ghost-managed non-Omarchy accounts, falling back to one implicit `main` entry).
pub fn list_sub_accounts(env: &Env, home: &Path, runtime: RuntimeKind) -> Vec<SubAccount> {
    if !runtime.is_cloud() {
        return Vec::new();
    }
    let mut accounts = omarchy_sub_accounts(env, home, runtime);
    let stored = read_stored_accounts(env, home).unwrap_or_default();
    if accounts.is_empty() {
        // Check Omarchy usage file for an account name (e.g. `agy.json`'s `accountName`).
        let usage_path = base_dir(env, Base::State, home)
            .join("omarchy")
            .join("agents")
            .join("usage")
            .join(format!("{}.json", runtime.usage_agent().unwrap_or("")));
        let usage_doc = read_json_bounded(&usage_path);
        let email = usage_doc.as_ref().and_then(|d| clean_opt_str(&d["accountName"]));
        let plan = usage_doc.as_ref().and_then(|d| clean_opt_str(&d["tierLabel"]));
        accounts.push(SubAccount {
            runtime,
            id: "main".to_string(),
            label: "Main".to_string(),
            primary: true,
            omarchy_active: true,
            omarchy_managed: false,
            email,
            plan,
            config_dir: None,
        });
    }
    for extra in stored.sub_accounts.into_iter().filter(|s| s.runtime == runtime) {
        if accounts.iter().any(|a| a.id == extra.id) {
            continue;
        }
        accounts.push(SubAccount {
            runtime,
            id: extra.id,
            label: extra.label,
            primary: false,
            omarchy_active: false,
            omarchy_managed: false,
            email: extra.email,
            plan: extra.plan,
            config_dir: Some(extra.home),
        });
    }
    accounts
}

/// Resolve one specific subscription account for `runtime` by `account_id` (case-insensitive id or label match).
pub fn find_sub_account(env: &Env, home: &Path, runtime: RuntimeKind, account_id: &str) -> Option<SubAccount> {
    let needle = account_id.trim();
    if needle.is_empty() {
        return None;
    }
    let list = list_sub_accounts(env, home, runtime);
    list.iter()
        .find(|a| a.id == needle)
        .or_else(|| list.iter().find(|a| a.id.eq_ignore_ascii_case(needle)))
        .or_else(|| list.iter().find(|a| a.label.eq_ignore_ascii_case(needle)))
        .cloned()
}

/// Apply account-specific environment overrides onto `child_env` for a subscription CLI turn,
/// stripping ambient API-key variables so subscription turns never silently bill pay-as-you-go
/// and explicitly pinning `OMARCHY_AGENT_*_HOME` so Omarchy's dispatcher honors Ghost's choice
/// without altering the user's terminal sessions.
pub fn apply_sub_account_env(runtime: RuntimeKind, config_dir: Option<&Path>, child_env: &mut Env) {
    match runtime {
        RuntimeKind::Claude => {
            child_env.remove("ANTHROPIC_API_KEY");
            child_env.remove("ANTHROPIC_AUTH_TOKEN");
            match config_dir {
                Some(dir) => {
                    let s = dir.to_string_lossy().into_owned();
                    child_env.insert("CLAUDE_CONFIG_DIR".to_string(), s.clone());
                    child_env.insert("OMARCHY_AGENT_CLAUDE_HOME".to_string(), s);
                }
                None => {
                    child_env.remove("CLAUDE_CONFIG_DIR");
                    child_env.insert("OMARCHY_AGENT_CLAUDE_HOME".to_string(), String::new());
                }
            }
        }
        RuntimeKind::Codex => {
            child_env.remove("OPENAI_API_KEY");
            match config_dir {
                Some(dir) => {
                    let s = dir.to_string_lossy().into_owned();
                    child_env.insert("CODEX_HOME".to_string(), s.clone());
                    child_env.insert("OMARCHY_AGENT_CODEX_HOME".to_string(), s);
                }
                None => {
                    child_env.remove("CODEX_HOME");
                    child_env.insert("OMARCHY_AGENT_CODEX_HOME".to_string(), String::new());
                }
            }
        }
        RuntimeKind::Agy => {
            child_env.remove("GEMINI_API_KEY");
            child_env.remove("GOOGLE_API_KEY");
            match config_dir {
                Some(dir) => {
                    child_env.insert("AGY_DIR".to_string(), dir.to_string_lossy().into_owned());
                }
                None => {
                    child_env.remove("AGY_DIR");
                }
            }
        }
        RuntimeKind::Local => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-accounts-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn env(&self) -> Env {
            Env::from([
                ("XDG_CONFIG_HOME".to_string(), self.0.join("config").to_string_lossy().into_owned()),
                ("XDG_STATE_HOME".to_string(), self.0.join("state").to_string_lossy().into_owned()),
                ("XDG_DATA_HOME".to_string(), self.0.join("data").to_string_lossy().into_owned()),
            ])
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_omarchy_claude_and_codex_multi_account_registries_independently() {
        let s = Scratch::new();
        let env = s.env();
        let reg_dir = s.0.join("state/omarchy/agents/accounts");
        std::fs::create_dir_all(&reg_dir).unwrap();
        let primary_claude = s.0.join(".claude");
        let main_parked = reg_dir.join("claude/.primary");
        let sg2_home = reg_dir.join("claude/summonghost-2");
        std::fs::write(
            reg_dir.join("claude.json"),
            json!({
                "active": "summonghost",
                "seated": "summonghost",
                "accounts": [
                    { "id": "main", "label": "Main", "primary": true, "email": "a@example.com", "plan": "Pro", "login": main_parked.to_string_lossy() },
                    { "id": "summonghost", "label": "SummonGhost", "primary": false, "email": "b@example.com", "plan": "Team 5x", "home": reg_dir.join("claude/summonghost").to_string_lossy(), "login": primary_claude.to_string_lossy() },
                    { "id": "summonghost-2", "label": "SummonGhost 2", "primary": false, "email": "c@example.com", "plan": "Team 5x", "home": sg2_home.to_string_lossy(), "login": sg2_home.to_string_lossy() }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let claude = list_sub_accounts(&env, &s.0, RuntimeKind::Claude);
        assert_eq!(claude.len(), 3);
        assert_eq!(claude[0].id, "main");
        assert_eq!(claude[0].config_dir.as_deref(), Some(main_parked.as_path()));
        assert!(!claude[0].omarchy_active);

        assert_eq!(claude[1].id, "summonghost");
        assert_eq!(claude[1].config_dir, None, "seated Claude account uses ~/.claude directly");
        assert!(claude[1].omarchy_active);

        assert_eq!(claude[2].id, "summonghost-2");
        assert_eq!(claude[2].config_dir.as_deref(), Some(sg2_home.as_path()));
        assert_eq!(claude[2].target(), "claude@summonghost-2");

        // Applying env strips ambient API keys and pins OMARCHY_AGENT_CLAUDE_HOME.
        let mut child = Env::from([("ANTHROPIC_API_KEY".into(), "sk-ant-leak".into())]);
        apply_sub_account_env(RuntimeKind::Claude, claude[2].config_dir.as_deref(), &mut child);
        assert!(!child.contains_key("ANTHROPIC_API_KEY"));
        assert_eq!(child.get("CLAUDE_CONFIG_DIR").map(String::as_str), Some(sg2_home.to_string_lossy().as_ref()));
        assert_eq!(child.get("OMARCHY_AGENT_CLAUDE_HOME").map(String::as_str), Some(sg2_home.to_string_lossy().as_ref()));

        apply_sub_account_env(RuntimeKind::Claude, claude[1].config_dir.as_deref(), &mut child);
        assert!(!child.contains_key("CLAUDE_CONFIG_DIR"));
        assert_eq!(child.get("OMARCHY_AGENT_CLAUDE_HOME").map(String::as_str), Some(""));
    }

    #[test]
    fn api_accounts_store_metadata_and_0600_keys_separately_and_remove_cleanly() {
        let s = Scratch::new();
        let env = s.env();
        let saved = save_api_account(
            &env,
            &s.0,
            SaveApiAccountInput {
                id: None,
                label: "Anthropic Work".to_string(),
                provider: "anthropic".to_string(),
                protocol: None,
                base_url: None,
                default_model: Some("claude-sonnet-4-6".to_string()),
                context: None,
                env_var: None,
                api_key: Some("sk-ant-test-secret".to_string()),
            },
        )
        .unwrap();
        assert_eq!(saved.id, "anthropic-work");
        assert_eq!(saved.protocol, ApiProtocol::Anthropic);
        assert_eq!(saved.base_url, "https://api.anthropic.com/v1");
        assert_eq!(saved.target(), "api:anthropic-work");

        // Raw key is NEVER written into accounts.json, only into 0600 keys/<id>.
        let accounts_raw = std::fs::read_to_string(accounts_file(&env, &s.0)).unwrap();
        assert!(!accounts_raw.contains("sk-ant-test-secret"));
        let key_path = api_key_file(&env, &s.0, &saved.id);
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(resolve_api_key(&env, &s.0, &saved).as_deref(), Some("sk-ant-test-secret"));

        // Plaintext HTTP for remote host is rejected; loopback HTTP is allowed for local gateways/tests.
        let err = save_api_account(
            &env,
            &s.0,
            SaveApiAccountInput {
                id: Some("bad".into()),
                label: "Bad".into(),
                provider: "custom".into(),
                protocol: Some(ApiProtocol::OpenAi),
                base_url: Some("http://example.com/v1".into()),
                default_model: Some("m".into()),
                context: None,
                env_var: None,
                api_key: Some("k".into()),
            },
        )
        .unwrap_err();
        assert!(err.contains("https://"));

        assert!(remove_api_account(&env, &s.0, &saved.id).unwrap());
        assert!(!key_path.exists());
        assert!(list_api_accounts(&env, &s.0).is_empty());
    }

    #[test]
    fn an_accounts_file_that_does_not_read_is_never_written_over() {
        let s = Scratch::new();
        let env = Env::from([("XDG_CONFIG_HOME".to_string(), s.0.join("config").to_string_lossy().into_owned())]);
        let path = accounts_file(&env, &s.0);
        ensure_private_dir(path.parent().unwrap()).unwrap();
        for bad in ["{ cut", r#"{"apiAccounts":[{"id":"later","provider":"x","protocol":"not-yet-known","baseUrl":"https://example.com"}]}"#] {
            std::fs::write(&path, bad).unwrap();
            let sub = SaveSubAccountInput { runtime: RuntimeKind::Claude, id: "work", label: "", account_home: &s.0, email: None, plan: None };
            assert!(save_ghost_sub_account(&env, &s.0, sub).is_err());
            assert!(remove_api_account(&env, &s.0, "other").is_err());
            assert!(remove_ghost_sub_account(&env, &s.0, RuntimeKind::Claude, "other").is_err());
            assert!(accounts_problem(&env, &s.0).is_some());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }
}
