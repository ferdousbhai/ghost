//! Remote access over Tailscale Serve. Two halves:
//!
//! Who is calling over the tailnet. `tailscale serve` terminates TLS on the
//! tailnet address, proxies to the loopback daemon, and stamps the caller's
//! identity on the request as `Tailscale-User-Login`, stripping any such
//! header a client sent itself. Ghost accepts that header only on a loopback
//! connection AND only while `tailscale serve status --json` confirms Serve is
//! actively proxying HTTPS to this daemon's port, so local processes cannot
//! bypass the mode-0600 bearer token when Serve is off.
//!
//! And what the owner serves. Turning Serve on and off is Tailscale's own
//! command, which the owner or the ghost runs (`tailscale serve --bg
//! --https=443 http://127.0.0.1:<port>`); Ghost writes no Serve entry. It
//! only reads whether one proxies to this daemon over HTTPS, since the app is
//! an https page and cannot call an http address: that is what links the app
//! to this machine and names the machine in an alert's link.
use crate::config::{RemoteConfig, normalise_login};
use crate::env::Env;
use crate::error::GhostError;
use crate::process::{CommandFailure, CommandResult, run_command};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Runs `tailscale` with these arguments; a test hands in a script.
pub type TailscaleRunner = Arc<dyn Fn(&[&str]) -> Result<CommandResult, CommandFailure> + Send + Sync>;

/// The real `tailscale`, bounded at ten seconds a call.
pub fn tailscale_runner(env: Env) -> TailscaleRunner {
    Arc::new(move |args| run_command("tailscale", args, &env, Duration::from_secs(10)))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TailscalePeer {
    pub hostname: String,
    /// As logins are compared; None for a tagged node, which is owned by its tags.
    pub login: Option<String>,
    pub online: bool,
    /// `linux`, `macOS`, `iOS`, `android`, ... as Tailscale names it; empty when it does not say.
    pub os: String,
}

/// `tailscale status --json`, reduced to what Ghost asks of it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TailscaleNode {
    /// `Running`, `NeedsLogin`, `Stopped`, ... as `tailscale status` reports it.
    pub backend_state: String,
    /// The login this node is signed in as, as logins are compared.
    pub login: Option<String>,
    /// The node's MagicDNS name, without the trailing dot.
    pub hostname: Option<String>,
    pub peers: Vec<TailscalePeer>,
}

fn login_of(users: &Value, user_id: &Value) -> Option<String> {
    let key = match user_id {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    normalise_login(users.get(key)?.get("LoginName")?.as_str()?)
}

fn dns_hostname(name: &Value) -> Option<String> {
    let name = name.as_str()?.trim();
    let name = name.strip_suffix('.').unwrap_or(name);
    (!name.is_empty()).then(|| name.to_string())
}

/// Ask Tailscale about this node; an error when it is missing or does not answer.
pub(crate) fn read_tailscale_node(run: &TailscaleRunner) -> Result<TailscaleNode, CommandFailure> {
    let result = run(&["status", "--json"])?;
    if result.code != 0 {
        return Err(CommandFailure::Other(detail(&result)));
    }
    let status: Value = serde_json::from_str(&result.stdout).map_err(|error| CommandFailure::Other(error.to_string()))?;
    let users = &status["User"];
    let peers = status["Peer"]
        .as_object()
        .map(|peers| {
            peers
                .values()
                .filter_map(|peer| {
                    let hostname = dns_hostname(&peer["DNSName"])?;
                    // A tagged node is owned by its tags, whatever user id it reports.
                    let tagged = peer["Tags"].as_array().is_some_and(|tags| !tags.is_empty());
                    Some(TailscalePeer {
                        hostname,
                        login: if tagged { None } else { login_of(users, &peer["UserID"]) },
                        online: peer["Online"] == true,
                        os: peer["OS"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let self_tagged = status["Self"]["Tags"].as_array().is_some_and(|tags| !tags.is_empty());
    Ok(TailscaleNode {
        backend_state: status["BackendState"].as_str().unwrap_or("").to_string(),
        login: if self_tagged { None } else { login_of(users, &status["Self"]["UserID"]) },
        hostname: dns_hostname(&status["Self"]["DNSName"]),
        peers,
    })
}

type SelfLogin = Box<dyn Fn() -> Option<String> + Send + Sync>;
type SelfHost = Box<dyn Fn() -> Option<String> + Send + Sync>;
type ServeActive = Box<dyn Fn() -> bool + Send + Sync>;

fn normalise_tailnet_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() || !trimmed.ends_with(".ts.net") || trimmed.bytes().any(|b| b.is_ascii_whitespace() || matches!(b, b':' | b',')) {
        return None;
    }
    Some(trimmed)
}

const OWNER_CACHE_TTL: Duration = Duration::from_secs(30);
const SERVE_CACHE_TTL: Duration = Duration::from_secs(5);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(5);
const STATUS_CACHE_TTL: Duration = Duration::from_secs(5);

struct Singleflight<T> {
    state: Mutex<SingleflightState<T>>,
    done: Condvar,
}

struct SingleflightState<T> {
    cached: Option<(T, Instant)>,
    in_flight: bool,
}

impl<T: Clone> Singleflight<T> {
    fn new() -> Self {
        Self { state: Mutex::new(SingleflightState { cached: None, in_flight: false }), done: Condvar::new() }
    }

    fn get_or_probe(&self, ttl_for: impl Fn(&T) -> Duration, probe: impl FnOnce() -> T) -> T {
        {
            let mut state = self.state.lock().unwrap();
            loop {
                if let Some((val, at)) = &state.cached
                    && at.elapsed() < ttl_for(val)
                {
                    return val.clone();
                }
                if state.in_flight {
                    state = self.done.wait(state).unwrap();
                    continue;
                }
                state.in_flight = true;
                break;
            }
        }
        struct Reset<'a, T>(&'a Singleflight<T>);
        impl<T> Drop for Reset<'_, T> {
            fn drop(&mut self) {
                let mut state = self.0.state.lock().unwrap();
                state.in_flight = false;
                self.0.done.notify_all();
            }
        }
        let _reset = Reset(self);
        let value = probe();
        let mut state = self.state.lock().unwrap();
        state.cached = Some((value.clone(), Instant::now()));
        value
    }

    #[cfg(test)]
    fn clear(&self) {
        self.state.lock().unwrap().cached = None;
    }
}

pub struct RemoteAccess {
    self_login: SelfLogin,
    self_host: SelfHost,
    serve_active: ServeActive,
    configured_owner: Option<String>,
    /// Singleflight TTL-cached owner login so logout/account changes take effect without restarting ghostd.
    owner: Singleflight<Option<String>>,
    /// Singleflight TTL-cached MagicDNS `.ts.net` hostname for this node (lowercased, no trailing dot).
    host_cache: Singleflight<Option<String>>,
    /// Singleflight TTL-cached Serve-active flag so `Tailscale-User-Login` is refused while Serve is off.
    serve_cache: Singleflight<bool>,
}

#[derive(Clone)]
struct NodeIdentity {
    login: Option<String>,
    hostname: Option<String>,
}

impl RemoteAccess {
    pub fn new(port: u16, config: &RemoteConfig, run: TailscaleRunner) -> Self {
        let node_cache: Arc<Singleflight<Option<NodeIdentity>>> = Arc::new(Singleflight::new());
        let login_cache = node_cache.clone();
        let login_run = run.clone();
        let host_run = run.clone();
        let serve_run = run;
        let target = format!("http://127.0.0.1:{port}");
        let node_ttl = |cached: &Option<NodeIdentity>| {
            if cached.as_ref().is_some_and(|n| n.login.is_some() && n.hostname.is_some()) { OWNER_CACHE_TTL } else { NEGATIVE_CACHE_TTL }
        };
        Self::with_all_probes(
            config,
            Box::new(move || {
                login_cache
                    .get_or_probe(node_ttl, || {
                        read_tailscale_node(&login_run).ok().map(|node| NodeIdentity { login: node.login, hostname: node.hostname })
                    })?
                    .login
            }),
            Box::new(move || {
                node_cache
                    .get_or_probe(node_ttl, || {
                        read_tailscale_node(&host_run).ok().map(|node| NodeIdentity { login: node.login, hostname: node.hostname })
                    })?
                    .hostname
            }),
            Box::new(move || {
                let Ok(result) = serve_run(&["serve", "status", "--json"]) else { return false };
                if result.code != 0 {
                    return false;
                }
                let Ok(parsed) = serde_json::from_str::<Value>(&result.stdout) else { return false };
                served_over_https(&parsed, &target)
            }),
        )
    }

    /// Test seam over `tailscale status` (with Serve treated as active and a default test `.ts.net` host).
    #[cfg(test)]
    pub fn with_self_login(config: &RemoteConfig, self_login: SelfLogin) -> Self {
        Self::with_all_probes(config, self_login, Box::new(|| Some("ghostbox.example.ts.net".to_string())), Box::new(|| true))
    }

    /// Test seam over both `tailscale status` and `tailscale serve status`.
    #[cfg(test)]
    pub fn with_probes(config: &RemoteConfig, self_login: SelfLogin, serve_active: ServeActive) -> Self {
        Self::with_all_probes(config, self_login, Box::new(|| None), serve_active)
    }

    /// Override the node `.ts.net` hostname probe (for tests).
    #[cfg(test)]
    pub fn with_self_host(mut self, self_host: SelfHost) -> Self {
        self.self_host = self_host;
        self.host_cache.clear();
        self
    }

    fn with_all_probes(config: &RemoteConfig, self_login: SelfLogin, self_host: SelfHost, serve_active: ServeActive) -> Self {
        Self {
            self_login,
            self_host,
            serve_active,
            configured_owner: config.owner.clone(),
            owner: Singleflight::new(),
            host_cache: Singleflight::new(),
            serve_cache: Singleflight::new(),
        }
    }

    /// This node's cached MagicDNS `.ts.net` hostname (lowercased, without trailing dot), if known.
    pub fn tailnet_host(&self) -> Option<String> {
        self.host_cache.get_or_probe(
            |cached| if cached.is_some() { OWNER_CACHE_TTL } else { NEGATIVE_CACHE_TTL },
            || (self.self_host)().as_deref().and_then(normalise_tailnet_host),
        )
    }

    /// Whether an incoming HTTP `Host` header matches this node's `.ts.net` hostname (bare or `:443`).
    pub fn matches_tailnet_host(&self, host_header: &str) -> bool {
        let Some(expected) = self.tailnet_host() else { return false };
        let candidate = host_header.trim().to_ascii_lowercase();
        candidate == expected || candidate.strip_suffix(":443") == Some(expected.as_str())
    }

    /// Whether a request is the owner's, calling through Tailscale Serve: it
    /// carries their login, arrived on loopback, and Serve is actively proxying this daemon.
    pub fn identify(&self, login_header: Option<&str>, peer: IpAddr) -> bool {
        let Some(login) = login_header.and_then(normalise_login) else { return false };
        // The addresses a connection to the daemon's own 127.0.0.1 or ::1 arrives from, and no other in 127.0.0.0/8.
        let loopback = match peer {
            IpAddr::V4(address) => address == Ipv4Addr::LOCALHOST,
            IpAddr::V6(address) => address == Ipv6Addr::LOCALHOST || address.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST),
        };
        loopback && self.is_serve_active() && self.owner_login() == Some(login)
    }

    fn is_serve_active(&self) -> bool {
        self.serve_cache.get_or_probe(|_| SERVE_CACHE_TTL, || (self.serve_active)())
    }

    /// The configured owner, else the login this node is signed in as.
    fn owner_login(&self) -> Option<String> {
        if let Some(owner) = &self.configured_owner {
            return Some(owner.clone());
        }
        self.owner.get_or_probe(
            |cached| if cached.is_some() { OWNER_CACHE_TTL } else { NEGATIVE_CACHE_TTL },
            || (self.self_login)().as_deref().and_then(normalise_login),
        )
    }
}

// ── Serve ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteProblem {
    pub code: String,
    pub message: String,
    /// A command the owner can run to clear the problem.
    pub action: Option<String>,
}

impl RemoteProblem {
    fn new(code: &str, message: impl Into<String>, action: Option<&str>) -> Self {
        Self { code: code.to_string(), message: message.into(), action: action.map(str::to_string) }
    }
    fn to_json(&self) -> Value {
        let mut problem = json!({ "code": self.code, "message": self.message });
        if let Some(action) = &self.action {
            problem["action"] = json!(action);
        }
        problem
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteStatus {
    /// `on`, `off`, or `unavailable` while Tailscale is missing, stopped, or logged out.
    pub state: &'static str,
    pub hostname: Option<String>,
    pub owner: Option<String>,
    /// The first of `remote.apps`, and its link adding this machine
    /// (`<origin>/#add=<hostname>`), None while Serve is off.
    pub app: Option<(String, Option<String>)>,
    /// Tailscale's command that turns Serve on for this daemon.
    pub command: String,
    pub problem: Option<RemoteProblem>,
}

impl RemoteStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "hostname": self.hostname,
            "owner": self.owner,
            "app": self.app.as_ref().map(|(origin, url)| json!({ "origin": origin, "url": url })),
            "command": self.command,
            "problem": self.problem.as_ref().map(RemoteProblem::to_json),
        })
    }
}

fn tailscale_missing() -> RemoteProblem {
    RemoteProblem::new("tailscale_missing", "Tailscale is not installed.", Some("omarchy-install-service-tailscale"))
}

pub(crate) fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or("").trim().to_string()
}

/// What a failed `tailscale` said: the first line of stderr, else of stdout, else its exit code.
fn detail(result: &CommandResult) -> String {
    [first_line(&result.stderr), first_line(&result.stdout)]
        .into_iter()
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| format!("tailscale exited with code {}", result.code))
}

fn serve_failed(message: impl Into<String>) -> RemoteProblem {
    RemoteProblem::new("serve_failed", message, None)
}

/// Whether Serve proxies HTTPS on port 443 to `target`, from `tailscale serve
/// status --json`, whose `Web` map is keyed by `host:port`.
fn served_over_https(config: &Value, target: &str) -> bool {
    config["Web"].as_object().into_iter().flatten().any(|(host_port, server)| {
        host_port.ends_with(":443")
            && server["Handlers"].as_object().is_some_and(|handlers| {
                handlers.values().any(|handler| handler["Proxy"].as_str().is_some_and(|proxy| proxy.strip_suffix('/').unwrap_or(proxy) == target))
            })
    })
}

/// What Tailscale Serve exposes of this daemon. `status()` uses a short-TTL singleflight cache
/// (`STATUS_CACHE_TTL`) so bursts of `/api/remote` callers share one `tailscale` probe pair;
/// `machine_url()` caches for a slightly longer TTL for turn-end push alerts.
pub struct RemoteServe {
    target: String,
    run: TailscaleRunner,
    owner: Option<String>,
    app: Option<String>,
    status_cache: Singleflight<RemoteStatus>,
    url_cache: std::sync::Mutex<Option<(std::time::Instant, Option<String>)>>,
}

const MACHINE_URL_TTL: std::time::Duration = std::time::Duration::from_secs(15);

impl RemoteServe {
    pub fn new(port: u16, config: &RemoteConfig, run: TailscaleRunner) -> Self {
        Self {
            target: format!("http://127.0.0.1:{port}"),
            run,
            owner: config.owner.clone(),
            app: config.apps.first().cloned(),
            status_cache: Singleflight::new(),
            url_cache: std::sync::Mutex::new(None),
        }
    }

    /// The configured owner, else the login `node` is signed in as: what RemoteAccess admits.
    fn owner_of(&self, node: &TailscaleNode) -> Option<String> {
        self.owner.clone().or_else(|| node.login.clone())
    }

    /// Tailscale's own command that serves this daemon to the tailnet over HTTPS.
    pub fn command(&self) -> String {
        format!("tailscale serve --bg --https=443 {}", self.target)
    }

    /// The owner's other tailnet machines: nodes signed in as the owner's
    /// login, which excludes this one and tagged nodes. Whether one runs Ghost
    /// is the app's probe to find out.
    pub fn machines(&self) -> Result<Value, GhostError> {
        let node = read_tailscale_node(&self.run).map_err(|error| {
            GhostError::new("tailscale_unavailable", format!("Tailscale did not answer: {}", first_line(&error.to_string())), 503)
        })?;
        let owner = self.owner_of(&node);
        let machines: Vec<Value> = node
            .peers
            .iter()
            .filter(|peer| owner.is_some() && peer.login == owner)
            .map(|peer| json!({ "hostname": peer.hostname, "online": peer.online }))
            .collect();
        Ok(Value::Array(machines))
    }

    fn machine_url_of(status: &RemoteStatus) -> Option<String> {
        let (origin, link) = status.app.as_ref()?;
        link.as_ref()?;
        Some(format!("{origin}/#/{}", status.hostname.as_deref()?))
    }

    /// The app's link to this machine's conversation, `<origin>/#/<hostname>`,
    /// None while there is no app link.
    pub fn machine_url(&self) -> Option<String> {
        {
            let guard = self.url_cache.lock().unwrap();
            if let Some((at, url)) = guard.as_ref()
                && at.elapsed() < MACHINE_URL_TTL
            {
                return url.clone();
            }
        }
        let status = self.status();
        Self::machine_url_of(&status)
    }

    pub fn status(&self) -> RemoteStatus {
        let status = self.status_cache.get_or_probe(|_| STATUS_CACHE_TTL, || self.status_live());
        *self.url_cache.lock().unwrap() = Some((std::time::Instant::now(), Self::machine_url_of(&status)));
        status
    }

    fn status_live(&self) -> RemoteStatus {
        let off = RemoteStatus {
            state: "off",
            hostname: None,
            owner: self.owner.clone(),
            app: self.app.clone().map(|origin| (origin, None)),
            command: self.command(),
            problem: None,
        };
        let unavailable = |status: RemoteStatus, problem: RemoteProblem| RemoteStatus { state: "unavailable", problem: Some(problem), ..status };
        let node = match read_tailscale_node(&self.run) {
            Ok(node) => node,
            Err(CommandFailure::Missing) => return unavailable(off, tailscale_missing()),
            Err(error) => return unavailable(off, RemoteProblem::new("tailscale_stopped", first_line(&error.to_string()), None)),
        };
        let known = RemoteStatus { hostname: node.hostname.clone(), owner: self.owner_of(&node), ..off };
        if node.backend_state == "NeedsLogin" || node.hostname.is_none() {
            return unavailable(known, RemoteProblem::new("not_logged_in", "This machine is not logged in to Tailscale.", Some("tailscale up")));
        }
        if node.backend_state != "Running" {
            return unavailable(known, RemoteProblem::new("tailscale_stopped", "Tailscale is not running.", None));
        }
        let failed = |status: RemoteStatus, message: String| RemoteStatus { problem: Some(serve_failed(message)), ..status };
        let result = match (self.run)(&["serve", "status", "--json"]) {
            Ok(result) => result,
            Err(error) => return failed(known, first_line(&error.to_string())),
        };
        if result.code != 0 {
            return failed(known, detail(&result));
        }
        let https = match serde_json::from_str::<Value>(&result.stdout) {
            Ok(config) => served_over_https(&config, &self.target),
            Err(error) => return failed(known, format!("tailscale serve status returned invalid JSON: {error}")),
        };
        let link = https.then(|| format!("{}/#add={}", self.app.clone().unwrap_or_default(), node.hostname.clone().unwrap_or_default()));
        RemoteStatus { state: if https { "on" } else { "off" }, app: known.app.clone().map(|(origin, _)| (origin, link)), ..known }
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
