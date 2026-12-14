//! A missing config file is not an error; a malformed one is, and so is a key
//! ghostd does not read. Falling back to defaults would silently move the
//! owner's ghost instead of telling them.
use crate::env::{Env, var};
use crate::xdg::{Base, base_dir, expand_home, resolve};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static CONFIG_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The web apps admitted to call this daemon with a tailnet identity (CONTRACTS.md "Daemon HTTP API").
const DEFAULT_REMOTE_APPS: &[&str] = &["https://summonghost.com"];
pub const DEFAULT_PORT: u16 = 7717;

/// Who may reach the daemon through `tailscale serve`: `owner` is the login
/// that owns the ghost (default: the login this node belongs to), the only
/// one admitted, as logins are compared (`normalise_login`); `apps` the web
/// app origins admitted with a tailnet identity (`[]` admits none).
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteConfig {
    pub owner: Option<String>,
    pub apps: Vec<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self { owner: None, apps: DEFAULT_REMOTE_APPS.iter().map(|app| app.to_string()).collect() }
    }
}

/// A ghost on another machine, as this machine's `ghost` command and bar reach
/// it: its Tailscale Serve address (CONTRACTS.md "A ghost on another machine").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhostAddress {
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

impl GhostAddress {
    /// A host name (`https://` on 443), an `https://host[:port]` origin, or loopback `http://127.0.0.1[:port]` / `http://localhost[:port]` (for local stand-in/test harnesses).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        let (tls, authority) = match (text.strip_prefix("https://"), text.strip_prefix("http://")) {
            (Some(authority), _) => (true, authority),
            (_, Some(authority)) => (false, authority),
            _ => (true, text.as_str()),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse::<u16>().ok().filter(|port| *port != 0)?),
            None => (authority, if tls { 443 } else { 80 }),
        };
        if !tls && !matches!(host, "127.0.0.1" | "localhost") {
            return None;
        }
        host_ok(host).then(|| Self { tls, host: host.to_string(), port })
    }

    /// `https://host`, with the port when it is not the scheme's own.
    pub fn origin(&self) -> String {
        let (scheme, default) = if self.tls { ("https", 443) } else { ("http", 80) };
        if self.port == default { format!("{scheme}://{}", self.host) } else { format!("{scheme}://{}:{}", self.host, self.port) }
    }

    /// As the config's `ghost` holds it: the host name alone when that says it all, else the origin.
    pub fn written(&self) -> String {
        if self.tls && self.port == 443 { self.host.clone() } else { self.origin() }
    }

    /// What the machine is called: the first label of its name, or the whole of a numeric address.
    pub fn machine(&self) -> &str {
        if self.host.parse::<std::net::IpAddr>().is_ok() {
            return &self.host;
        }
        self.host.split('.').next().unwrap_or(&self.host)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DaemonConfig {
    pub port: u16,
    /// The ghost home.
    pub home: PathBuf,
    pub remote: RemoteConfig,
    /// The config file read; it need not exist.
    pub config_path: PathBuf,
    /// The conversational model choice (`"local"`, `"local/<recipe>"`, `"llama.cpp/<id>"`, `"agy"`, `"agy/<id>"`,
    /// `"claude"`, `"claude/<id>"`, `"codex"`, `"codex/<id>"`, or `"<agy-id>"`);
    /// None means automatic default walking `model_order` by available quota.
    pub model: Option<String>,
    /// Automatic fallback priority order (`"modelOrder"`: non-empty unique subset of `local|agy|claude|codex`);
    /// None means default `["local", "agy", "claude", "codex"]`.
    pub model_order: Option<Vec<crate::quota::RuntimeKind>>,
    /// The decision model the owner named (`"decisionModel": "<provider>/<model>"`, including `"llama.cpp/<model>"`);
    /// None means local automatic resolution (`llama.cpp` router).
    pub decision_model: Option<String>,
    /// Where the `ghost` command and the bar find the ghost when it is not
    /// this machine's: `$GHOST_AT`, else the file's `ghost`. ghostd reads
    /// neither.
    pub ghost: Option<GhostAddress>,
}

#[derive(Default, Clone, Debug)]
pub struct Overrides {
    pub port: Option<u16>,
    pub home: Option<String>,
    pub config_path: Option<PathBuf>,
}

/// `$XDG_DATA_HOME/ghost`, else `~/.local/share/ghost`.
fn default_ghost_home(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Data, home).join("ghost")
}

fn default_config_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("ghost").join("config.json")
}

/// A tailnet login as it is compared: without the space around it or its case; None when nothing is left.
pub fn normalise_login(login: &str) -> Option<String> {
    Some(login.trim().to_lowercase()).filter(|login| !login.is_empty())
}

/// Refuse, by name, the keys of `object` that ghostd does not read; `within` is the path to it (`remote.`).
fn only_keys(object: &serde_json::Map<String, Value>, known: &[&str], within: &str, path: &str) -> Result<(), String> {
    let unknown: Vec<String> = object.keys().filter(|key| !known.contains(&key.as_str())).map(|key| format!("\"{within}{key}\"")).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let known: Vec<String> = known.iter().map(|key| format!("\"{within}{key}\"")).collect();
    Err(format!("{path}: unknown {}; the keys are {}.", unknown.join(", "), known.join(", ")))
}

/// A host name in lowercase, or a numeric IPv4 address.
fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && !host.contains("..")
        && host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
}

/// An `https://host[:port]` origin exactly as a browser sends it, or None.
fn app_origin(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let authority = text.strip_prefix("https://")?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    // A browser's origin leaves the default port out and writes no leading zero.
    let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|n| n != 0 && n != 443 && n.to_string() == port));
    (host_ok(host) && port_ok).then(|| text.to_string())
}

/// Supported declarative source action names (CONTRACTS.md "For you").
pub const SOURCE_ACTIONS: [&str; 4] = ["archive", "spam", "trash", "block"];
const SOURCE_ACTION_KEYS: [&str; 8] = ["archive", "spam", "trash", "block", "undo_archive", "undo_spam", "undo_trash", "undo_block"];

/// One periodic read-only snapshot source in `config.json` (`sources`, CONTRACTS.md "For you").
#[derive(Clone, Debug, PartialEq)]
pub struct SourceConfig {
    pub command: Vec<String>,
    pub every: Duration,
    /// Optional `events` watcher names that immediately trigger a snapshot refresh of this source.
    pub on: Vec<String>,
    pub app: Option<String>,
    /// Optional `https://` URL template with `{id}` placeholder for sources whose CLI omits browser links.
    pub open_url: Option<String>,
    /// Declarative CLI argv templates (`archive`, `spam`, `trash`, `block`, `undo_*`) using `{id}` / `{from}`.
    pub actions: BTreeMap<String, Vec<String>>,
    /// Confidence thresholds (`0.50..=1.00`) for automatic triage per action name.
    pub auto: BTreeMap<String, f64>,
    /// Shadow mode (default `true`): logs proposed auto-actions without executing until explicitly set `false`.
    pub dry_run: bool,
}

const DEFAULT_SOURCE_EVERY: Duration = Duration::from_secs(5 * 60);
const MIN_SOURCE_EVERY_SECS: u64 = 30;
const MAX_SOURCE_EVERY_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_AUTO_REVIEW_COOLDOWN_SECS: u64 = 4 * 60 * 60;
const MIN_AUTO_REVIEW_AT: usize = 1;
const MAX_AUTO_REVIEW_AT: usize = 100;
const MIN_AUTO_REVIEW_COOLDOWN_HOURS: u64 = 1;
const MAX_AUTO_REVIEW_COOLDOWN_HOURS: u64 = 168;

/// Optional For you thresholds in `config.json` (`forYou`, CONTRACTS.md "For you").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForYouConfig {
    /// Launch a review turn when at least this many filtered For you items wait (`None` = off).
    pub auto_review_at: Option<usize>,
    /// Minimum spacing between automatic threshold reviews (default 4 h).
    pub auto_review_cooldown: Duration,
}

impl Default for ForYouConfig {
    fn default() -> Self {
        Self { auto_review_at: None, auto_review_cooldown: Duration::from_secs(DEFAULT_AUTO_REVIEW_COOLDOWN_SECS) }
    }
}

#[derive(Default)]
struct ConfigFile {
    port: Option<u16>,
    home: Option<String>,
    owner: Option<String>,
    apps: Option<Vec<String>>,
    model: Option<String>,
    model_order: Option<Vec<crate::quota::RuntimeKind>>,
    decision_model: Option<String>,
    ghost: Option<GhostAddress>,
    events: BTreeMap<String, Vec<String>>,
    sources: BTreeMap<String, SourceConfig>,
    for_you: ForYouConfig,
}

fn valid_source_name(source: &str) -> bool {
    !source.is_empty() && source.len() <= 32 && source.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn parse_source_every(raw: &Value, path: &str) -> Result<Duration, String> {
    let wrong = || format!("{path}: \"sources.<name>.every\" must be a duration from 30s to 24h (like \"5m\", \"1h\", or \"90s\").");
    let text = raw.as_str().map(str::trim).filter(|s| s.len() >= 2 && s.is_ascii()).ok_or_else(wrong)?;
    let (digits, unit) = text.split_at(text.len() - 1);
    let count: u64 = digits.parse().ok().filter(|n| *n > 0).ok_or_else(wrong)?;
    let multiplier = match unit {
        "s" => 1u64,
        "m" => 60,
        "h" => 3600,
        _ => return Err(wrong()),
    };
    let secs = count.checked_mul(multiplier).ok_or_else(wrong)?;
    if !(MIN_SOURCE_EVERY_SECS..=MAX_SOURCE_EVERY_SECS).contains(&secs) {
        return Err(wrong());
    }
    Ok(Duration::from_secs(secs))
}

fn parse_sources(raw: &Value, path: &str) -> Result<BTreeMap<String, SourceConfig>, String> {
    let wrong = || {
        format!(
            "{path}: \"sources\" must map a source's name (lowercase letters, digits and hyphens) to {{ \"command\": [...], \"every\"?: \"5m\", \"on\"?: \"...\" | [...], \"app\"?: \"...\", \"openUrl\"?: \"https://...\", \"actions\"?: {{...}}, \"auto\"?: {{...}}, \"dryRun\"?: true }}."
        )
    };
    let entries = raw.as_object().ok_or_else(wrong)?;
    let mut parsed = BTreeMap::new();
    for (name, spec) in entries {
        if !valid_source_name(name) {
            return Err(wrong());
        }
        let obj = spec.as_object().ok_or_else(wrong)?;
        let within = format!("sources.{name}.");
        only_keys(obj, &["command", "every", "on", "app", "openUrl", "actions", "auto", "dryRun"], &within, path)?;
        let command: Vec<String> = obj
            .get("command")
            .and_then(Value::as_array)
            .and_then(|words| words.iter().map(|word| word.as_str().filter(|word| !word.is_empty()).map(str::to_string)).collect())
            .filter(|words: &Vec<String>| !words.is_empty())
            .ok_or_else(wrong)?;
        let every = match obj.get("every") {
            Some(raw_every) => parse_source_every(raw_every, path)?,
            None => DEFAULT_SOURCE_EVERY,
        };
        let on = match obj.get("on") {
            None => Vec::new(),
            Some(Value::String(one)) if valid_source_name(one) => vec![one.clone()],
            Some(Value::Array(list)) => {
                let names: Option<Vec<String>> = list.iter().map(|v| v.as_str().filter(|s| valid_source_name(s)).map(str::to_string)).collect();
                names.filter(|v| !v.is_empty()).ok_or_else(|| {
                    format!("{path}: \"sources.{name}.on\" must be a valid event source name or non-empty list of event source names.")
                })?
            }
            Some(_) => {
                return Err(format!("{path}: \"sources.{name}.on\" must be a valid event source name or non-empty list of event source names."));
            }
        };
        let app = match obj.get("app") {
            Some(raw_app) => {
                let text = raw_app
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 40 && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
                    .ok_or_else(|| format!("{path}: \"sources.{name}.app\" must be an app command name."))?;
                Some(text.to_string())
            }
            None => None,
        };
        let open_url = match obj.get("openUrl") {
            Some(raw_url) => {
                let text = raw_url
                    .as_str()
                    .map(str::trim)
                    .filter(|s| crate::for_you::valid_https_url(s))
                    .ok_or_else(|| format!("{path}: \"sources.{name}.openUrl\" must be an https:// URL template."))?;
                Some(text.to_string())
            }
            None => None,
        };
        let mut actions = BTreeMap::new();
        if let Some(raw_actions) = obj.get("actions") {
            let map = raw_actions.as_object().ok_or_else(|| format!("{path}: \"sources.{name}.actions\" must be a JSON object."))?;
            only_keys(map, &SOURCE_ACTION_KEYS, &format!("sources.{name}.actions."), path)?;
            for (act_name, cmd_val) in map {
                let argv: Vec<String> = cmd_val
                    .as_array()
                    .and_then(|words| words.iter().map(|w| w.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect())
                    .filter(|words: &Vec<String>| !words.is_empty())
                    .ok_or_else(|| format!("{path}: \"sources.{name}.actions.{act_name}\" must be a non-empty list of strings."))?;
                actions.insert(act_name.clone(), argv);
            }
        }
        let mut auto = BTreeMap::new();
        if let Some(raw_auto) = obj.get("auto") {
            let map = raw_auto.as_object().ok_or_else(|| format!("{path}: \"sources.{name}.auto\" must be a JSON object."))?;
            only_keys(map, &SOURCE_ACTIONS, &format!("sources.{name}.auto."), path)?;
            for (act_name, threshold_val) in map {
                let threshold = threshold_val
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.50..=1.0).contains(v))
                    .ok_or_else(|| format!("{path}: \"sources.{name}.auto.{act_name}\" must be a number from 0.50 to 1.00."))?;
                if !actions.contains_key(act_name) {
                    return Err(format!("{path}: \"sources.{name}.auto.{act_name}\" requires \"sources.{name}.actions.{act_name}\"."));
                }
                auto.insert(act_name.clone(), threshold);
            }
        }
        let dry_run = match obj.get("dryRun") {
            Some(raw_dry) => raw_dry.as_bool().ok_or_else(|| format!("{path}: \"sources.{name}.dryRun\" must be a boolean."))?,
            None => true,
        };
        parsed.insert(name.clone(), SourceConfig { command, every, on, app, open_url, actions, auto, dry_run });
    }
    Ok(parsed)
}

/// `events`: `{ <source>: [<command>, <argument>…] }`, each an app's `watch` command (CONTRACTS.md "Inbox"). A
/// source is a short name the ghost is told an item came from.
fn parse_events(raw: &Value, path: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let wrong = || {
        format!(
            "{path}: \"events\" must map a source's name (lowercase letters, digits and hyphens) to its watch command, a list of words like [\"wacli\", \"watch\"]."
        )
    };
    let sources = raw.as_object().ok_or_else(wrong)?;
    let mut events = BTreeMap::new();
    for (source, command) in sources {
        let named = valid_source_name(source);
        let words: Option<Vec<String>> =
            command.as_array().and_then(|words| words.iter().map(|word| word.as_str().filter(|word| !word.is_empty()).map(str::to_string)).collect());
        match words.filter(|words| named && !words.is_empty()) {
            Some(words) => drop(events.insert(source.clone(), words)),
            None => return Err(wrong()),
        }
    }
    Ok(events)
}

fn parse_for_you_config(raw: &Value, path: &str) -> Result<ForYouConfig, String> {
    let obj = raw.as_object().ok_or_else(|| format!("{path}: \"forYou\" must be a JSON object."))?;
    only_keys(obj, &["autoReviewAt", "autoReviewCooldownHours"], "forYou.", path)?;
    let mut cfg = ForYouConfig::default();
    if let Some(at) = obj.get("autoReviewAt") {
        let count = at.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| (MIN_AUTO_REVIEW_AT..=MAX_AUTO_REVIEW_AT).contains(n));
        cfg.auto_review_at =
            Some(count.ok_or_else(|| {
                format!("{path}: \"forYou.autoReviewAt\" must be a whole number from {MIN_AUTO_REVIEW_AT} to {MAX_AUTO_REVIEW_AT}.")
            })?);
    }
    if let Some(hours) = obj.get("autoReviewCooldownHours") {
        let count = hours.as_u64().filter(|n| (MIN_AUTO_REVIEW_COOLDOWN_HOURS..=MAX_AUTO_REVIEW_COOLDOWN_HOURS).contains(n));
        let valid = count.ok_or_else(|| {
            format!(
                "{path}: \"forYou.autoReviewCooldownHours\" must be a whole number from {MIN_AUTO_REVIEW_COOLDOWN_HOURS} to {MAX_AUTO_REVIEW_COOLDOWN_HOURS}."
            )
        })?;
        cfg.auto_review_cooldown = Duration::from_secs(valid * 3600);
    }
    Ok(cfg)
}

fn validate_config(parsed: &Value, shown: &str) -> Result<ConfigFile, String> {
    let file = parsed.as_object().ok_or_else(|| format!("{shown} must contain a JSON object."))?;
    only_keys(file, &["port", "home", "remote", "model", "modelOrder", "decisionModel", "ghost", "events", "sources", "forYou"], "", shown)?;
    let mut config = ConfigFile::default();
    if let Some(port) = file.get("port") {
        let port = port.as_u64().and_then(|port| u16::try_from(port).ok());
        config.port = Some(port.ok_or_else(|| format!("{shown}: \"port\" must be a whole number from 0 to 65535."))?);
    }
    if let Some(dir) = file.get("home") {
        config.home = Some(dir.as_str().ok_or_else(|| format!("{shown}: \"home\" must be a string."))?.to_string());
    }
    if let Some(remote) = file.get("remote") {
        let remote = remote.as_object().ok_or_else(|| format!("{shown}: \"remote\" must be a JSON object."))?;
        only_keys(remote, &["owner", "apps"], "remote.", shown)?;
        if let Some(owner) = remote.get("owner") {
            let owner = owner.as_str().and_then(normalise_login);
            config.owner = Some(owner.ok_or_else(|| format!("{shown}: \"remote.owner\" must be a login."))?);
        }
        if let Some(apps) = remote.get("apps") {
            let origins: Option<Vec<String>> = apps.as_array().and_then(|apps| apps.iter().map(app_origin).collect());
            config.apps =
                Some(origins.ok_or_else(|| format!("{shown}: \"remote.apps\" must be a list of origins like \"https://summonghost.com\"."))?);
        }
    }
    if let Some(model) = file.get("model") {
        config.model = model
            .as_str()
            .and_then(model_choice)
            .ok_or_else(|| format!("{shown}: \"model\" must be \"default\", \"local\", \"agy\", \"claude\", \"codex\", or a valid model id."))?;
    }
    if let Some(order) = file.get("modelOrder") {
        config.model_order = Some(
            parse_model_order_value(order)
                .ok_or_else(|| format!("{shown}: \"modelOrder\" must be a non-empty list of unique runtimes (local, agy, claude, codex)."))?,
        );
    }
    if let Some(model) = file.get("decisionModel") {
        config.decision_model = model
            .as_str()
            .and_then(decision_model_choice)
            .ok_or_else(|| format!("{shown}: \"decisionModel\" must be \"local\" or \"<provider>/<model>\"."))?;
    }
    if let Some(events) = file.get("events") {
        config.events = parse_events(events, shown)?;
    }
    if let Some(sources) = file.get("sources") {
        config.sources = parse_sources(sources, shown)?;
    }
    if let Some(for_you) = file.get("forYou") {
        config.for_you = parse_for_you_config(for_you, shown)?;
    }
    if let Some(ghost) = file.get("ghost") {
        let address = ghost.as_str().and_then(GhostAddress::parse);
        config.ghost = Some(address.ok_or_else(|| {
            format!("{shown}: \"ghost\" must be another machine's address like \"machine.tailnet.ts.net\" or \"https://machine.tailnet.ts.net\".")
        })?);
    }
    Ok(config)
}

fn read_config_file(path: &Path) -> Result<Option<ConfigFile>, String> {
    let shown = path.display().to_string();
    let Some(text) = crate::private_file::read_text(path).map_err(|error| format!("Cannot read {shown}: {error}"))? else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|error| format!("{shown} is not valid JSON: {error}"))?;
    validate_config(&parsed, &shown).map(Some)
}

/// The config file: `$GHOSTD_CONFIG`, else the XDG one.
pub(crate) fn config_path(env: &Env, home: &Path) -> PathBuf {
    var(env, "GHOSTD_CONFIG").map(|path| expand_home(path, home)).unwrap_or_else(|| default_config_path(env, home))
}

/// The file's own `ghost`: what `ghost use` saved, whatever `$GHOST_AT` says for one command.
/// `events` in the config file at `path`: the apps whose `watch` commands fill the ghost's inbox, by the name of
/// each source. None when there is no file. ghostd reads it again whenever the file changes (`inbox::watch`).
pub fn read_events(path: &Path) -> Result<BTreeMap<String, Vec<String>>, String> {
    Ok(read_config_file(path)?.map(|file| file.events).unwrap_or_default())
}

/// `sources` in the config file at `path`: periodic snapshot commands feeding For you (`sources_poll::watch`).
pub fn read_sources(path: &Path) -> Result<BTreeMap<String, SourceConfig>, String> {
    Ok(read_config_file(path)?.map(|file| file.sources).unwrap_or_default())
}

/// `forYou` settings in the config file at `path` (auto-review threshold and cooldown).
pub fn read_for_you_config(path: &Path) -> Result<ForYouConfig, String> {
    Ok(read_config_file(path)?.map(|file| file.for_you).unwrap_or_default())
}

pub fn saved_ghost(env: &Env, home: &Path) -> Result<Option<GhostAddress>, String> {
    Ok(read_config_file(&config_path(env, home))?.and_then(|file| file.ghost))
}

/// Set the file's `ghost` to `address`, or remove it (None: this machine's own ghost).
pub fn save_ghost(env: &Env, home: &Path, address: Option<&GhostAddress>) -> Result<(), String> {
    save_key(env, home, "ghost", address.map(|address| Value::String(address.written())))
}

/// Set the file's `model` to the named choice, or remove it (`default`).
pub fn save_model(env: &Env, home: &Path, named: Option<&str>) -> Result<(), String> {
    save_key(env, home, "model", named.map(|name| Value::String(name.to_string())))
}

/// Set the file's `modelOrder` to the named runtime priority list, or remove it when `None` or matching the default order.
pub fn save_model_order(env: &Env, home: &Path, order: Option<&[crate::quota::RuntimeKind]>) -> Result<(), String> {
    let stored = order
        .filter(|list| *list != crate::quota::DEFAULT_ORDER)
        .map(|list| Value::Array(list.iter().map(|rt| Value::String(rt.as_str().to_string())).collect()));
    save_key(env, home, "modelOrder", stored)
}

/// Parse a non-empty unique list of runtime names (`local`, `agy`, `claude`, `codex`).
pub fn parse_model_order_words<S: AsRef<str>>(words: &[S]) -> Option<Vec<crate::quota::RuntimeKind>> {
    if words.is_empty() || words.len() > crate::quota::DEFAULT_ORDER.len() {
        return None;
    }
    let mut out = Vec::with_capacity(words.len());
    for word in words {
        let rt = crate::quota::RuntimeKind::parse(word.as_ref())?;
        if out.contains(&rt) {
            return None;
        }
        out.push(rt);
    }
    Some(out)
}

/// Parse `modelOrder` from a JSON array of unique runtime names.
pub fn parse_model_order_value(raw: &Value) -> Option<Vec<crate::quota::RuntimeKind>> {
    let items: Option<Vec<&str>> = raw.as_array()?.iter().map(Value::as_str).collect();
    parse_model_order_words(&items?)
}

/// Parse an API `PUT /api/ghost/model-order` `"order"` value:
/// - `"default"` or `null` → `Some(None)` (restore default order)
/// - `["claude", "agy", ...]` → `Some(Some(order))`
pub fn model_order_choice(raw: &Value) -> Option<Option<Vec<crate::quota::RuntimeKind>>> {
    match raw {
        Value::Null => Some(None),
        Value::String(s) if s == "default" => Some(None),
        Value::Array(_) => parse_model_order_value(raw).map(Some),
        _ => None,
    }
}

/// Set the file's `decisionModel` to the named model (`<provider>/<model>`), or remove it for local auto-detection.
pub fn save_decision_model(env: &Env, home: &Path, named: Option<&str>) -> Result<(), String> {
    save_key(env, home, "decisionModel", named.map(|name| Value::String(name.to_string())))
}

/// The owner's conversational model choice:
/// - `"default"` → `Some(None)` (removes `"model"`, preferring local and falling back to `agy`)
/// - `"local"`, `"local/<recipe>"`, `"llama.cpp/<id>"`, `"agy"`, or `"<agy-id>"` → `Some(Some(id))`
/// - Bare `"cloud"` and invalid characters/slashes are refused (`None`).
pub fn model_choice(said: &str) -> Option<Option<String>> {
    match said {
        "default" => Some(None),
        "cloud" => None,
        named => {
            let valid = !named.is_empty()
                && named.len() <= 160
                && !named.starts_with(['-', '/'])
                && !named.ends_with('/')
                && !named.contains("//")
                && named.chars().all(|c| c.is_ascii_alphanumeric() || "._:-/@~".contains(c))
                && named.split('/').all(|seg| !seg.is_empty() && !seg.starts_with('-') && seg != "." && seg != "..");
            valid.then(|| Some(named.to_string()))
        }
    }
}

/// The owner's decision model choice: `local` (`Some(None)`), or `<provider>/<model>` (`Some(Some(named))`).
pub fn decision_model_choice(said: &str) -> Option<Option<String>> {
    match said {
        "local" => Some(None),
        named => {
            let (provider, model) = named.split_once('/')?;
            let plain = |part: &str| {
                !part.is_empty()
                    && !part.starts_with('-')
                    && part.chars().all(|c| c.is_ascii_alphanumeric() || "._:-/@~".contains(c))
                    && part.split('/').all(|seg| !seg.is_empty() && !seg.starts_with('-') && seg != "." && seg != "..")
            };
            (named.len() <= 160 && plain(provider) && !provider.contains('/') && plain(model)).then(|| Some(named.to_string()))
        }
    }
}

/// Mutate the JSON config file under `CONFIG_WRITE_LOCK`, validating before and after,
/// and atomically replacing it (mode 0600) only when `mutate` returns `Ok(true)`.
fn update_config_document(
    env: &Env,
    home: &Path,
    mutate: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<bool, String>,
) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    let _guard = CONFIG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let raw_path = config_path(env, home);
    // A link (a dotfiles checkout) is written through, to the file it names (including dangling links).
    let path = if raw_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        match std::fs::canonicalize(&raw_path) {
            Ok(real) => real,
            Err(_) => match std::fs::read_link(&raw_path) {
                Ok(target) if target.is_absolute() => target,
                Ok(target) => raw_path.parent().map_or(target.clone(), |p| p.join(target)),
                Err(_) => raw_path,
            },
        }
    } else {
        raw_path
    };
    let shown = path.display().to_string();
    let text = crate::private_file::read_text(&path).map_err(|error| format!("Cannot read {shown}: {error}"))?;
    let mut document: Value = match text.as_deref() {
        Some(text) => {
            let parsed: Value = serde_json::from_str(text).map_err(|error| format!("{shown} is not valid JSON: {error}"))?;
            validate_config(&parsed, &shown)?;
            parsed
        }
        None => Value::Object(Default::default()),
    };
    let keys = document.as_object_mut().ok_or_else(|| format!("{shown} must contain a JSON object."))?;
    if !mutate(keys)? {
        return Ok(());
    }
    validate_config(&document, &shown)?;
    let written = |error: std::io::Error| format!("Cannot write {shown}: {error}");
    if let Some(directory) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(directory).map_err(written)?;
    }
    crate::private_file::write_json_atomic(&path, &document).map_err(written)
}

/// Set one top-level key of the file, or remove it (None), keeping every other key.
/// The file and its directory are made when absent, private, and the file is replaced whole, through one rename.
/// A file ghostd would refuse is not rewritten: the error says what is wrong with it.
fn save_key(env: &Env, home: &Path, key: &str, value: Option<Value>) -> Result<(), String> {
    update_config_document(env, home, |keys| match value {
        Some(value) => {
            keys.insert(key.to_string(), value);
            Ok(true)
        }
        // Nothing to take out: the file is left as it is, or absent.
        None => Ok(keys.shift_remove(key).is_some()),
    })
}

/// Merge `events` and `sources` entries into `config.json`, preserving all other keys
/// (and keeping existing per-source customizations unless `overwrite_existing` is true).
/// Returns `(written_events, written_sources)`.
pub fn merge_events_and_sources(
    env: &Env,
    home: &Path,
    events: &BTreeMap<String, Vec<String>>,
    sources: &BTreeMap<String, Value>,
    overwrite_existing: bool,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut added_events = Vec::new();
    let mut added_sources = Vec::new();
    update_config_document(env, home, |keys| {
        let mut changed = false;
        if !events.is_empty() {
            let entry = keys.entry("events".to_string()).or_insert_with(|| Value::Object(Default::default()));
            let map = entry.as_object_mut().ok_or_else(|| "\"events\" must be a JSON object.".to_string())?;
            for (name, argv) in events {
                let val = Value::Array(argv.iter().map(|s| Value::String(s.clone())).collect());
                if (overwrite_existing || !map.contains_key(name)) && map.get(name) != Some(&val) {
                    map.insert(name.clone(), val);
                    added_events.push(name.clone());
                    changed = true;
                }
            }
        }
        if !sources.is_empty() {
            let entry = keys.entry("sources".to_string()).or_insert_with(|| Value::Object(Default::default()));
            let map = entry.as_object_mut().ok_or_else(|| "\"sources\" must be a JSON object.".to_string())?;
            for (name, spec) in sources {
                if (overwrite_existing || !map.contains_key(name)) && map.get(name) != Some(spec) {
                    map.insert(name.clone(), spec.clone());
                    added_sources.push(name.clone());
                    changed = true;
                }
            }
        }
        Ok(changed)
    })?;
    Ok((added_events, added_sources))
}

/// Remove named entries from `events` and `sources` in `config.json`, dropping empty objects.
/// Returns `(removed_events, removed_sources)`.
pub fn remove_events_and_sources(env: &Env, home: &Path, event_names: &[&str], source_names: &[&str]) -> Result<(Vec<String>, Vec<String>), String> {
    let mut removed_events = Vec::new();
    let mut removed_sources = Vec::new();
    update_config_document(env, home, |keys| {
        let mut changed = false;
        if let Some(map) = keys.get_mut("events").and_then(Value::as_object_mut) {
            for &name in event_names {
                if map.shift_remove(name).is_some() {
                    removed_events.push(name.to_string());
                    changed = true;
                }
            }
            if map.is_empty() {
                keys.shift_remove("events");
            }
        }
        if let Some(map) = keys.get_mut("sources").and_then(Value::as_object_mut) {
            for &name in source_names {
                if map.shift_remove(name).is_some() {
                    removed_sources.push(name.to_string());
                    changed = true;
                }
            }
            if map.is_empty() {
                keys.shift_remove("sources");
            }
        }
        Ok(changed)
    })?;
    Ok((removed_events, removed_sources))
}

pub fn load_config(overrides: &Overrides, env: &Env, home: &Path) -> Result<DaemonConfig, String> {
    let config_path = overrides.config_path.clone().unwrap_or_else(|| config_path(env, home));
    let file = read_config_file(&config_path)?.unwrap_or_default();
    let env_port = var(env, "GHOSTD_PORT")
        .map(|raw| raw.parse::<u16>().map_err(|_| format!("Invalid port from GHOSTD_PORT: {}", Value::String(raw.to_string()))))
        .transpose()?;
    let port = overrides.port.or(env_port).or(file.port).unwrap_or(DEFAULT_PORT);
    let raw_home = overrides
        .home
        .clone()
        .or_else(|| var(env, "GHOST_HOME").map(str::to_string))
        .or(file.home)
        .unwrap_or_else(|| default_ghost_home(env, home).to_string_lossy().into_owned());
    // `local` is this machine's own ghost, whatever the file says: an empty variable is not set, so it cannot say so.
    let ghost = match var(env, "GHOST_AT") {
        Some("local") => None,
        Some(raw) => Some(GhostAddress::parse(raw).ok_or_else(|| format!("Invalid address from GHOST_AT: {}", Value::String(raw.to_string())))?),
        None => file.ghost,
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    Ok(DaemonConfig {
        port,
        home: resolve(&cwd, &expand_home(&raw_home, home)),
        remote: RemoteConfig { owner: file.owner, apps: file.apps.unwrap_or_else(|| RemoteConfig::default().apps) },
        config_path,
        model: file.model,
        model_order: file.model_order,
        decision_model: file.decision_model,
        ghost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(config: Option<Value>) -> (PathBuf, Env) {
        let dir = std::env::temp_dir().join(format!("ghost-config-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join(".config/ghost")).unwrap();
        if let Some(config) = config {
            std::fs::write(dir.join(".config/ghost/config.json"), config.to_string()).unwrap();
        }
        (dir, Env::new())
    }

    fn load(dir: &Path, env: &Env) -> Result<DaemonConfig, String> {
        load_config(&Overrides::default(), env, dir)
    }

    #[test]
    fn defaults_without_a_file() {
        let (dir, env) = scratch(None);
        let config = load(&dir, &env).unwrap();
        assert_eq!(config.port, 7717);
        assert_eq!(config.home, dir.join(".local/share/ghost"));
        assert_eq!(config.remote, RemoteConfig::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn rewrite(dir: &Path, config: Value) {
        std::fs::write(dir.join(".config/ghost/config.json"), config.to_string()).unwrap();
    }

    #[test]
    fn a_number_is_a_plain_whole_one() {
        let (dir, env) = scratch(Some(json!({ "port": 8123 })));
        assert_eq!(load(&dir, &env).unwrap().port, 8123);
        // Port 0 is any free port.
        rewrite(&dir, json!({ "port": 0 }));
        assert_eq!(load(&dir, &env).unwrap().port, 0);
        let path = dir.join(".config/ghost/config.json");
        for port in ["70000", "-1", "80.5", "8123.0", "8.123e3", "\"7717\"", "null"] {
            std::fs::write(&path, format!("{{ \"port\": {port} }}")).unwrap();
            assert_eq!(load(&dir, &env).unwrap_err(), format!("{}: \"port\" must be a whole number from 0 to 65535.", path.display()), "{port}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_the_remote_owner_and_apps() {
        // The owner is kept as logins are compared: trimmed, without its case.
        let (dir, env) = scratch(Some(json!({ "remote": { "owner": " Owner@Example.com " } })));
        assert_eq!(
            load(&dir, &env).unwrap().remote,
            RemoteConfig { owner: Some("owner@example.com".into()), apps: vec!["https://summonghost.com".into()] }
        );
        for owner in [json!(" "), json!(7)] {
            rewrite(&dir, json!({ "remote": { "owner": owner } }));
            assert!(load(&dir, &env).unwrap_err().ends_with("\"remote.owner\" must be a login."), "{owner}");
        }
        // `[]` admits none.
        rewrite(&dir, json!({ "remote": { "apps": [] } }));
        assert_eq!(load(&dir, &env).unwrap().remote.apps, Vec::<String>::new());
        rewrite(&dir, json!({ "remote": { "apps": ["https://lab.summonghost.com", "https://app.example:8443"] } }));
        assert_eq!(load(&dir, &env).unwrap().remote.apps, ["https://lab.summonghost.com", "https://app.example:8443"]);
        for apps in [
            json!("https://summonghost.com"),
            json!(["http://summonghost.com"]),
            json!(["https://summonghost.com/"]),
            json!(["summonghost.com"]),
            json!([7]),
            json!(["https://Summonghost.com"]),
            json!(["https://summonghost.com:443"]),
            json!(["https://summonghost.com:0"]),
            json!(["https://summonghost.com:08443"]),
            json!(["https://user@summonghost.com"]),
            json!(["https://"]),
        ] {
            rewrite(&dir, json!({ "remote": { "apps": apps } }));
            assert!(load(&dir, &env).unwrap_err().contains("remote.apps"), "{apps}");
        }
        rewrite(&dir, json!({ "remote": [] }));
        assert!(load(&dir, &env).unwrap_err().contains("\"remote\" must be a JSON object"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_where_the_ghost_is_and_the_environment_overrides_the_file() {
        let (dir, mut env) = scratch(None);
        let ghost = |dir: &Path, env: &Env| load(dir, env).map(|config| config.ghost.map(|ghost| (ghost.origin(), ghost.machine().to_string())));
        let at = |origin: &str, machine: &str| Ok(Some((origin.to_string(), machine.to_string())));
        // Neither set: this machine's own.
        assert_eq!(ghost(&dir, &env), Ok(None));
        // A host name is https on 443; an origin says its scheme, and its port when it is not the scheme's own.
        for (written, origin, machine) in [
            ("beelink.tailnet.ts.net", "https://beelink.tailnet.ts.net", "beelink"),
            (" HTTPS://Beelink.Tailnet.ts.net:443 ", "https://beelink.tailnet.ts.net", "beelink"),
            ("https://beelink.tailnet.ts.net:8443", "https://beelink.tailnet.ts.net:8443", "beelink"),
            ("http://localhost:80", "http://localhost", "localhost"),
            ("http://127.0.0.1:7000", "http://127.0.0.1:7000", "127.0.0.1"),
        ] {
            rewrite(&dir, json!({ "ghost": written }));
            assert_eq!(ghost(&dir, &env), at(origin, machine), "{written}");
        }
        let path = dir.join(".config/ghost/config.json");
        for refused in [
            json!(""),
            json!("https://"),
            json!("http://beelink:80"),
            json!("beelink/"),
            json!("https://beelink/api"),
            json!("user@beelink"),
            json!("beelink:0"),
            json!("beelink:port"),
            json!("ftp://beelink"),
            json!(7),
            json!(null),
        ] {
            rewrite(&dir, json!({ "ghost": refused }));
            assert_eq!(
                load(&dir, &env).unwrap_err(),
                format!(
                    "{}: \"ghost\" must be another machine's address like \"machine.tailnet.ts.net\" or \"https://machine.tailnet.ts.net\".",
                    path.display()
                ),
                "{refused}"
            );
        }
        // GHOST_AT overrides the file for one command; `local` is this machine's own ghost, and empty is not set.
        rewrite(&dir, json!({ "ghost": "beelink.tailnet.ts.net" }));
        env.insert("GHOST_AT".into(), "http://127.0.0.1:7000".into());
        assert_eq!(ghost(&dir, &env), at("http://127.0.0.1:7000", "127.0.0.1"));
        env.insert("GHOST_AT".into(), "local".into());
        assert_eq!(ghost(&dir, &env), Ok(None));
        env.insert("GHOST_AT".into(), " ".into());
        assert_eq!(ghost(&dir, &env), at("https://beelink.tailnet.ts.net", "beelink"));
        env.insert("GHOST_AT".into(), "bee link".into());
        assert_eq!(load(&dir, &env).unwrap_err(), "Invalid address from GHOST_AT: \"bee link\"");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_owners_choice_of_a_model_is_one_key_saved_and_removed_like_any_other() {
        let (dir, env) = scratch(Some(json!({ "port": 7000 })));
        let path = dir.join(".config/ghost/config.json");
        let chosen = |dir: &Path| load(dir, &env).map(|config| config.model);
        assert_eq!(chosen(&dir), Ok(None));
        assert_eq!(save_model(&env, &dir, Some("gemini-4-neon-high")), Ok(()));
        assert_eq!(
            serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap(),
            json!({ "port": 7000, "model": "gemini-4-neon-high" })
        );
        assert_eq!(chosen(&dir), Ok(Some("gemini-4-neon-high".to_string())));
        assert_eq!(save_model(&env, &dir, None), Ok(()));
        assert_eq!(model_choice("claude-opus-5-5-high"), Some(Some("claude-opus-5-5-high".to_string())));
        assert_eq!(model_choice("default"), Some(None));
        assert_eq!(model_choice("local"), Some(Some("local".to_string())));
        assert_eq!(model_choice("local/spark/big"), Some(Some("local/spark/big".to_string())));
        assert_eq!(model_choice("llama.cpp/qwen3-8b"), Some(Some("llama.cpp/qwen3-8b".to_string())));
        assert_eq!(model_choice("agy"), Some(Some("agy".to_string())));
        for refused in ["", "cloud", "/opus", "anthropic/", "local/", "local//a", "--model", "a b", "a/-x; rm"] {
            assert_eq!(model_choice(refused), None, "{refused:?}");
        }
        assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap(), json!({ "port": 7000 }));
        std::fs::write(&path, json!({ "model": "default" }).to_string()).unwrap();
        assert_eq!(chosen(&dir), Ok(None));
        std::fs::write(&path, json!({ "model": "local" }).to_string()).unwrap();
        assert_eq!(chosen(&dir), Ok(Some("local".to_string())));
        for refused in [json!("cloud"), json!(true), json!(null)] {
            std::fs::write(&path, json!({ "model": refused }).to_string()).unwrap();
            assert_eq!(
                chosen(&dir),
                Err(format!("{}: \"model\" must be \"default\", \"local\", \"agy\", \"claude\", \"codex\", or a valid model id.", path.display())),
                "{refused}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_order_is_validated_saved_and_removed() {
        use crate::quota::RuntimeKind;
        let (dir, env) = scratch(None);
        let path = dir.join(".config/ghost/config.json");
        assert_eq!(load(&dir, &env).unwrap().model_order, None);

        save_model_order(&env, &dir, Some(&[RuntimeKind::Claude, RuntimeKind::Agy, RuntimeKind::Codex, RuntimeKind::Local])).unwrap();
        assert_eq!(load(&dir, &env).unwrap().model_order, Some(vec![RuntimeKind::Claude, RuntimeKind::Agy, RuntimeKind::Codex, RuntimeKind::Local]));

        // Saving the default order removes the key cleanly.
        save_model_order(&env, &dir, Some(&crate::quota::DEFAULT_ORDER)).unwrap();
        assert_eq!(load(&dir, &env).unwrap().model_order, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");

        for bad in [json!([]), json!(["agy", "agy"]), json!(["bogus"]), json!("agy")] {
            rewrite(&dir, json!({ "modelOrder": bad }));
            assert!(load(&dir, &env).unwrap_err().contains("\"modelOrder\""), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    // `ghost use` and the bar's offer write one key: every other key, and the file's privacy, survive it.
    #[test]
    fn saving_where_the_ghost_is_keeps_every_other_key_and_the_file_private() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut env) = scratch(None);
        let path = dir.join(".config/ghost/config.json");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let alarm = GhostAddress::parse("alarm.tailnet.ts.net").unwrap();
        // The owner's file, in their order, readable by them alone.
        std::fs::write(&path, "{\"port\": 8123, \"remote\": {\"owner\": \"me@example.com\"},\n \"model\": \"anthropic/claude-opus-5-5\"}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        save_ghost(&env, &dir, Some(&alarm)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"port\": 8123,\n  \"remote\": {\n    \"owner\": \"me@example.com\"\n  },\n  \"model\": \"anthropic/claude-opus-5-5\",\n  \"ghost\": \"alarm.tailnet.ts.net\"\n}\n"
        );
        assert_eq!((mode(&path), saved_ghost(&env, &dir)), (0o600, Ok(Some(alarm.clone()))));
        assert_eq!(std::fs::read_dir(dir.join(".config/ghost")).unwrap().count(), 1, "no temporary file is left");
        // An address that is not a host name on 443 is saved as its origin; a file anyone could read ends private.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_ghost(&env, &dir, Some(&GhostAddress::parse("http://127.0.0.1:7000").unwrap())).unwrap();
        assert_eq!((load(&dir, &env).unwrap().ghost.unwrap().origin().as_str(), mode(&path)), ("http://127.0.0.1:7000", 0o600));
        // Back to this machine's own: the key goes, the rest stays; with no key there is nothing to write.
        save_ghost(&env, &dir, None).unwrap();
        let config = load(&dir, &env).unwrap();
        assert_eq!((config.ghost, config.port, config.remote.owner.as_deref()), (None, 8123, Some("me@example.com")));
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        save_ghost(&env, &dir, None).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);

        // A file ghostd would refuse is never rewritten: what is wrong with it is the error.
        for broken in ["{ not json", "[]", "{\"host\": 1}", "{\"port\": \"7717\"}"] {
            std::fs::write(&path, broken).unwrap();
            for address in [Some(&alarm), None] {
                assert!(save_ghost(&env, &dir, address).unwrap_err().starts_with(&path.display().to_string()), "{broken}");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }

        // No file and no directory: both are made, private. Removing from no file makes none.
        env.insert("XDG_CONFIG_HOME".into(), dir.join("fresh/config").display().to_string());
        let fresh = dir.join("fresh/config/ghost/config.json");
        save_ghost(&env, &dir, None).unwrap();
        assert!(!dir.join("fresh").exists());
        save_ghost(&env, &dir, Some(&alarm)).unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "{\n  \"ghost\": \"alarm.tailnet.ts.net\"\n}\n");
        assert_eq!((mode(&fresh), mode(fresh.parent().unwrap())), (0o600, 0o700));
        // A link is written through: it stays a link, and the file it names is the one replaced.
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&fresh, &link).unwrap();
        env.insert("GHOSTD_CONFIG".into(), link.display().to_string());
        save_ghost(&env, &dir, None).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "{}\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_the_xdg_config_file_and_honours_xdg_config_home() {
        let (dir, mut env) = scratch(Some(json!({ "port": 8123, "home": "~/Spirits" })));
        let config = load(&dir, &env).unwrap();
        assert_eq!((config.port, config.home, config.config_path), (8123, dir.join("Spirits"), dir.join(".config/ghost/config.json")));
        let xdg = dir.join("xdg");
        std::fs::create_dir_all(xdg.join("ghost")).unwrap();
        std::fs::write(xdg.join("ghost/config.json"), json!({ "port": 9001 }).to_string()).unwrap();
        env.insert("XDG_CONFIG_HOME".into(), xdg.display().to_string());
        assert_eq!(default_config_path(&env, &dir), xdg.join("ghost/config.json"));
        let config = load(&dir, &env).unwrap();
        assert_eq!(config.port, 9001);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_environment_overrides_the_file_and_an_empty_variable_is_not_set() {
        let (dir, mut env) = scratch(Some(json!({ "port": 8123, "home": "/from-file" })));
        env.insert("GHOSTD_PORT".into(), " 7000 ".into());
        env.insert("GHOST_HOME".into(), dir.join("FromEnv").display().to_string());
        let config = load(&dir, &env).unwrap();
        assert_eq!((config.port, config.home), (7000, dir.join("FromEnv")));
        // An explicit override beats the environment.
        let flagged = load_config(&Overrides { port: Some(7788), home: Some("/flagged".into()), config_path: None }, &env, &dir).unwrap();
        assert_eq!((flagged.port, flagged.home), (7788, PathBuf::from("/flagged")));
        // Empty variables fall back: the default config path, the file's port and root.
        for name in ["GHOSTD_CONFIG", "GHOSTD_PORT", "GHOST_HOME"] {
            env.insert(name.into(), "  ".into());
        }
        let config = load(&dir, &env).unwrap();
        assert_eq!(config.config_path, dir.join(".config/ghost/config.json"));
        assert_eq!((config.port, config.home), (8123, PathBuf::from("/from-file")));
        // A named config file is the one read.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("c.json"), json!({ "port": 9100 }).to_string()).unwrap();
        env.insert("GHOSTD_CONFIG".into(), elsewhere.join("c.json").display().to_string());
        let config = load(&dir, &env).unwrap();
        assert_eq!(config.port, 9100);
        let flagged = load_config(&Overrides { config_path: Some(dir.join("none.json")), ..Default::default() }, &env, &dir).unwrap();
        assert_eq!((flagged.port, flagged.config_path), (DEFAULT_PORT, dir.join("none.json")));
        // A path from the environment may start at the home directory.
        env.insert("GHOSTD_CONFIG".into(), "~/elsewhere/c.json".into());
        let config = load(&dir, &env).unwrap();
        assert_eq!((config.port, config.config_path), (9100, elsewhere.join("c.json")));
        env.insert("GHOSTD_PORT".into(), "70000".into());
        assert_eq!(load(&dir, &env).unwrap_err(), "Invalid port from GHOSTD_PORT: \"70000\"");
        env.insert("GHOSTD_PORT".into(), "not-a-port".into());
        assert_eq!(load(&dir, &env).unwrap_err(), "Invalid port from GHOSTD_PORT: \"not-a-port\"");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_each_events_source_and_its_watch_command() {
        let (dir, env) =
            scratch(Some(json!({ "events": { "mail": ["cloudmail", "watch"], "whats-app2": ["wacli", "watch", "--account", "Personal"] } })));
        let events = read_events(&load(&dir, &env).unwrap().config_path).unwrap();
        assert_eq!(events.get("mail"), Some(&vec!["cloudmail".to_string(), "watch".to_string()]));
        assert_eq!(events["whats-app2"].len(), 4);
        // None by default: a ghost watches only what its owner named.
        rewrite(&dir, json!({}));
        assert!(read_events(&load(&dir, &env).unwrap().config_path).unwrap().is_empty());
        for wrong in [
            json!(["cloudmail", "watch"]),
            json!({ "Mail": ["cloudmail"] }),
            json!({ "mail": "cloudmail watch" }),
            json!({ "mail": [] }),
            json!({ "mail": ["cloudmail", 3] }),
            json!({ "": ["x"] }),
        ] {
            rewrite(&dir, json!({ "events": wrong }));
            assert!(load(&dir, &env).unwrap_err().contains("\"events\" must map a source's name"), "{wrong}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_a_file_that_is_not_an_object_of_the_keys_it_reads() {
        let (dir, env) = scratch(None);
        let path = dir.join(".config/ghost/config.json");
        let refused = |config: Value| {
            rewrite(&dir, config);
            load(&dir, &env).unwrap_err().strip_prefix(&format!("{}: ", path.display())).expect("the file is named").to_string()
        };
        // A key ghostd does not read is named, with the ones it does, wherever it is.
        assert_eq!(
            refused(json!({ "host": "0.0.0.0", "prot": 1 })),
            "unknown \"host\", \"prot\"; the keys are \"port\", \"home\", \"remote\", \"model\", \"modelOrder\", \"decisionModel\", \"ghost\", \"events\", \"sources\", \"forYou\"."
        );
        assert_eq!(refused(json!({ "remote": { "port": 443 } })), "unknown \"remote.port\"; the keys are \"remote.owner\", \"remote.apps\".");
        assert_eq!(refused(json!({ "home": 7 })), "\"home\" must be a string.");
        rewrite(&dir, json!([]));
        assert_eq!(load(&dir, &env).unwrap_err(), format!("{} must contain a JSON object.", path.display()));
        std::fs::write(&path, "{").unwrap();
        assert!(load(&dir, &env).unwrap_err().starts_with(&format!("{} is not valid JSON: ", path.display())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_and_saves_decision_model_including_tilde_and_local_llama() {
        let (dir, env) = scratch(None);
        assert_eq!(load(&dir, &env).unwrap().decision_model, None);
        for spec in
            ["google/gemini-decision-1", "openrouter/~typesafe/jev-latest", "cloudflare-workers-ai/@cf/cloudflare/clef-flash", "llama.cpp/julia-1"]
        {
            save_decision_model(&env, &dir, Some(spec)).unwrap();
            assert_eq!(load(&dir, &env).unwrap().decision_model.as_deref(), Some(spec));
        }
        save_decision_model(&env, &dir, None).unwrap();
        assert_eq!(load(&dir, &env).unwrap().decision_model, None);
        rewrite(&dir, json!({ "decisionModel": "local" }));
        assert_eq!(load(&dir, &env).unwrap().decision_model, None);
        for bad in [json!("cloud"), json!("bare"), json!(7), json!("-bad/model")] {
            rewrite(&dir, json!({ "decisionModel": bad }));
            assert!(load(&dir, &env).unwrap_err().contains("\"decisionModel\" must be \"local\" or \"<provider>/<model>\"."), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_polled_sources_and_validates_intervals_and_apps() {
        let (dir, env) = scratch(Some(json!({
            "sources": {
                "github": { "command": ["gh", "api", "notifications?participating=true"] },
                "icloud-cal": { "command": ["icloud", "calendar", "list", "--range", "today", "--quiet"], "every": "15m", "app": "icloud" },
                "mail": {
                    "command": ["cloudmail", "inbox", "--unread", "--quiet"],
                    "on": "mail",
                    "openUrl": "https://mail.example.com/threads/{id}",
                    "actions": {
                        "archive": ["cloudmail", "thread", "archive", "{id}"],
                        "undo_archive": ["cloudmail", "thread", "unarchive", "{id}"]
                    },
                    "auto": { "archive": 0.90 }
                },
                "multi": {
                    "command": ["icloud", "mail", "list", "--unread", "--quiet"],
                    "every": "30m",
                    "on": ["icloud-mail", "mail"]
                }
            }
        })));
        let sources = read_sources(&load(&dir, &env).unwrap().config_path).unwrap();
        assert_eq!(sources["github"].every, Duration::from_secs(300));
        assert!(sources["github"].on.is_empty());
        assert_eq!(sources["github"].app, None);
        assert_eq!(sources["github"].open_url, None);
        assert!(sources["github"].dry_run);
        assert_eq!(sources["icloud-cal"].every, Duration::from_secs(900));
        assert_eq!(sources["icloud-cal"].app.as_deref(), Some("icloud"));
        assert_eq!(sources["mail"].on, ["mail"]);
        assert_eq!(sources["mail"].open_url.as_deref(), Some("https://mail.example.com/threads/{id}"));
        assert_eq!(sources["mail"].actions["archive"], ["cloudmail", "thread", "archive", "{id}"]);
        assert_eq!(sources["mail"].auto["archive"], 0.90);
        assert!(sources["mail"].dry_run);
        assert_eq!(sources["multi"].on, ["icloud-mail", "mail"]);

        for wrong in [
            json!([]),
            json!({ "GitHub": { "command": ["gh"] } }),
            json!({ "gh": { "command": [] } }),
            json!({ "gh": { "command": ["gh"], "every": "10s" } }),
            json!({ "gh": { "command": ["gh"], "every": "25h" } }),
            json!({ "gh": { "command": ["gh"], "every": "5d" } }),
            json!({ "gh": { "command": ["gh"], "on": "" } }),
            json!({ "gh": { "command": ["gh"], "on": [] } }),
            json!({ "gh": { "command": ["gh"], "on": ["BadName"] } }),
            json!({ "gh": { "command": ["gh"], "on": 123 } }),
            json!({ "gh": { "command": ["gh"], "app": "-bad" } }),
            json!({ "gh": { "command": ["gh"], "openUrl": "http://insecure.example/{id}" } }),
            json!({ "gh": { "command": ["gh"], "openUrl": "https://bad url/{id}" } }),
            json!({ "gh": { "command": ["gh"], "extra": 1 } }),
            json!({ "gh": { "command": ["gh"], "actions": { "delete": ["rm", "{id}"] } } }),
            json!({ "gh": { "command": ["gh"], "actions": { "archive": [] } } }),
            json!({ "gh": { "command": ["gh"], "auto": { "archive": 0.90 } } }),
            json!({ "gh": { "command": ["gh"], "actions": { "archive": ["x", "{id}"] }, "auto": { "archive": 0.30 } } }),
            json!({ "gh": { "command": ["gh"], "dryRun": "yes" } }),
        ] {
            rewrite(&dir, json!({ "sources": wrong }));
            assert!(load(&dir, &env).is_err(), "{wrong}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merges_and_removes_events_and_sources_preserving_customizations() {
        let (dir, env) = scratch(Some(json!({
            "port": 7000,
            "sources": {
                "github": { "command": ["gh", "api", "custom"], "every": "10m" }
            }
        })));
        let events = BTreeMap::from([("whatsapp".to_string(), vec!["wacli".to_string(), "watch".to_string()])]);
        let sources = BTreeMap::from([
            ("github".to_string(), json!({ "command": ["gh", "api", "notifications?participating=true"], "every": "5m" })),
            ("github-prs".to_string(), json!({ "command": ["gh", "search", "prs"], "every": "15m" })),
        ]);
        let (added_e, added_s) = merge_events_and_sources(&env, &dir, &events, &sources, false).unwrap();
        assert_eq!(added_e, ["whatsapp"]);
        assert_eq!(added_s, ["github-prs"]);
        let path = load(&dir, &env).unwrap().config_path;
        assert_eq!(read_events(&path).unwrap()["whatsapp"], ["wacli", "watch"]);
        assert_eq!(read_sources(&path).unwrap()["github"].command, ["gh", "api", "custom"]);
        assert_eq!(read_sources(&path).unwrap()["github-prs"].command, ["gh", "search", "prs"]);

        // Overwrite replaces existing when requested.
        let (_, over_s) = merge_events_and_sources(&env, &dir, &events, &sources, true).unwrap();
        assert_eq!(over_s, ["github"]);
        assert_eq!(read_sources(&path).unwrap()["github"].command, ["gh", "api", "notifications?participating=true"]);

        // Removal cleans entries and drops empty maps.
        let (rem_e, rem_s) = remove_events_and_sources(&env, &dir, &["whatsapp"], &["github", "github-prs"]).unwrap();
        assert_eq!(rem_e, ["whatsapp"]);
        assert_eq!(rem_s, ["github", "github-prs"]);
        assert!(read_events(&path).unwrap().is_empty());
        assert!(read_sources(&path).unwrap().is_empty());
        assert_eq!(load(&dir, &env).unwrap().port, 7000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_and_validates_for_you_auto_review_config() {
        let (dir, env) = scratch(None);
        let path = load(&dir, &env).unwrap().config_path;
        assert_eq!(read_for_you_config(&path).unwrap(), ForYouConfig::default());

        rewrite(&dir, json!({ "forYou": { "autoReviewAt": 6 } }));
        assert_eq!(
            read_for_you_config(&path).unwrap(),
            ForYouConfig { auto_review_at: Some(6), auto_review_cooldown: Duration::from_secs(DEFAULT_AUTO_REVIEW_COOLDOWN_SECS) }
        );

        rewrite(&dir, json!({ "forYou": { "autoReviewAt": 10, "autoReviewCooldownHours": 8 } }));
        assert_eq!(
            read_for_you_config(&path).unwrap(),
            ForYouConfig { auto_review_at: Some(10), auto_review_cooldown: Duration::from_secs(8 * 3600) }
        );

        for bad in [
            json!([]),
            json!({ "autoReviewAt": 0 }),
            json!({ "autoReviewAt": 101 }),
            json!({ "autoReviewAt": "6" }),
            json!({ "autoReviewCooldownHours": 0 }),
            json!({ "autoReviewCooldownHours": 169 }),
            json!({ "extra": true }),
        ] {
            rewrite(&dir, json!({ "forYou": bad }));
            assert!(load(&dir, &env).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
