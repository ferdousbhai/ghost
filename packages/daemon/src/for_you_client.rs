//! Thin loopback HTTP bridge to a standalone `for-youd` daemon (`https://github.com/ferdousbhai/for-you`).
//!
//! When `for-youd` is running on this machine, `ghostd` uses it to:
//! 1. Wake affected source pollers immediately after mutating CLI tool calls (`POST /api/wake`).
//! 2. Proxy `/api/for-you*` and `/api/inbox` so `summonghost.com` keeps its For you drawer over
//!    Ghost's single Tailscale Serve port.
//!
//! Ghost queries `for-you` via CLI on demand rather than auto-injecting context on every turn.
//! When `for-youd` is not installed or stopped, no turn is blocked, and the caller is told which it is.
use crate::abort::Abort;
use crate::env::{Env, var};
use crate::error::GhostError;
use crate::http::{Address, send_pooled_text};
use crate::token::read_api_token;
use crate::xdg::{Base, base_dir, expand_home};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

const DEFAULT_FOR_YOU_PORT: u16 = 7719;
const PROXY_TIMEOUT: Duration = Duration::from_secs(30);
const WAKE_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct ForYouClient {
    env: Env,
    home: PathBuf,
}

impl ForYouClient {
    pub fn new(env: Env, home: PathBuf) -> Self {
        Self { env, home }
    }

    fn resolve_endpoint(&self) -> Option<(SocketAddr, String)> {
        let token_path = match var(&self.env, "FOR_YOU_API_TOKEN_FILE") {
            Some(path) => expand_home(path, &self.home),
            None => base_dir(&self.env, Base::State, &self.home).join("for-you").join("api-token"),
        };
        let token = read_api_token(&token_path).ok().flatten()?;
        let port = self.resolve_port();
        Some((SocketAddr::from((Ipv4Addr::LOCALHOST, port)), token))
    }

    fn resolve_port(&self) -> u16 {
        if let Some(raw) = var(&self.env, "FOR_YOU_PORT")
            && let Ok(port) = raw.parse::<u16>()
            && port > 0
        {
            return port;
        }
        let cfg_path = match var(&self.env, "FOR_YOU_CONFIG") {
            Some(path) => expand_home(path, &self.home),
            None => base_dir(&self.env, Base::Config, &self.home).join("for-you").join("config.json"),
        };
        if let Ok(Some(text)) = crate::private_file::read_text(&cfg_path)
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
            && let Some(port) = parsed.get("port").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok())
            && port > 0
        {
            return port;
        }
        DEFAULT_FOR_YOU_PORT
    }

    fn call_endpoint(
        addr: SocketAddr,
        token: &str,
        method: &str,
        target: &str,
        body: Option<&[u8]>,
        timeout: Duration,
        abort: Option<&Abort>,
    ) -> Result<(u16, Value), Option<String>> {
        let auth = format!("Bearer {token}");
        let mut headers: Vec<(&str, &str)> = vec![("authorization", auth.as_str())];
        if body.is_some() {
            headers.push(("content-type", "application/json"));
        }
        let (status, _, text) = send_pooled_text(Address::Socket(addr), method, target, &headers, body, Some(timeout), abort, MAX_RESPONSE_BYTES + 1)
            .map_err(|e| Some(e.to_string()))?;
        if text.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(Some("for-youd response exceeded size cap".to_string()));
        }
        let parsed = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) };
        Ok((status, parsed))
    }

    fn call(
        &self,
        method: &str,
        target: &str,
        body: Option<&[u8]>,
        timeout: Duration,
        abort: Option<&Abort>,
    ) -> Result<(u16, Value), Option<String>> {
        let Some((addr, token)) = self.resolve_endpoint() else {
            return Err(None);
        };
        Self::call_endpoint(addr, &token, method, target, body, timeout, abort)
    }

    /// Fire-and-forget notification telling `for-youd` to refresh pollers affected by a mutating CLI call.
    pub fn wake(&self, app: Option<&str>, subcommand: Option<&str>) {
        let Some((addr, token)) = self.resolve_endpoint() else {
            return;
        };
        let app = app.map(str::to_string);
        let sub = subcommand.map(str::to_string);
        std::thread::spawn(move || {
            let payload = serde_json::to_vec(&json!({ "app": app, "subcommand": sub })).unwrap_or_default();
            let _ = Self::call_endpoint(addr, &token, "POST", "/api/wake", Some(&payload), WAKE_TIMEOUT, None);
        });
    }

    /// Fire-and-forget notification when the owner handles a For you item through Ghost ("Ask Ghost").
    /// Notifies `POST /api/for-you/act` (`action: "handle"`) so `for-youd` records `outcome = "handled"`,
    /// falling back to `POST /api/wake` if `for-youd` runs an older action schema.
    pub fn notify_handled(&self, item_id: &str) {
        let id = item_id.trim();
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')) {
            return;
        }
        let Some((addr, token)) = self.resolve_endpoint() else {
            return;
        };
        let id = id.to_string();
        std::thread::spawn(move || {
            let act_payload = serde_json::to_vec(&json!({ "id": id, "action": "handle" })).unwrap_or_default();
            let ok = Self::call_endpoint(addr, &token, "POST", "/api/for-you/act", Some(&act_payload), WAKE_TIMEOUT, None)
                .is_ok_and(|(status, _)| (200..300).contains(&status));
            if !ok {
                let wake_payload = serde_json::to_vec(&json!({ "app": "for-you", "subcommand": "handle", "id": id })).unwrap_or_default();
                let _ = Self::call_endpoint(addr, &token, "POST", "/api/wake", Some(&wake_payload), WAKE_TIMEOUT, None);
            }
        });
    }

    /// Pass through `/api/for-you*` and `/api/inbox` to `for-youd` so remote clients (`summonghost.com`)
    /// keep their For you drawer over Ghost's single Tailscale Serve port.
    pub fn proxy(&self, method: &str, target: &str, body: Option<&[u8]>, abort: &Abort) -> Result<(u16, Value), GhostError> {
        self.call(method, target, body, PROXY_TIMEOUT, Some(abort)).map_err(|error| match error {
            None => GhostError::new("for_you_not_installed", "For you is not installed: https://github.com/ferdousbhai/for-you.", 503),
            Some(_) => GhostError::new("for_you_unavailable", "For you is not running: start `for-youd.service`.", 503),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Server;
    use crate::token::ensure_api_token;
    use std::sync::{Arc, Mutex};

    #[test]
    fn says_when_for_youd_is_absent_and_round_trips_when_running() {
        let dir = std::env::temp_dir().join(format!("ghost-for-you-client-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = Env::new();
        env.insert("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());

        // Not installed: no token file. Every proxy route reports it cleanly.
        let offline = ForYouClient::new(env.clone(), dir.clone());
        for path in ["/api/for-you", "/api/inbox", "/api/for-you/actions"] {
            let err = offline.proxy("GET", path, None, &Abort::new()).unwrap_err();
            assert_eq!((err.status, err.code.as_str()), (503, "for_you_not_installed"));
        }

        // Stand-in for-youd server with bearer auth.
        let token_path = dir.join("state/for-you/api-token");
        let (token, _) = ensure_api_token(&token_path).unwrap();
        let expected_auth = format!("Bearer {token}");
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ref = seen.clone();
        let server = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            assert_eq!(req.header("authorization"), Some(expected_auth.as_str()));
            let _ = req.read_optional_body(64 * 1024).unwrap_or_default();
            seen_ref.lock().unwrap().push(format!("{} {}", req.method, req.path));
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/wake") => res.json(200, &json!({ "ok": true })),
                ("GET", "/api/for-you") => res.json(200, &json!({ "items": [{ "id": "m1", "title": "Hi" }], "recentActions": [] })),
                _ => res.json(404, &json!({ "error": { "code": "not_found", "message": "missing" } })),
            }
        })
        .unwrap();

        env.insert("FOR_YOU_PORT".into(), server.address.port().to_string());
        let online = ForYouClient::new(env, dir.clone());

        let (st2, feed) = online.proxy("GET", "/api/for-you", None, &Abort::new()).unwrap();
        assert_eq!((st2, feed["items"][0]["id"].as_str()), (200, Some("m1")));

        online.wake(Some("cloudmail"), Some("archive"));
        for _ in 0..40 {
            if seen.lock().unwrap().iter().any(|entry| entry == "POST /api/wake") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(seen.lock().unwrap().iter().any(|entry| entry == "POST /api/wake"));

        // Installed and stopped: an outage, not an empty list.
        server.close();
        let err = online.proxy("GET", "/api/for-you", None, &Abort::new()).unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (503, "for_you_unavailable"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
