//! The daemon's HTTP API (CONTRACTS.md "Daemon HTTP API"): the gate every
//! `/api` request passes, the routes, and the two event streams. A turn runs
//! on its own thread and never waits on the response that started it.
use crate::attachments::MAX_ATTACHMENT_BYTES;
use crate::conversation_host::{AdmitOutcome, ConversationHost, Emit, TurnAdmission, TurnOptions};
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const MAX_BODY_BYTES: usize = 1_048_576;
/// How much of a turn may wait unsent for its reader. A reader further behind
/// than this is not reading: its response ends there, and the turn carries on.
const MAX_TURN_BACKLOG_BYTES: usize = 8 * 1_048_576;
const SSE_KEEPALIVE_COMMENT: &str = ": keepalive\n\n";
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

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

struct Shared {
    options: ServerOptions,
    api_token: Option<String>,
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
    Value::Array(host.model_order().into_iter().map(|rt| json!(rt.as_str())).collect())
}

fn runtimes_json(host: &ConversationHost) -> Value {
    Value::Array(host.runtimes().into_iter().map(|rt| rt.to_json()).collect())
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
    Ghost,
    ModelPut,
    ModelOrderPut,
    DecisionModelPut,
    InstructionsGet,
    InstructionsPut,
    Decide,
    DecideAuditGet,
    DecideAuditClear,
    Messages,
    Events,
    Inbox,
    ForYouGet,
    ForYouPost,
    ForYouRefresh,
    ForYouDone,
    ForYouAct,
    ForYouUndo,
    ForYouActions,
    ForYouDismiss,
    ForYouSnooze,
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
    Answer,
    QueueGet,
    QueuePost,
    SteerPost,
}

enum Matched<'a> {
    Found(Route),
    Attachment(&'a str),
    SessionDelete(&'a str),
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
    ["api", "push", "subscription"] => { "PUT" => Matched::Found(Route::PushPut), "DELETE" => Matched::Found(Route::PushDelete) },
    ["api", "push", "test"] => { "POST" => Matched::Found(Route::PushTest) },
    ["api", "ghost"] => { "GET" => Matched::Found(Route::Ghost) },
    ["api", "ghost", "model"] => { "PUT" => Matched::Found(Route::ModelPut) },
    ["api", "ghost", "model-order"] => { "PUT" => Matched::Found(Route::ModelOrderPut) },
    ["api", "ghost", "decision-model"] => { "PUT" => Matched::Found(Route::DecisionModelPut) },
    ["api", "instructions"] => { "GET" => Matched::Found(Route::InstructionsGet), "PUT" => Matched::Found(Route::InstructionsPut) },
    ["api", "decide"] => { "POST" => Matched::Found(Route::Decide) },
    ["api", "decide", "audit"] => { "GET" => Matched::Found(Route::DecideAuditGet), "DELETE" => Matched::Found(Route::DecideAuditClear) },
    ["api", "messages"] => { "POST" => Matched::Found(Route::Messages) },
    ["api", "events"] => { "GET" => Matched::Found(Route::Events) },
    ["api", "inbox"] => { "GET" => Matched::Found(Route::Inbox) },
    ["api", "for-you"] => { "GET" => Matched::Found(Route::ForYouGet), "POST" => Matched::Found(Route::ForYouPost) },
    ["api", "for-you", "refresh"] => { "POST" => Matched::Found(Route::ForYouRefresh) },
    ["api", "for-you", "done"] => { "POST" => Matched::Found(Route::ForYouDone) },
    ["api", "for-you", "act"] => { "POST" => Matched::Found(Route::ForYouAct) },
    ["api", "for-you", "undo"] => { "POST" => Matched::Found(Route::ForYouUndo) },
    ["api", "for-you", "actions"] => { "GET" => Matched::Found(Route::ForYouActions) },
    ["api", "for-you", "dismiss"] => { "POST" => Matched::Found(Route::ForYouDismiss) },
    ["api", "for-you", "snooze"] => { "POST" => Matched::Found(Route::ForYouSnooze) },
    ["api", "conversation"] => { "GET" => Matched::Found(Route::Conversation), "DELETE" => Matched::Found(Route::ConversationDelete) },
    ["api", "conversation", "read"] => { "PUT" => Matched::Found(Route::Read) },
    ["api", "conversation", "attachments"] => { "POST" => Matched::Found(Route::AttachmentSave) },
    ["api", "conversation", "attachments", :file] => { "GET" => Matched::Attachment(file) },
    ["api", "conversation", "transcript"] => { "GET" => Matched::Found(Route::Transcript) },
    ["api", "conversation", "sessions"] => { "GET" => Matched::Found(Route::SessionsList), "DELETE" => Matched::Found(Route::SessionsDeleteAll) },
    ["api", "conversation", "sessions", :id] => { "DELETE" => Matched::SessionDelete(id) },
    ["api", "conversation", "stop"] => { "POST" => Matched::Found(Route::Stop) },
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

    /// The gate every `/api` request passes before it is routed: the owner,
    /// by the bearer token or their own tailnet login, or a refusal. Paths
    /// outside `/api` pass, to be 404s.
    fn authenticate(&self, request: &Request, responder: &mut Responder) -> Result<()> {
        let Some(api_token) = &self.api_token else { return Ok(()) };
        if request.segments().first() != Some(&"api") {
            return Ok(());
        }
        // A local UI sends no Origin; an app in `remote.apps` is admitted by
        // tailnet identity alone; anything else (including cross-site GET/navigation
        // carrying `Sec-Fetch-Site: cross-site` without Origin) is refused.
        let origin = request.header("origin");
        let app = origin.is_some_and(|origin| self.options.remote_apps.iter().any(|allowed| allowed == origin));
        if origin.is_some() && !app {
            return Err(GhostError::new("forbidden_origin", "That origin may not call this daemon.", 403));
        }
        if !app && request.header("sec-fetch-site").is_some_and(|site| site.eq_ignore_ascii_case("cross-site")) {
            return Err(GhostError::new("forbidden_origin", "Cross-site requests may not call this daemon.", 403));
        }
        if app && request.header("authorization").is_some() {
            return Err(GhostError::new("app_token_refused", "A web app is admitted by its Tailscale identity, never the bearer token.", 403));
        }
        let presented = bearer_token(request.header("authorization"));
        let token_ok = !presented.is_empty() && token_matches(api_token, presented);
        let owner_by_tailnet =
            || self.options.remote.as_ref().is_some_and(|remote| remote.identify(request.header("tailscale-user-login"), request.peer.ip()));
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

    /// Passive invalidations of the conversation. This subscription never opens a
    /// turn; it ends when the client goes away or stops reading, or the host shuts down.
    fn conversation_events(&self, responder: Responder) {
        let Ok(mut stream) = responder.event_stream() else { return };
        let (events, receiver) = mpsc::sync_channel::<Option<String>>(256);
        let dropped = Arc::new(AtomicBool::new(false));
        let slow = dropped.clone();
        let closed = events.clone();
        let subscription = self.host().subscribe(
            move |event| {
                if events.try_send(Some(encode_sse(event))).is_err() {
                    slow.store(true, Ordering::Relaxed);
                }
            },
            move || {
                let _ = closed.try_send(None);
            },
        );
        let mut frame = SSE_KEEPALIVE_COMMENT.to_string();
        while !dropped.load(Ordering::Relaxed) && stream.write(&frame).is_ok() {
            frame = match receiver.recv_timeout(SSE_KEEPALIVE_INTERVAL) {
                Ok(Some(event)) => event,
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => SSE_KEEPALIVE_COMMENT.to_string(),
            };
        }
        self.host().unsubscribe(subscription);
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
                }))
            }
            Route::Ghost => {
                // The ghost's notes are the owner's to read, edit and delete: where they are.
                let notes = options.host.notes_path();
                let identity = options.host.identity();
                ok(json!({
                    "owner": identity.owner,
                    "machine": identity.machine,
                    "model": answering(&options.host),
                    "modelOrder": model_order_json(&options.host),
                    "runtimes": runtimes_json(&options.host),
                    "decisionModel": deciding(&options.host),
                    "notes": { "path": notes.to_string_lossy() },
                    "usage": options.host.spent(),
                }))
            }
            Route::ModelPut => {
                let named = context.body()?.get("model").and_then(Value::as_str).and_then(crate::config::model_choice).ok_or_else(|| {
                    GhostError::invalid("model must be \"default\", \"local\", \"agy\", \"claude\", \"codex\", or a valid model id.")
                })?;
                // Saved first: a choice that could not be kept is not made.
                crate::config::save_model(&options.env, &options.home, named.as_deref())
                    .map_err(|error| GhostError::new("config_unwritable", error, 500))?;
                options.host.choose_model(named);
                ok(json!({ "model": answering(&options.host) }))
            }
            Route::ModelOrderPut => {
                let order = context.body()?.get("order").and_then(crate::config::model_order_choice).ok_or_else(|| {
                    GhostError::invalid("order must be \"default\", null, or a non-empty list of unique runtimes (local, agy, claude, codex).")
                })?;
                // Saved first: a choice that could not be kept is not made.
                crate::config::save_model_order(&options.env, &options.home, order.as_deref())
                    .map_err(|error| GhostError::new("config_unwritable", error, 500))?;
                options.host.choose_model_order(order);
                ok(json!({
                    "modelOrder": model_order_json(&options.host),
                    "model": answering(&options.host),
                    "runtimes": runtimes_json(&options.host),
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
            Route::Decide => {
                let body = context.body_limited(crate::decision::MAX_DECIDE_BODY_BYTES)?;
                let request = crate::decision::parse_request(&body).map_err(GhostError::invalid)?;
                let abort = caller_gone(responder);
                let response = host.decide(&request, &abort)?;
                let encoded = response.to_http_json(request.batch).map_err(|error| GhostError::new("decision_failed", error, 502))?;
                ok(encoded)
            }
            Route::DecideAuditGet => {
                let entries = host.decision_audit();
                ok(json!({
                    "total": entries.len(),
                    "entries": entries.iter().map(crate::for_you::DecisionAuditEntry::to_json).collect::<Vec<_>>(),
                }))
            }
            Route::DecideAuditClear => {
                let cleared = host.clear_decision_audit();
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
                let opts = TurnOptions {
                    aside: body.get("aside").and_then(Value::as_bool).unwrap_or(false),
                    lane: optional_lane_field(&body, "lane")?,
                    viewing_lane: optional_lane_field(&body, "viewingLane")?,
                    queue_if_busy: body.get("queueIfBusy").and_then(Value::as_bool).unwrap_or(false),
                    screen,
                };
                let abort = caller_gone(responder);
                match host.admit_turn_with_options(prompt, opts, &abort)? {
                    AdmitOutcome::Turn(admission) => Ok(Reply::Stream(Box::new(Self::start_turn(admission)))),
                    AdmitOutcome::Queued { lane, follow_up } => Ok(Reply::Stream(Box::new(move |responder| {
                        if let Ok(mut stream) = responder.event_stream() {
                            let _ = stream.write(&encode_sse(&json!({ "type": "queued", "lane": lane, "followUp": follow_up })));
                        }
                    }))),
                }
            }
            // What arrived and waits for the owner's next message: read only, since only a turn takes from it.
            Route::Inbox => {
                let (waiting, dropped) = options.host.inbox().map(|inbox| inbox.waiting()).unwrap_or_default();
                ok(
                    json!({ "watching": options.host.inbox().is_some_and(|inbox| inbox.watching()), "items": waiting.iter().map(crate::inbox::Item::to_json).collect::<Vec<_>>(), "dropped": dropped }),
                )
            }
            Route::ForYouGet => {
                let refresh = matches!(context.request.query("refresh"), Some("1" | "true"));
                let abort = if refresh { caller_gone(responder) } else { crate::abort::Abort::new() };
                ok(host.for_you(refresh, &abort).to_json())
            }
            Route::ForYouPost => {
                let body = context.body()?;
                let title = body
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && crate::text::len(s) <= crate::for_you::MAX_TITLE)
                    .ok_or_else(|| {
                        GhostError::invalid(format!("\"title\" must be non-empty text (at most {} characters).", crate::for_you::MAX_TITLE))
                    })?
                    .to_string();
                let kind = match body.get("kind").and_then(Value::as_str) {
                    None => "worker".to_string(),
                    Some(k @ ("worker" | "inbox" | "reminder" | "note")) => k.to_string(),
                    Some(_) => return Err(GhostError::invalid("\"kind\" must be \"worker\", \"inbox\", \"reminder\", or \"note\".")),
                };
                let source = match body.get("source") {
                    None | Some(Value::Null) => kind.clone(),
                    Some(Value::String(raw)) if raw.trim().is_empty() => kind.clone(),
                    Some(Value::String(raw)) => {
                        let s = raw.trim();
                        if crate::text::len(s) <= crate::for_you::MAX_SOURCE && !s.starts_with('-') && !s.chars().any(char::is_control) {
                            s.to_string()
                        } else {
                            return Err(GhostError::invalid(format!(
                                "\"source\" must be at most {} chars without control characters or a leading '-'.",
                                crate::for_you::MAX_SOURCE
                            )));
                        }
                    }
                    Some(_) => return Err(GhostError::invalid("\"source\" must be a string.")),
                };
                let from = match body.get("from") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(raw)) => {
                        let s = raw.trim();
                        if crate::text::len(s) <= crate::for_you::MAX_FROM {
                            s.to_string()
                        } else {
                            return Err(GhostError::invalid(format!("\"from\" must be at most {} characters.", crate::for_you::MAX_FROM)));
                        }
                    }
                    Some(_) => return Err(GhostError::invalid("\"from\" must be a string.")),
                };
                let snippet = match body.get("snippet") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(raw)) => {
                        let s = raw.trim();
                        if crate::text::len(s) <= crate::for_you::MAX_SNIPPET {
                            s.to_string()
                        } else {
                            return Err(GhostError::invalid(format!("\"snippet\" must be at most {} characters.", crate::for_you::MAX_SNIPPET)));
                        }
                    }
                    Some(_) => return Err(GhostError::invalid("\"snippet\" must be a string.")),
                };
                let url = match body.get("url").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    Some(u) if crate::for_you::valid_https_url(u) => Some(u.to_string()),
                    Some(_) => return Err(GhostError::invalid("\"url\" must be a valid https:// URL.")),
                    None => None,
                };
                let id = match body.get("id").and_then(Value::as_str) {
                    Some(id) if crate::for_you::valid_id(id) => id.trim().to_string(),
                    Some(_) => return Err(GhostError::invalid("\"id\" must be non-empty, without control characters or a leading '-'.")),
                    None => format!("{kind}:{source}:{}", &crate::random::uuid()[..8]),
                };
                let saved = host.post_for_you(crate::for_you::PostedItem { id, kind, source, title, from, snippet, at: crate::clock::now_ms(), url });
                Ok(Reply::Json(201, json!({ "item": saved.to_json() })))
            }
            Route::ForYouRefresh => {
                let abort = caller_gone(responder);
                ok(host.refresh_for_you(&abort).to_json())
            }
            Route::ForYouDone => {
                let body = context.body()?;
                let id = string_field(&body, "id")?;
                if !crate::for_you::valid_id(id) {
                    return Err(GhostError::invalid("\"id\" must be non-empty, without control characters or a leading '-'."));
                }
                let clean = id.trim();
                let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
                match host.complete_for_you(clean, undo)? {
                    crate::for_you::DoneOutcome::Done(entry) => ok(json!({ "ok": true, "id": clean, "done": true, "entry": entry.to_json() })),
                    crate::for_you::DoneOutcome::Undone { changed } => ok(json!({ "ok": true, "id": clean, "done": false, "changed": changed })),
                }
            }
            Route::ForYouAct => {
                let body = context.body()?;
                let id = string_field(&body, "id")?;
                let action = string_field(&body, "action")?;
                if !crate::for_you::valid_id(id) {
                    return Err(GhostError::invalid("\"id\" must be non-empty, without control characters or a leading '-'."));
                }
                if !crate::config::SOURCE_ACTIONS.contains(&action) {
                    return Err(GhostError::invalid("\"action\" must be \"archive\", \"spam\", \"trash\", or \"block\"."));
                }
                let abort = caller_gone(responder);
                let entry = host.act_for_you(id.trim(), action, &abort)?;
                ok(json!({ "ok": true, "entry": entry.to_json() }))
            }
            Route::ForYouUndo => {
                let body = context.body()?;
                let id = string_field(&body, "id")?;
                if !crate::for_you::valid_id(id) {
                    return Err(GhostError::invalid("\"id\" must be non-empty, without control characters or a leading '-'."));
                }
                let abort = caller_gone(responder);
                let entry = host.undo_for_you(id.trim(), &abort)?;
                ok(json!({ "ok": true, "entry": entry.to_json() }))
            }
            Route::ForYouActions => {
                let actions = host.for_you_actions();
                ok(json!({ "actions": actions.iter().map(crate::for_you::ActionEntry::to_json).collect::<Vec<_>>() }))
            }
            Route::ForYouDismiss => {
                let body = context.body()?;
                let id = string_field(&body, "id")?;
                if !crate::for_you::valid_id(id) {
                    return Err(GhostError::invalid("\"id\" must be non-empty, without control characters or a leading '-'."));
                }
                let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
                let changed = host.dismiss_for_you(id.trim(), undo);
                ok(json!({ "ok": true, "dismissed": !undo, "changed": changed }))
            }
            Route::ForYouSnooze => {
                let body = context.body()?;
                let id = string_field(&body, "id")?;
                if !crate::for_you::valid_id(id) {
                    return Err(GhostError::invalid("\"id\" must be non-empty, without control characters or a leading '-'."));
                }
                let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
                let hours = match body.get("hours") {
                    None | Some(Value::Null) => crate::for_you::DEFAULT_SNOOZE_HOURS,
                    Some(v) => match v.as_f64() {
                        Some(h) if h.is_finite() && (1.0..=crate::for_you::MAX_SNOOZE_HOURS).contains(&h) => h,
                        _ => return Err(GhostError::invalid("\"hours\" must be a number between 1 and 720.")),
                    },
                };
                let (changed, until) = host.snooze_for_you(id.trim(), hours, undo);
                ok(json!({ "ok": true, "id": id.trim(), "snoozed": !undo, "until": until, "changed": changed }))
            }
            Route::Events => {
                let shared = self.clone();
                Ok(Reply::Stream(Box::new(move |responder| shared.conversation_events(responder))))
            }
            Route::Conversation => ok(host.conversation()?),
            Route::ConversationDelete => {
                host.delete_conversation()?;
                ok(json!({ "ok": true }))
            }
            // The owner's devices that get an alert when a turn ends (CONTRACTS.md "Push alerts").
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
                let lane = match context.request.query("lane").map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(s) if crate::lanes::is_valid_lane_id(s) => Some(s),
                    Some(_) => return Err(GhostError::invalid("\"lane\" must be a valid lane identifier.")),
                };
                let role = match context.request.query("role").map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(s) if crate::conversation_log::is_valid_search_role(s) => Some(s),
                    Some(_) => return Err(GhostError::invalid("\"role\" must be one of user, assistant, command, inbox, hook.")),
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
                if index {
                    return ok(host.index_transcript_scoped(lane, since, until, session, all, offset, limit)?);
                }
                if q.is_some() || lane.is_some() || role.is_some() || since.is_some() || until.is_some() || all {
                    return ok(host.search_transcript_scoped(q.unwrap_or(""), lane, role, since, until, session, all, offset, limit)?);
                }
                let read_through = crate::clock::now_iso();
                let mut transcript = host.read_transcript_for(session, limit, offset)?;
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
                host.stop_turn_targeted(lane.as_deref(), all)?;
                ok(json!({ "stopped": true }))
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
                ok(host.queue_message_on(text, lane.as_deref())?)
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

/// Bind `127.0.0.1:<port>` and serve the API. Closing the server stops it
/// accepting; the streams still open end with the host, whose shutdown aborts
/// the running turn and closes the event subscriptions.
pub fn start_daemon_server(options: ServerOptions) -> std::result::Result<Server, String> {
    let api_token = resolve_api_token(&options)?;
    let address = SocketAddr::from(([127, 0, 0, 1], options.port));
    let shared = Arc::new(Shared { api_token, options });
    Server::start(address, move |request, responder| shared.serve(request, responder)).map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
