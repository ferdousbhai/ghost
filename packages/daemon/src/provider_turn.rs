//! One turn answered by Ghost's own Rust tool loop over `@earendil-works/pi-ai`
//! (`packages/provider`, CONTRACTS.md "What answers"): a single persistent
//! `node provider.mjs serve` child streams model responses for both cloud
//! models (43 providers, OAuth/API-key auth shared via `~/.pi/agent/auth.json`)
//! and local/paired models from Omarchy's engine (`omarchy_engine.rs`).
//! Ghost runs every tool (`bash`, `question`, and handoff's notes-only `read`,
//! `edit`, `write`) directly in Rust and owns the conversation loop.
use crate::abort::Abort;
use crate::env::Env;
use crate::omarchy_engine::{Engine, EngineEndpoint};
use crate::process::{ProcessOptions, run_process, signal_name};
use crate::sidecars::QuestionOption;
use crate::turn::{Answerer, Answering, NO_MODEL, PassEvent, PassInput, PassTools, characters, local_tools, printed};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// The latest output a running command shows: more than any card displays.
const LATEST_CHARS: usize = 4_000;
/// Live command output update throttle.
const OUTPUT_UPDATE: Duration = Duration::from_millis(100);
/// Maximum lines kept inline from one bash command result (CONTRACTS.md "Local model").
const BASH_MAX_LINES: usize = 2_000;
/// Maximum bytes kept inline from one bash command result.
const BASH_MAX_BYTES: usize = 50 * 1024;
/// Maximum bytes kept from provider bridge stderr for error reporting.
const BRIDGE_STDERR_TAIL: usize = 8_192;

/// What a cloud model's failure is followed by: another model, or a sign-in.
/// A conversation that is too long is not helped by either, and a model on this machine is Omarchy's to set up.
pub(crate) const WAY_OUT: &str = "To use another model, run `ghost model <provider>/<model>` (`ghost model list` shows them). To sign in to a provider, run `ghost model login <provider>`.";
/// What a cloud decision model's failure is followed by.
const DECISION_WAY_OUT: &str = "To use another decision model, run `ghost decide model <provider>/<model>` (`ghost decide model list` shows them). To sign in to a provider, run `ghost model login <provider>`.";
const DEFAULT_LLAMA_BASE_URL: &str = "http://127.0.0.1:9931";
const LOCAL_DECISION_PROBE_TTL: Duration = Duration::from_secs(5);

/// Locate Ghost's bundled `provider.mjs` script.
///
/// Order: `$GHOST_PROVIDER` (explicit override), paths relative to the running
/// executable (dev checkout or installed prefix), `/usr/share/ghost/provider.mjs`,
/// and (in tests) the workspace's `packages/provider/dist/provider.mjs`.
pub(crate) fn find_provider_script(env: &Env) -> Option<PathBuf> {
    if let Some(explicit) = crate::env::var(env, "GHOST_PROVIDER") {
        return Some(PathBuf::from(explicit));
    }
    let exe = crate::running_source::running_executable();
    if let Some(dir) = exe.parent() {
        for rel in [
            Path::new("provider.mjs"),
            Path::new("../share/ghost/provider.mjs"),
            Path::new("../../packages/provider/dist/provider.mjs"),
            Path::new("../../../packages/provider/dist/provider.mjs"),
        ] {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let installed = PathBuf::from("/usr/share/ghost/provider.mjs");
    if installed.is_file() {
        return Some(installed);
    }
    #[cfg(test)]
    {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../provider/dist/provider.mjs");
        if workspace.is_file() {
            return Some(workspace);
        }
    }
    None
}

/// Locate the `node` runtime used to execute `provider.mjs`.
pub(crate) fn find_node(env: &Env) -> Option<PathBuf> {
    if let Some(explicit) = crate::env::var(env, "GHOST_NODE") {
        return Some(PathBuf::from(explicit));
    }
    crate::env::which("node", env)
}

/// Persistent `node provider.mjs serve` process demultiplexing concurrent requests by `id`.
struct RunningBridge {
    child: Child,
    pid: u32,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<String, mpsc::Sender<Value>>>>,
    stderr_tail: Arc<Mutex<String>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
}

impl RunningBridge {
    fn spawn(node: &Path, script: &Path, env: &Env) -> Result<Self, String> {
        let mut command = Command::new(node);
        command
            .args([script.to_string_lossy().as_ref(), "serve"])
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().map_err(|error| format!("provider bridge could not start ({}): {error}", node.display()))?;
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| "provider bridge stdin unavailable".to_string())?));
        let stdout = child.stdout.take().ok_or_else(|| "provider bridge stdout unavailable".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "provider bridge stderr unavailable".to_string())?;
        let pending: Arc<Mutex<HashMap<String, mpsc::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));

        // Drain stderr continuously so the child can never stall on a full pipe.
        let tail_sink = stderr_tail.clone();
        std::thread::spawn(move || {
            let mut reader = stderr;
            let mut buf = [0u8; 4096];
            while let Ok(read) = reader.read(&mut buf) {
                if read == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buf[..read]);
                let mut tail = tail_sink.lock().unwrap();
                tail.push_str(&text);
                if tail.len() > BRIDGE_STDERR_TAIL {
                    let mut cut = tail.len() - BRIDGE_STDERR_TAIL;
                    while !tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    tail.drain(..cut);
                }
            }
        });

        // Demultiplex JSONL responses from stdout to waiting callers by request id.
        let pending_reader = pending.clone();
        let alive_reader = alive.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(event) = serde_json::from_str::<Value>(trimmed) else { continue };
                        let Some(id) = event["id"].as_str() else { continue };
                        let sender = pending_reader.lock().unwrap().get(id).cloned();
                        if let Some(sender) = sender {
                            let _ = sender.send(event);
                        }
                    }
                }
            }
            alive_reader.store(false, std::sync::atomic::Ordering::SeqCst);
            // Drop all senders so blocked callers wake immediately on child exit.
            pending_reader.lock().unwrap().clear();
        });

        Ok(Self { child, pid, stdin, pending, stderr_tail, alive })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn write_json(&self, value: &Value) -> Result<(), String> {
        let mut line = value.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().unwrap();
        stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush()).map_err(|error| format!("provider bridge write failed: {error}"))
    }

    fn stderr_summary(&self) -> String {
        self.stderr_tail.lock().unwrap().trim().to_string()
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        // Signal the child's process group cleanly, then SIGKILL if it refuses to exit.
        // SAFETY: plain syscall on a process group this struct spawned.
        unsafe {
            libc::kill(-(self.pid as i32), libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if Instant::now() >= deadline => {
                    // SAFETY: plain syscall on the same spawned process group.
                    unsafe {
                        libc::kill(-(self.pid as i32), libc::SIGKILL);
                    }
                    let _ = self.child.wait();
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

struct PendingGuard {
    pending: Arc<Mutex<HashMap<String, mpsc::Sender<Value>>>>,
    id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

struct Bridge {
    node: Option<PathBuf>,
    script: Option<PathBuf>,
    env: Env,
    running: Mutex<Option<Arc<RunningBridge>>>,
}

impl Bridge {
    fn new(node: Option<PathBuf>, script: Option<PathBuf>, env: Env) -> Self {
        Self { node, script, env, running: Mutex::new(None) }
    }

    fn ensure(&self) -> Result<Arc<RunningBridge>, String> {
        let mut slot = self.running.lock().unwrap();
        if let Some(bridge) = slot.as_ref()
            && bridge.is_alive()
        {
            return Ok(bridge.clone());
        }
        let node = self.node.as_ref().ok_or_else(|| "node is not installed: install `nodejs` to run Ghost's provider bridge.".to_string())?;
        let script = self.script.as_ref().ok_or_else(|| "Ghost's provider bridge (`provider.mjs`) was not found.".to_string())?;
        if !script.is_file() {
            return Err(format!("Ghost's provider bridge could not be found at {}.", script.display()));
        }
        let fresh = Arc::new(RunningBridge::spawn(node, script, &self.env)?);
        *slot = Some(fresh.clone());
        Ok(fresh)
    }

    /// Send one request and deliver streamed events to `on_event` until a terminal event (`done`, `model_info`, `error`).
    fn call(&self, mut payload: Value, abort: &Abort, mut on_event: impl FnMut(&Value)) -> Result<Value, String> {
        if abort.is_aborted() {
            return Ok(json!({ "type": "done", "message": { "stopReason": "aborted" } }));
        }
        let bridge = self.ensure()?;
        let id = crate::random::uuid();
        payload["id"] = Value::String(id.clone());
        let (tx, rx) = mpsc::channel();
        bridge.pending.lock().unwrap().insert(id.clone(), tx);
        let _guard = PendingGuard { pending: bridge.pending.clone(), id: id.clone() };

        // Forward turn aborts to the bridge so the in-flight HTTP stream cancels immediately.
        let abort_stdin = bridge.stdin.clone();
        let abort_target = id.clone();
        let _on_abort = abort.on_abort(move || {
            let mut line = json!({ "id": format!("abort-{abort_target}"), "type": "abort", "targetId": abort_target }).to_string();
            line.push('\n');
            if let Ok(mut stdin) = abort_stdin.lock() {
                let _ = stdin.write_all(line.as_bytes());
                let _ = stdin.flush();
            }
        });

        if let Err(error) = bridge.write_json(&payload) {
            let stderr = bridge.stderr_summary();
            return Err(if stderr.is_empty() { error } else { format!("{error}: {stderr}") });
        }

        let mut aborted_at: Option<Instant> = None;
        loop {
            let wait = if abort.is_aborted() {
                let since = *aborted_at.get_or_insert_with(Instant::now);
                let left = Duration::from_secs(2).saturating_sub(since.elapsed());
                if left.is_zero() {
                    return Ok(json!({ "type": "done", "message": { "stopReason": "aborted" } }));
                }
                left.min(Duration::from_millis(50))
            } else {
                Duration::from_millis(50)
            };
            match rx.recv_timeout(wait) {
                Ok(event) => {
                    let kind = event["type"].as_str().unwrap_or_default();
                    if matches!(kind, "done" | "model_info" | "classifier_info" | "local_decision_probe" | "classify_done" | "pong" | "error") {
                        return Ok(event);
                    }
                    on_event(&event);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if abort.is_aborted() {
                        return Ok(json!({ "type": "done", "message": { "stopReason": "aborted" } }));
                    }
                    let stderr = bridge.stderr_summary();
                    return Err(if stderr.is_empty() { "Provider bridge stopped unexpectedly.".to_string() } else { failure(&stderr) });
                }
            }
        }
    }
}

/// Cached metadata for the currently selected cloud model, tied to the model choice string.
struct SeenCloud {
    chosen: Option<String>,
    info: Option<Option<(String, u64)>>,
}

#[derive(Clone)]
struct LocalDecisionProbe {
    model: String,
    name: String,
    api: String,
    endpoint: String,
    context: Option<u64>,
}

struct SeenDecision {
    chosen: Option<String>,
    info: Option<Option<(String, Option<u64>)>>,
    local_probed_at: Option<Instant>,
    local_probe: Option<LocalDecisionProbe>,
}

/// Fast TCP reachability check for `LLAMA_BASE_URL` (default `http://127.0.0.1:9931`) so `GET /api/ghost`
/// and `state.json` never spawn the Node provider bridge when no local llama.cpp server is listening.
fn llama_port_reachable(env: &Env) -> bool {
    let raw = crate::env::var(env, "LLAMA_BASE_URL").unwrap_or(DEFAULT_LLAMA_BASE_URL);
    let (default_port, rest) = if let Some(rest) = raw.strip_prefix("https://") {
        (443u16, rest)
    } else if let Some(rest) = raw.strip_prefix("http://") {
        (80u16, rest)
    } else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return false;
    }
    let addr_text = if authority.contains(':') { authority.to_string() } else { format!("{authority}:{default_port}") };
    let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&addr_text) else {
        return false;
    };
    addrs.into_iter().take(2).any(|addr| std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok())
}

/// Ghost's native answerer: runs the Rust tool loop over `@earendil-works/pi-ai` (`provider.mjs`).
pub struct ProviderAnswerer {
    /// Selected cloud model (`"<provider>/<model>"`), or `None` to answer on Omarchy's local engine.
    pub named: Mutex<Option<String>>,
    /// Selected decision model (`"<provider>/<model>"`, including `"llama.cpp/<model>"`), or `None` for local auto.
    pub decision_named: Mutex<Option<String>>,
    /// Omarchy's engine: a text model set up with it answers when `named` is `None`.
    pub engine: Option<Engine>,
    bridge: Bridge,
    seen: Mutex<SeenCloud>,
    decision_seen: Mutex<SeenDecision>,
}

enum Target {
    Cloud(String),
    Local(EngineEndpoint),
}

impl Target {
    fn json(&self) -> (bool, Value) {
        match self {
            Self::Cloud(spec) => (true, json!({ "kind": "cloud", "model": spec })),
            Self::Local(ep) => (
                false,
                json!({
                    "kind": "local",
                    "endpoint": ep.url,
                    "apiKey": ep.api_key,
                    "model": ep.model_id,
                    "name": ep.name,
                    "context": ep.context,
                }),
            ),
        }
    }
}

impl ProviderAnswerer {
    pub fn new(node: Option<PathBuf>, script: Option<PathBuf>, env: Env) -> Self {
        Self {
            named: Mutex::new(None),
            decision_named: Mutex::new(None),
            engine: None,
            bridge: Bridge::new(node, script, env),
            seen: Mutex::new(SeenCloud { chosen: None, info: None }),
            decision_seen: Mutex::new(SeenDecision { chosen: None, info: None, local_probed_at: None, local_probe: None }),
        }
    }

    pub fn discover(env: Env) -> Self {
        let node = find_node(&env);
        let script = find_provider_script(&env);
        Self::new(node, script, env)
    }

    fn with_target<T>(&self, on_loading: Option<&dyn Fn()>, abort: &Abort, answer: impl FnOnce(Target) -> Result<T, String>) -> Result<T, String> {
        let cloud_model = self.named.lock().unwrap().clone();
        if let Some(cloud_model) = cloud_model {
            return answer(Target::Cloud(cloud_model));
        }
        if let Some((engine, model)) = self.engine.as_ref().and_then(|engine| Some((engine, engine.model()?))) {
            let (endpoint, _held) = engine.acquire(&model, on_loading, abort)?;
            return answer(Target::Local(endpoint));
        }
        Err(NO_MODEL.to_string())
    }

    /// Ask the provider bridge for a cloud model's display name and context window, cached by `<provider>/<model>`.
    fn cloud_model_info(&self, spec: &str) -> Option<(String, u64)> {
        {
            let seen = self.seen.lock().unwrap();
            if seen.chosen.as_deref() == Some(spec)
                && let Some(info) = &seen.info
            {
                return info.clone();
            }
        }
        let reply = self.bridge.call(json!({ "type": "model_info", "model": spec }), &Abort::new(), |_| {}).ok()?;
        let probed = reply["found"].as_bool().filter(|found| *found).and_then(|_| {
            let name = reply["name"].as_str().filter(|name| !name.is_empty())?.to_string();
            let context = reply["context"].as_u64().unwrap_or(crate::config::DEFAULT_CONTEXT);
            Some((name, context))
        });
        let mut seen = self.seen.lock().unwrap();
        if self.named.lock().unwrap().as_deref() == Some(spec) {
            seen.chosen = Some(spec.to_string());
            seen.info = Some(probed.clone());
        }
        probed
    }

    /// Ask the provider bridge for a decision model's display name and context window, cached by `<provider>/<model>`.
    fn classifier_info(&self, spec: &str) -> Option<(String, Option<u64>)> {
        {
            let seen = self.decision_seen.lock().unwrap();
            if seen.chosen.as_deref() == Some(spec)
                && let Some(info) = &seen.info
            {
                return info.clone();
            }
        }
        let reply = self.bridge.call(json!({ "type": "classifier_info", "model": spec }), &Abort::new(), |_| {}).ok()?;
        let probed = reply["found"].as_bool().filter(|found| *found).and_then(|_| {
            let name = reply["name"].as_str().filter(|name| !name.is_empty())?.to_string();
            Some((name, reply["context"].as_u64()))
        });
        let mut seen = self.decision_seen.lock().unwrap();
        if self.decision_named.lock().unwrap().as_deref() == Some(spec) {
            seen.chosen = Some(spec.to_string());
            seen.info = Some(probed.clone());
        }
        probed
    }

    /// Probe the local llama.cpp server/router (`LLAMA_BASE_URL`, default `http://127.0.0.1:9931`) for a decision
    /// or chat model. Skips spawning the provider bridge when nothing is listening on that port.
    fn local_decision_probe(&self, fresh: bool) -> Option<LocalDecisionProbe> {
        if !fresh {
            let seen = self.decision_seen.lock().unwrap();
            if seen.local_probed_at.is_some_and(|at| at.elapsed() < LOCAL_DECISION_PROBE_TTL) {
                return seen.local_probe.clone();
            }
        }
        let probed = if llama_port_reachable(&self.bridge.env) {
            self.bridge
                .call(json!({ "type": "local_decision_probe" }), &Abort::new(), |_| {})
                .ok()
                .filter(|reply| reply["found"] == Value::Bool(true))
                .and_then(|reply| {
                    Some(LocalDecisionProbe {
                        model: reply["model"].as_str()?.to_string(),
                        name: reply["name"].as_str().unwrap_or_default().to_string(),
                        api: reply["api"].as_str()?.to_string(),
                        endpoint: reply["endpoint"].as_str()?.to_string(),
                        context: reply["context"].as_u64(),
                    })
                })
        } else {
            None
        };
        let mut seen = self.decision_seen.lock().unwrap();
        seen.local_probed_at = Some(Instant::now());
        seen.local_probe = probed.clone();
        probed
    }
}

/// Convert Ghost's conversation log replay (`turn::conversation_messages`) plus the current prompt
/// into `@earendil-works/pi-ai` `Message[]`.
pub(crate) fn to_provider_messages(history: &[Value], prompt: &str) -> Vec<Value> {
    let text = |content: &str| json!([{ "type": "text", "text": content }]);
    let zero_usage = json!({
        "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
    });
    let mut messages = Vec::with_capacity(history.len() + usize::from(!prompt.is_empty()));
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for message in history {
        let content = message["content"].as_str().unwrap_or_default();
        match message["role"].as_str() {
            Some("user") => {
                messages.push(json!({ "role": "user", "content": text(content), "timestamp": 0 }));
            }
            Some("assistant") => {
                let mut parts = if content.is_empty() { Vec::new() } else { vec![json!({ "type": "text", "text": content })] };
                let calls = message.get("tool_calls").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
                for call in calls {
                    let (id, name) = (call["id"].as_str().unwrap_or_default(), call["function"]["name"].as_str().unwrap_or_default());
                    tool_names.insert(id.to_string(), name.to_string());
                    let arguments =
                        call["function"]["arguments"].as_str().and_then(|raw| serde_json::from_str::<Value>(raw).ok()).unwrap_or_else(|| json!({}));
                    parts.push(json!({ "type": "toolCall", "id": id, "name": name, "arguments": arguments }));
                }
                messages.push(json!({
                    "role": "assistant",
                    "content": parts,
                    "api": "openai-completions",
                    "provider": "ghost",
                    "model": "ghost",
                    "usage": zero_usage,
                    "stopReason": if calls.is_empty() { "stop" } else { "toolUse" },
                    "timestamp": 0,
                }));
            }
            Some("tool") => {
                let id = message["tool_call_id"].as_str().unwrap_or_default();
                messages.push(json!({
                    "role": "toolResult",
                    "toolCallId": id,
                    "toolName": tool_names.get(id).map_or("bash", String::as_str),
                    "content": text(content),
                    "isError": false,
                    "timestamp": 0,
                }));
            }
            _ => {}
        }
    }
    if !prompt.is_empty() {
        messages.push(json!({ "role": "user", "content": text(prompt), "timestamp": 0 }));
    }
    messages
}

/// Tools declared for a pass, in `@earendil-works/pi-ai`'s `Tool[]` shape.
fn provider_tools(tools: &PassTools) -> Vec<Value> {
    match tools {
        PassTools::Turn => local_tools()
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                let func = &entry["function"];
                json!({
                    "name": func["name"],
                    "description": func["description"].as_str().unwrap_or(""),
                    "parameters": func["parameters"],
                })
            })
            .collect(),
        PassTools::Notes(_) => vec![
            json!({
                "name": "read",
                "description": "",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "offset": { "type": "number" },
                        "limit": { "type": "number" },
                    },
                    "required": ["path"],
                },
            }),
            json!({
                "name": "edit",
                "description": "",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "oldText": { "type": "string" },
                                    "newText": { "type": "string" },
                                },
                                "required": ["oldText", "newText"],
                            },
                        },
                    },
                    "required": ["path", "edits"],
                },
            }),
            json!({
                "name": "write",
                "description": "",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                    },
                    "required": ["path", "content"],
                },
            }),
        ],
    }
}

/// Append a 75%-context handoff hint to the last message copy for one request without mutating conversation history.
fn with_handoff_hint(messages: &[Value], tokens: u64, context_window: u64) -> Vec<Value> {
    let mut sent = messages.to_vec();
    if context_window == 0 || tokens * 4 < context_window * 3 {
        return sent;
    }
    let pct = ((tokens as f64 / context_window as f64) * 100.0).round() as u64;
    let told = json!({ "type": "text", "text": format!("Your context is {pct}% full. Consider a handoff: `ghost handoff`.") });
    if let Some(last) = sent.last_mut()
        && last["role"] == "user"
        && let Some(parts) = last["content"].as_array_mut()
    {
        parts.push(told);
    } else {
        sent.push(json!({ "role": "user", "content": [told], "timestamp": 0 }));
    }
    sent
}

/// Provider failure normalized for a turn: context overflow starts with `turn::NO_FIT`,
/// provider JSON refusals surface their `message`, and JS stacks are stripped.
pub(crate) fn failure(message: &str) -> String {
    let lower = message.to_lowercase();
    let message = message.split("; stack=").next().unwrap_or(message).trim();
    if lower.contains("context") && ["exceed", "too long", "too large", "n_ctx", "overflow"].iter().any(|sign| lower.contains(sign)) {
        format!("{} ({message}).", crate::turn::NO_FIT)
    } else {
        let said = message.find('{').and_then(|at| serde_json::from_str::<Value>(&message[at..]).ok()).and_then(|body| {
            let text = body["error"]["message"].as_str().or_else(|| body["message"].as_str())?.trim().to_string();
            (!text.is_empty()).then_some(text)
        });
        said.unwrap_or_else(|| message.to_string())
    }
}

pub(crate) fn with_way_out(failed: String, cloud: bool) -> String {
    if cloud && !failed.starts_with(crate::turn::NO_FIT) { format!("{failed}\n\n{WAY_OUT}") } else { failed }
}

/// Format a provider retry event: `"Retrying, 2 of 3: 529 overloaded"`.
pub(crate) fn retrying(event: &Value) -> String {
    let count = match (event["attempt"].as_u64(), event["maxAttempts"].as_u64()) {
        (Some(attempt), Some(most)) => format!(", {attempt} of {most}"),
        (Some(attempt), None) => format!(", {attempt}"),
        _ => String::new(),
    };
    let why = failure(event["errorMessage"].as_str().unwrap_or_default().trim());
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    if why.is_empty() { format!("Retrying{count}…") } else { format!("Retrying{count}: {}", crate::text::prefix(&why, 160)) }
}

/// Prompt token count from a llama.cpp context refusal, when present.
pub(crate) fn asked_tokens(error: &str) -> Option<u64> {
    let refusal = serde_json::from_str::<Value>(&error[error.find('{')?..]).ok()?;
    refusal["n_prompt_tokens"].as_u64().or_else(|| refusal["error"]["n_prompt_tokens"].as_u64())
}

// ── Streaming preview extraction for `question` tool calls ───────────────

/// What a `question` call shows the owner, as far as its arguments have been written: what they must read to
/// decide, where the call has any, and under it the question.
///
/// Nothing is shown before it is known what comes first. A preview is shown above its question, so a question
/// written first waits for the call to end: a preview may still follow it.
pub(crate) fn asked_so_far(arguments: &str) -> String {
    match (key(arguments, "preview"), key(arguments, "question")) {
        (Some(preview), question) if question.is_none_or(|question| preview < question) => {
            asked(&written_so_far(arguments, "preview"), &written_so_far(arguments, "question"))
        }
        _ => String::new(),
    }
}

fn key(arguments: &str, name: &str) -> Option<usize> {
    let quoted = format!("\"{name}\"");
    arguments.match_indices(&quoted).find_map(|(at, _)| {
        let after = &arguments[at + quoted.len()..];
        let value = after.trim_start().strip_prefix(':')?;
        Some(arguments.len() - value.len())
    })
}

fn asked(preview: &str, question: &str) -> String {
    match (preview.trim().is_empty(), question.is_empty()) {
        (true, _) => question.to_string(),
        // Space at its end is held back until what follows it is known.
        (false, true) => preview.trim_end().to_string(),
        (false, false) => format!("{}\n\n{question}", preview.trim_end()),
    }
}

#[cfg(test)]
pub(crate) fn question_so_far(arguments: &str) -> String {
    written_so_far(arguments, "question")
}

pub(crate) fn written_so_far(arguments: &str, name: &str) -> String {
    let Some(value) = key(arguments, name).and_then(|at| arguments[at..].trim_start().strip_prefix('"')) else { return String::new() };
    let mut end = value.len();
    let mut escaped = false;
    for (at, character) in value.char_indices() {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => {
                end = at;
                break;
            }
            _ => {}
        }
    }
    let mut written = &value[..end];
    for _ in 0..4 {
        if let Ok(text) = serde_json::from_str::<String>(&format!("\"{written}\"")) {
            return text;
        }
        match written.rfind('\\') {
            Some(at) => written = &written[..at],
            None => break,
        }
    }
    String::new()
}

// ── Native Rust tool execution ─────────────────────────────────────────

/// Keep the tail of `output` within `BASH_MAX_LINES` lines and `BASH_MAX_BYTES` bytes.
/// When anything is cut, write the full output to a private temp file and name it.
pub(crate) fn bound_bash_output(output: &str) -> String {
    let line_count = output.lines().count();
    if line_count <= BASH_MAX_LINES && output.len() <= BASH_MAX_BYTES {
        return output.to_string();
    }
    let mut kept_lines: Vec<&str> = Vec::new();
    let mut bytes = 0usize;
    for line in output.lines().rev() {
        let extra = line.len() + usize::from(!kept_lines.is_empty());
        if kept_lines.len() >= BASH_MAX_LINES || (bytes + extra > BASH_MAX_BYTES && !kept_lines.is_empty()) {
            break;
        }
        kept_lines.push(line);
        bytes += extra;
    }
    kept_lines.reverse();
    let mut tail = kept_lines.join("\n");
    if tail.len() > BASH_MAX_BYTES {
        let mut cut = tail.len() - BASH_MAX_BYTES;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail = tail[cut..].to_string();
    }
    let spill = std::env::temp_dir().join(format!("ghost-bash-{}.log", crate::random::uuid()));
    let saved = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&spill)
        .and_then(|mut file| file.write_all(output.as_bytes()))
        .is_ok();
    let header = if saved {
        format!(
            "[Showing last {} lines ({} bytes) of {} lines ({} bytes). Full output: {}]\n",
            kept_lines.len(),
            tail.len(),
            line_count,
            output.len(),
            spill.display()
        )
    } else {
        format!("[Showing last {} lines ({} bytes) of {} lines ({} bytes).]\n", kept_lines.len(), tail.len(), line_count, output.len())
    };
    format!("{header}{tail}")
}

/// Run one `bash` tool call in `input.cwd`, streaming live output updates and bounding the final result.
fn execute_bash(id: &str, args: &Value, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> (bool, String, bool) {
    let Some(command) = args.get("command").and_then(Value::as_str).filter(|cmd| !cmd.trim().is_empty()) else {
        return (true, r#"The arguments were not {"command": "…"}; nothing was run."#.to_string(), false);
    };
    let mut raw = String::new();
    let mut last_update = Instant::now() - OUTPUT_UPDATE;
    let exit = run_process(
        ProcessOptions {
            argv: &["bash", "-c", command],
            cwd: &input.cwd,
            env: &input.env,
            abort: &input.abort,
            timeout: None,
            stdin: None,
            merge_stderr: true,
            tick: false,
        },
        |chunk| {
            raw.push_str(chunk);
            if last_update.elapsed() >= OUTPUT_UPDATE {
                last_update = Instant::now();
                on_event(PassEvent::ToolUpdate { id: id.to_string(), output: crate::text::suffix(&raw, LATEST_CHARS).to_string() });
            }
        },
    );
    if input.abort.is_aborted() {
        return (true, "Command aborted.".to_string(), false);
    }
    if let Some(error) = exit.spawn_error {
        return (true, format!("Command could not start: {error}"), true);
    }
    let mut bounded = bound_bash_output(&raw);
    let (is_error, status_line) = match (exit.code, exit.signal) {
        (Some(0), _) => (false, None),
        (Some(code), _) => (true, Some(format!("Command exited with code {code}"))),
        (None, Some(sig)) => (true, Some(format!("Command killed by {}", signal_name(sig)))),
        (None, None) => (true, Some("Command failed".to_string())),
    };
    if let Some(line) = status_line {
        let trimmed = bounded.trim_end_matches('\n');
        bounded = if trimmed.is_empty() { line } else { format!("{trimmed}\n\n{line}") };
    }
    (is_error, bounded, true)
}

/// Resolve a file path strictly inside `notes_dir`, blocking `..` escapes and symlinks pointing outside.
fn resolve_note_path(notes_dir: &Path, raw: &Value) -> Result<PathBuf, String> {
    let Some(raw) = raw.as_str().map(str::trim).filter(|path| !path.is_empty()) else {
        return Err("The path names no file.".to_string());
    };
    let root = std::fs::canonicalize(notes_dir).unwrap_or_else(|_| lexical_normalize(notes_dir));
    let candidate = if Path::new(raw).is_absolute() { lexical_normalize(Path::new(raw)) } else { lexical_normalize(&root.join(raw)) };
    let refuse = || Err(format!("Only the files of {} can be read or written here.", notes_dir.display()));
    let rel = candidate.strip_prefix(&root).map_err(|_| ()).or_else(|()| {
        let logical = lexical_normalize(notes_dir);
        candidate.strip_prefix(&logical).map_err(|_| ())
    });
    let Ok(rel) = rel else { return refuse() };
    if rel.as_os_str().is_empty() {
        return refuse();
    }
    let resolved = root.join(rel);
    // Check that no existing ancestor or target is a symlink escaping `root` (including dangling symlinks).
    let mut prefix = resolved.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while std::fs::symlink_metadata(prefix).is_err() {
        let Some(name) = prefix.file_name() else { break };
        tail.push(name.to_os_string());
        let Some(parent) = prefix.parent() else { break };
        prefix = parent;
    }
    if let Ok(meta) = std::fs::symlink_metadata(prefix)
        && meta.file_type().is_symlink()
        && std::fs::canonicalize(prefix).is_err()
    {
        return refuse();
    }
    if let Ok(canon) = std::fs::canonicalize(prefix) {
        if !canon.starts_with(&root) {
            return refuse();
        }
        let mut rebuilt = canon;
        for part in tail.into_iter().rev() {
            rebuilt.push(part);
        }
        if !rebuilt.starts_with(&root) || rebuilt == root {
            return refuse();
        }
        return Ok(rebuilt);
    }
    Ok(resolved)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn execute_notes_tool(notes_dir: &Path, name: &str, args: &Value) -> (bool, String) {
    match name {
        "read" => {
            let path = match resolve_note_path(notes_dir, &args["path"]) {
                Ok(path) => path,
                Err(message) => return (true, message),
            };
            let content = match std::fs::read_to_string(&path) {
                Ok(content) => content,
                Err(error) => return (true, format!("Could not read {}: {error}", path.display())),
            };
            let offset = args["offset"].as_u64().map(|n| n.saturating_sub(1) as usize);
            let limit = args["limit"].as_u64().map(|n| n as usize);
            if offset.is_none() && limit.is_none() {
                return (false, content);
            }
            let lines: Vec<&str> = content.lines().collect();
            let start = offset.unwrap_or(0).min(lines.len());
            let end = limit.map_or(lines.len(), |n| start.saturating_add(n).min(lines.len()));
            (false, lines[start..end].join("\n"))
        }
        "write" => {
            let path = match resolve_note_path(notes_dir, &args["path"]) {
                Ok(path) => path,
                Err(message) => return (true, message),
            };
            let Some(content) = args["content"].as_str() else {
                return (true, "The arguments did not include \"content\".".to_string());
            };
            // A document written empty is deleted: there is no shell to remove it with.
            if content.trim().is_empty() {
                if path.exists()
                    && let Err(error) = std::fs::remove_file(&path)
                {
                    return (true, format!("Could not delete {}: {error}", path.display()));
                }
                return (false, "Deleted.".to_string());
            }
            if let Some(parent) = path.parent()
                && let Err(error) = std::fs::create_dir_all(parent)
            {
                return (true, format!("Could not create {}: {error}", parent.display()));
            }
            match std::fs::write(&path, content) {
                Ok(()) => (false, format!("Wrote {} bytes.", content.len())),
                Err(error) => (true, format!("Could not write {}: {error}", path.display())),
            }
        }
        "edit" => {
            let path = match resolve_note_path(notes_dir, &args["path"]) {
                Ok(path) => path,
                Err(message) => return (true, message),
            };
            let mut text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => return (true, format!("Could not read {}: {error}", path.display())),
            };
            let edits: Vec<(&str, &str)> = if let Some(list) = args["edits"].as_array() {
                let mut pairs = Vec::with_capacity(list.len());
                for item in list {
                    let (Some(old), Some(new)) = (item["oldText"].as_str(), item["newText"].as_str()) else {
                        return (true, "Each edit needs \"oldText\" and \"newText\".".to_string());
                    };
                    pairs.push((old, new));
                }
                pairs
            } else if let (Some(old), Some(new)) = (args["oldText"].as_str(), args["newText"].as_str()) {
                vec![(old, new)]
            } else {
                return (true, "The arguments did not include \"edits\".".to_string());
            };
            if edits.is_empty() {
                return (true, "No edits provided.".to_string());
            }
            for (old, new) in edits {
                if old.is_empty() {
                    return (true, "oldText must not be empty.".to_string());
                }
                let matches: Vec<_> = text.match_indices(old).collect();
                match matches.as_slice() {
                    [] => return (true, format!("Could not find text to replace in {}.", path.display())),
                    [(at, _)] => {
                        let mut next = String::with_capacity(text.len() - old.len() + new.len());
                        next.push_str(&text[..*at]);
                        next.push_str(new);
                        next.push_str(&text[*at + old.len()..]);
                        text = next;
                    }
                    _ => return (true, format!("Found {} matches for oldText in {}; provide more context.", matches.len(), path.display())),
                }
            }
            match std::fs::write(&path, &text) {
                Ok(()) => (false, "Edited.".to_string()),
                Err(error) => (true, format!("Could not write {}: {error}", path.display())),
            }
        }
        other => (true, format!("There is no tool named {other}; the tools are read, edit and write.")),
    }
}

/// Remove thinking blocks from an assistant message for local models so intra-pass rounds match replayed history byte for byte.
fn strip_thinking(mut message: Value) -> Value {
    if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
        parts.retain(|part| part["type"] != "thinking");
    }
    message
}

struct RoundCall {
    id: String,
    name: String,
    args: Value,
    arguments_error: Option<String>,
}

impl Answerer for ProviderAnswerer {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let events = std::cell::RefCell::new(on_event);
        let loading = || (events.borrow_mut())(PassEvent::Thinking { block: "load".to_string(), delta: "Loading the local model…".to_string() });

        self.with_target(Some(&loading), &input.abort, |target| {
            let (is_cloud, target_json) = target.json();
            let context_window = match &target {
                Target::Cloud(spec) => self.cloud_model_info(spec).map_or(crate::config::DEFAULT_CONTEXT, |(_, ctx)| ctx),
                Target::Local(ep) => ep.context,
            };

            let system_prompt = input.persona.trim_end().to_string();
            let tools = provider_tools(&input.tools);
            let mut messages = to_provider_messages(&input.history, &input.prompt);
            let mut chars = system_prompt.len() + characters(&input.history) + input.prompt.len();
            let mut last_tokens: Option<u64> = None;
            let mut round = 0usize;

            loop {
                if input.abort.is_aborted() {
                    return Ok(());
                }
                round += 1;
                let block = format!("r{round}");
                let sent_messages = if matches!(input.tools, PassTools::Turn) {
                    let est = last_tokens.unwrap_or((chars / 4) as u64);
                    with_handoff_hint(&messages, est, context_window)
                } else {
                    messages.clone()
                };

                let mut writing_question: Option<String> = None;
                let mut shown_question: Option<(String, String)> = None;
                let mut round_calls: Vec<RoundCall> = Vec::new();

                let request = json!({
                    "type": "stream",
                    "target": target_json,
                    "systemPrompt": system_prompt,
                    "messages": sent_messages,
                    "tools": tools,
                    "options": {
                        "retry": is_cloud,
                        "stripMaxTokens": !is_cloud,
                    },
                });

                let done = self.bridge.call(request, &input.abort, |event| {
                    let mut emit = events.borrow_mut();
                    match event["type"].as_str().unwrap_or_default() {
                        "text_delta" => {
                            if let Some(delta) = event["delta"].as_str().filter(|delta| !delta.is_empty()) {
                                chars += delta.len();
                                emit(PassEvent::Text { block: block.clone(), delta: delta.to_string() });
                            }
                        }
                        "thinking_delta" => {
                            if let Some(delta) = event["delta"].as_str().filter(|delta| !delta.is_empty()) {
                                emit(PassEvent::Thinking { block: block.clone(), delta: delta.to_string() });
                            }
                        }
                        "retry" => {
                            emit(PassEvent::Thinking { block: "load".to_string(), delta: retrying(event) });
                        }
                        "toolcall_start" => {
                            if event["toolName"] == "question" {
                                writing_question = Some(String::new());
                                let index = event["contentIndex"].as_u64().unwrap_or(0);
                                shown_question = Some((format!("q{round}-{index}"), String::new()));
                            }
                        }
                        "toolcall_delta" => {
                            if let (Some(delta), Some(written), Some((q_block, shown))) =
                                (event["delta"].as_str(), &mut writing_question, &mut shown_question)
                            {
                                written.push_str(delta);
                                let asked_text = asked_so_far(written);
                                if let Some(more) = asked_text.strip_prefix(shown.as_str()).filter(|more| !more.is_empty()) {
                                    emit(PassEvent::Text { block: q_block.clone(), delta: more.to_string() });
                                    *shown = asked_text;
                                }
                            }
                        }
                        "toolcall_end" => {
                            let id = event["toolCallId"].as_str().unwrap_or_default().to_string();
                            let name = event["toolName"].as_str().unwrap_or_default().to_string();
                            let args = if event["args"].is_object() { event["args"].clone() } else { json!({}) };
                            let arguments_error = event["argumentsError"].as_str().map(str::to_string);
                            round_calls.push(RoundCall { id, name, args, arguments_error });
                        }
                        _ => {}
                    }
                })?;

                if input.abort.is_aborted() {
                    return Ok(());
                }
                if done["type"] == "error" {
                    let message = done["error"].as_str().unwrap_or("The model failed.");
                    return Err(with_way_out(failure(message), is_cloud));
                }

                let message = &done["message"];
                let stop_reason = message["stopReason"].as_str().unwrap_or("error");
                let error_message = message["errorMessage"].as_str().map(str::to_string);
                let is_overflow = message["isOverflow"].as_bool().unwrap_or(false);

                if let Some(tokens) = error_message.as_deref().and_then(asked_tokens) {
                    last_tokens = Some(tokens);
                    (events.borrow_mut())(PassEvent::Context { tokens, characters: chars });
                }
                if let Some(tokens) = message["usage"]["totalTokens"].as_u64().filter(|tokens| *tokens > 0) {
                    last_tokens = Some(tokens);
                    let mut emit = events.borrow_mut();
                    emit(PassEvent::Context { tokens, characters: chars });
                    let count = |field: &str| message["usage"][field].as_u64().unwrap_or(0);
                    emit(PassEvent::Usage(crate::turn::Usage {
                        input: count("input"),
                        cache_read: count("cacheRead"),
                        cache_write: count("cacheWrite"),
                        output: count("output"),
                        cost: message["usage"]["cost"].as_f64().unwrap_or(0.0),
                    }));
                }

                if stop_reason == "aborted" {
                    return Ok(());
                }
                if stop_reason == "error" || is_overflow {
                    let raw_error = error_message.unwrap_or_else(|| "The model failed.".to_string());
                    let formatted = if is_overflow && !failure(&raw_error).starts_with(crate::turn::NO_FIT) {
                        format!("{} ({}).", crate::turn::NO_FIT, failure(&raw_error))
                    } else {
                        failure(&raw_error)
                    };
                    return Err(with_way_out(formatted, is_cloud));
                }

                // Append the assistant message for the next round if there are tool calls.
                if round_calls.is_empty() {
                    return Ok(());
                }
                let raw_message = &message["rawMessage"];
                if raw_message.is_object() {
                    let kept = if is_cloud { raw_message.clone() } else { strip_thinking(raw_message.clone()) };
                    messages.push(kept);
                }

                // Execute every tool call in order.
                for call in round_calls {
                    if input.abort.is_aborted() {
                        return Ok(());
                    }
                    chars += call.args.to_string().len();
                    (events.borrow_mut())(PassEvent::ToolStart { id: call.id.clone(), name: call.name.clone(), args: call.args.clone() });

                    let (is_error, plain_output, wrap_as_data, end_turn) = if let Some(err) = call.arguments_error {
                        (true, err, false, false)
                    } else {
                        match &input.tools {
                            PassTools::Notes(dir) => {
                                let (is_err, out) = execute_notes_tool(dir, &call.name, &call.args);
                                (is_err, out, false, false)
                            }
                            PassTools::Turn => match call.name.as_str() {
                                "bash" => {
                                    let (is_err, out, ran) = execute_bash(&call.id, &call.args, input, &mut **events.borrow_mut());
                                    if input.abort.is_aborted() {
                                        return Ok(());
                                    }
                                    (is_err, out, ran, false)
                                }
                                "question" => {
                                    let question = call.args["question"].as_str().unwrap_or_default().trim().to_string();
                                    let options: Vec<QuestionOption> =
                                        call.args["options"].as_array().into_iter().flatten().filter_map(QuestionOption::from_json).collect();
                                    if question.is_empty() {
                                        (
                                            true,
                                            r#"The arguments were not {"question": "…", "options": [{"label": "…"}]}; nothing was asked."#
                                                .to_string(),
                                            false,
                                            false,
                                        )
                                    } else if options.is_empty() {
                                        (true, "Error: No options provided".to_string(), false, false)
                                    } else {
                                        match (input.ask)(&question, &options) {
                                            Ok(()) => {
                                                let (q_block, shown) =
                                                    shown_question.take().unwrap_or_else(|| (format!("q-{}", call.id), String::new()));
                                                let preview = call.args["preview"].as_str().unwrap_or_default().trim();
                                                let whole = asked(preview, &question);
                                                let rest =
                                                    whole.strip_prefix(shown.trim_start()).unwrap_or(if shown.is_empty() { &whole } else { "" });
                                                let offered: Vec<String> =
                                                    options.iter().enumerate().map(|(index, option)| option.line(index)).collect();
                                                let between = if rest.is_empty() { "" } else { "\n\n" };
                                                (events.borrow_mut())(PassEvent::Text {
                                                    block: q_block,
                                                    delta: format!("{rest}{between}{}", offered.join("\n")),
                                                });
                                                (false, "Asked.".to_string(), false, true)
                                            }
                                            Err(message) => (true, format!("Nothing was asked: {message}"), false, true),
                                        }
                                    }
                                }
                                other => (true, format!("There is no tool named {other}; the tools are bash and question."), false, false),
                            },
                        }
                    };

                    let model_output = if wrap_as_data { printed(&plain_output) } else { plain_output.clone() };
                    chars += model_output.len();
                    (events.borrow_mut())(PassEvent::ToolEnd { id: call.id.clone(), is_error, output: plain_output });
                    if end_turn {
                        return Ok(());
                    }
                    messages.push(json!({
                        "role": "toolResult",
                        "toolCallId": call.id,
                        "toolName": call.name,
                        "content": [{ "type": "text", "text": model_output }],
                        "isError": is_error,
                        "timestamp": 0,
                    }));
                }
            }
        })
    }

    fn complete(&self, prompt: &str, abort: &Abort) -> Result<String, String> {
        const MAX_COMPLETE_BYTES: usize = 2 * 1024 * 1024;
        self.with_target(None, abort, |target| {
            let (is_cloud, target_json) = target.json();
            let mut answer = String::new();
            let request = json!({
                "type": "stream",
                "target": target_json,
                "systemPrompt": "",
                "messages": [{ "role": "user", "content": [{ "type": "text", "text": prompt }], "timestamp": 0 }],
                "tools": [],
                "options": {
                    "retry": is_cloud,
                    "stripMaxTokens": !is_cloud,
                },
            });
            let done = self.bridge.call(request, abort, |event| {
                if event["type"] == "text_delta"
                    && let Some(chunk) = event["delta"].as_str()
                    && answer.len() < MAX_COMPLETE_BYTES
                {
                    let take = MAX_COMPLETE_BYTES - answer.len();
                    if chunk.len() <= take {
                        answer.push_str(chunk);
                    } else {
                        let mut end = take;
                        while end > 0 && !chunk.is_char_boundary(end) {
                            end -= 1;
                        }
                        answer.push_str(&chunk[..end]);
                    }
                }
            })?;
            if abort.is_aborted() {
                return Err("Completion aborted.".to_string());
            }
            if done["type"] == "error" {
                return Err(with_way_out(failure(done["error"].as_str().unwrap_or("Completion failed.")), is_cloud));
            }
            let message = &done["message"];
            if message["stopReason"] == "error" {
                let err = message["errorMessage"].as_str().unwrap_or("Completion failed.");
                return Err(with_way_out(failure(err), is_cloud));
            }
            Ok(answer.trim().to_string())
        })
    }

    fn answering(&self) -> Option<Answering> {
        let chosen = self.named.lock().unwrap().clone();
        if let Some(spec) = chosen {
            let (name, context) = self.cloud_model_info(&spec).unzip();
            return Some(Answering { cloud: true, name, context, chosen: Some(spec) });
        }
        if let Some(model) = self.engine.as_ref().and_then(Engine::model) {
            return Some(Answering { cloud: false, name: Some(model.name), context: Some(model.context), chosen: None });
        }
        None
    }

    fn choose_cloud(&self, named: Option<String>) {
        let mut seen = self.seen.lock().unwrap();
        *self.named.lock().unwrap() = named;
        seen.chosen = None;
        seen.info = None;
    }

    fn deciding(&self) -> Option<Answering> {
        let chosen = self.decision_named.lock().unwrap().clone();
        if let Some(spec) = chosen {
            if crate::decision::is_local_decision_spec(&spec) {
                let fallback_name = spec.strip_prefix("llama.cpp/").unwrap_or(&spec).to_string();
                let (name, context) = if llama_port_reachable(&self.bridge.env) {
                    self.classifier_info(&spec).unwrap_or((fallback_name, None))
                } else {
                    (fallback_name, None)
                };
                return Some(Answering { cloud: false, name: Some(name), context, chosen: Some(spec) });
            }
            let (name, context) = match self.classifier_info(&spec) {
                Some((name, context)) => (Some(name), context),
                None => (None, None),
            };
            return Some(Answering { cloud: true, name, context, chosen: Some(spec) });
        }
        if let Some(probe) = self.local_decision_probe(false) {
            let name = if probe.name.is_empty() { probe.model } else { probe.name };
            return Some(Answering { cloud: false, name: Some(name), context: probe.context, chosen: None });
        }
        if let Some(model) = self.engine.as_ref().and_then(Engine::model) {
            return Some(Answering { cloud: false, name: Some(model.name), context: Some(model.context), chosen: None });
        }
        None
    }

    fn choose_decision(&self, named: Option<String>) {
        let mut seen = self.decision_seen.lock().unwrap();
        *self.decision_named.lock().unwrap() = named;
        seen.chosen = None;
        seen.info = None;
        seen.local_probed_at = None;
        seen.local_probe = None;
    }

    fn decide(&self, request: &crate::decision::DecisionRequest, abort: &Abort) -> Result<crate::decision::DecisionResponse, String> {
        let chosen = self.decision_named.lock().unwrap().clone();
        let mut _hold = None;
        let (is_cloud, target_json) = if let Some(spec) = chosen {
            if crate::decision::is_local_decision_spec(&spec) {
                if !llama_port_reachable(&self.bridge.env) {
                    return Err(format!("Local llama.cpp server is not reachable for \"{spec}\": start `llama serve` or check LLAMA_BASE_URL."));
                }
                let info = self.bridge.call(json!({ "type": "classifier_info", "model": spec }), abort, |_| {})?;
                if info["found"] != Value::Bool(true) {
                    return Err(format!(
                        "Decision model \"{spec}\" was not found on the local llama.cpp server. Run `ghost decide model list` to see available models."
                    ));
                }
                let model_id = spec.strip_prefix("llama.cpp/").unwrap_or(&spec);
                (
                    false,
                    json!({
                        "kind": "local_llama",
                        "provider": "llama.cpp",
                        "chosen": spec,
                        "model": model_id,
                        "name": info["name"],
                        "api": info["api"],
                        "endpoint": info["endpoint"],
                        "context": info["context"],
                    }),
                )
            } else {
                (true, json!({ "kind": "cloud", "model": spec }))
            }
        } else if let Some(probe) = self.local_decision_probe(true) {
            let chosen_label = format!("llama.cpp/{}", probe.model);
            (
                false,
                json!({
                    "kind": "local_llama",
                    "provider": "llama.cpp",
                    "chosen": chosen_label,
                    "model": probe.model,
                    "name": if probe.name.is_empty() { probe.model.clone() } else { probe.name },
                    "api": probe.api,
                    "endpoint": probe.endpoint,
                    "context": probe.context,
                }),
            )
        } else if let Some((engine, model)) = self.engine.as_ref().and_then(|engine| Some((engine, engine.model()?))) {
            let (ep, held) = engine.acquire(&model, None, abort)?;
            _hold = Some(held);
            (
                false,
                json!({
                    "kind": "local_llama",
                    "provider": "omarchy-local",
                    "chosen": ep.model_id,
                    "model": ep.model_id,
                    "name": ep.name,
                    "api": "llama-cpp-classify",
                    "endpoint": ep.url,
                    "apiKey": ep.api_key,
                    "context": ep.context,
                }),
            )
        } else {
            return Err(crate::decision::NO_DECISION_MODEL.to_string());
        };

        let items: Vec<Value> = request
            .items
            .iter()
            .map(|item| if item.images.is_empty() { json!({ "state": item.state }) } else { json!({ "state": item.state, "images": item.images }) })
            .collect();
        let mut options = serde_json::Map::new();
        if let Some(temperature) = request.temperature {
            options.insert("temperature".to_string(), json!(temperature));
        }
        let payload = json!({
            "type": "classify",
            "target": target_json,
            "items": items,
            "questions": Value::Object(request.questions.clone()),
            "options": Value::Object(options),
        });
        let reply = self.bridge.call(payload, abort, |_| {})?;
        if abort.is_aborted() {
            return Err("Decision request aborted.".to_string());
        }
        if reply["type"] == "error" {
            let raw = reply["error"].as_str().unwrap_or("Decision failed.");
            let formatted = failure(raw);
            return Err(if is_cloud { format!("{formatted} {DECISION_WAY_OUT}") } else { formatted });
        }
        if reply["type"] != "classify_done" {
            return Err("Provider bridge returned an unexpected decision response.".to_string());
        }
        let results = reply["results"].as_array().cloned().unwrap_or_default();
        let count = |key: &str| reply["usage"][key].as_u64().unwrap_or(0);
        let usage = crate::turn::Usage {
            input: count("input"),
            cache_read: count("cacheRead"),
            cache_write: count("cacheWrite"),
            output: count("output"),
            cost: reply["usage"]["cost"].as_f64().unwrap_or(0.0),
        };
        let model = reply["model"].as_str().unwrap_or("unknown").to_string();
        Ok(crate::decision::DecisionResponse { model, cloud: is_cloud, results, usage })
    }
}

#[cfg(test)]
#[path = "provider_turn_tests.rs"]
pub(crate) mod tests;
