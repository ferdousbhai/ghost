//! The daemon's HTTP API: the gate every
//! `/api` request passes, the routes, and the two event streams. A turn runs
//! on its own thread and never waits on the response that started it.
use crate::attachments::MAX_ATTACHMENT_BYTES;
use crate::client_errors::{ClientErrorStore, parse_batch as parse_client_errors};
use crate::conversation_host::{AdmitOutcome, ConversationHost, DuplicateMessage, Emit, TurnAdmission, TurnOptions};
use crate::env::Env;
use crate::error::{GhostError, Result};
use crate::home::{Home, MAX_INSTRUCTIONS_BODY_LENGTH};
use crate::http::{Request, Responder, Server, percent_decode};
use crate::log::Logger;
use crate::remote::{RemoteAccess, RemoteServe};
use crate::running_source::{RunningSource, replaced_since_start};
use crate::token::{api_token_path, ensure_api_token, token_matches};
use serde_json::{Map, Value, json};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const MAX_BODY_BYTES: usize = 1_048_576;
/// How much of a turn may wait unsent for its reader. A reader further behind
/// than this is not reading: its response ends there, and the turn carries on.
const MAX_TURN_BACKLOG_BYTES: usize = 8 * 1_048_576;
const SSE_KEEPALIVE_COMMENT: &str = ": keepalive\n\n";
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const SSE_EVENTS_OPEN: &str = "retry: 2000\n\n";
const SSE_EVENTS_PING: &str = "event: ping\ndata: {\"type\":\"ping\"}\n\n";

/// The bearer token every private `/api` route requires.
pub enum ApiToken {
    /// Read from, and minted into, the XDG state token file: a client that
    /// reads that file is authenticated and a web page that cannot is not.
    File,
    /// Use this token.
    #[cfg(test)]
    Fixed(String),
    /// No authentication at all, for tests whose subject is routing or streaming.
    #[cfg(test)]
    Off,
}

pub struct ServerOptions {
    /// The machine's one ghost.
    pub ghost: Home,
    pub host: ConversationHost,
    /// What runs this daemon, as `GET /api/status` reports it.
    pub running_source: RunningSource,
    pub logger: Logger,
    pub api_token: ApiToken,
    /// Callers reaching the daemon through `tailscale serve`; None admits none.
    pub remote: Option<Arc<RemoteAccess>>,
    /// Web app origins (`remote.apps`) admitted past the Origin check, with a
    /// tailnet identity only, never the bearer token.
    pub remote_apps: Vec<String>,
    /// Reads what Tailscale Serve exposes of this daemon.
    pub remote_serve: Arc<RemoteServe>,
    pub port: u16,
    /// Where the token file is resolved from.
    pub env: Env,
    pub home: std::path::PathBuf,
}

fn encode_sse(event: &Value) -> String {
    format!("data: {event}\n\n")
}

fn encode_invalidation_sse(event: &Value) -> String {
    match event["rev"].as_u64() {
        Some(rev) => format!("id: {rev}\ndata: {event}\n\n"),
        None => format!("data: {event}\n\n"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostKind {
    Loopback,
    Tailnet,
}

fn is_loopback_host(host: &str, bound_port: u16) -> bool {
    let lower = host.to_ascii_lowercase();
    for name in ["127.0.0.1", "localhost", "[::1]"] {
        if lower == format!("{name}:{bound_port}") {
            return true;
        }
        if bound_port == 80 && lower == name {
            return true;
        }
    }
    false
}

fn is_unix_loopback_host(host: &str, bound_port: u16) -> bool {
    if host.is_empty() {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    matches!(lower.as_str(), "localhost" | "127.0.0.1" | "[::1]") || is_loopback_host(&lower, bound_port)
}

fn accepts_json_only(request: &Request) -> bool {
    let Some(accept) = request.header("accept") else { return false };
    let lower = accept.to_ascii_lowercase();
    lower.contains("application/json") && !lower.contains("text/event-stream") && !lower.contains("*/*")
}

struct Shared {
    options: ServerOptions,
    api_token: Option<String>,
    bound_port: Arc<AtomicU16>,
    client_errors: ClientErrorStore,
    events_ping_interval: Duration,
}

enum Reply {
    Json(u16, Value),
    /// A stored attachment, which never changes under its name.
    Image {
        content_type: String,
        body: Vec<u8>,
    },
    /// The handler writes its own response (an event stream).
    Stream(Box<dyn FnOnce(Responder) + Send>),
}

fn answering(host: &ConversationHost) -> Value {
    crate::turn::model_json(host.answering())
}

fn model_order_json(host: &ConversationHost) -> Value {
    Value::Array(host.model_order().into_iter().map(|entry| json!(entry.as_string())).collect())
}

fn runtimes_json(host: &ConversationHost) -> Value {
    Value::Array(host.runtimes().into_iter().map(|rt| rt.to_json()).collect())
}

fn accounts_json(host: &ConversationHost) -> Value {
    Value::Array(host.accounts().into_iter().map(|a| a.to_json()).collect())
}

fn api_presets_json() -> Value {
    Value::Array(
        crate::accounts::API_PRESETS
            .iter()
            .map(|p| {
                json!({
                    "provider": p.provider,
                    "defaultId": p.default_id,
                    "label": p.label,
                    "protocol": p.protocol.as_str(),
                    "baseUrl": p.base_url,
                    "defaultModel": p.default_model,
                    "defaultContext": p.default_context,
                    "defaultEnvVar": p.default_env_var,
                })
            })
            .collect(),
    )
}

fn deciding(host: &ConversationHost) -> Value {
    crate::turn::model_json(host.deciding())
}

fn ok(body: Value) -> Result<Reply> {
    Ok(Reply::Json(200, body))
}

#[derive(Clone, PartialEq)]
enum Route {
    Whoami,
    Machines,
    RemoteGet,
    Status,
    ClientErrors,
    Ghost,
    ModelsGet,
    ModelPut,
    ModelOrderPut,
    DecisionModelPut,
    AccountsGet,
    ApiAccountPost,
    ApiAccountDelete(String),
    SubAccountDelete(String),
    InstructionsGet,
    InstructionsPut,
    LearnGet,
    LearnPost,
    Decide,
    DecideAuditGet,
    DecideAuditDelete,
    Messages,
    Events,
    ForYouImmediate,
    ForYouProxy,
    Conversation,
    ConversationDelete,
    PushPut,
    PushDelete,
    PushTest,
    Read,
    AttachmentSave,
    AttachmentRead(String),
    Transcript,
    SessionsList,
    SessionsDeleteAll,
    SessionDelete(String),
    Stop,
    LaneClose,
    Answer,
    QueueGet,
    QueuePost,
    SteerPost,
}

enum Matched<'a> {
    Found(Route),
    Attachment(&'a str),
    SessionDelete(&'a str),
    ApiAccountDelete(&'a str),
    SubAccountDelete(&'a str),
    NotFound,
    MethodNotAllowed,
}

macro_rules! routes {
    (
        $( [ $($seg:literal),+ $(, :$param:ident)? ] => { $( $method:literal => $result:expr ),+ $(,)? } ),+ $(,)?
    ) => {
        /// The route for this path and method; a path with no route for the method is a 405.
        fn match_route<'a>(segments: &[&'a str], method: &str) -> Matched<'a> {
            match segments {
                $(
                    [ $($seg),+ $(, $param)? ] => match method {
                        $( $method => $result, )+
                        _ => Matched::MethodNotAllowed,
                    },
                )+
                _ => Matched::NotFound,
            }
        }

        #[cfg(test)]
        const ROUTES: &[(&str, &[&str])] = &[
            $(
                (concat!($( "/", $seg ),+ $(, "/:", stringify!($param))?), &[ $( $method ),+ ]),
            )+
        ];
    };
}

routes! {
    ["api", "remote", "whoami"] => { "GET" => Matched::Found(Route::Whoami) },
    ["api", "remote", "machines"] => { "GET" => Matched::Found(Route::Machines) },
    ["api", "remote"] => { "GET" => Matched::Found(Route::RemoteGet) },
    ["api", "status"] => { "GET" => Matched::Found(Route::Status) },
    ["api", "client-errors"] => { "POST" => Matched::Found(Route::ClientErrors) },
    ["api", "push", "subscription"] => { "PUT" => Matched::Found(Route::PushPut), "DELETE" => Matched::Found(Route::PushDelete) },
    ["api", "push", "test"] => { "POST" => Matched::Found(Route::PushTest) },
    ["api", "ghost"] => { "GET" => Matched::Found(Route::Ghost) },
    ["api", "ghost", "models"] => { "GET" => Matched::Found(Route::ModelsGet) },
    ["api", "ghost", "model"] => { "PUT" => Matched::Found(Route::ModelPut) },
    ["api", "ghost", "model-order"] => { "PUT" => Matched::Found(Route::ModelOrderPut) },
    ["api", "ghost", "decision-model"] => { "PUT" => Matched::Found(Route::DecisionModelPut) },
    ["api", "accounts"] => { "GET" => Matched::Found(Route::AccountsGet) },
    ["api", "accounts", "api"] => { "POST" => Matched::Found(Route::ApiAccountPost) },
    ["api", "accounts", "api", :id] => { "DELETE" => Matched::ApiAccountDelete(id) },
    ["api", "accounts", "sub", :target] => { "DELETE" => Matched::SubAccountDelete(target) },
    ["api", "instructions"] => { "GET" => Matched::Found(Route::InstructionsGet), "PUT" => Matched::Found(Route::InstructionsPut) },
    ["api", "learn"] => { "GET" => Matched::Found(Route::LearnGet), "POST" => Matched::Found(Route::LearnPost) },
    ["api", "decide"] => { "POST" => Matched::Found(Route::Decide) },
    ["api", "decide", "audit"] => { "GET" => Matched::Found(Route::DecideAuditGet), "DELETE" => Matched::Found(Route::DecideAuditDelete) },
    ["api", "messages"] => { "POST" => Matched::Found(Route::Messages) },
    ["api", "events"] => { "GET" => Matched::Found(Route::Events) },
    ["api", "inbox"] => { "GET" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you"] => { "GET" => Matched::Found(Route::ForYouProxy), "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "refresh"] => { "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "done"] => { "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "act"] => { "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "undo"] => { "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "actions"] => { "GET" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "dismiss"] => { "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "snooze"] => { "POST" => Matched::Found(Route::ForYouProxy) },
    ["api", "for-you", "immediate"] => { "POST" => Matched::Found(Route::ForYouImmediate) },
    ["api", "conversation"] => { "GET" => Matched::Found(Route::Conversation), "DELETE" => Matched::Found(Route::ConversationDelete) },
    ["api", "conversation", "read"] => { "PUT" => Matched::Found(Route::Read) },
    ["api", "conversation", "attachments"] => { "POST" => Matched::Found(Route::AttachmentSave) },
    ["api", "conversation", "attachments", :file] => { "GET" => Matched::Attachment(file) },
    ["api", "conversation", "transcript"] => { "GET" => Matched::Found(Route::Transcript) },
    ["api", "conversation", "sessions"] => { "GET" => Matched::Found(Route::SessionsList), "DELETE" => Matched::Found(Route::SessionsDeleteAll) },
    ["api", "conversation", "sessions", :id] => { "DELETE" => Matched::SessionDelete(id) },
    ["api", "conversation", "stop"] => { "POST" => Matched::Found(Route::Stop) },
    ["api", "conversation", "lanes", "close"] => { "POST" => Matched::Found(Route::LaneClose) },
    ["api", "conversation", "answer"] => { "POST" => Matched::Found(Route::Answer) },
    ["api", "conversation", "queue"] => { "GET" => Matched::Found(Route::QueueGet), "POST" => Matched::Found(Route::QueuePost) },
    ["api", "conversation", "steer"] => { "POST" => Matched::Found(Route::SteerPost) },
}

fn bearer_token(header: Option<&str>) -> &str {
    let Some(header) = header else { return "" };
    let rest = header.trim_start_matches(' ');
    let Some(scheme) = rest.get(..6) else { return "" };
    if !scheme.eq_ignore_ascii_case("bearer") || !rest[6..].starts_with(' ') {
        return "";
    }
    let token = rest[6..].trim_matches(' ');
    if token.is_empty() || token.contains(char::is_whitespace) { "" } else { token }
}

/// A Content-Type header's media type, lowercased and without parameters.
fn media_type(header: Option<&str>) -> String {
    header.and_then(|header| header.split(';').next()).unwrap_or("").trim().to_ascii_lowercase()
}

/// `application/json`, or `image/*` for an attachment, parameters allowed
/// (`; charset=utf-8`). The point is to exclude the three types a form can post
/// without a preflight — `text/plain`, `application/x-www-form-urlencoded`,
/// `multipart/form-data` — so a mutating route cannot be reached by a simple
/// cross-site request.
fn is_preflighted_content_type(request: &Request) -> bool {
    let kind = media_type(request.header("content-type"));
    if kind == "application/json" {
        return true;
    }
    request.path == "/api/conversation/attachments" && kind.starts_with("image/")
}

/// A query parameter as a count; None when absent.
fn count_param(request: &Request, key: &str) -> Result<Option<usize>> {
    let Some(raw) = request.query(key) else { return Ok(None) };
    raw.trim().parse().map(Some).map_err(|_| GhostError::invalid(format!("\"{key}\" must be a whole number, zero or more.")))
}

fn string_field<'a>(body: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    body.get(key).and_then(Value::as_str).ok_or_else(|| GhostError::invalid(format!("\"{key}\" must be a string.")))
}

fn optional_lane_field(body: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if crate::lanes::is_valid_lane_id(trimmed) {
                Ok(Some(trimmed.to_string()))
            } else {
                Err(GhostError::invalid(format!("\"{key}\" must be a valid lane identifier.")))
            }
        }
        Some(_) => Err(GhostError::invalid(format!("\"{key}\" must be a string."))),
    }
}

fn optional_request_id_field(body: &Map<String, Value>) -> Result<Option<String>> {
    match body.get("requestId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
                Ok(Some(s.clone()))
            } else {
                Err(GhostError::invalid("\"requestId\" must be 1 to 64 printable ASCII characters."))
            }
        }
        Some(_) => Err(GhostError::invalid("\"requestId\" must be a string.")),
    }
}

struct Context {
    request: Request,
}

impl Context {
    fn json_body_limited(&mut self, max_bytes: usize) -> Result<Value> {
        let bytes = self.request.read_body(max_bytes)?;
        serde_json::from_slice(&bytes).map_err(|_| GhostError::invalid("Request body must be JSON."))
    }

    fn optional_body(&mut self) -> Result<Map<String, Value>> {
        let bytes = self.request.read_optional_body(MAX_BODY_BYTES)?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Map::new());
        }
        match serde_json::from_slice(&bytes) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(GhostError::invalid("Request body must be a JSON object.")),
            Err(_) => Err(GhostError::invalid("Request body must be JSON.")),
        }
    }

    /// The request's JSON object body, read within the size bound.
    fn body(&mut self) -> Result<Map<String, Value>> {
        self.body_limited(MAX_BODY_BYTES)
    }

    fn body_limited(&mut self, max_bytes: usize) -> Result<Map<String, Value>> {
        match self.json_body_limited(max_bytes)? {
            Value::Object(body) => Ok(body),
            _ => Err(GhostError::invalid("Request body must be a JSON object.")),
        }
    }
}

impl Shared {
    fn host(&self) -> &ConversationHost {
        &self.options.host
    }

    fn bound_port(&self) -> u16 {
        self.bound_port.load(Ordering::Acquire)
    }

    /// Strict `Host` allowlist (DNS-rebinding defense):
    /// - Rejects duplicate `Host` headers everywhere.
    /// - On TCP (`peer.is_some()`): requires exactly one `Host` matching loopback (`127.0.0.1:<port>`,
    ///   `localhost:<port>`, `[::1]:<port>`, or bare when port == 80) OR this node's `.ts.net[:443]` hostname.
    /// - On Unix socket (`peer.is_none()`): permits empty/loopback host only (never tailnet).
    fn classify_host(&self, request: &Request) -> Result<HostKind> {
        let count = request.header_count("host");
        if count > 1 {
            return Err(GhostError::new("invalid_host", "Duplicate Host header is not allowed.", 403));
        }
        let port = self.bound_port();
        if request.peer.is_none() {
            let raw = request.header("host").unwrap_or("");
            if raw.contains(',') || raw.bytes().any(|b| b.is_ascii_whitespace()) || !is_unix_loopback_host(raw, port) {
                return Err(GhostError::new("invalid_host", "Request Host header is not allowed.", 403));
            }
            return Ok(HostKind::Loopback);
        }
        if count == 0 {
            return Err(GhostError::new("invalid_host", "Request Host header is required.", 403));
        }
        let raw = request.header("host").unwrap_or("");
        if raw.is_empty() || raw.contains(',') || raw.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(GhostError::new("invalid_host", "Request Host header is invalid.", 403));
        }
        if is_loopback_host(raw, port) {
            return Ok(HostKind::Loopback);
        }
        if self.options.remote.as_ref().is_some_and(|remote| remote.matches_tailnet_host(raw)) {
            return Ok(HostKind::Tailnet);
        }
        Err(GhostError::new("invalid_host", "Request Host header is not allowed.", 403))
    }

    /// The gate every `/api` request passes before it is routed: strict `Host` validation,
    /// Fetch-Metadata & Origin checks, and the owner by bearer token or their own tailnet
    /// login (admitted ONLY when `Host` matches this node's `.ts.net` hostname). Paths
    /// outside `/api` pass, to be 404s.
    fn authenticate(&self, request: &Request, responder: &mut Responder) -> Result<()> {
        let Some(api_token) = &self.api_token else { return Ok(()) };
        let host_kind = self.classify_host(request)?;
        if request.segments().first() != Some(&"api") {
            return Ok(());
        }
        // A local UI sends no Origin; an app in `remote.apps` is admitted by
        // tailnet identity alone; anything else (including cross-site and same-site
        // Fetch-Metadata requests or frame embeddings) is refused.
        let origin = request.header("origin");
        let app = origin.is_some_and(|origin| self.options.remote_apps.iter().any(|allowed| allowed == origin));
        if origin.is_some() && !app {
            return Err(GhostError::new("forbidden_origin", "That origin may not call this daemon.", 403));
        }
        let fetch_site = request.header("sec-fetch-site");
        if !app
            && let Some(site) = fetch_site
            && !site.eq_ignore_ascii_case("same-origin")
            && !site.eq_ignore_ascii_case("none")
        {
            return Err(GhostError::new("forbidden_origin", "Cross-site requests may not call this daemon.", 403));
        }
        let is_frame_dest = request.header("sec-fetch-dest").is_some_and(|dest| {
            dest.eq_ignore_ascii_case("iframe")
                || dest.eq_ignore_ascii_case("frame")
                || dest.eq_ignore_ascii_case("object")
                || dest.eq_ignore_ascii_case("embed")
                || dest.eq_ignore_ascii_case("fencedframe")
        });
        if is_frame_dest && !fetch_site.is_some_and(|site| site.eq_ignore_ascii_case("none")) {
            return Err(GhostError::new("forbidden_origin", "Embedded frame requests may not call this daemon.", 403));
        }
        if app && request.header("authorization").is_some() {
            return Err(GhostError::new("app_token_refused", "A web app is admitted by its Tailscale identity, never the bearer token.", 403));
        }
        let presented = bearer_token(request.header("authorization"));
        let token_ok = !presented.is_empty() && token_matches(api_token, presented);
        let owner_by_tailnet = || {
            host_kind == HostKind::Tailnet
                && request.peer.is_some_and(|peer| {
                    self.options.remote.as_ref().is_some_and(|remote| remote.identify(request.header("tailscale-user-login"), peer.ip()))
                })
        };
        if !token_ok && !owner_by_tailnet() {
            responder.set_header("www-authenticate", "Bearer");
            return Err(GhostError::new("unauthorized", "This API needs the machine-local bearer token. Run `ghostd api-token`.", 401));
        }
        if matches!(request.method.as_str(), "POST" | "PUT") && !is_preflighted_content_type(request) {
            return Err(GhostError::new("unsupported_media_type", "Mutating requests must be application/json, or an image for an attachment.", 415));
        }
        Ok(())
    }

    /// The daemon serves no web page. Only a `remote.apps` origin is answered,
    /// so a page on any other origin cannot read a ghost's conversation
    /// through the owner's own browser. An app is identified by Tailscale,
    /// never by the token, so it is not offered `authorization`. Chrome's
    /// private-network preflight is answered for it: a public origin calling
    /// a tailnet address.
    fn apply_cors(&self, request: &Request, responder: &mut Responder) {
        let Some(origin) = request.header("origin").filter(|origin| self.options.remote_apps.iter().any(|allowed| allowed == origin)) else {
            responder.set_header("cross-origin-resource-policy", "same-origin");
            return;
        };
        responder.set_header("access-control-allow-origin", origin);
        responder.set_header("vary", "origin");
        responder.set_header("access-control-allow-methods", "GET, POST, PUT, DELETE, OPTIONS");
        responder.set_header("access-control-allow-headers", "content-type");
        responder.set_header("access-control-max-age", "600");
        if request.header("access-control-request-private-network") == Some("true") {
            responder.set_header("access-control-allow-private-network", "true");
        }
    }

    /// Run an admitted turn on its own thread and return what streams it to
    /// the response. The turn never waits on its reader: each event is queued
    /// in memory, and a reader whose queue passes `MAX_TURN_BACKLOG_BYTES`, or
    /// whose socket refuses a write (gone, or not reading for the socket's
    /// timeout), is dropped. The turn runs on to its end and its log either
    /// way: `POST …/stop` is the only stop. The response ends when the turn
    /// has given the conversation back, after its terminal event.
    fn start_turn(admission: TurnAdmission) -> impl FnOnce(Responder) + Send {
        let (queue, frames) = mpsc::channel::<String>();
        // Bytes queued and not yet taken for writing, and whether anyone still reads.
        let (backlog, reading) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(true)));
        let (queued, read) = (backlog.clone(), reading.clone());
        let emit: Emit = Arc::new(move |event| {
            if !read.load(Ordering::Relaxed) {
                return;
            }
            let frame = encode_sse(&event);
            if queued.fetch_add(frame.len(), Ordering::Relaxed) + frame.len() > MAX_TURN_BACKLOG_BYTES {
                read.store(false, Ordering::Relaxed);
            } else {
                let _ = queue.send(frame);
            }
        });
        // The queue closes when the turn drops `emit`, as it returns.
        std::thread::spawn(move || admission.run(emit));
        move |responder| {
            let Ok(mut stream) = responder.event_stream() else { return reading.store(false, Ordering::Relaxed) };
            let mut frame = SSE_KEEPALIVE_COMMENT.to_string();
            while reading.load(Ordering::Relaxed) && stream.write(&frame).is_ok() {
                // A turn can idle behind a slow model; a comment keeps the
                // connection warm and costs a client nothing.
                frame = match frames.recv_timeout(SSE_KEEPALIVE_INTERVAL) {
                    Ok(frame) => {
                        backlog.fetch_sub(frame.len(), Ordering::Relaxed);
                        frame
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => SSE_KEEPALIVE_COMMENT.to_string(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                };
            }
            reading.store(false, Ordering::Relaxed);
        }
    }

    /// Passive coalesced invalidations of the conversation. This subscription never opens a
    /// turn; slow viewers always receive the latest invalidation rather than dropping events,
    /// and a named `event: ping` keepalive every 15 s lets browser `EventSource` watchdogs
    /// verify liveness without triggering `onmessage`.
    fn conversation_events(&self, responder: Responder) {
        let Ok(mut stream) = responder.event_stream() else { return };
        let subscription = self.host().subscribe_coalesced();
        if stream.write(SSE_EVENTS_OPEN).is_err() {
            return;
        }
        loop {
            let frame = match subscription.recv_timeout(self.events_ping_interval) {
                Ok(Some(event)) => encode_invalidation_sse(&event),
                Ok(None) => SSE_EVENTS_PING.to_string(),
                Err(()) => break,
            };
            if stream.write(&frame).is_err() {
                break;
            }
        }
    }

    fn handle(self: &Arc<Self>, route: Route, mut context: Context, responder: &Responder) -> Result<Reply> {
        let options = &self.options;
        let host = self.host();
        // What a request's own work stops with: its caller going away.
        let caller_gone = |responder: &Responder| responder.peer_gone().unwrap_or_default();
        match route {
            // Anyone admitted is the owner: through the token on this machine, or their own Tailscale login.
            Route::Whoami => ok(json!({ "role": "owner" })),
            Route::Machines => ok(json!({ "machines": options.remote_serve.machines()? })),
            Route::RemoteGet => ok(options.remote_serve.status().to_json()),
            Route::Status => {
                let running = &options.running_source;
                ok(json!({
                    "version": running.version,
                    "source": { "commit": running.commit, "root": running.root.as_ref().map(|root| root.to_string_lossy()) },
                    "startedAt": crate::clock::iso(running.started_at),
                    "restartNeeded": replaced_since_start(running),
                    "clientErrors": self.client_errors.snapshot_json(),
                }))
            }
            Route::ClientErrors => {
                let body = context.body()?;
                let batch = parse_client_errors(&body)?;
                let accepted = self.client_errors.record(batch, &options.logger);
                ok(json!({ "accepted": accepted }))
            }
            Route::Ghost => {
                // The ghost's notes are the owner's to read, edit and delete: where they are.
                let notes = options.host.notes_path();
                let identity = options.host.identity();
                let snap = options.host.runtime_snapshot();
                let model_order: Vec<Value> = snap.model_order.iter().map(|entry| json!(entry.as_string())).collect();
                let runtimes: Vec<Value> = snap.runtimes.iter().map(|rt| rt.to_json()).collect();
                let accounts: Vec<Value> = snap.accounts.iter().map(|a| a.to_json()).collect();
                ok(json!({
                    "owner": identity.owner,
                    "machine": identity.machine,
                    "model": crate::turn::model_json(snap.model.clone()),
                    "modelOrder": model_order,
                    "runtimes": runtimes,
                    "accounts": accounts,
                    "localSetup": crate::setup::fast_local_hint().map(|hint| hint.to_json()),
                    "decisionModel": crate::turn::model_json(snap.deciding.clone()),
                    "notes": { "path": notes.to_string_lossy() },
                    "usage": options.host.spent(),
                }))
            }
            Route::ModelsGet => {
                let search: Vec<String> = context.request.query("q").map(|q| q.split_whitespace().map(str::to_string).collect()).unwrap_or_default();
                let listed = crate::answerer::list_all_models(&options.env, &options.home, &search).unwrap_or_default();
                let models: Vec<Value> = listed
                    .into_iter()
                    .map(|m| {
                        let mut obj = Map::new();
                        obj.insert("id".to_string(), json!(m.id));
                        obj.insert("name".to_string(), json!(m.name));
                        obj.insert("where".to_string(), json!(if m.cloud { "cloud" } else { "local" }));
                        obj.insert("runtime".to_string(), json!(m.runtime));
                        obj.insert("auth".to_string(), json!(m.auth));
                        if let Some(ctx) = m.context {
                            obj.insert("context".to_string(), json!(ctx));
                        }
                        Value::Object(obj)
                    })
                    .collect();
                ok(json!({ "models": models }))
            }
            Route::AccountsGet => {
                options.host.refresh_accounts();
                ok(json!({
                    "accounts": accounts_json(&options.host),
                    "presets": api_presets_json(),
                }))
            }
            Route::ApiAccountPost => {
                let body = context.body()?;
                let provider = string_field(&body, "provider")?.trim().to_string();
                if provider.is_empty() {
                    return Err(GhostError::invalid("\"provider\" must be a non-empty string."));
                }
                let opt_str = |key: &str| -> Result<Option<String>> {
                    match body.get(key) {
                        None | Some(Value::Null) => Ok(None),
                        Some(Value::String(s)) => Ok(Some(s.trim().to_string()).filter(|v| !v.is_empty())),
                        Some(_) => Err(GhostError::invalid(format!("\"{key}\" must be a string."))),
                    }
                };
                let id = opt_str("id")?;
                let label = opt_str("label")?.unwrap_or_default();
                let protocol = match opt_str("protocol")? {
                    Some(raw) => Some(
                        crate::accounts::ApiProtocol::parse(&raw)
                            .ok_or_else(|| GhostError::invalid("\"protocol\" must be \"openai\" or \"anthropic\"."))?,
                    ),
                    None => None,
                };
                let base_url = opt_str("baseUrl")?;
                let default_model = opt_str("defaultModel")?;
                let env_var = opt_str("envVar")?;
                let api_key = opt_str("apiKey")?;
                let context_window = match body.get("context") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(n)) => n.as_u64().filter(|v| *v >= 1_024),
                    Some(_) => return Err(GhostError::invalid("\"context\" must be a positive integer.")),
                };
                let verify = body.get("verify").and_then(Value::as_bool).unwrap_or(false);
                if verify {
                    let preset = crate::accounts::api_preset(&provider);
                    let probe_proto = protocol.or_else(|| preset.map(|p| p.protocol)).unwrap_or(crate::accounts::ApiProtocol::OpenAi);
                    let probe_url = base_url
                        .clone()
                        .or_else(|| preset.map(|p| p.base_url.to_string()).filter(|s| !s.is_empty()))
                        .ok_or_else(|| GhostError::invalid("Custom API providers require \"baseUrl\"."))?;
                    let probe_id = id.clone().unwrap_or_else(|| crate::accounts::slugify_account_id(&provider));
                    let probe_acct = crate::accounts::ApiAccount {
                        id: probe_id,
                        label: if label.is_empty() { provider.clone() } else { label.clone() },
                        provider: provider.clone(),
                        protocol: probe_proto,
                        base_url: probe_url,
                        default_model: default_model.clone(),
                        context: context_window,
                        env_var: env_var.clone(),
                    };
                    let probe_key = api_key
                        .clone()
                        .or_else(|| crate::accounts::resolve_api_key(&options.env, &options.home, &probe_acct))
                        .ok_or_else(|| GhostError::invalid("Provide \"apiKey\" or \"envVar\"."))?;
                    crate::api_turn::fetch_account_models(&probe_acct, &probe_key).map_err(|err| GhostError::new("api_key_rejected", err, 400))?;
                }
                let saved = crate::accounts::save_api_account(
                    &options.env,
                    &options.home,
                    crate::accounts::SaveApiAccountInput {
                        id,
                        label,
                        provider,
                        protocol,
                        base_url,
                        default_model,
                        context: context_window,
                        env_var,
                        api_key,
                    },
                )
                .map_err(GhostError::invalid)?;
                options.host.refresh_accounts();
                let accounts = accounts_json(&options.host);
                let summary = accounts.as_array().and_then(|arr| arr.iter().find(|a| a["target"] == saved.target()).cloned()).unwrap_or_else(
                    || json!({ "target": saved.target(), "id": saved.id, "label": saved.label, "provider": saved.provider, "auth": "api" }),
                );
                ok(json!({ "account": summary, "accounts": accounts }))
            }
            Route::ApiAccountDelete(id) => {
                if !crate::accounts::is_valid_account_id(&id) {
                    return Err(GhostError::invalid(format!("Invalid API account id \"{id}\".")));
                }
                let removed = crate::accounts::remove_api_account(&options.env, &options.home, &id)
                    .map_err(|err| GhostError::new("config_unwritable", err, 500))?;
                if !removed {
                    return Err(GhostError::not_found(format!("No API account named \"{id}\".")));
                }
                // If the deleted API account was pinned as `model` or listed in `modelOrder`, clean up cleanly.
                let prefix = format!("api:{id}");
                if let Ok(cfg) = crate::config::load_config(&crate::config::Overrides::default(), &options.env, &options.home) {
                    if cfg.model.as_deref().is_some_and(|m| m == prefix || m.starts_with(&format!("{prefix}/"))) {
                        let _ = crate::config::save_model(&options.env, &options.home, None);
                        options.host.choose_model(None);
                    }
                    if let Some(order) = cfg.model_order {
                        let filtered: Vec<_> =
                            order.into_iter().filter(|e| !matches!(e, crate::quota::OrderEntry::ApiAccount(aid) if aid == &id)).collect();
                        let next = (!filtered.is_empty()).then_some(filtered);
                        let _ = crate::config::save_model_order(&options.env, &options.home, next.as_deref());
                        options.host.choose_model_order(next);
                    }
                }
                options.host.refresh_accounts();
                ok(json!({ "removed": id, "accounts": accounts_json(&options.host), "model": answering(&options.host) }))
            }
            Route::SubAccountDelete(target) => {
                let Some((rt_str, aid)) = target.split_once('@') else {
                    return Err(GhostError::invalid(format!("Subscription account target must be `<runtime>@<id>`, got \"{target}\".")));
                };
                let Some(rt) = crate::quota::RuntimeKind::parse(rt_str).filter(|r| r.is_cloud()) else {
                    return Err(GhostError::invalid(format!("Unknown cloud runtime \"{rt_str}\".")));
                };
                if !crate::accounts::is_valid_account_id(aid) {
                    return Err(GhostError::invalid(format!("Invalid account id \"{aid}\".")));
                }
                if let Some(sub) = crate::accounts::find_sub_account(&options.env, &options.home, rt, aid) {
                    if sub.omarchy_managed {
                        return Err(GhostError::invalid(format!(
                            "{} is managed by Omarchy. Remove it with: omarchy agent account remove {} {}",
                            sub.target(),
                            rt.as_str(),
                            sub.id
                        )));
                    }
                    if sub.primary {
                        return Err(GhostError::invalid(format!("Primary {} account cannot be removed here.", rt.display_name())));
                    }
                }
                let removed = crate::accounts::remove_ghost_sub_account(&options.env, &options.home, rt, aid)
                    .map_err(|err| GhostError::new("config_unwritable", err, 500))?;
                if !removed {
                    return Err(GhostError::not_found(format!("No Ghost-managed {} account named \"{aid}\".", rt.display_name())));
                }
                let canonical = format!("{}@{aid}", rt.as_str());
                if let Ok(cfg) = crate::config::load_config(&crate::config::Overrides::default(), &options.env, &options.home) {
                    if cfg.model.as_deref().is_some_and(|m| m == canonical || m.starts_with(&format!("{canonical}/"))) {
                        let _ = crate::config::save_model(&options.env, &options.home, None);
                        options.host.choose_model(None);
                    }
                    if let Some(order) = cfg.model_order {
                        let filtered: Vec<_> = order
                            .into_iter()
                            .filter(
                                |e| !matches!(e, crate::quota::OrderEntry::SubAccount { runtime, account_id } if *runtime == rt && account_id == aid),
                            )
                            .collect();
                        let next = (!filtered.is_empty()).then_some(filtered);
                        let _ = crate::config::save_model_order(&options.env, &options.home, next.as_deref());
                        options.host.choose_model_order(next);
                    }
                }
                options.host.refresh_accounts();
                ok(json!({ "removed": canonical, "accounts": accounts_json(&options.host), "model": answering(&options.host) }))
            }
            Route::ModelPut => {
                let named = context.body()?.get("model").and_then(Value::as_str).and_then(crate::config::model_choice).ok_or_else(|| {
                    GhostError::invalid("model must be \"default\", \"local\", \"agy\", \"claude\", \"codex\", \"<rt>@<account>\", \"api:<id>\", or a valid model id.")
                })?;
                // Saved first: a choice that could not be kept is not made.
                crate::config::save_model(&options.env, &options.home, named.as_deref())
                    .map_err(|error| GhostError::new("config_unwritable", error, 500))?;
                options.host.choose_model(named);
                ok(json!({ "model": answering(&options.host), "accounts": accounts_json(&options.host) }))
            }
            Route::ModelOrderPut => {
                let order = context.body()?.get("order").and_then(crate::config::model_order_choice).ok_or_else(|| {
                    GhostError::invalid(
                        "order must be \"default\", null, or a non-empty list of unique targets (local, agy, claude, codex, <rt>@<account>, or api:<id>).",
                    )
                })?;
                // Saved first: a choice that could not be kept is not made.
                crate::config::save_model_order(&options.env, &options.home, order.as_deref())
                    .map_err(|error| GhostError::new("config_unwritable", error, 500))?;
                options.host.choose_model_order(order);
                ok(json!({
                    "modelOrder": model_order_json(&options.host),
                    "model": answering(&options.host),
                    "runtimes": runtimes_json(&options.host),
                    "accounts": accounts_json(&options.host),
                }))
            }
            Route::DecisionModelPut => {
                let named = context
                    .body()?
                    .get("model")
                    .and_then(Value::as_str)
                    .and_then(crate::config::decision_model_choice)
                    .ok_or_else(|| GhostError::invalid("model must be \"local\" or \"<provider>/<model>\"."))?;
                // Saved first: a choice that could not be kept is not made.
                crate::config::save_decision_model(&options.env, &options.home, named.as_deref())
                    .map_err(|error| GhostError::new("config_unwritable", error, 500))?;
                options.host.choose_decision(named);
                ok(json!({ "decisionModel": deciding(&options.host) }))
            }
            Route::InstructionsGet => {
                let instructions = options.ghost.read_instructions(false)?;
                ok(json!({ "body": instructions.unwrap_or_default(), "limit": MAX_INSTRUCTIONS_BODY_LENGTH }))
            }
            Route::InstructionsPut => {
                let body = context.body()?;
                options.ghost.write_instructions(string_field(&body, "body")?)?;
                ok(json!({ "ok": true, "limit": MAX_INSTRUCTIONS_BODY_LENGTH }))
            }
            Route::LearnGet => {
                let status = crate::learn_decision::learn_status(&options.env, &options.home);
                ok(status.to_json())
            }
            Route::LearnPost => {
                let body = context.body()?;
                let action = body.get("action").and_then(Value::as_str).unwrap_or("").trim();
                let now_ms = crate::clock::now_ms();
                match action {
                    "now" => {
                        let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
                        let report = crate::learn_decision::run_consolidation(&options.env, &options.home, force, now_ms)
                            .map_err(|msg| GhostError::new("learn_failed", msg, 409))?;
                        host.reload_route_calibrator();
                        host.append_consolidation_notice(&report.notice_headline, Some(report.notice_detail.clone()));
                        ok(report.to_json())
                    }
                    "undo" => {
                        let report = crate::learn_decision::undo_consolidation(&options.env, &options.home, now_ms)
                            .map_err(|msg| GhostError::new("learn_undo_failed", msg, 409))?;
                        host.reload_route_calibrator();
                        ok(report.to_json())
                    }
                    "key" => {
                        let raw_key = string_field(&body, "key")?;
                        let saved =
                            crate::learn_decision::save_summonghost_api_key(&options.env, &options.home, raw_key).map_err(GhostError::invalid)?;
                        let status = crate::learn_decision::learn_status(&options.env, &options.home);
                        ok(json!({ "ok": true, "path": saved.display().to_string(), "status": status.to_json() }))
                    }
                    "overnight" => {
                        let enabled =
                            body.get("enabled").and_then(Value::as_bool).ok_or_else(|| GhostError::invalid("\"enabled\" must be a boolean."))?;
                        let status =
                            crate::learn_decision::set_update_overnight(&options.env, &options.home, enabled).map_err(GhostError::internal)?;
                        ok(status.to_json())
                    }
                    _ => Err(GhostError::invalid("\"action\" must be \"now\", \"undo\", \"key\", or \"overnight\".")),
                }
            }
            Route::Decide => {
                let body = context.body_limited(crate::decision::MAX_DECIDE_BODY_BYTES)?;
                let request = crate::decision::parse_request(&body).map_err(GhostError::invalid)?;
                let abort = caller_gone(responder);
                let response = host.decide(&request, &abort)?;
                let encoded = response.to_http_json(request.batch).map_err(|error| GhostError::new("decision_failed", error, 502))?;
                ok(encoded)
            }
            Route::DecideAuditGet => {
                let entries: Vec<Value> = host.lane_decision_audit().iter().map(crate::lanes::LaneAuditEntry::to_json).collect();
                ok(json!({ "total": entries.len(), "entries": entries }))
            }
            Route::DecideAuditDelete => {
                let cleared = host.clear_lane_decision_audit();
                ok(json!({ "ok": true, "cleared": cleared }))
            }
            // Fail before any byte of the stream, so the client sees a real status
            // code rather than an SSE error event it has to unwrap.
            Route::Messages => {
                let body = context.body()?;
                let prompt = body.get("prompt").and_then(Value::as_str).map(str::trim).filter(|prompt| !prompt.is_empty());
                let prompt = prompt.ok_or_else(|| GhostError::invalid("\"prompt\" must be non-empty text."))?;
                let screen = match body.get("screen") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else if crate::text::len(trimmed) > 2_000 {
                            return Err(GhostError::invalid("\"screen\" must be at most 2000 characters."));
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => return Err(GhostError::invalid("\"screen\" must be a string.")),
                };
                let request_id = optional_request_id_field(&body)?;
                let wants_json = accepts_json_only(&context.request);
                let opts = TurnOptions {
                    aside: body.get("aside").and_then(Value::as_bool).unwrap_or(false),
                    lane: optional_lane_field(&body, "lane")?,
                    viewing_lane: optional_lane_field(&body, "viewingLane")?,
                    queue_if_busy: body.get("queueIfBusy").and_then(Value::as_bool).unwrap_or(false),
                    screen,
                    request_id,
                    from_lane: optional_lane_field(&body, "fromLane")?,
                };
                let abort = caller_gone(responder);
                match host.admit_turn_with_options(prompt, opts, &abort)? {
                    AdmitOutcome::Turn(admission) => {
                        if wants_json {
                            let lane = admission.lane_id().to_string();
                            std::thread::spawn(move || admission.run(Arc::new(|_| {})));
                            ok(json!({ "started": true, "lane": lane }))
                        } else {
                            Ok(Reply::Stream(Box::new(Self::start_turn(admission))))
                        }
                    }
                    AdmitOutcome::Queued { lane, follow_up } => {
                        if wants_json {
                            ok(json!({ "queued": true, "lane": lane, "followUp": follow_up }))
                        } else {
                            Ok(Reply::Stream(Box::new(move |responder| {
                                if let Ok(mut stream) = responder.event_stream() {
                                    let _ = stream.write(&encode_sse(&json!({ "type": "queued", "lane": lane, "followUp": follow_up })));
                                }
                            })))
                        }
                    }
                    AdmitOutcome::Duplicate(dup) => match dup {
                        DuplicateMessage::Turn { lane, running } => {
                            if wants_json {
                                ok(json!({ "deduplicated": true, "lane": lane, "running": running }))
                            } else {
                                Ok(Reply::Stream(Box::new(move |responder| {
                                    if let Ok(mut stream) = responder.event_stream() {
                                        let _ = stream.write(&encode_sse(&json!({
                                            "type": "start",
                                            "lane": lane,
                                            "deduplicated": true,
                                            "running": running,
                                        })));
                                        let _ = stream.write(&encode_sse(&json!({ "type": "done", "deduplicated": true })));
                                    }
                                })))
                            }
                        }
                        DuplicateMessage::Queued { lane, follow_up } => {
                            if wants_json {
                                ok(json!({ "deduplicated": true, "queued": true, "lane": lane, "followUp": follow_up }))
                            } else {
                                Ok(Reply::Stream(Box::new(move |responder| {
                                    if let Ok(mut stream) = responder.event_stream() {
                                        let _ = stream.write(&encode_sse(&json!({
                                            "type": "queued",
                                            "lane": lane,
                                            "followUp": follow_up,
                                            "deduplicated": true,
                                        })));
                                    }
                                })))
                            }
                        }
                    },
                }
            }
            Route::ForYouImmediate => {
                let body = context.body()?;
                ok(host.report_for_you_immediate(&body)?)
            }
            // Pass through `/api/for-you*` and `/api/inbox` to standalone `for-youd` so remote clients
            // (`summonghost.com`) keep their For you drawer over Ghost's single Tailscale Serve port.
            Route::ForYouProxy => {
                let body = if context.request.method == "POST" {
                    let raw = context.request.read_optional_body(MAX_BODY_BYTES)?;
                    (!raw.is_empty()).then_some(raw)
                } else {
                    None
                };
                let target = if context.request.path == "/api/for-you" && matches!(context.request.query("refresh"), Some("1" | "true")) {
                    "/api/for-you?refresh=1"
                } else {
                    context.request.path.as_str()
                };
                let abort = caller_gone(responder);
                let (status, value) = host.for_you().proxy(&context.request.method, target, body.as_deref(), &abort)?;
                Ok(Reply::Json(status, value))
            }
            Route::Events => {
                let shared = self.clone();
                Ok(Reply::Stream(Box::new(move |responder| shared.conversation_events(responder))))
            }
            Route::Conversation => {
                let include_closed = matches!(context.request.query("closed").map(str::trim), Some("1" | "true"));
                ok(host.conversation_with_closed(include_closed)?)
            }
            Route::ConversationDelete => {
                host.delete_conversation()?;
                ok(json!({ "ok": true }))
            }
            // The owner's devices that get an alert when a turn ends.
            Route::PushPut | Route::PushDelete | Route::PushTest => {
                let push = host.push();
                let body = context.body()?;
                match route {
                    Route::PushPut => {
                        let subscription = crate::push::Subscription::parse(&Value::Object(body)).map_err(GhostError::invalid)?;
                        push.subscribe(subscription).map_err(GhostError::internal)?;
                        ok(json!({ "ok": true }))
                    }
                    Route::PushDelete => {
                        let removed = push.unsubscribe(string_field(&body, "endpoint")?).map_err(GhostError::internal)?;
                        ok(json!({ "ok": true, "removed": removed }))
                    }
                    // One alert to one device, now, so the owner sees that alerts reach it.
                    _ => {
                        let sent = push.test(string_field(&body, "endpoint")?, &options.host.alert_title()).map_err(GhostError::invalid)?;
                        ok(match sent {
                            crate::push::Sent::Delivered => json!({ "ok": true, "delivered": true }),
                            crate::push::Sent::Gone => json!({ "ok": true, "delivered": false, "reason": "The device is no longer subscribed." }),
                            crate::push::Sent::Failed(reason) => json!({ "ok": true, "delivered": false, "reason": reason }),
                        })
                    }
                }
            }
            Route::Read => {
                let body = context.body()?;
                let now = crate::clock::now_ms();
                let lane = optional_lane_field(&body, "lane")?;
                let read_at = match body.get("readThrough") {
                    None => Some(now),
                    Some(_) => crate::clock::parse_iso(string_field(&body, "readThrough")?).filter(|at| *at <= now),
                };
                let read_at = read_at.ok_or_else(|| GhostError::invalid("readThrough must be a valid timestamp no later than now."))?;
                ok(json!({ "ok": true, "readAt": host.mark_read_for(lane.as_deref(), read_at)? }))
            }
            // The body is the image itself.
            Route::AttachmentSave => {
                let bytes = context.request.read_body(MAX_ATTACHMENT_BYTES)?;
                Ok(Reply::Json(201, json!({ "path": host.save_attachment(&bytes)? })))
            }
            Route::AttachmentRead(file) => {
                let attachment = host.read_attachment(&file)?;
                Ok(Reply::Image { content_type: attachment.content_type, body: attachment.bytes })
            }
            Route::Transcript => {
                let limit = count_param(&context.request, "limit")?;
                let offset = count_param(&context.request, "offset")?;
                let q = context.request.query("q").map(str::trim).filter(|s| !s.is_empty());
                let session = context.request.query("session").map(str::trim).filter(|s| !s.is_empty());
                let all = matches!(context.request.query("all").map(str::trim), Some("1" | "true"));
                let index = matches!(context.request.query("index").map(str::trim), Some("1" | "true"));
                let tail = matches!(context.request.query("tail").map(str::trim), Some("1" | "true"));
                let lane = match context.request.query("lane").map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(s) if crate::lanes::is_valid_lane_id(s) => Some(s),
                    Some(_) => return Err(GhostError::invalid("\"lane\" must be a valid lane identifier.")),
                };
                let role = match context.request.query("role").map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(s) if crate::conversation_log::is_valid_search_role(s) => Some(s),
                    Some(_) => return Err(GhostError::invalid("\"role\" must be one of user, assistant, command, inbox.")),
                };
                let date_param = |key: &str| -> Result<Option<&str>> {
                    match context.request.query(key).map(str::trim).filter(|s| !s.is_empty()) {
                        None => Ok(None),
                        Some(s)
                            if s.len() >= 10
                                && s.as_bytes()[4] == b'-'
                                && s.as_bytes()[7] == b'-'
                                && s.bytes().take(10).enumerate().all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit()) =>
                        {
                            Ok(Some(s))
                        }
                        Some(_) => Err(GhostError::invalid(format!("\"{key}\" must start with YYYY-MM-DD."))),
                    }
                };
                let since = date_param("since")?;
                let until = date_param("until")?;
                let view_messages = matches!(context.request.query("view").map(str::trim), Some("messages"));
                if index {
                    return ok(host.index_transcript_scoped(lane, since, until, session, all, offset, limit)?);
                }
                if view_messages
                    && q.is_none()
                    && role.is_none()
                    && since.is_none()
                    && until.is_none()
                    && !all
                    && let Some(lane_id) = lane
                {
                    let read_through = crate::clock::now_iso();
                    let mut transcript = host.read_transcript_for_lane(session, lane_id, limit, offset, tail)?;
                    transcript["readThrough"] = json!(read_through);
                    return ok(transcript);
                }
                if q.is_some() || lane.is_some() || role.is_some() || since.is_some() || until.is_some() || all {
                    return ok(host.search_transcript_scoped(q.unwrap_or(""), lane, role, since, until, session, all, offset, limit)?);
                }
                let read_through = crate::clock::now_iso();
                let mut transcript = host.read_transcript_for(session, limit, offset, tail)?;
                transcript["readThrough"] = json!(read_through);
                ok(transcript)
            }
            Route::SessionsList => ok(host.list_sessions()?),
            Route::SessionsDeleteAll => ok(host.delete_archived_session(None)?),
            Route::SessionDelete(id) => ok(host.delete_archived_session(Some(&id))?),
            Route::Stop => {
                let body = context.optional_body()?;
                let lane = optional_lane_field(&body, "lane")?;
                let all = body.get("all").and_then(Value::as_bool).unwrap_or(false);
                let withdrawn: Vec<Value> = host.stop_turn_targeted(lane.as_deref(), all)?.into_iter().map(|w| w.to_json()).collect();
                ok(json!({ "stopped": true, "withdrawn": withdrawn }))
            }
            Route::LaneClose => {
                let body = context.body()?;
                let lane = optional_lane_field(&body, "lane")?.ok_or_else(|| GhostError::invalid("\"lane\" must be a non-empty lane identifier."))?;
                let reopen = body.get("reopen").and_then(Value::as_bool).unwrap_or(false);
                let stop = body.get("stop").and_then(Value::as_bool).unwrap_or(false);
                host.close_lane_with_stop(&lane, reopen, stop)?;
                ok(json!({ "ok": true, "lane": lane, "closed": !reopen }))
            }
            Route::Answer => {
                let body = context.body()?;
                ok(host.answer_question(&body)?)
            }
            Route::QueueGet => {
                let lane = match context.request.query("lane").map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(s) if crate::lanes::is_valid_lane_id(s) => Some(s),
                    Some(_) => return Err(GhostError::invalid("\"lane\" must be a valid lane identifier.")),
                };
                ok(host.queued_messages_for(lane))
            }
            Route::QueuePost => {
                let body = context.body()?;
                let text = body.get("text").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
                let text = text.ok_or_else(|| GhostError::invalid("\"text\" must be a non-empty string."))?;
                let lane = optional_lane_field(&body, "lane")?;
                let request_id = optional_request_id_field(&body)?;
                let from_lane = optional_lane_field(&body, "fromLane")?;
                ok(host.queue_message_from_lane(text, lane.as_deref(), request_id.as_deref(), from_lane.as_deref())?)
            }
            Route::SteerPost => {
                let body = context.body()?;
                let text = body.get("text").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
                let text = text.ok_or_else(|| GhostError::invalid("\"text\" must be a non-empty string."))?;
                let lane = optional_lane_field(&body, "lane")?;
                ok(host.steer_message(text, lane.as_deref())?)
            }
        }
    }

    fn route(self: &Arc<Self>, request: Request, responder: &Responder) -> Result<Reply> {
        let route = match match_route(&request.segments(), &request.method) {
            Matched::Found(route) => route,
            Matched::Attachment(file) => {
                let decoded = percent_decode(file).ok_or_else(|| GhostError::invalid("URL path segments must use valid percent-encoding."))?;
                Route::AttachmentRead(decoded)
            }
            Matched::SessionDelete(id) => {
                let decoded = percent_decode(id).ok_or_else(|| GhostError::invalid("URL path segments must use valid percent-encoding."))?;
                Route::SessionDelete(decoded)
            }
            Matched::ApiAccountDelete(id) => {
                let decoded = percent_decode(id).ok_or_else(|| GhostError::invalid("URL path segments must use valid percent-encoding."))?;
                Route::ApiAccountDelete(decoded)
            }
            Matched::SubAccountDelete(target) => {
                let decoded = percent_decode(target).ok_or_else(|| GhostError::invalid("URL path segments must use valid percent-encoding."))?;
                Route::SubAccountDelete(decoded)
            }
            Matched::NotFound => return Err(GhostError::not_found("Not found.")),
            Matched::MethodNotAllowed => {
                return Err(GhostError::new("method_not_allowed", format!("{} is not allowed here.", request.method), 405));
            }
        };
        self.handle(route, Context { request }, responder)
    }

    /// Nothing a request carries may take the process down: every failure is
    /// an answer, and a handler that panics loses only its own thread.
    fn serve(self: &Arc<Self>, request: Request, mut responder: Responder) {
        self.apply_cors(&request, &mut responder);
        if request.method == "OPTIONS" {
            // A preflight cannot carry credentials — that is what it is asking
            // permission to do. Answering it reveals nothing.
            return responder.empty(204);
        }
        let path = request.path.clone();
        let outcome = self.authenticate(&request, &mut responder).and_then(|()| self.route(request, &responder));
        match outcome {
            Ok(Reply::Json(status, body)) => responder.json(status, &body),
            Ok(Reply::Image { content_type, body }) => {
                let headers = [
                    ("content-type", content_type.as_str()),
                    ("cache-control", "private, max-age=31536000, immutable"),
                    ("x-content-type-options", "nosniff"),
                    ("referrer-policy", "no-referrer"),
                    ("x-frame-options", "DENY"),
                ];
                responder.bytes(200, &headers, &body);
            }
            Ok(Reply::Stream(stream)) => stream(responder),
            Err(error) if error.is_internal() => {
                self.options.logger.error("request failed", json!({ "path": path, "error": error.message }));
                responder.error(&GhostError::internal("The daemon failed to handle the request."));
            }
            Err(error) => responder.error(&error),
        }
    }
}

/// What `ServerOptions.api_token` means. `File` is the machine-local token,
/// minted here rather than on the first authenticated request so a client that
/// starts alongside the daemon finds the file.
fn resolve_api_token(options: &ServerOptions) -> std::result::Result<Option<String>, String> {
    match &options.api_token {
        #[cfg(test)]
        ApiToken::Off => Ok(None),
        #[cfg(test)]
        ApiToken::Fixed(token) => Ok(Some(token.clone())),
        ApiToken::File => {
            let path = api_token_path(&options.env, &options.home);
            let (token, created) = ensure_api_token(&path)?;
            // The path, never the token: `ghostd api-token` is the only way to see it.
            options.logger.info(if created { "minted the API token" } else { "API token loaded" }, json!({ "path": path.to_string_lossy() }));
            Ok(Some(token))
        }
    }
}

/// Optional owner-only Unix domain socket path for same-host clients alongside `127.0.0.1:<port>`:
/// `$XDG_RUNTIME_DIR/ghost/ghostd.sock` for the default port `7717`, and `ghostd-<port>.sock` for
/// non-default/canary ports so parallel or test daemons sharing `$XDG_RUNTIME_DIR` never collide.
pub fn daemon_socket_path(env: &Env, port: u16) -> Option<std::path::PathBuf> {
    let runtime = env.get("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())?;
    let name = if port == crate::config::DEFAULT_PORT { "ghostd.sock".to_string() } else { format!("ghostd-{port}.sock") };
    let path = std::path::Path::new(runtime).join("ghost").join(name);
    // Stay comfortably within macOS (104 B) and Linux (108 B) `sockaddr_un.sun_path` limits.
    (path.as_os_str().len() <= 100).then_some(path)
}

/// Bind `127.0.0.1:<port>` (mandatory for Tailscale Serve) and an optional owner-only (`0600`)
/// Unix socket (`$XDG_RUNTIME_DIR/ghost/ghostd.sock`) for same-host clients.
pub fn start_daemon_server(options: ServerOptions) -> std::result::Result<Server, String> {
    start_daemon_server_with_ping(options, SSE_KEEPALIVE_INTERVAL)
}

fn start_daemon_server_with_ping(options: ServerOptions, events_ping_interval: Duration) -> std::result::Result<Server, String> {
    let api_token = resolve_api_token(&options)?;
    let address = SocketAddr::from(([127, 0, 0, 1], options.port));
    let env_for_sock = options.env.clone();
    let bound_port = Arc::new(AtomicU16::new(options.port));
    let bound_port_init = bound_port.clone();
    let shared = Arc::new(Shared { api_token, options, bound_port, client_errors: ClientErrorStore::new(), events_ping_interval });
    Server::start_with_unix(
        address,
        move |port| {
            bound_port_init.store(port, Ordering::Release);
            daemon_socket_path(&env_for_sock, port)
        },
        move |request, responder| shared.serve(request, responder),
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
