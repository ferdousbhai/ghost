//! Omarchy per-agent token quota tracking and live rate-limit cooldowns.
//!
//! Reads `$XDG_STATE_HOME/omarchy/agents/usage/{agy,claude,codex}.json`
//! (`schemaVersion: 1`), ignores windows whose `resetsAt` has already passed,
//! evaluates general session/weekly/window limits at `>= 0.995` used fraction,
//! and tracks short in-memory cooldowns after live rate-limit rejections so
//! default fallback moves cleanly through `modelOrder` without wasting turns.
use crate::clock;
use crate::env::{Env, which};
use crate::xdg::{Base, base_dir};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Conversational runtime backend identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuntimeKind {
    Local,
    Agy,
    Claude,
    Codex,
}

/// One entry in `modelOrder`:
/// - `"local"` → local model
/// - `"agy"`, `"claude"`, `"codex"` → subscription provider (walks all ready sub accounts)
/// - `"claude@summonghost"`, `"codex@work"`, `"agy@main"` → one specific subscription account
/// - `"api:<id>"` → one opt-in pure-Rust API-key account
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum OrderEntry {
    Local,
    Runtime(RuntimeKind),
    SubAccount { runtime: RuntimeKind, account_id: String },
    ApiAccount(String),
}

impl OrderEntry {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed == "local" {
            return Some(Self::Local);
        }
        if let Some(rt) = RuntimeKind::parse(trimmed) {
            return Some(if rt == RuntimeKind::Local { Self::Local } else { Self::Runtime(rt) });
        }
        if let Some(id) = trimmed.strip_prefix("api:") {
            return crate::accounts::is_valid_account_id(id).then(|| Self::ApiAccount(id.to_string()));
        }
        if let Some((rt_raw, acct_raw)) = trimmed.split_once('@')
            && let Some(rt) = RuntimeKind::parse(rt_raw).filter(|r| r.is_cloud())
            && crate::accounts::is_valid_account_id(acct_raw)
        {
            return Some(Self::SubAccount { runtime: rt, account_id: acct_raw.to_string() });
        }
        None
    }

    pub fn as_string(&self) -> String {
        match self {
            Self::Local => "local".to_string(),
            Self::Runtime(rt) => rt.as_str().to_string(),
            Self::SubAccount { runtime, account_id } => format!("{}@{account_id}", runtime.as_str()),
            Self::ApiAccount(id) => format!("api:{id}"),
        }
    }

    pub fn is_cloud(&self) -> bool {
        !matches!(self, Self::Local)
    }

    pub fn runtime_kind(&self) -> Option<RuntimeKind> {
        match self {
            Self::Local => Some(RuntimeKind::Local),
            Self::Runtime(rt) | Self::SubAccount { runtime: rt, .. } => Some(*rt),
            Self::ApiAccount(_) => None,
        }
    }
}

/// Default automatic fallback priority: frontier cloud CLIs first, then local as offline / last-resort fallback.
pub const DEFAULT_ORDER: [RuntimeKind; 4] = [RuntimeKind::Agy, RuntimeKind::Claude, RuntimeKind::Codex, RuntimeKind::Local];

/// Default `modelOrder` as [`OrderEntry`] values (`["agy", "claude", "codex", "local"]`; API keys stay opt-in).
pub fn default_order_entries() -> Vec<OrderEntry> {
    vec![OrderEntry::Runtime(RuntimeKind::Agy), OrderEntry::Runtime(RuntimeKind::Claude), OrderEntry::Runtime(RuntimeKind::Codex), OrderEntry::Local]
}

/// Default cooldown when a live turn hits a rate-limit error with no explicit `resetsAt`.
const DEFAULT_COOLDOWN_MS: i64 = 15 * 60 * 1_000;
/// Cap any parsed `resetsAt` cooldown to 24 hours so clock skew cannot lock out a runtime indefinitely.
const MAX_COOLDOWN_MS: i64 = 24 * 60 * 60 * 1_000;
/// Minimum interval between detached `omarchy agent usage update --limits-only` refreshes per runtime.
const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// Fraction used at or above which a window counts as exhausted (handles rounding like 0.999 / 1.0).
const EXHAUSTED_THRESHOLD: f64 = 0.995;

impl RuntimeKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "local" => Some(Self::Local),
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Agy => "Gemini",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
        }
    }

    pub fn is_cloud(self) -> bool {
        self != Self::Local
    }

    /// Filename stem under `$XDG_STATE_HOME/omarchy/agents/usage/<name>.json`, and Omarchy's name for the agent.
    pub fn usage_agent(self) -> Option<&'static str> {
        match self {
            Self::Local => None,
            Self::Agy => Some("agy"),
            Self::Claude => Some("claude"),
            Self::Codex => Some("codex"),
        }
    }

    /// The account a cloud runtime signs in with, as a sign-in button names it.
    pub fn account_name(self) -> Option<&'static str> {
        match self {
            Self::Local => None,
            Self::Agy => Some("Gemini"),
            Self::Claude => Some("Claude"),
            Self::Codex => Some("ChatGPT"),
        }
    }

    /// Sign-in command for a cloud runtime: on Omarchy delegates to `omarchy agent account add`,
    /// and on macOS / non-Omarchy uses `ghost account add`.
    pub fn sign_in_command(self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            self.is_cloud().then(|| format!("ghost account add {}", self.as_str()))
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.usage_agent().map(|agent| format!("omarchy agent account add {agent}"))
        }
    }

    /// What a turn fails with when this runtime's CLI is signed out.
    pub fn signed_out_message(self) -> String {
        #[cfg(target_os = "macos")]
        {
            format!("{} {SIGNED_OUT_GHOST}{}`.", self.display_name(), self.as_str())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let agent = self.usage_agent().unwrap_or(self.as_str());
            format!("{} {SIGNED_OUT}{agent}`.", self.display_name())
        }
    }
}

/// What every signed-out turn failure says before the agent's name, which `signed_out_runtime` reads back.
const SIGNED_OUT: &str = "is not signed in: run `omarchy agent account add ";
const SIGNED_OUT_GHOST: &str = "is not signed in: run `ghost account add ";

/// The runtime a failure says is signed out (`RuntimeKind::signed_out_message`).
pub fn signed_out_runtime(message: &str) -> Option<RuntimeKind> {
    let rest = message.split_once(SIGNED_OUT).or_else(|| message.split_once(SIGNED_OUT_GHOST))?.1;
    RuntimeKind::parse(rest.split('`').next()?).filter(|runtime| runtime.is_cloud())
}

/// Snapshot of one runtime's quota availability.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuotaStatus {
    pub exhausted: bool,
    /// Lowest remaining percentage (`0..=100`) across active general windows, if known.
    pub remaining_percent: Option<u8>,
    /// Earliest reset timestamp of the constraining window, if known.
    pub resets_at: Option<String>,
    /// Subscription / tier label from Omarchy usage state, if known.
    pub tier: Option<String>,
    /// Whether Omarchy flagged the cached limits as stale.
    pub stale: bool,
    /// Whether Omarchy found the sign-in lapsed or missing.
    pub signed_out: bool,
}

/// Per-runtime summary surfaced in `GET /api/ghost`, `state.json`, and `ghost model order`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeSummary {
    pub id: RuntimeKind,
    pub available: bool,
    pub active: bool,
    pub exhausted: bool,
    pub signed_out: bool,
    pub remaining_percent: Option<u8>,
    pub resets_at: Option<String>,
    pub tier: Option<String>,
    pub accounts: Vec<crate::accounts::AccountSummary>,
}

impl RuntimeSummary {
    /// Installed, signed in and with quota left: a turn can go there first.
    pub fn ready(&self) -> bool {
        self.available && !self.exhausted && !self.signed_out
    }

    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(self.id.as_str()));
        obj.insert("available".to_string(), json!(self.available));
        obj.insert("active".to_string(), json!(self.active));
        obj.insert("exhausted".to_string(), json!(self.exhausted));
        obj.insert("signedOut".to_string(), json!(self.signed_out));
        if let Some(pct) = self.remaining_percent {
            obj.insert("remainingPercent".to_string(), json!(pct));
        }
        if let Some(resets) = &self.resets_at {
            obj.insert("resetsAt".to_string(), json!(resets));
        }
        if let Some(tier) = &self.tier {
            obj.insert("tier".to_string(), json!(tier));
        }
        if !self.accounts.is_empty() {
            obj.insert("accounts".to_string(), Value::Array(self.accounts.iter().map(crate::accounts::AccountSummary::to_json).collect()));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CooldownKey {
    Runtime(RuntimeKind),
    SubAccount(RuntimeKind, String),
    ApiAccount(String),
}

#[derive(Clone, Debug)]
struct LiveCooldown {
    until_ms: i64,
    observed_at_secs: u64,
    resets_at: Option<String>,
}

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

#[derive(Clone, Debug)]
struct ParsedLimit {
    general: bool,
    used: f64,
    resets_at: Option<String>,
    reset_ms: Option<i64>,
}

#[derive(Clone, Debug)]
struct ParsedAccountUsage {
    id: String,
    active: bool,
    tier: Option<String>,
    stale: bool,
    signed_out: bool,
    fetched_at_secs: Option<u64>,
    limits: Vec<ParsedLimit>,
}

#[derive(Clone, Debug)]
struct ParsedUsage {
    tier: Option<String>,
    stale: bool,
    signed_out: bool,
    fetched_at_secs: Option<u64>,
    limits: Vec<ParsedLimit>,
    accounts: Vec<ParsedAccountUsage>,
}

struct UsageCacheEntry {
    path: PathBuf,
    stamp: Option<FileStamp>,
    parsed: Option<ParsedUsage>,
}

fn usage_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()))
}

/// Normalize an Omarchy `limitsFetchedAt` / `fetchedAt` timestamp (either Unix seconds or Unix ms) into Unix seconds.
fn timestamp_to_secs(raw: u64) -> u64 {
    if raw >= 10_000_000_000 { raw / 1_000 } else { raw }
}

/// Reads Omarchy usage JSON files and tracks live rate-limit cooldowns per runtime,
/// per subscription account, and per API-key account.
pub struct QuotaTracker {
    env: Env,
    home: PathBuf,
    cooldowns: Mutex<HashMap<CooldownKey, LiveCooldown>>,
    last_refresh: Mutex<HashMap<RuntimeKind, Instant>>,
    usage_cache: Mutex<HashMap<RuntimeKind, UsageCacheEntry>>,
}

impl QuotaTracker {
    pub fn new(env: Env, home: PathBuf) -> Self {
        Self { env, home, cooldowns: Mutex::new(HashMap::new()), last_refresh: Mutex::new(HashMap::new()), usage_cache: Mutex::new(HashMap::new()) }
    }

    /// Path to Omarchy's usage JSON file for a cloud runtime.
    pub fn usage_file(&self, runtime: RuntimeKind) -> Option<PathBuf> {
        let agent = runtime.usage_agent()?;
        Some(base_dir(&self.env, Base::State, &self.home).join("omarchy").join("agents").join("usage").join(format!("{agent}.json")))
    }

    /// Current quota status for `runtime` (top-level / active account) at `now_ms`.
    pub fn status(&self, runtime: RuntimeKind) -> QuotaStatus {
        self.status_at(runtime, clock::now_ms())
    }

    /// Current quota status for one specific subscription account (`runtime`, `account_id`).
    pub fn account_status(&self, runtime: RuntimeKind, account_id: &str) -> QuotaStatus {
        self.account_status_at(runtime, account_id, clock::now_ms())
    }

    /// Current cooldown status for one pure-Rust API-key account (`api:<id>`).
    pub fn api_status(&self, account_id: &str) -> QuotaStatus {
        self.api_status_at(account_id, clock::now_ms())
    }

    fn load_usage(&self, runtime: RuntimeKind, path: &Path) -> Option<ParsedUsage> {
        let stamp = usage_file_stamp(path);
        {
            let cache = self.usage_cache.lock().unwrap();
            if let Some(entry) = cache.get(&runtime)
                && entry.path == path
                && entry.stamp == stamp
            {
                return entry.parsed.clone();
            }
        }
        let parsed = stamp.and_then(|_| parse_usage_file(path));
        self.usage_cache.lock().unwrap().insert(runtime, UsageCacheEntry { path: path.to_path_buf(), stamp, parsed: parsed.clone() });
        parsed
    }

    fn apply_cooldown(&self, key: &CooldownKey, status: &mut QuotaStatus, fetched_at_secs: Option<u64>, now_ms: i64) {
        let mut cooldowns = self.cooldowns.lock().unwrap();
        if let Some(cd) = cooldowns.get(key).cloned() {
            if cd.until_ms <= now_ms {
                cooldowns.remove(key);
            } else if fetched_at_secs.is_some_and(|at| at > cd.observed_at_secs) && !status.exhausted {
                // Omarchy refreshed usage data after our live rejection and confirms quota is available again.
                cooldowns.remove(key);
            } else {
                status.exhausted = true;
                status.remaining_percent = Some(0);
                if status.resets_at.is_none() {
                    status.resets_at = cd.resets_at;
                }
            }
        }
    }

    pub(crate) fn status_at(&self, runtime: RuntimeKind, now_ms: i64) -> QuotaStatus {
        let Some(path) = self.usage_file(runtime) else {
            return QuotaStatus::default();
        };
        let (mut status, fetched_at) = self.load_usage(runtime, &path).map(|u| evaluate_usage(&u, now_ms)).unwrap_or_default();
        self.apply_cooldown(&CooldownKey::Runtime(runtime), &mut status, fetched_at, now_ms);
        status
    }

    pub(crate) fn account_status_at(&self, runtime: RuntimeKind, account_id: &str, now_ms: i64) -> QuotaStatus {
        let Some(path) = self.usage_file(runtime) else {
            return QuotaStatus::default();
        };
        let (mut status, fetched_at) = match self.load_usage(runtime, &path) {
            Some(usage) => {
                if let Some(acct) = usage.accounts.iter().find(|a| a.id == account_id) {
                    evaluate_limits(&acct.limits, acct.tier.clone(), acct.stale, acct.signed_out, acct.fetched_at_secs, now_ms)
                } else if usage.accounts.is_empty() && account_id == "main" {
                    evaluate_usage(&usage, now_ms)
                } else {
                    (QuotaStatus::default(), None)
                }
            }
            None => (QuotaStatus::default(), None),
        };
        self.apply_cooldown(&CooldownKey::SubAccount(runtime, account_id.to_string()), &mut status, fetched_at, now_ms);
        // If no account-specific cooldown exists, still respect a runtime-wide cooldown only when single-account.
        if !status.exhausted && account_id == "main" {
            let has_multi = self.load_usage(runtime, &path).is_some_and(|u| u.accounts.len() > 1);
            if !has_multi {
                self.apply_cooldown(&CooldownKey::Runtime(runtime), &mut status, fetched_at, now_ms);
            }
        }
        status
    }

    pub(crate) fn api_status_at(&self, account_id: &str, now_ms: i64) -> QuotaStatus {
        let mut status = QuotaStatus::default();
        self.apply_cooldown(&CooldownKey::ApiAccount(account_id.to_string()), &mut status, None, now_ms);
        status
    }

    /// Record that `runtime` just hit a live quota / rate-limit error, and trigger a best-effort
    /// background refresh of Omarchy's usage state.
    pub fn record_exhausted(&self, runtime: RuntimeKind, resets_at: Option<String>) {
        self.record_exhausted_at(runtime, resets_at, clock::now_ms(), !cfg!(test));
    }

    /// Record that one specific subscription account hit a live rate limit.
    pub fn record_account_exhausted(&self, runtime: RuntimeKind, account_id: &str, resets_at: Option<String>) {
        self.record_account_exhausted_at(runtime, account_id, resets_at, clock::now_ms(), !cfg!(test));
    }

    /// Record that one API-key account hit a live rate limit / quota error.
    pub fn record_api_exhausted(&self, account_id: &str, resets_at: Option<String>) {
        self.insert_cooldown(CooldownKey::ApiAccount(account_id.to_string()), resets_at, clock::now_ms());
    }

    fn insert_cooldown(&self, key: CooldownKey, resets_at: Option<String>, now_ms: i64) {
        let until_ms = resets_at
            .as_deref()
            .and_then(parse_iso_ms)
            .filter(|ms| *ms > now_ms)
            .map(|ms| ms.min(now_ms.saturating_add(MAX_COOLDOWN_MS)))
            .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_COOLDOWN_MS));
        let observed_at_secs = u64::try_from(now_ms.max(0) / 1000).unwrap_or(0);
        self.cooldowns.lock().unwrap().insert(key, LiveCooldown { until_ms, observed_at_secs, resets_at });
    }

    pub(crate) fn record_exhausted_at(&self, runtime: RuntimeKind, resets_at: Option<String>, now_ms: i64, trigger_refresh: bool) {
        if !runtime.is_cloud() {
            return;
        }
        self.insert_cooldown(CooldownKey::Runtime(runtime), resets_at, now_ms);
        if trigger_refresh {
            self.trigger_usage_refresh(runtime);
        }
    }

    pub(crate) fn record_account_exhausted_at(
        &self,
        runtime: RuntimeKind,
        account_id: &str,
        resets_at: Option<String>,
        now_ms: i64,
        trigger_refresh: bool,
    ) {
        if !runtime.is_cloud() {
            return;
        }
        self.insert_cooldown(CooldownKey::SubAccount(runtime, account_id.to_string()), resets_at, now_ms);
        if trigger_refresh {
            self.trigger_usage_refresh(runtime);
        }
    }

    /// Record that `runtime`'s CLI just refused a turn as signed out: Omarchy's usage state is asked again, so its
    /// record, and every surface that reads it, says so.
    pub fn record_signed_out(&self, runtime: RuntimeKind) {
        if !cfg!(test) {
            self.trigger_usage_refresh(runtime);
        }
    }

    /// Best-effort detached refresh via `omarchy agent usage update --limits-only <agent>`, throttled.
    fn trigger_usage_refresh(&self, runtime: RuntimeKind) {
        let Some(agent) = runtime.usage_agent() else { return };
        {
            let mut last = self.last_refresh.lock().unwrap();
            if last.get(&runtime).is_some_and(|at| at.elapsed() < REFRESH_MIN_INTERVAL) {
                return;
            }
            last.insert(runtime, Instant::now());
        }
        let Some(omarchy) = which("omarchy", &self.env) else { return };
        let env = self.env.clone();
        let agent = agent.to_string();
        std::thread::spawn(move || {
            let _ = Command::new(omarchy)
                .args(["agent", "usage", "update", "--limits-only", &agent])
                .env_clear()
                .envs(&env)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

/// Whether an Omarchy limit entry represents a general account-wide quota window
/// (as opposed to a single model-scoped sub-limit such as `"Fable Weekly"`).
fn is_general_limit(label: &str, title: Option<&str>) -> bool {
    let lower = label.to_ascii_lowercase();
    let title_lower = title.unwrap_or("").to_ascii_lowercase();
    let check = |s: &str| {
        s == "session"
            || s == "weekly"
            || s == "daily"
            || s.starts_with("session ")
            || s.starts_with("session(")
            || s.starts_with("weekly ")
            || s.starts_with("weekly(")
            || s.contains("5-hour")
            || s.contains("5h")
            || s.contains("7-day")
            || s.contains("7d")
            || s.contains("24h")
            || s.contains("720h")
            || s.contains("window")
            || s.contains("all models")
            || s == "primary"
            || s == "secondary"
    };
    check(&lower) || (!title_lower.is_empty() && check(&title_lower))
}

fn parse_limits_array(entries: Option<&Vec<Value>>) -> Vec<ParsedLimit> {
    let mut limits = Vec::new();
    if let Some(entries) = entries {
        limits.reserve(entries.len());
        for entry in entries {
            let Some(used) = entry["percent"].as_f64().filter(|v| v.is_finite()) else { continue };
            let resets_at = entry["resetsAt"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let reset_ms = resets_at.as_deref().and_then(parse_iso_ms);
            let label = entry["label"].as_str().unwrap_or("");
            let title = entry["title"].as_str();
            limits.push(ParsedLimit { general: is_general_limit(label, title), used: used.clamp(0.0, 1.0), resets_at, reset_ms });
        }
    }
    limits
}

fn parse_usage_file(path: &Path) -> Option<ParsedUsage> {
    use std::io::Read;
    const MAX_USAGE_FILE_BYTES: u64 = 4 * 1_048_576;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_USAGE_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_USAGE_FILE_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    let tier = doc["tierLabel"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let stale = doc["limitsStale"].as_bool().unwrap_or(false);
    // Omarchy's agents panel reads these two as a lapsed or missing sign-in (its `signedOut`).
    let signed_out = matches!(doc["usageStatusText"].as_str(), Some("Sign-in expired" | "Waiting for auth"));
    let fetched_at_secs = doc["limitsFetchedAt"].as_u64().map(timestamp_to_secs);
    let limits = parse_limits_array(doc["limits"].as_array());

    let mut accounts = Vec::new();
    if let Some(entries) = doc["accounts"].as_array() {
        for entry in entries {
            let Some(id) = entry["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string) else { continue };
            let active = entry["active"].as_bool().unwrap_or(false);
            let acct_tier = entry["plan"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let acct_stale = entry["stale"].as_bool().unwrap_or(false);
            let acct_signed_out = matches!(entry["usageStatusText"].as_str(), Some("Sign-in expired" | "Waiting for auth"));
            let acct_fetched = entry["fetchedAt"].as_u64().map(timestamp_to_secs).or(fetched_at_secs);
            let acct_limits = parse_limits_array(entry["limits"].as_array());
            accounts.push(ParsedAccountUsage {
                id,
                active,
                tier: acct_tier,
                stale: acct_stale,
                signed_out: acct_signed_out,
                fetched_at_secs: acct_fetched,
                limits: acct_limits,
            });
        }
    }
    Some(ParsedUsage { tier, stale, signed_out, fetched_at_secs, limits, accounts })
}

fn evaluate_limits(
    limits: &[ParsedLimit],
    tier: Option<String>,
    stale: bool,
    signed_out: bool,
    fetched_at_secs: Option<u64>,
    now_ms: i64,
) -> (QuotaStatus, Option<u64>) {
    let is_active = |l: &&ParsedLimit| !l.reset_ms.is_some_and(|ms| ms <= now_ms);
    // Check across all parsed limits so an expired general window does not silently fall back to model sub-limits.
    let has_general = limits.iter().any(|l| l.general);

    let mut max_used: Option<f64> = None;
    let mut constraining_reset: Option<&str> = None;
    for limit in limits.iter().filter(is_active) {
        if has_general && !limit.general {
            continue;
        }
        if max_used.is_none_or(|prev| limit.used > prev) {
            max_used = Some(limit.used);
            constraining_reset = limit.resets_at.as_deref();
        }
    }

    let exhausted = max_used.is_some_and(|u| u >= EXHAUSTED_THRESHOLD);
    let remaining_percent = max_used.map(|u| ((1.0 - u).clamp(0.0, 1.0) * 100.0).round() as u8);

    (QuotaStatus { exhausted, remaining_percent, resets_at: constraining_reset.map(str::to_string), tier, stale, signed_out }, fetched_at_secs)
}

fn evaluate_usage(usage: &ParsedUsage, now_ms: i64) -> (QuotaStatus, Option<u64>) {
    if !usage.accounts.is_empty()
        && let Some(active) = usage.accounts.iter().find(|a| a.active)
    {
        return evaluate_limits(
            &active.limits,
            active.tier.clone().or_else(|| usage.tier.clone()),
            active.stale,
            active.signed_out,
            active.fetched_at_secs,
            now_ms,
        );
    }
    evaluate_limits(&usage.limits, usage.tier.clone(), usage.stale, usage.signed_out, usage.fetched_at_secs, now_ms)
}

/// Whether an error message from a conversational CLI indicates token quota or rate-limit exhaustion
/// (triggering live automatic failover in default mode).
pub fn looks_like_quota_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let phrases = [
        "rate limit",
        "rate_limit",
        "ratelimit",
        "usage limit",
        "quota exceeded",
        "exceeded your current quota",
        "insufficient_quota",
        "insufficient quota",
        "hit your limit",
        "reached your limit",
        "limit reached",
        "out of extra usage",
        "credit balance is too low",
        "out of credits",
        "too many requests",
        "resource_exhausted",
        "resource exhausted",
        "billing hard limit",
    ];
    if phrases.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Match HTTP status 429 without matching unrelated numbers like "4290" or ports.
    for (idx, _) in lower.match_indices("429") {
        let before = lower[..idx].chars().next_back();
        let after = lower[idx + 3..].chars().next();
        let boundary = |c: Option<char>| c.is_none_or(|ch| !ch.is_ascii_alphanumeric());
        if boundary(before) && boundary(after) {
            return true;
        }
    }
    false
}

/// Parse an RFC 3339 / ISO-8601 timestamp (e.g. `2026-12-17T06:15:35+00:00` or `...Z`) into Unix ms.
pub fn parse_iso_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') || bytes[13] != b':' || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let min: u32 = s.get(14..16)?.parse().ok()?;
    let sec: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        let frac = &after_dot[..frac_len];
        let padded = match frac.len() {
            1 => format!("{frac}00"),
            2 => format!("{frac}0"),
            _ => frac[..3].to_string(),
        };
        millis = padded.parse().ok()?;
        rest = &after_dot[frac_len..];
    }
    let offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else if rest.len() == 6 && matches!(rest.as_bytes()[0], b'+' | b'-') && rest.as_bytes()[3] == b':' {
        let sign: i64 = if rest.as_bytes()[0] == b'+' { 1 } else { -1 };
        let oh: i64 = rest.get(1..3)?.parse().ok()?;
        let om: i64 = rest.get(4..6)?.parse().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day)?;
    let secs = days * 86_400 + i64::from(hour) * 3_600 + i64::from(min) * 60 + i64::from(sec) - offset_secs;
    Some(secs * 1_000 + millis)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-quota-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join("state/omarchy/agents/usage")).unwrap();
            Self(dir)
        }
        fn env(&self) -> Env {
            Env::from([("XDG_STATE_HOME".to_string(), self.0.join("state").to_string_lossy().into_owned())])
        }
        /// Writes a usage file as `omarchy-agent-usage-update` does: a new file renamed over the old one. Rewritten in
        /// place, it would keep its inode and size, and on a kernel whose file times are coarse (a few ms) its times
        /// too, so the tracker would take a second write as the first.
        fn write_usage(&self, agent: &str, body: Value) {
            let dir = self.0.join("state/omarchy/agents/usage");
            let new = dir.join(format!(".{agent}.new"));
            std::fs::write(&new, body.to_string()).unwrap();
            std::fs::rename(&new, dir.join(format!("{agent}.json"))).unwrap();
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_rfc3339_timestamps_with_utc_offsets_and_fractional_seconds() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_ms("2026-12-12T05:32:11+00:00"), Some(1_797_053_531_000));
        assert_eq!(parse_iso_ms("2026-12-12T07:32:11.25+02:00"), Some(1_797_053_531_250));
        assert_eq!(parse_iso_ms("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
        assert_eq!(parse_iso_ms("2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso_ms("not-a-timestamp"), None);
    }

    #[test]
    fn a_sign_in_omarchy_found_lapsed_or_missing_is_signed_out_and_each_failure_names_its_runtime() {
        let s = Scratch::new();
        let tracker = QuotaTracker::new(s.env(), s.0.clone());
        s.write_usage("claude", json!({ "schemaVersion": 1, "usageStatusText": "Sign-in expired", "limits": [] }));
        s.write_usage("codex", json!({ "schemaVersion": 1, "usageStatusText": "Waiting for auth" }));
        s.write_usage("agy", json!({ "schemaVersion": 1, "usageStatusText": "Limits paused", "limits": [] }));
        assert!(tracker.status(RuntimeKind::Claude).signed_out);
        assert!(tracker.status(RuntimeKind::Codex).signed_out);
        // Any other trouble is Omarchy's to report, and the CLI is still tried.
        assert!(!tracker.status(RuntimeKind::Agy).signed_out);

        for runtime in [RuntimeKind::Agy, RuntimeKind::Claude, RuntimeKind::Codex] {
            let message = runtime.signed_out_message();
            assert_eq!(signed_out_runtime(&message), Some(runtime), "{message}");
            assert!(message.contains(&runtime.sign_in_command().unwrap()), "{message}");
            assert!(!looks_like_quota_error(&message), "{message}");
        }
        #[cfg(target_os = "macos")]
        assert_eq!(RuntimeKind::Claude.signed_out_message(), "Claude is not signed in: run `ghost account add claude`.");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(RuntimeKind::Claude.signed_out_message(), "Claude is not signed in: run `omarchy agent account add claude`.");
        assert_eq!(signed_out_runtime("Claude is not signed in: run `ghost account add claude`."), Some(RuntimeKind::Claude));
        assert_eq!(signed_out_runtime("Claude is not signed in: run `omarchy agent account add claude`."), Some(RuntimeKind::Claude));
        assert_eq!(signed_out_runtime("Tailscale is not signed in here"), None);
        assert_eq!(RuntimeKind::Local.sign_in_command(), None);
    }

    #[test]
    fn reads_omarchy_usage_respects_general_windows_and_ignores_expired_resets() {
        let s = Scratch::new();
        let now = parse_iso_ms("2026-12-12T04:00:00Z").unwrap();
        // Model-specific "Fable Weekly" at 100% must NOT mark Claude exhausted when general "Weekly (7-day)" is at 10%.
        s.write_usage(
            "claude",
            json!({
                "schemaVersion": 1,
                "ready": true,
                "tierLabel": "Max 20x",
                "limitsFetchedAt": 1_797_040_000u64,
                "limits": [
                    { "label": "Weekly (7-day)", "percent": 0.1, "resetsAt": "2026-12-19T00:00:00+00:00" },
                    { "label": "Fable Weekly", "title": "Fable Weekly", "percent": 1.0, "resetsAt": "2026-12-19T00:00:00+00:00" }
                ]
            }),
        );
        // An expired 100% session window must be ignored because its reset already passed.
        s.write_usage(
            "agy",
            json!({
                "schemaVersion": 1,
                "ready": true,
                "tierLabel": "Google AI Ultra",
                "limits": [
                    { "label": "Session (5-hour)", "percent": 1.0, "resetsAt": "2026-12-12T03:00:00+00:00" },
                    { "label": "Weekly (7-day)", "percent": 0.42, "resetsAt": "2026-12-17T06:00:00+00:00" }
                ]
            }),
        );
        // Active 100% window marks Codex exhausted.
        s.write_usage(
            "codex",
            json!({
                "schemaVersion": 1,
                "ready": true,
                "tierLabel": "Free",
                "limits": [
                    { "label": "720h window", "percent": 1.0, "resetsAt": "2027-01-10T01:21:52+00:00" }
                ]
            }),
        );

        let tracker = QuotaTracker::new(s.env(), s.0.clone());
        let claude = tracker.status_at(RuntimeKind::Claude, now);
        assert!(!claude.exhausted);
        assert_eq!(claude.remaining_percent, Some(90));
        assert_eq!(claude.tier.as_deref(), Some("Max 20x"));

        let agy = tracker.status_at(RuntimeKind::Agy, now);
        assert!(!agy.exhausted);
        assert_eq!(agy.remaining_percent, Some(58));
        assert_eq!(agy.tier.as_deref(), Some("Google AI Ultra"));

        let codex = tracker.status_at(RuntimeKind::Codex, now);
        assert!(codex.exhausted);
        assert_eq!(codex.remaining_percent, Some(0));
        assert_eq!(codex.resets_at.as_deref(), Some("2027-01-10T01:21:52+00:00"));
    }

    #[test]
    fn live_cooldown_marks_exhausted_until_expiry_or_newer_usage_file() {
        let s = Scratch::new();
        let now = parse_iso_ms("2026-12-12T04:00:00Z").unwrap();
        let now_secs = (now / 1000) as u64;
        s.write_usage(
            "agy",
            json!({
                "schemaVersion": 1,
                "limitsFetchedAt": now_secs - 60,
                "limits": [{ "label": "Session (5-hour)", "percent": 0.5, "resetsAt": "2026-12-12T09:00:00Z" }]
            }),
        );
        let tracker = QuotaTracker::new(s.env(), s.0.clone());
        assert!(!tracker.status_at(RuntimeKind::Agy, now).exhausted);

        tracker.record_exhausted_at(RuntimeKind::Agy, None, now, false);
        let during = tracker.status_at(RuntimeKind::Agy, now + 60_000);
        assert!(during.exhausted);
        assert_eq!(during.remaining_percent, Some(0));

        // Cooldown clears once a newer usage file reports remaining quota, which the tracker sees as new however
        // close the two writes are.
        let path = s.0.join("state/omarchy/agents/usage/agy.json");
        let first = usage_file_stamp(&path);
        s.write_usage(
            "agy",
            json!({
                "schemaVersion": 1,
                "limitsFetchedAt": now_secs + 120,
                "limits": [{ "label": "Session (5-hour)", "percent": 0.2, "resetsAt": "2026-12-12T09:00:00Z" }]
            }),
        );
        assert_ne!(usage_file_stamp(&path), first);
        let recovered = tracker.status_at(RuntimeKind::Agy, now + 120_000);
        assert!(!recovered.exhausted);
        assert_eq!(recovered.remaining_percent, Some(80));

        // Removing the usage file invalidates the cached usage entry.
        std::fs::remove_file(s.0.join("state/omarchy/agents/usage/agy.json")).unwrap();
        assert_eq!(tracker.status_at(RuntimeKind::Agy, now + 120_000).remaining_percent, None);

        // Or once the cooldown window expires naturally.
        tracker.record_exhausted_at(RuntimeKind::Claude, None, now, false);
        assert!(tracker.status_at(RuntimeKind::Claude, now + 60_000).exhausted);
        assert!(!tracker.status_at(RuntimeKind::Claude, now + DEFAULT_COOLDOWN_MS + 1).exhausted);
    }

    #[test]
    fn detects_quota_and_rate_limit_errors_without_false_positives() {
        assert!(looks_like_quota_error("HTTP 429 Too Many Requests"));
        assert!(looks_like_quota_error("You've hit your limit · resets 5pm"));
        assert!(looks_like_quota_error("RESOURCE_EXHAUSTED: quota exceeded"));
        assert!(looks_like_quota_error("Rate limit reached for model"));
        assert!(!looks_like_quota_error("agy is not signed in: run `agy login`."));
        assert!(!looks_like_quota_error("Connected to 127.0.0.1:4290"));
        assert!(!looks_like_quota_error("The conversation no longer fits the model's context."));
    }

    #[test]
    fn parses_per_account_omarchy_usage_and_isolates_per_account_cooldowns() {
        let s = Scratch::new();
        let now = parse_iso_ms("2026-12-28T14:00:00Z").unwrap();
        let now_ms_u64 = now as u64;
        s.write_usage(
            "claude",
            json!({
                "schemaVersion": 1,
                "tierLabel": "Team 5x",
                "limitsFetchedAt": now_ms_u64 - 60_000,
                "limits": [
                    { "label": "Session (5-hour)", "percent": 0.26, "resetsAt": "2026-12-28T17:40:00+00:00" }
                ],
                "accounts": [
                    {
                        "id": "main",
                        "label": "Main",
                        "active": false,
                        "plan": "Pro",
                        "fetchedAt": now_ms_u64 - 60_000,
                        "limits": [{ "label": "Session (5-hour)", "percent": 1.0, "resetsAt": "2026-12-28T16:00:00+00:00" }]
                    },
                    {
                        "id": "summonghost",
                        "label": "SummonGhost",
                        "active": true,
                        "plan": "Team 5x",
                        "fetchedAt": now_ms_u64 - 60_000,
                        "limits": [{ "label": "Session (5-hour)", "percent": 0.26, "resetsAt": "2026-12-28T17:40:00+00:00" }]
                    },
                    {
                        "id": "summonghost-2",
                        "label": "SummonGhost 2",
                        "active": false,
                        "plan": "Team 5x",
                        "fetchedAt": now_ms_u64 - 60_000,
                        "limits": [{ "label": "Session (5-hour)", "percent": 0.0, "resetsAt": "" }]
                    }
                ]
            }),
        );
        let tracker = QuotaTracker::new(s.env(), s.0.clone());
        let main = tracker.account_status_at(RuntimeKind::Claude, "main", now);
        assert!(main.exhausted);
        assert_eq!(main.remaining_percent, Some(0));
        assert_eq!(main.tier.as_deref(), Some("Pro"));

        let sg1 = tracker.account_status_at(RuntimeKind::Claude, "summonghost", now);
        assert!(!sg1.exhausted);
        assert_eq!(sg1.remaining_percent, Some(74));

        let sg2 = tracker.account_status_at(RuntimeKind::Claude, "summonghost-2", now);
        assert!(!sg2.exhausted);
        assert_eq!(sg2.remaining_percent, Some(100));

        // Recording a live cooldown on summonghost must NOT exhaust summonghost-2.
        tracker.record_account_exhausted_at(RuntimeKind::Claude, "summonghost", None, now, false);
        assert!(tracker.account_status_at(RuntimeKind::Claude, "summonghost", now + 30_000).exhausted);
        assert!(!tracker.account_status_at(RuntimeKind::Claude, "summonghost-2", now + 30_000).exhausted);
        assert_eq!(tracker.account_status_at(RuntimeKind::Claude, "summonghost-2", now + 30_000).remaining_percent, Some(100));
    }
}
