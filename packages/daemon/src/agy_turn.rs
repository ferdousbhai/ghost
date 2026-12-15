//! Official Agent Client Protocol (ACP) adapter for Omarchy's installed `agy`
//! binary (CONTRACTS.md "What answers"):
//!
//! - Conversational turns speak ACP (JSON-RPC 2.0 NDJSON over stdio) to the
//!   unmodified `agy acp` subprocess, persisting `agy`'s `sessionId` in
//!   `conversation/.agy-session` so `agy` owns Google OAuth sign-in, history,
//!   prompt caching, compaction, skills, subagents, and tools.
//! - Ghost's rendered instructions and policy sections go through ACP's
//!   `_meta.antigravity.systemPrompt.append` on `session/new` and
//!   `session/resume` (re-resuming whenever `instructions.md` changes), and
//!   `Documents` is passed via `--add-dir` / `additionalDirectories`.
//! - Attached photos (`![image](attachments/<file>)`) are handed to `agy acp`
//!   as native ACP `image` content blocks in `session/prompt`.
//! - Interactive owner questions flow through ACP's native `elicitation/create`
//!   form requests (`ask_question`), pausing mid-turn and resuming in-place
//!   across `ghost-bar`, the Omarchy widget, `summonghost.com`, and `ghost`.
use crate::abort::Abort;
use crate::conversation_log::AssistantPart;
use crate::env::{Env, var, which};
use crate::turn::{
    Answering, CANCEL_GRACE, CONTROL_TIMEOUT, ElicitationReply, IdleSink, LanePool, MODELS_TIMEOUT, NO_MODEL, OwnerQuestion, PassEvent, PassInput,
    Usage, b64_standard, call_shown, extract_attachment_names, read_session_file, remove_session_file, shutdown_child_group, spawn_cancel_watchdog,
    spawn_retry, spawn_stderr_drain, write_ndjson_line, write_session_file,
};
use crate::xdg::documents_dir;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long an idle post-`end_turn` wakeup waits with no in-flight tools or new chunks before flushing to the log.
const IDLE_FLUSH_QUIET: Duration = Duration::from_millis(if cfg!(test) { 120 } else { 1_500 });
/// Maximum detail snippet attached to a follow-up background-task completion notice.
const NOTICE_DETAIL_MAX: usize = 1_600;

/// Sidecar inside `conversation/` holding the `agy` ACP session UUID for resume.
pub const SESSION_FILE: &str = ".agy-session";

/// Clear message when `agy acp` has no fetched model catalog (e.g. started offline) and rejects `session/set_model`.
const AGY_MODEL_LIST_UNREACHABLE: &str = "agy could not reach its model list (offline or not signed in).";

/// Locate the agent binary (`$GHOST_AGENT` override, else `agy` on `PATH`).
pub fn find_agent(env: &Env) -> Option<PathBuf> {
    if let Some(explicit) = var(env, "GHOST_AGENT") {
        let p = PathBuf::from(explicit);
        return p.is_file().then_some(p);
    }
    which("agy", env)
}

/// One model entry returned by `agy models` (`<id>\t<Display Name>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedAgentModel {
    pub id: String,
    pub name: String,
}

/// Parse `agy models` stdout (`<id>\t<Display Name>` when piped, or `<id>  <Display Name>` on a TTY, skipping status lines).
pub fn parse_agy_models(stdout: &str) -> Vec<ListedAgentModel> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((id, name)) = trimmed.split_once('\t').or_else(|| trimmed.split_once("  ")) else { continue };
        let id = id.trim();
        let name = name.trim();
        if id.is_empty()
            || name.is_empty()
            || id.starts_with('-')
            || id.len() > 160
            || !id.chars().all(|c| c.is_ascii_alphanumeric() || "._:-/@~".contains(c))
        {
            continue;
        }
        out.push(ListedAgentModel { id: id.to_string(), name: name.to_string() });
    }
    out
}

/// Ask `agy models` for the owner's available models on this machine.
pub fn list_agent_models(env: &Env, search: &[String]) -> Result<Vec<ListedAgentModel>, String> {
    let Some(agent) = find_agent(env) else {
        return Err("`agy` is not installed on this machine.".to_string());
    };
    let out = crate::process::run_command(&agent.to_string_lossy(), &["models"], env, MODELS_TIMEOUT)
        .map_err(|e| format!("Could not run `agy models`: {e}"))?;
    if out.code != 0 {
        let why = if !out.stderr.trim().is_empty() { out.stderr.trim() } else { out.stdout.trim() };
        return Err(if why.is_empty() { "Could not list `agy` models.".to_string() } else { format!("Could not list `agy` models: {why}") });
    }
    let models = parse_agy_models(&out.stdout);
    if search.is_empty() {
        return Ok(models);
    }
    Ok(models
        .into_iter()
        .filter(|m| {
            let hay = format!("{} {}", m.id, m.name).to_ascii_lowercase();
            search.iter().all(|term| hay.contains(&term.to_ascii_lowercase()))
        })
        .collect())
}

/// Read the persisted `agy` ACP session id from `conversation/.agy-session` (primary lane), if valid.
pub fn read_session_id(conversation_dir: &Path) -> Option<String> {
    read_session_file(conversation_dir, SESSION_FILE)
}

pub fn has_session_for(conversation_dir: &Path, lane: &str) -> bool {
    read_session_file(conversation_dir, &crate::lanes::session_file(SESSION_FILE, lane)).is_some()
}

/// Build ACP `session/prompt` content blocks: native `image` blocks for any validated
/// `![...](attachments/<file>)` references under `cwd`, followed by the `text` block.
fn build_prompt_blocks(cwd: &Path, prompt: &str) -> Vec<Value> {
    let mut blocks = Vec::new();
    for name in extract_attachment_names(prompt) {
        if let Ok(att) = crate::attachments::read_attachment(cwd, &name) {
            blocks.push(json!({
                "type": "image",
                "data": b64_standard(&att.bytes),
                "mimeType": att.content_type,
            }));
        }
    }
    blocks.push(json!({ "type": "text", "text": prompt }));
    blocks
}

/// Normalize `agy` ACP tool calls into the shape Ghost's bar, widget, sources, and phone page expect.
fn normalize_tool_call(tool_name: &str, params: &Value, locations: Option<&Value>) -> (String, Value) {
    if tool_name == "run_command" {
        let mut obj = serde_json::Map::new();
        if let Some(cmd) = params["CommandLine"].as_str().or_else(|| params["command"].as_str()) {
            obj.insert("command".to_string(), json!(cmd));
        }
        if let Some(summary) = params["toolSummary"].as_str().or_else(|| params["description"].as_str()) {
            obj.insert("description".to_string(), json!(summary));
        }
        return ("bash".to_string(), Value::Object(obj));
    }
    let mut normalized = if params.is_object() { params.clone() } else { json!({}) };
    if normalized.get("description").is_none()
        && let Some(summary) = params.get("toolSummary").and_then(Value::as_str)
    {
        normalized["description"] = json!(summary);
    }
    if normalized.get("Path").is_none()
        && normalized.get("path").is_none()
        && let Some(path) = locations.and_then(Value::as_array).and_then(|arr| arr.first()).and_then(|loc| loc["path"].as_str())
    {
        normalized["path"] = json!(path);
    }
    (tool_name.to_string(), normalized)
}

fn extract_chunk_text(content: &Value) -> Option<String> {
    if let Some(text) = content["text"].as_str().filter(|s| !s.is_empty()) {
        return Some(text.to_string());
    }
    if let Some(list) = content.as_array() {
        let joined: String = list.iter().filter_map(|item| item["text"].as_str()).collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn extract_tool_output(update: &Value) -> String {
    if let Some(out) = update["rawOutput"]["output"].as_str() {
        return out.to_string();
    }
    if let Some(out) = update["rawOutput"].as_str() {
        return out.to_string();
    }
    if let Some(list) = update["content"].as_array() {
        let joined: Vec<&str> = list.iter().filter_map(|item| item["content"]["text"].as_str().or_else(|| item["text"].as_str())).collect();
        if !joined.is_empty() {
            return joined.join("\n");
        }
    }
    if let Some(err) = update["rawOutput"]["error"]["message"]
        .as_str()
        .or_else(|| update["rawOutput"]["error"].as_str())
        .or_else(|| update["error"]["message"].as_str())
        .or_else(|| update["error"].as_str())
    {
        return err.to_string();
    }
    String::new()
}

fn is_tool_error(update: &Value, status: &str) -> bool {
    matches!(status, "failed" | "error")
        || update["rawOutput"]["exit_code"].as_i64().is_some_and(|code| code != 0)
        || update["rawOutput"].get("error").is_some_and(|e| !e.is_null() && e != &Value::Bool(false))
        || update.get("error").is_some_and(|e| !e.is_null() && e != &Value::Bool(false))
}

fn looks_like_missing_conversation(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    (lower.contains("conversation") || lower.contains("session"))
        && (lower.contains("not found") || lower.contains("unknown") || lower.contains("does not exist"))
}

fn looks_like_unknown_model(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unknown model") || lower.contains("model not found")
}

fn format_rpc_error(error: &Value) -> String {
    let code = error["code"].as_i64();
    let msg = error["message"].as_str().map(str::trim).filter(|s| !s.is_empty());
    if code == Some(-32000) || msg.is_some_and(|m| m.to_ascii_lowercase().contains("authentication required")) {
        return "agy is not signed in: run `agy login` or `agy acp --login`.".to_string();
    }
    match (msg, error["data"].as_str().map(str::trim).filter(|s| !s.is_empty())) {
        (Some(m), Some(d)) if !m.contains(d) => format!("{m}: {d}"),
        (Some(m), _) => m.to_string(),
        (None, Some(d)) => d.to_string(),
        (None, None) => "The agent returned an ACP error.".to_string(),
    }
}

fn send_rpc_line(stdin: &Arc<Mutex<ChildStdin>>, message: &Value) -> Result<(), String> {
    write_ndjson_line(stdin, "`agy acp`", message)
}

fn send_cancel(stdin: &Arc<Mutex<ChildStdin>>, session_id: &str) {
    let _ = send_rpc_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        }),
    );
}

/// Answer an incoming ACP server→client JSON-RPC request outside a live prompt
/// (`session/request_permission` is auto-approved with its allow option;
/// unexpected `elicitation/create` cancels cleanly; unknown requests receive `-32601`).
fn handle_server_request(stdin: &Arc<Mutex<ChildStdin>>, msg: &Value) {
    let Some(id) = msg.get("id").filter(|v| !v.is_null()) else { return };
    let method = msg["method"].as_str().unwrap_or("");
    if method == "session/request_permission" {
        let options = msg["params"]["options"].as_array().map(Vec::as_slice).unwrap_or_default();
        let allow_id = options
            .iter()
            .find(|o| o["kind"].as_str() == Some("allow_once"))
            .or_else(|| options.iter().find(|o| o["kind"].as_str().is_some_and(|k| k.contains("allow"))))
            .and_then(|o| o["optionId"].as_str());
        let outcome = match allow_id {
            Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
            None => json!({ "outcome": "cancelled" }),
        };
        let _ = send_rpc_line(stdin, &json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } }));
        return;
    }
    if method == "elicitation/create" {
        let _ = send_rpc_line(stdin, &json!({ "jsonrpc": "2.0", "id": id, "result": { "action": "cancel" } }));
        return;
    }
    let _ = send_rpc_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not supported: {method}") },
        }),
    );
}

/// Cached ACP session metadata surfaced in `GET /api/ghost` and `ghost status`.
#[derive(Default)]
struct AcpMeta {
    names: HashMap<String, String>,
    default_model_id: Option<String>,
    context: Option<u64>,
    tier: Option<String>,
}

impl AcpMeta {
    fn ingest_session(&mut self, result: &Value) {
        if let Some(models) = result["models"]["availableModels"].as_array() {
            for entry in models {
                if let (Some(id), Some(name)) = (entry["modelId"].as_str(), entry["name"].as_str()) {
                    self.names.insert(id.to_string(), name.to_string());
                }
            }
        }
        if let Some(current) = result["models"]["currentModelId"].as_str().filter(|s| !s.is_empty())
            && self.default_model_id.is_none()
        {
            self.default_model_id = Some(current.to_string());
        }
        if let Some(tier) = result["_meta"]["antigravity"]["tier"]["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            self.tier = Some(tier.to_string());
        }
    }

    fn ingest_update(&mut self, update: &Value) {
        if update["sessionUpdate"].as_str() == Some("usage_update")
            && let Some(size) = update["size"].as_u64().filter(|n| *n > 0)
        {
            self.context = Some(size);
        }
    }
}

/// Routes incoming JSON-RPC frames from `agy acp`'s persistent stdout reader thread to whichever
/// `call_control` or `run_prompt` is currently active, or to idle wakeup handling between turns.
///
/// `dispatch` serializes idle handling across the reader thread and `ActiveRoute::drop` so frames
/// already buffered in the active channel right after a response (such as an immediate
/// `usage_update` after `session/new` or a post-`end_turn` daemon wakeup) are drained in strict
/// FIFO order without ever being dropped.
struct StdoutRouter {
    inner: Mutex<RouterInner>,
    dispatch: Mutex<()>,
    stdin: Weak<Mutex<ChildStdin>>,
    meta: Arc<Mutex<AcpMeta>>,
    idle: Arc<IdleState>,
}

#[derive(Default)]
struct RouterInner {
    active: Option<mpsc::Sender<Value>>,
    eof: bool,
}

struct ActiveRoute {
    router: Arc<StdoutRouter>,
    rx: mpsc::Receiver<Value>,
}

impl ActiveRoute {
    fn recv(&self) -> Result<Value, mpsc::RecvError> {
        self.rx.recv()
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<Value, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for ActiveRoute {
    fn drop(&mut self) {
        let _serial = self.router.dispatch.lock().unwrap();
        self.router.inner.lock().unwrap().active = None;
        while let Ok(leftover) = self.rx.try_recv() {
            self.router.dispatch_unclaimed(&leftover);
        }
    }
}

impl StdoutRouter {
    fn new(stdin: Weak<Mutex<ChildStdin>>, meta: Arc<Mutex<AcpMeta>>, idle: Arc<IdleState>) -> Self {
        Self { inner: Mutex::new(RouterInner::default()), dispatch: Mutex::new(()), stdin, meta, idle }
    }

    fn acquire(self: &Arc<Self>) -> ActiveRoute {
        let _serial = self.dispatch.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut inner = self.inner.lock().unwrap();
        if !inner.eof {
            inner.active = Some(tx);
        }
        drop(inner);
        ActiveRoute { router: self.clone(), rx }
    }

    fn try_forward(&self, msg: Value) -> Option<Value> {
        let mut inner = self.inner.lock().unwrap();
        match inner.active.as_ref() {
            Some(tx) => match tx.send(msg) {
                Ok(()) => None,
                Err(mpsc::SendError(unsent)) => {
                    inner.active = None;
                    Some(unsent)
                }
            },
            None => Some(msg),
        }
    }

    /// Route one frame from the stdout reader thread: forward to the active caller if present,
    /// otherwise handle it in strict FIFO order under `dispatch`.
    fn route_from_reader(&self, msg: Value) {
        let Some(msg) = self.try_forward(msg) else { return };
        let _serial = self.dispatch.lock().unwrap();
        let Some(msg) = self.try_forward(msg) else { return };
        self.dispatch_unclaimed(&msg);
    }

    fn handle_unclaimed(&self, msg: &Value) {
        let _serial = self.dispatch.lock().unwrap();
        self.dispatch_unclaimed(msg);
    }

    fn dispatch_unclaimed(&self, msg: &Value) {
        if msg.get("method").is_some() && msg.get("id").is_some_and(|v| !v.is_null()) {
            if let Some(stdin) = self.stdin.upgrade() {
                handle_server_request(&stdin, msg);
            }
        } else if msg["method"].as_str() == Some("session/update") {
            let update = &msg["params"]["update"];
            self.meta.lock().unwrap().ingest_update(update);
            if update["sessionUpdate"].as_str() != Some("usage_update") {
                self.idle.ingest(update);
            }
        }
    }

    fn mark_eof(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.eof = true;
        inner.active = None;
    }
}

/// Shared state for translating ACP `session/update` notifications into Ghost [`PassEvent`]s,
/// both during an active `session/prompt` and during post-`end_turn` idle wakeups.
#[derive(Default)]
struct SessionUpdateState {
    started_tools: HashSet<String>,
    tool_labels: HashMap<String, String>,
    ended_tools: HashMap<String, (bool, String)>,
    question_summaries: HashMap<String, String>,
    plan_seq: u64,
}

fn normalize_acp_plan_steps(update: &Value) -> Option<Vec<Value>> {
    let entries = update["entries"].as_array()?;
    let steps: Vec<Value> = entries
        .iter()
        .filter_map(|entry| {
            let title = entry["content"].as_str().or_else(|| entry["title"].as_str()).map(str::trim).filter(|s| !s.is_empty())?;
            let status = match entry["status"].as_str().unwrap_or("pending") {
                "in_progress" | "inProgress" => "in_progress",
                "completed" | "done" => "done",
                "skipped" => "skipped",
                "failed" => "failed",
                _ => "pending",
            };
            Some(json!({ "title": title, "status": status }))
        })
        .collect();
    (!steps.is_empty()).then_some(steps)
}

fn extract_notice_text(update: &Value) -> Option<String> {
    extract_chunk_text(&update["content"])
        .or_else(|| update["message"].as_str().map(str::to_string))
        .or_else(|| update["text"].as_str().map(str::to_string))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

impl SessionUpdateState {
    fn emit_tool_start(&mut self, update: &Value, on_event: &mut dyn FnMut(PassEvent)) -> String {
        let call_id = update["toolCallId"].as_str().unwrap_or("tool").to_string();
        if self.started_tools.insert(call_id.clone()) {
            let raw_name = update["name"].as_str().or_else(|| update["title"].as_str()).unwrap_or("tool");
            let raw_args = if update["args"].is_object() { &update["args"] } else { &update["rawInput"] };
            let (name, args) = normalize_tool_call(raw_name, raw_args, update.get("locations"));
            let label = call_shown(&name, &args);
            self.tool_labels.insert(call_id.clone(), label);
            on_event(PassEvent::ToolStart { id: call_id.clone(), name, args });
        }
        call_id
    }

    fn handle(&mut self, update: &Value, on_event: &mut dyn FnMut(PassEvent)) {
        match update["sessionUpdate"].as_str() {
            Some("agent_thought_chunk") => {
                if let Some(delta) = extract_chunk_text(&update["content"]) {
                    let block = format!("t-{}", update["messageId"].as_str().unwrap_or("thought"));
                    on_event(PassEvent::Thinking { block, delta });
                }
            }
            Some("agent_message_chunk") => {
                if let Some(delta) = extract_chunk_text(&update["content"]) {
                    let block = format!("a-{}", update["messageId"].as_str().unwrap_or("msg"));
                    on_event(PassEvent::Text { block, delta });
                }
            }
            Some("tool_call") => {
                self.emit_tool_start(update, on_event);
            }
            Some("tool_call_update") => {
                let call_id = self.emit_tool_start(update, on_event);
                let status = update["status"].as_str().unwrap_or("");
                if matches!(status, "completed" | "failed" | "error" | "cancelled") {
                    let mut output = extract_tool_output(update);
                    if let Some(summary) = self.question_summaries.remove(&call_id) {
                        output = summary;
                    }
                    let is_error = is_tool_error(update, status);
                    match self.ended_tools.get(&call_id) {
                        None => {
                            self.ended_tools.insert(call_id.clone(), (is_error, output.clone()));
                            on_event(PassEvent::ToolEnd { id: call_id, is_error, output });
                        }
                        // A later terminal update for an already-ended call (e.g. a backgrounded command/subagent
                        // reporting its final exit) becomes a chronological milestone right where it happened.
                        Some(prev) if prev.0 != is_error || prev.1 != output => {
                            self.ended_tools.insert(call_id.clone(), (is_error, output.clone()));
                            let label = self.tool_labels.get(&call_id).cloned().unwrap_or_else(|| "Background task".to_string());
                            let verb = if is_error { "failed" } else { "finished" };
                            let trimmed = output.trim();
                            let detail = (!trimmed.is_empty()).then(|| crate::text::suffix(trimmed, NOTICE_DETAIL_MAX).to_string());
                            on_event(PassEvent::Notice { text: format!("{label} {verb}"), detail, failed: is_error });
                        }
                        Some(_) => {}
                    }
                } else if status == "in_progress" {
                    let output = extract_tool_output(update);
                    if !output.is_empty() {
                        on_event(PassEvent::ToolUpdate { id: call_id, output });
                    }
                }
            }
            Some("plan") => {
                if let Some(steps) = normalize_acp_plan_steps(update) {
                    self.plan_seq += 1;
                    let id = format!("acp-plan-{}", self.plan_seq);
                    on_event(PassEvent::ToolStart { id: id.clone(), name: "update_steps".to_string(), args: json!({ "steps": steps }) });
                    on_event(PassEvent::ToolEnd { id, is_error: false, output: String::new() });
                }
            }
            Some("notice") => {
                if let Some(text) = extract_notice_text(update) {
                    on_event(PassEvent::Notice { text, detail: None, failed: false });
                }
            }
            Some("compaction_update") => {
                let status = update["status"].as_str().unwrap_or("completed");
                if matches!(status, "" | "completed" | "done") {
                    on_event(PassEvent::Notice { text: "Context compacted".to_string(), detail: None, failed: false });
                }
            }
            Some("usage_update") => {
                on_event(PassEvent::StepEnd);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct IdleBuffer {
    translator: SessionUpdateState,
    content: Vec<AssistantPart>,
    open_text: Option<(String, usize)>,
    open_thinking: Option<usize>,
    tool_parts: HashMap<String, usize>,
    in_flight_tools: HashSet<String>,
    last_activity: Option<Instant>,
    flusher_running: bool,
    closed: bool,
}

impl IdleBuffer {
    fn has_publishable(&self) -> bool {
        self.content.iter().any(|p| match p {
            AssistantPart::Text { text } => !text.trim().is_empty(),
            AssistantPart::ToolCall { .. } | AssistantPart::Notice { .. } => true,
            _ => false,
        })
    }

    fn apply_event(&mut self, event: PassEvent) {
        match event {
            PassEvent::Thinking { delta, .. } => {
                if delta.is_empty() {
                    return;
                }
                self.open_text = None;
                match self.open_thinking.and_then(|idx| self.content.get_mut(idx)) {
                    Some(AssistantPart::Thinking { text }) => text.push_str(&delta),
                    _ => {
                        self.open_thinking = Some(self.content.len());
                        self.content.push(AssistantPart::Thinking { text: delta.trim_start_matches('\n').to_string() });
                    }
                }
            }
            PassEvent::Text { block, delta } => {
                if delta.is_empty() {
                    return;
                }
                self.open_thinking = None;
                let same = self.open_text.as_ref().is_some_and(|(key, _)| *key == block);
                if !same {
                    let idx = self.content.len();
                    self.content.push(AssistantPart::text(""));
                    self.open_text = Some((block, idx));
                }
                if let Some((_, idx)) = &self.open_text
                    && let Some(AssistantPart::Text { text }) = self.content.get_mut(*idx)
                {
                    text.push_str(&delta);
                }
            }
            PassEvent::ToolStart { id, name, args } => {
                self.open_text = None;
                self.open_thinking = None;
                let idx = self.content.len();
                self.tool_parts.insert(id.clone(), idx);
                self.in_flight_tools.insert(id.clone());
                self.content.push(AssistantPart::ToolCall { id, name, arguments: args, failed: false, output: None });
            }
            PassEvent::ToolUpdate { .. } => {}
            PassEvent::ToolEnd { id, is_error, output } => {
                self.in_flight_tools.remove(&id);
                if let Some(&idx) = self.tool_parts.get(&id)
                    && let Some(AssistantPart::ToolCall { failed, output: logged, .. }) = self.content.get_mut(idx)
                {
                    *failed = is_error;
                    *logged = Some(output);
                }
            }
            PassEvent::Notice { text, detail, failed } => {
                self.open_text = None;
                self.open_thinking = None;
                self.content.push(AssistantPart::Notice { text, detail, failed });
            }
            PassEvent::StepEnd => {
                self.open_text = None;
                self.open_thinking = None;
            }
            PassEvent::Usage(_) | PassEvent::Taken(_) => {}
        }
    }

    fn take_publishable(&mut self) -> Option<Vec<AssistantPart>> {
        let publishable = self.has_publishable();
        let parts = std::mem::take(&mut self.content);
        self.translator = SessionUpdateState::default();
        self.open_text = None;
        self.open_thinking = None;
        self.tool_parts.clear();
        self.in_flight_tools.clear();
        self.last_activity = None;
        publishable.then_some(parts)
    }

    fn clear(&mut self) {
        self.content.clear();
        self.translator = SessionUpdateState::default();
        self.open_text = None;
        self.open_thinking = None;
        self.tool_parts.clear();
        self.in_flight_tools.clear();
        self.last_activity = None;
    }
}

/// Accumulates unsolicited post-`end_turn` `session/update` frames from a warm `agy acp` session
/// (e.g. a daemon task or background cron waking the agent) and flushes them cleanly into the host log.
struct IdleState {
    lane: String,
    sink: Arc<Mutex<Option<IdleSink>>>,
    buf: Mutex<IdleBuffer>,
    cv: Condvar,
}

impl IdleState {
    fn new(lane: String, sink: Arc<Mutex<Option<IdleSink>>>) -> Self {
        Self { lane, sink, buf: Mutex::new(IdleBuffer::default()), cv: Condvar::new() }
    }

    fn ingest(self: &Arc<Self>, update: &Value) {
        let mut buf = self.buf.lock().unwrap();
        if buf.closed {
            return;
        }
        let mut events = Vec::new();
        buf.translator.handle(update, &mut |ev| events.push(ev));
        if events.is_empty() {
            return;
        }
        for ev in events {
            buf.apply_event(ev);
        }
        buf.last_activity = Some(Instant::now());
        self.cv.notify_all();
        if buf.has_publishable() && !buf.flusher_running {
            buf.flusher_running = true;
            let state = self.clone();
            std::thread::spawn(move || state.flush_loop());
        }
    }

    fn flush_loop(&self) {
        let drained = {
            let mut buf = self.buf.lock().unwrap();
            loop {
                if buf.closed || !buf.has_publishable() {
                    buf.flusher_running = false;
                    return;
                }
                if !buf.in_flight_tools.is_empty() {
                    buf = self.cv.wait(buf).unwrap();
                    continue;
                }
                let elapsed = buf.last_activity.map_or(IDLE_FLUSH_QUIET, |at| at.elapsed());
                if elapsed >= IDLE_FLUSH_QUIET {
                    let taken = buf.take_publishable();
                    buf.flusher_running = false;
                    break taken;
                }
                let remaining = IDLE_FLUSH_QUIET - elapsed;
                let (next_buf, _) = self.cv.wait_timeout(buf, remaining).unwrap();
                buf = next_buf;
            }
        };
        if let Some(parts) = drained {
            self.deliver(parts);
        }
    }

    fn deliver(&self, parts: Vec<AssistantPart>) {
        let sink = self.sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(&self.lane, parts);
        }
    }

    fn flush(&self) {
        let drained = {
            let mut buf = self.buf.lock().unwrap();
            let taken = buf.take_publishable();
            self.cv.notify_all();
            taken
        };
        if let Some(parts) = drained {
            self.deliver(parts);
        }
    }

    fn flush_and_close(&self) {
        let drained = {
            let mut buf = self.buf.lock().unwrap();
            buf.closed = true;
            let taken = buf.take_publishable();
            self.cv.notify_all();
            taken
        };
        if let Some(parts) = drained {
            self.deliver(parts);
        }
    }

    fn discard(&self) {
        let mut buf = self.buf.lock().unwrap();
        buf.clear();
        self.cv.notify_all();
    }
}

/// Persistent `agy acp` stdio JSON-RPC client owned by [`AgyAnswerer`].
struct AcpClient {
    agent_path: PathBuf,
    cwd: PathBuf,
    documents_dir: PathBuf,
    child: Child,
    pid: u32,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    router: Arc<StdoutRouter>,
    idle: Arc<IdleState>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    /// Request ids, shared with what steers a message into the running turn from another thread.
    next_id: Arc<AtomicU64>,
    /// A steered prompt was left unresolved when the turn exited; retire this process rather than letting it answer later.
    holds_untaken: bool,
    session_id: Option<String>,
    loaded_persona: String,
    applied_model: Option<String>,
    default_model_id: Option<String>,
    has_model_catalog: bool,
}

impl AcpClient {
    fn spawn(
        lane: &str,
        agent: &Path,
        cwd: &Path,
        documents: &Path,
        env: &Env,
        meta: &Arc<Mutex<AcpMeta>>,
        idle_sink: Arc<Mutex<Option<IdleSink>>>,
    ) -> Result<Self, String> {
        let mut child_env = env.clone();
        if !child_env.contains_key(crate::sources::VARIABLE) {
            child_env.insert(crate::sources::VARIABLE.to_string(), crate::sources::file(cwd).to_string_lossy().into_owned());
        }

        let mut cmd = Command::new(agent);
        cmd.arg("acp").arg("--disable-telemetry");
        if documents.is_dir() {
            cmd.arg("--add-dir").arg(documents);
        }
        cmd.current_dir(cwd).env_clear().envs(&child_env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);

        let mut child = spawn_retry(&mut cmd).map_err(|e| format!("Could not start `{} acp`: {e}", agent.display()))?;
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| "ACP stdin unavailable.".to_string())?));
        let stdout = child.stdout.take().ok_or_else(|| "ACP stdout unavailable.".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "ACP stderr unavailable.".to_string())?;
        let (stderr_tail, stderr_thread) = spawn_stderr_drain(stderr);

        let idle = Arc::new(IdleState::new(lane.to_string(), idle_sink));
        let router = Arc::new(StdoutRouter::new(Arc::downgrade(&stdin), meta.clone(), idle.clone()));
        let stdout_thread = {
            let router = router.clone();
            let idle = idle.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() || !trimmed.starts_with('{') {
                                continue;
                            }
                            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                            router.route_from_reader(msg);
                        }
                    }
                }
                router.mark_eof();
                idle.flush();
            })
        };

        let mut client = Self {
            agent_path: agent.to_path_buf(),
            cwd: cwd.to_path_buf(),
            documents_dir: documents.to_path_buf(),
            child,
            pid,
            stdin: Some(stdin),
            router,
            idle,
            stdout_thread: Some(stdout_thread),
            stderr_tail,
            stderr_thread: Some(stderr_thread),
            next_id: Arc::new(AtomicU64::new(0)),
            holds_untaken: false,
            session_id: None,
            loaded_persona: String::new(),
            applied_model: None,
            default_model_id: None,
            has_model_catalog: false,
        };

        client.call_control(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                    "elicitation": { "form": {} },
                },
                "clientInfo": {
                    "name": "ghost",
                    "version": crate::VERSION,
                },
            }),
            None,
        )?;
        Ok(client)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stdin_arc(&self) -> Result<Arc<Mutex<ChildStdin>>, String> {
        self.stdin.clone().ok_or_else(|| "ACP connection is closed.".to_string())
    }

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let stdin = self.stdin_arc()?;
        send_rpc_line(&stdin, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        Ok(id)
    }

    fn last_stderr_line(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap();
        tail.trim().lines().last().unwrap_or("").trim().to_string()
    }

    fn call_control(&mut self, method: &str, params: Value, abort: Option<&Abort>) -> Result<Value, String> {
        let route = self.router.acquire();
        let req_id = self.send_request(method, params)?;
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        loop {
            if abort.is_some_and(Abort::is_aborted) {
                return Err("Turn aborted.".to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("`agy acp` timed out waiting for control response.".to_string());
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            let msg = match route.recv_timeout(wait) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let err = self.last_stderr_line();
                    return Err(if err.is_empty() {
                        format!("`agy acp` closed while handling `{method}`.")
                    } else {
                        format!("`agy acp` closed while handling `{method}`: {err}")
                    });
                }
            };
            if (msg.get("method").is_some() && msg.get("id").is_some_and(|v| !v.is_null())) || msg["method"].as_str() == Some("session/update") {
                self.router.handle_unclaimed(&msg);
                continue;
            }
            if msg["id"].as_u64() == Some(req_id) {
                if let Some(error) = msg.get("error").filter(|v| !v.is_null()) {
                    return Err(format_rpc_error(error));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn close_session(&mut self, discard_idle: bool) {
        if discard_idle {
            self.idle.discard();
        } else {
            self.idle.flush();
        }
        let Some(sid) = self.session_id.take() else { return };
        self.loaded_persona.clear();
        self.applied_model = None;
        let _ = self.call_control("session/close", json!({ "sessionId": sid }), None);
    }

    fn session_params(&self, persona: &str, session_id: Option<&str>) -> Value {
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": [],
        });
        if let Some(sid) = session_id {
            params["sessionId"] = json!(sid);
        }
        if self.documents_dir.is_dir() {
            params["additionalDirectories"] = json!([self.documents_dir.to_string_lossy()]);
        }
        let trimmed = persona.trim();
        if !trimmed.is_empty() {
            params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": { "append": trimmed }
                }
            });
        }
        params
    }

    fn ensure_session(
        &mut self,
        session_file: &str,
        persona: &str,
        chosen_model: Option<&str>,
        allow_new: bool,
        meta: &Arc<Mutex<AcpMeta>>,
        abort: Option<&Abort>,
    ) -> Result<Option<String>, String> {
        let disk_session = read_session_file(&self.cwd, session_file);

        // Close any open session whose disk id was replaced/trashed or whose persona changed.
        if let Some(open_sid) = &self.session_id
            && (disk_session.as_deref() != Some(open_sid.as_str()) || self.loaded_persona != persona)
        {
            self.close_session(disk_session.as_deref() != Some(open_sid.as_str()));
        }

        if self.session_id.is_none() {
            let mut opened: Option<(String, Value)> = None;
            if let Some(sid) = disk_session {
                let params = self.session_params(persona, Some(&sid));
                match self.call_control("session/resume", params, abort) {
                    Ok(res) => {
                        let resolved = res["sessionId"].as_str().filter(|s| !s.is_empty()).unwrap_or(&sid).to_string();
                        opened = Some((resolved, res));
                    }
                    Err(err) if allow_new && looks_like_missing_conversation(&err) => {
                        remove_session_file(&self.cwd, session_file);
                    }
                    Err(err) => return Err(err),
                }
            }
            if opened.is_none() {
                if !allow_new {
                    return Ok(None);
                }
                let params = self.session_params(persona, None);
                let res = self.call_control("session/new", params, abort)?;
                let sid = res["sessionId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "`agy acp` session/new did not return a sessionId.".to_string())?
                    .to_string();
                write_session_file(&self.cwd, session_file, &sid);
                opened = Some((sid, res));
            }
            if let Some((sid, res)) = opened {
                meta.lock().unwrap().ingest_session(&res);
                self.has_model_catalog = res["models"]["availableModels"].as_array().is_some_and(|a| !a.is_empty());
                self.default_model_id = res["models"]["currentModelId"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                self.session_id = Some(sid.clone());
                self.loaded_persona = persona.to_string();
                self.applied_model = None;
                // Stay in `auto` mode (non-fatal if a minimal test server omits modes).
                let _ = self.call_control("session/set_mode", json!({ "sessionId": sid, "modeId": "auto" }), abort);
            }
        }

        let Some(sid) = self.session_id.clone() else { return Ok(None) };
        let desired = chosen_model.map(str::to_string);
        if desired != self.applied_model {
            let target = desired.as_deref().or(self.default_model_id.as_deref());
            if let Some(model_id) = target
                && let Err(err) = self.call_control("session/set_model", json!({ "sessionId": sid, "modelId": model_id }), abort)
            {
                if !self.has_model_catalog && looks_like_unknown_model(&err) {
                    return Err(AGY_MODEL_LIST_UNREACHABLE.to_string());
                }
                return Err(err);
            }
            self.applied_model = desired;
        }
        Ok(Some(sid))
    }

    fn run_prompt(
        &mut self,
        session_id: &str,
        prompt_text: &str,
        input: &PassInput,
        meta: &Arc<Mutex<AcpMeta>>,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<bool, String> {
        // Flush any buffered post-`end_turn` idle wakeup before starting the next user turn so it never bleeds across prompts.
        self.idle.flush();
        let route = self.router.acquire();
        let blocks = build_prompt_blocks(&input.cwd, prompt_text);
        let req_id = self.send_request("session/prompt", json!({ "sessionId": session_id, "prompt": blocks }))?;
        let stdin = self.stdin_arc()?;
        let pid = self.pid;
        let finished = Arc::new(AtomicBool::new(false));

        // Cooperative ACP `session/cancel` on abort, with a bounded fallback process-group kill if wedged.
        let cancel_stdin = stdin.clone();
        let cancel_sid = session_id.to_string();
        let cancel_done = finished.clone();
        let _abort_guard = input.abort.on_abort(move || {
            if cancel_done.load(Ordering::SeqCst) {
                return;
            }
            send_cancel(&cancel_stdin, &cancel_sid);
            spawn_cancel_watchdog(pid, cancel_done, CANCEL_GRACE);
        });

        // A queued message the owner steers goes as a second `session/prompt` while the first is open, as agy's own
        // client steers: agy answers the prompt before it `end_turn` and carries the turn on under the new one. So
        // the pass ends with the answer to its last prompt, and each answer before that says the next was taken.
        let open: OpenPrompts = Arc::new(Mutex::new(vec![(req_id, None)]));
        let _taking = {
            let (stdin, open, next_id, sid, cwd) = (stdin.clone(), open.clone(), self.next_id.clone(), session_id.to_string(), input.cwd.clone());
            input.steer.accept(move |text| {
                let id = next_id.fetch_add(1, Ordering::SeqCst) + 1;
                let prompt = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/prompt",
                    "params": { "sessionId": sid, "prompt": build_prompt_blocks(&cwd, text) },
                });
                // Counted as open before it is written, so agy's answers always find it.
                open.lock().unwrap().push((id, Some(text.to_string())));
                let written = send_rpc_line(&stdin, &prompt).is_ok();
                if !written {
                    open.lock().unwrap().retain(|(open, _)| *open != id);
                }
                written
            })
        };

        let mut updates = SessionUpdateState::default();
        let mut eof_broken = false;
        let mut outcome: Result<(), String> = Ok(());

        loop {
            let msg = match route.recv() {
                Ok(msg) => msg,
                Err(_) => {
                    eof_broken = true;
                    if !input.abort.is_aborted() {
                        let why = self.last_stderr_line();
                        outcome = Err(if why.is_empty() { "`agy acp` exited unexpectedly during the turn.".to_string() } else { why });
                    }
                    break;
                }
            };

            // Server→client RPC requests (`elicitation/create` for `ask_question`, `session/request_permission`).
            if msg.get("method").is_some() && msg.get("id").is_some_and(|v| !v.is_null()) {
                if msg["method"].as_str() == Some("elicitation/create") {
                    let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
                    let tool_call_id = msg["params"]["toolCallId"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("elicit-{rpc_id}"));
                    if let Some(question) = OwnerQuestion::from_elicitation(tool_call_id.clone(), &msg["params"], crate::clock::now_iso()) {
                        match (input.elicit)(question) {
                            ElicitationReply::Accept { content, summary } => {
                                updates.question_summaries.insert(tool_call_id, summary);
                                let _ = send_rpc_line(
                                    &stdin,
                                    &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "accept", "content": content } }),
                                );
                            }
                            ElicitationReply::Cancel => {
                                let _ = send_rpc_line(&stdin, &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "cancel" } }));
                            }
                        }
                    } else {
                        let _ = send_rpc_line(&stdin, &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "decline" } }));
                    }
                    continue;
                }
                handle_server_request(&stdin, &msg);
                continue;
            }

            if msg["method"].as_str() == Some("session/update") {
                let update = &msg["params"]["update"];
                meta.lock().unwrap().ingest_update(update);
                updates.handle(update, on_event);
                continue;
            }

            // An answer to one of the pass's prompts, when no request of agy's own.
            let answered = {
                let mut open = open.lock().unwrap();
                let at = msg.get("method").is_none().then(|| open.iter().position(|(id, _)| msg["id"].as_u64() == Some(*id))).flatten();
                at.map(|at| {
                    let (_, untaken) = open.remove(at);
                    // What the prompt after it carried is taken now, if this one ended for it.
                    let taken = if msg.get("error").is_none_or(Value::is_null) { open.get_mut(at).and_then(|(_, text)| text.take()) } else { None };
                    (untaken, taken, open.is_empty())
                })
            };
            if let Some((untaken, taken, last)) = answered {
                let error = msg.get("error").filter(|v| !v.is_null());
                // agy refused a steered message it had not taken: it stays queued for the next pass.
                if error.is_some() && untaken.is_some() && !last {
                    continue;
                }
                if let Some(error) = error {
                    finished.store(true, Ordering::SeqCst);
                    if !input.abort.is_aborted() {
                        outcome = Err(format_rpc_error(error));
                    }
                    break;
                }
                let result = &msg["result"];
                if let Some(u) = result["usage"].as_object() {
                    on_event(PassEvent::Usage(Usage {
                        input: u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0),
                        cache_read: u.get("cachedReadTokens").and_then(Value::as_u64).unwrap_or(0),
                        cache_write: u.get("cachedWriteTokens").and_then(Value::as_u64).unwrap_or(0),
                        output: u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0),
                        cost: u.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                    }));
                }
                if let Some(text) = taken {
                    on_event(PassEvent::Taken(text));
                }
                if !last {
                    continue;
                }
                finished.store(true, Ordering::SeqCst);
                if !input.abort.is_aborted() {
                    match result["stopReason"].as_str() {
                        Some("refusal") => outcome = Err("The agent refused this request.".to_string()),
                        Some("cancelled") => outcome = Err("Turn cancelled.".to_string()),
                        _ => {}
                    }
                }
                break;
            }
        }

        finished.store(true, Ordering::SeqCst);
        drop(_taking);
        self.holds_untaken = !open.lock().unwrap().is_empty();
        outcome.map(|()| eof_broken)
    }
}

/// A pass's prompts agy has yet to answer, by request id: its own, then each steered message, with its text until
/// agy takes it.
type OpenPrompts = Arc<Mutex<Vec<(u64, Option<String>)>>>;

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.idle.flush_and_close();
        if let (Some(sid), Some(stdin)) = (self.session_id.take(), self.stdin.as_ref()) {
            let _ = send_rpc_line(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": self.next_id.load(Ordering::SeqCst) + 1,
                    "method": "session/close",
                    "params": { "sessionId": sid },
                }),
            );
        }
        // Drop stdin first so EOF signals `agy acp` to shut down gracefully.
        self.stdin = None;
        shutdown_child_group(&mut self.child, self.pid, &mut self.stderr_thread);
        if let Some(thread) = self.stdout_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Persistent `agy acp` stdio JSON-RPC backend owned by [`crate::answerer::GhostAnswerer`].
pub struct AgyBackend {
    env: Env,
    owner_home: PathBuf,
    meta: Arc<Mutex<AcpMeta>>,
    idle_sink: Arc<Mutex<Option<IdleSink>>>,
    clients: LanePool<AcpClient>,
}

impl AgyBackend {
    pub fn new(env: Env, owner_home: PathBuf) -> Self {
        Self { env, owner_home, meta: Arc::new(Mutex::new(AcpMeta::default())), idle_sink: Arc::new(Mutex::new(None)), clients: LanePool::default() }
    }

    pub fn set_idle_sink(&self, sink: IdleSink) {
        *self.idle_sink.lock().unwrap() = Some(sink);
    }

    fn display_name_for(&self, id: &str) -> String {
        if let Some(cached) = self.meta.lock().unwrap().names.get(id).cloned() {
            return cached;
        }
        let listed = list_agent_models(&self.env, &[]).unwrap_or_default();
        let mut meta = self.meta.lock().unwrap();
        for m in listed {
            meta.names.insert(m.id, m.name);
        }
        // Cache misses as their own id so `publish()` never spawns `agy models` every 30s for an unknown id.
        meta.names.entry(id.to_string()).or_insert_with(|| id.to_string()).clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_connected<'a>(
        guard: &'a mut Option<AcpClient>,
        lane: &str,
        agent: &Path,
        cwd: &Path,
        documents: &Path,
        env: &Env,
        meta: &Arc<Mutex<AcpMeta>>,
        idle_sink: &Arc<Mutex<Option<IdleSink>>>,
    ) -> Result<(&'a mut AcpClient, bool), String> {
        let reuse = guard.as_mut().is_some_and(|c| c.is_alive() && c.agent_path == agent && c.cwd == cwd && c.documents_dir == documents);
        if !reuse {
            *guard = None;
            let spawned = AcpClient::spawn(lane, agent, cwd, documents, env, meta, idle_sink.clone())?;
            *guard = Some(spawned);
        }
        Ok((guard.as_mut().expect("just connected"), reuse))
    }

    #[cfg(test)]
    pub fn turn(&self, model_id: Option<&str>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        self.turn_with_prompt(model_id, &input.prompt, input, on_event)
    }

    pub fn turn_with_prompt(
        &self,
        model_id: Option<&str>,
        prompt_text: &str,
        input: &PassInput,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<(), String> {
        let Some(agent) = find_agent(&self.env) else {
            return Err(NO_MODEL.to_string());
        };
        let documents = documents_dir(&input.env, &self.owner_home);
        let session_file = crate::lanes::session_file(SESSION_FILE, &input.lane);
        let slot = self.clients.slot(&input.lane);
        let mut guard = slot.lock().unwrap();

        let (client, reused) =
            Self::ensure_connected(&mut guard, &input.lane, &agent, &input.cwd, &documents, &input.env, &self.meta, &self.idle_sink)?;
        let session_id = match client.ensure_session(&session_file, &input.persona, model_id, true, &self.meta, Some(&input.abort)) {
            Ok(Some(sid)) => sid,
            Ok(None) => return Err("Could not open an ACP session.".to_string()),
            Err(err) if !input.abort.is_aborted() && (!client.is_alive() || (reused && err == AGY_MODEL_LIST_UNREACHABLE)) => {
                // Transparently respawn once if an idle ACP subprocess died or was warmed offline with an empty catalog.
                *guard = None;
                let (fresh, _) =
                    Self::ensure_connected(&mut guard, &input.lane, &agent, &input.cwd, &documents, &input.env, &self.meta, &self.idle_sink)?;
                match fresh.ensure_session(&session_file, &input.persona, model_id, true, &self.meta, Some(&input.abort)) {
                    Ok(Some(sid)) => sid,
                    Ok(None) => return Err("Could not open an ACP session.".to_string()),
                    Err(err) => {
                        if err == AGY_MODEL_LIST_UNREACHABLE {
                            *guard = None;
                        }
                        return Err(err);
                    }
                }
            }
            Err(err) => {
                if err == AGY_MODEL_LIST_UNREACHABLE {
                    *guard = None;
                }
                return Err(err);
            }
        };

        let result = guard.as_mut().expect("connected").run_prompt(&session_id, prompt_text, input, &self.meta, on_event);
        if guard.as_ref().is_some_and(|c| c.holds_untaken) {
            *guard = None;
        }
        match result {
            Ok(eof_broken) => {
                if eof_broken {
                    *guard = None;
                }
                Ok(())
            }
            Err(err) => {
                if guard.as_mut().is_some_and(|c| !c.is_alive()) {
                    *guard = None;
                }
                Err(err)
            }
        }
    }

    pub fn answering(&self, model_id: Option<&str>, chosen: Option<String>, fallback_tier: Option<String>) -> Option<Answering> {
        find_agent(&self.env)?;
        let (default_id, context, tier) = {
            let meta = self.meta.lock().unwrap();
            (meta.default_model_id.clone(), meta.context, meta.tier.clone().or(fallback_tier))
        };
        let name = match model_id.or(default_id.as_deref()) {
            Some(id) => self.display_name_for(id),
            None => "agy".to_string(),
        };
        Some(Answering { cloud: true, runtime: Some("agy".to_string()), name: Some(name), context, tier, chosen })
    }

    pub fn warm_session(&self, cwd: &Path, persona: &str, model_id: Option<&str>) {
        let Some(agent) = find_agent(&self.env) else { return };
        if read_session_id(cwd).is_none() || !cwd.is_dir() {
            return;
        }
        let documents = documents_dir(&self.env, &self.owner_home);
        let slot = self.clients.slot(crate::lanes::PRIMARY_LANE);
        let mut guard = slot.lock().unwrap();
        if let Ok((client, _)) =
            Self::ensure_connected(&mut guard, crate::lanes::PRIMARY_LANE, &agent, cwd, &documents, &self.env, &self.meta, &self.idle_sink)
        {
            let ready = client.ensure_session(SESSION_FILE, persona, model_id, false, &self.meta, None).is_ok() && client.has_model_catalog;
            if !ready {
                *guard = None;
            }
        }
    }

    pub fn reset_session(&self) {
        self.clients.for_each_clear(|client| client.close_session(true));
    }

    pub fn shut_down(&self) {
        self.clients.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abort::Abort;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-agy-acp-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A Python fake `agy acp` server implementing full ACP JSON-RPC over stdio for deterministic unit tests.
    fn write_fake_acp(dir: &Path, log_path: &Path) -> PathBuf {
        write_script(
            dir,
            "fake-agy",
            &format!(
                r#"#!/usr/bin/env python3
import json, os, sys, time

log_path = {log_path:?}
def log(entry):
    with open(log_path, "a") as f:
        f.write(json.dumps(entry) + "\n")

args = sys.argv[1:]
log({{"argv": args}})
if args and args[0] == "models":
    sys.stdout.write("gemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)\n")
    sys.stdout.flush()
    sys.exit(0)

if not args or args[0] != "acp":
    sys.exit(2)

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

session_id = "acp-sess-1"
pending_perm_id = 900

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    log({{"recv": msg}})
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {{}}

    if method == "initialize":
        emit({{
            "jsonrpc": "2.0", "id": req_id,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{"loadSession": True, "promptCapabilities": {{"image": True}}, "_meta": {{"antigravity": {{"tier": True, "systemPrompt": {{"append": True}}}}}}}},
                "agentInfo": {{"name": "Fake ACP", "version": "1.0.0"}}
            }}
        }})
    elif method in ("session/new", "session/resume"):
        sid = params.get("sessionId") or session_id
        if sid == "stale-session":
            emit({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32004, "message": "Session not found"}}}})
            continue
        if sid == "unauth-session":
            emit({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32000, "message": "Authentication required"}}}})
            continue
        emit({{
            "jsonrpc": "2.0", "id": req_id,
            "result": {{
                "sessionId": sid,
                "models": {{
                    "availableModels": [
                        {{"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}},
                        {{"modelId": "gemini-4-hydrogen-low", "name": "Gemini 4 Hydrogen (Low)"}}
                    ],
                    "currentModelId": "gemini-4-neon-high"
                }},
                "_meta": {{"antigravity": {{"tier": {{"name": "Google AI Ultra", "id": "g1-ultra-tier"}}}}}}
            }}
        }})
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "usage_update", "used": 0, "size": 1048576}}}}}})
    elif method in ("session/set_mode", "session/set_model", "session/close"):
        emit({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        blocks = params.get("prompt", [])
        text = next((b.get("text", "") for b in blocks if b.get("type") == "text"), "")
        images = [b for b in blocks if b.get("type") == "image"]

        if "ASK_PIER" in text:
            emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call", "toolCallId": "call-ask", "name": "ask_question", "args": {{"questions": [{{"question": "Which pier?", "options": ["(Recommended) North pier", "South pier"], "is_multi_select": False}}]}}, "status": "in_progress"}}}}}})
            emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call_update", "toolCallId": "call-ask", "name": "ask_question", "status": "pending"}}}}}})
            emit({{
                "jsonrpc": "2.0", "id": "elicit-1", "method": "elicitation/create",
                "params": {{
                    "sessionId": sid,
                    "toolCallId": "call-ask",
                    "mode": "form",
                    "message": "The agent has a question.",
                    "requestedSchema": {{
                        "type": "object",
                        "properties": {{
                            "q1": {{
                                "type": "string",
                                "title": "Which pier?",
                                "oneOf": [
                                    {{"const": "1", "title": "(Recommended) North pier"}},
                                    {{"const": "2", "title": "South pier"}}
                                ]
                            }},
                            "q1_other": {{"type": "string", "title": "Other"}}
                        }}
                    }}
                }}
            }})
            elicit_reply = json.loads(sys.stdin.readline())
            log({{"elicit_reply": elicit_reply}})
            action = elicit_reply.get("result", {{}}).get("action")
            content = elicit_reply.get("result", {{}}).get("content", {{}})
            emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call_update", "toolCallId": "call-ask", "name": "ask_question", "status": "completed", "rawOutput": {{"output": "answered"}}}}}}}})
            answer_word = content.get("q1_other") or content.get("q1") or action
            emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": f"Booked: {{answer_word}}"}}, "messageId": "m-ask"}}}}}})
            emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})
            continue

        if "NEED_PERM" in text:
            pending_perm_id += 1
            emit({{
                "jsonrpc": "2.0", "id": pending_perm_id, "method": "session/request_permission",
                "params": {{"sessionId": sid, "options": [{{"optionId": "allow_once", "kind": "allow_once", "name": "Allow"}}, {{"optionId": "reject_once", "kind": "reject_once", "name": "Deny"}}]}}
            }})
            perm_reply = json.loads(sys.stdin.readline())
            log({{"perm_reply": perm_reply}})

        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_thought_chunk", "content": {{"type": "text", "text": "Checking. "}}, "messageId": "m1"}}}}}})
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call", "toolCallId": "call-1", "name": "run_command", "args": {{"CommandLine": "echo hi", "toolSummary": "Say hi"}}, "status": "in_progress"}}}}}})
        exit_code = 1 if "FAIL_TOOL" in text else 0
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call_update", "toolCallId": "call-1", "name": "run_command", "status": "completed", "rawOutput": {{"output": "hi\n", "exit_code": exit_code}}}}}}}})
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call", "toolCallId": "call-2", "name": "read_file", "args": {{}}, "locations": [{{"path": "/tmp/doc.md"}}], "status": "in_progress"}}}}}})
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call_update", "toolCallId": "call-2", "name": "read_file", "status": "completed", "rawOutput": {{"output": "note body"}}}}}}}})
        reply = f"Hello world! imgs={{len(images)}}"
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": reply}}, "messageId": "m2"}}}}}})
        emit({{
            "jsonrpc": "2.0", "id": req_id,
            "result": {{
                "stopReason": "end_turn",
                "usage": {{"inputTokens": 100, "cachedReadTokens": 40, "cachedWriteTokens": 0, "outputTokens": 12, "thoughtTokens": 5, "totalTokens": 152}}
            }}
        }})
"#,
                log_path = log_path.display().to_string()
            ),
        )
    }

    #[test]
    fn streams_acp_events_resumes_updates_persona_handles_images_permissions_and_failed_tools() {
        let scratch = Scratch::new();
        let docs = scratch.0.join("Documents");
        std::fs::create_dir_all(&docs).unwrap();
        let log_path = scratch.0.join("acp.jsonl");
        let stub = write_fake_acp(&scratch.0, &log_path);

        let env = Env::from([
            ("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()),
            ("XDG_DOCUMENTS_DIR".into(), docs.to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let backend = AgyBackend::new(env.clone(), scratch.0.clone());
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();

        // Save a real PNG attachment so ACP sends a native `image` content block.
        let att_rel = crate::attachments::save_attachment(&conv, b"\x89PNG\r\n\x1a\nrest").unwrap();

        let mut events = Vec::new();
        let input = PassInput {
            prompt: format!("![image]({att_rel})\nNEED_PERM FAIL_TOOL"),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            persona: "Be concise.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        backend.turn(Some("gemini-4-neon-high"), &input, &mut |ev| events.push(ev)).unwrap();

        // Session id persisted, subscription tier + 1M context captured in `answering()`.
        assert_eq!(read_session_id(&conv).as_deref(), Some("acp-sess-1"));
        let ans = backend.answering(Some("gemini-4-neon-high"), Some("gemini-4-neon-high".into()), None).unwrap();
        assert!(ans.cloud);
        assert_eq!(ans.name.as_deref(), Some("Gemini 4 Neon (High)"));
        assert_eq!(ans.tier.as_deref(), Some("Google AI Ultra"));
        assert_eq!(ans.context, Some(1_048_576));

        // Thinking, normalized bash tool with non-zero exit_code marked is_error=true,
        // read_file location preserved as path, image block delivered, and usage reported.
        assert!(events.iter().any(|e| matches!(e, PassEvent::Thinking { delta, .. } if delta == "Checking. ")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "bash")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, is_error: true, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, args, .. } if name == "read_file" && args["path"] == "/tmp/doc.md")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Hello world! imgs=1")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Usage(u) if u.input == 100 && u.cache_read == 40 && u.output == 12)));

        // Second turn with updated persona closes and re-resumes the SAME session with new systemPrompt.append!
        let input2 = PassInput { prompt: "Second turn".into(), persona: "Be extra brief.".into(), ..input };
        backend.turn(Some("gemini-4-neon-high"), &input2, &mut |_| {}).unwrap();

        // Model switch calls `session/set_model` on the live warm session without respawning `agy acp`.
        let input3 = PassInput { prompt: "Third turn".into(), ..input2 };
        backend.turn(Some("gemini-4-hydrogen-low"), &input3, &mut |_| {}).unwrap();

        let logged: Vec<Value> = std::fs::read_to_string(&log_path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        // Spawned only ONCE across all 3 passes, with `--add-dir <Documents>`.
        let spawns: Vec<&Value> = logged.iter().filter(|e| e.get("argv").is_some()).collect();
        assert_eq!(spawns.len(), 1, "{spawns:?}");
        assert!(spawns[0]["argv"].as_array().unwrap().contains(&json!(docs.to_string_lossy())));
        // Permission request was auto-approved with `allow_once`.
        assert!(logged.iter().any(|e| e["perm_reply"]["result"]["outcome"]["optionId"] == "allow_once"));
        // Updated persona triggered session/close + session/resume with the new systemPrompt.append.
        assert!(logged.iter().any(|e| e["recv"]["method"] == "session/close"));
        assert!(logged.iter().any(|e| {
            e["recv"]["method"] == "session/resume" && e["recv"]["params"]["_meta"]["antigravity"]["systemPrompt"]["append"] == "Be extra brief."
        }));
        // Model switch sent `session/set_model` for the new model.
        assert!(logged.iter().any(|e| { e["recv"]["method"] == "session/set_model" && e["recv"]["params"]["modelId"] == "gemini-4-hydrogen-low" }));

        backend.shut_down();
    }

    #[test]
    fn native_acp_elicitation_answers_mid_turn_and_keeps_process_warm() {
        let scratch = Scratch::new();
        let log_path = scratch.0.join("acp-ask.jsonl");
        let stub = write_fake_acp(&scratch.0, &log_path);
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let backend = AgyBackend::new(env.clone(), scratch.0.clone());
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();

        let asked = Arc::new(Mutex::new(None::<OwnerQuestion>));
        let asked_cb = asked.clone();
        let mut events = Vec::new();
        let input = PassInput {
            prompt: "ASK_PIER".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(move |question| {
                *asked_cb.lock().unwrap() = Some(question.clone());
                question.resolve_answer(json!({ "text": "2" }).as_object().unwrap()).unwrap()
            }),
        };
        backend.turn(None, &input, &mut |ev| events.push(ev)).unwrap();

        let q = asked.lock().unwrap().clone().expect("elicitation received");
        assert_eq!(q.text, "Which pier?");
        assert_eq!(q.questions[0].options.len(), 2);
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "ask_question")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, is_error: false, .. } if output == "South pier")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Booked: 2")));

        // Follow-up turn still runs on the same warm ACP process, and `initialize` advertised `elicitation.form`.
        let input2 = PassInput { prompt: "Next turn".into(), ..input };
        backend.turn(None, &input2, &mut |_| {}).unwrap();

        let logged: Vec<Value> = std::fs::read_to_string(&log_path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(
            logged
                .iter()
                .any(|e| { e["recv"]["method"] == "initialize" && e["recv"]["params"]["clientCapabilities"]["elicitation"]["form"].is_object() })
        );
        assert!(logged.iter().any(|e| {
            e["elicit_reply"]["id"] == "elicit-1"
                && e["elicit_reply"]["result"]["action"] == "accept"
                && e["elicit_reply"]["result"]["content"]["q1"] == "2"
        }));
        assert_eq!(logged.iter().filter(|e| e.get("argv").is_some()).count(), 1);
        backend.shut_down();
    }

    /// `agy acp` as a second prompt sent mid-turn finds it: the first prompt answered `end_turn` and the turn carried
    /// on under the second, or the second refused, here when it is "Refuse me".
    const FAKE_ACP_TAKES: &str = r#"#!/usr/bin/env python3
import json, sys

def emit(obj):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **obj}) + "\n")
    sys.stdout.flush()

def says(kind, text):
    emit({"method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": kind, "content": {"type": "text", "text": text}, "messageId": kind}}})

requests = (json.loads(line) for line in sys.stdin if line.strip())
for msg in requests:
    method, rid = msg.get("method"), msg.get("id")
    if method == "session/new":
        emit({"id": rid, "result": {"sessionId": "s1"}})
    elif method == "session/prompt":
        says("agent_thought_chunk", "Checking.")
        steer = next(m for m in requests if m.get("method") == "session/prompt")
        if steer["params"]["prompt"][-1]["text"] == "Refuse me":
            emit({"id": steer["id"], "error": {"code": -32600, "message": "no turn to steer"}})
            says("agent_message_chunk", "first only")
            emit({"id": rid, "result": {"stopReason": "end_turn"}})
        else:
            emit({"id": rid, "result": {"stopReason": "end_turn"}})
            says("agent_message_chunk", "both answered")
            emit({"id": steer["id"], "result": {"stopReason": "end_turn"}})
    elif rid is not None:
        emit({"id": rid, "result": {}})
"#;

    #[test]
    fn a_steered_message_goes_to_agy_as_a_second_prompt_and_stays_queued_if_refused() {
        let scratch = Scratch::new();
        let stub = write_script(&scratch.0, "fake-agy", FAKE_ACP_TAKES);
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let pass = |meanwhile: &str| {
            let input = PassInput {
                prompt: "Check the pier.".into(),
                lane: "main".into(),
                route: crate::turn::RoutePreference::Auto,
                history: Vec::new(),
                persona: String::new(),
                cwd: conv.clone(),
                env: env.clone(),
                steer: Default::default(),
                abort: Abort::new(),
                elicit: Arc::new(|_| ElicitationReply::Cancel),
            };
            let (steer, meanwhile) = (input.steer.clone(), meanwhile.to_string());
            let backend = AgyBackend::new(env.clone(), scratch.0.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut events = Vec::new();
                let result = backend.turn(None, &input, &mut |ev| {
                    if events.is_empty() {
                        assert!(steer.offer(&meanwhile));
                    }
                    events.push(ev)
                });
                backend.shut_down();
                let _ = tx.send(result.map(|()| events));
            });
            let events = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the pass never ended").unwrap();
            events
                .into_iter()
                .filter_map(|event| match event {
                    PassEvent::Taken(text) => Some(format!("taken {text}")),
                    PassEvent::Text { delta, .. } => Some(delta),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(pass("And the ferry?"), ["taken And the ferry?", "both answered"]);
        // Refused, it is never taken, so Ghost keeps it queued and runs it as the next pass.
        assert_eq!(pass("Refuse me"), ["first only"]);
    }

    #[test]
    fn stale_session_recovers_with_session_new_and_unauth_surfaces_login_hint() {
        let scratch = Scratch::new();
        let log_path = scratch.0.join("acp-err.jsonl");
        let stub = write_fake_acp(&scratch.0, &log_path);
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let backend = AgyBackend::new(env.clone(), scratch.0.clone());
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();

        // Stale `.agy-session` falls back once to `session/new`.
        write_session_file(&conv, SESSION_FILE, "stale-session");
        let input = PassInput {
            prompt: "Hi".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        backend.turn(None, &input, &mut |_| {}).unwrap();
        assert_eq!(read_session_id(&conv).as_deref(), Some("acp-sess-1"));

        // ACP -32000 Authentication required produces actionable login guidance.
        backend.reset_session();
        write_session_file(&conv, SESSION_FILE, "unauth-session");
        let err = backend.turn(None, &input, &mut |_| {}).unwrap_err();
        assert!(err.contains("agy login") && err.contains("agy acp --login"), "{err}");
        backend.shut_down();
    }

    #[test]
    fn parses_agy_models_output_and_encodes_base64() {
        let sample =
            "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-high           Claude Opus 5.5 (High)\n";
        let listed = parse_agy_models(sample);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0], ListedAgentModel { id: "gemini-4-neon-high".into(), name: "Gemini 4 Neon (High)".into() });
        assert_eq!(listed[1], ListedAgentModel { id: "claude-opus-5-5-high".into(), name: "Claude Opus 5.5 (High)".into() });
        assert_eq!(b64_standard(b"f"), "Zg==");
        assert_eq!(b64_standard(b"fo"), "Zm8=");
        assert_eq!(b64_standard(b"foo"), "Zm9v");
        assert_eq!(b64_standard(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn offline_empty_model_catalog_explains_reachability_retires_stale_worker_and_preserves_real_unknown_models() {
        let scratch = Scratch::new();
        let mode_file = scratch.0.join("mode.txt");
        let spawn_log = scratch.0.join("spawns.txt");
        let stub = write_script(
            &scratch.0,
            "fake-agy-offline",
            &format!(
                r#"#!/usr/bin/env python3
import json, pathlib, sys
mode = pathlib.Path({mode:?}).read_text().strip()
with open({spawns:?}, "a") as f:
    f.write(mode + "\n")
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        emit({{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": 1}}}})
    elif m in ("session/new", "session/resume"):
        res = {{"sessionId": "s-offline"}}
        if mode == "online":
            res["models"] = {{
                "availableModels": [{{"modelId": "gemini-4-neon-xhigh", "name": "Gemini 4 Neon (XHigh)"}}],
                "currentModelId": "gemini-4-neon-xhigh",
            }}
        emit({{"jsonrpc": "2.0", "id": rid, "result": res}})
    elif m == "session/set_model":
        wanted = msg["params"]["modelId"]
        if mode == "online" and wanted == "gemini-4-neon-xhigh":
            emit({{"jsonrpc": "2.0", "id": rid, "result": {{}}}})
        else:
            emit({{"jsonrpc": "2.0", "id": rid, "error": {{"code": -32602, "message": f"Unknown model ID: {{wanted}}"}}}})
    elif m == "session/prompt":
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": "s-offline", "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "online ok"}}, "messageId": "m1"}}}}}})
        emit({{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}})
    elif rid is not None:
        emit({{"jsonrpc": "2.0", "id": rid, "result": {{}}}})
"#,
                mode = mode_file.to_string_lossy(),
                spawns = spawn_log.to_string_lossy(),
            ),
        );
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let backend = AgyBackend::new(env.clone(), scratch.0.clone());
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = PassInput {
            prompt: "Daily review".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };

        // 1. Offline warm_session and turn: empty model catalog translates misleading `Unknown model ID` and retires the offline worker.
        std::fs::write(&mode_file, "offline").unwrap();
        write_session_file(&conv, SESSION_FILE, "s-offline");
        backend.warm_session(&conv, "", Some("gemini-4-neon-xhigh"));
        let err = backend.turn(Some("gemini-4-neon-xhigh"), &input, &mut |_| {}).unwrap_err();
        assert_eq!(err, AGY_MODEL_LIST_UNREACHABLE);

        // 2. Network returns: next turn spawns a fresh online `agy acp` and succeeds instead of reusing a stale offline worker.
        std::fs::write(&mode_file, "online").unwrap();
        let mut text = String::new();
        backend
            .turn(Some("gemini-4-neon-xhigh"), &input, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    text.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(text, "online ok");

        // 3. Online with a genuinely bogus model ID: real `Unknown model ID` error still surfaces.
        let bad = backend.turn(Some("nonexistent-model"), &input, &mut |_| {}).unwrap_err();
        assert!(bad.contains("Unknown model ID: nonexistent-model"), "{bad}");

        let spawns: Vec<String> = std::fs::read_to_string(&spawn_log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(spawns, vec!["offline", "offline", "online"]);
        backend.shut_down();
    }

    #[test]
    fn streams_multi_output_background_reupdates_plan_compaction_and_post_end_turn_idle_wakeups() {
        let scratch = Scratch::new();
        let perm_log = scratch.0.join("perms.jsonl");
        let stub = write_script(
            &scratch.0,
            "fake-agy-multi",
            &format!(
                r#"#!/usr/bin/env python3
import json, sys, threading, time

perm_log = {perm_log:?}
lock = threading.Lock()
def emit(obj):
    with lock:
        sys.stdout.write(json.dumps({{"jsonrpc": "2.0", **obj}}) + "\n")
        sys.stdout.flush()

def update(u):
    emit({{"method": "session/update", "params": {{"sessionId": "s-multi", "update": u}}}})

def fire_idle_wakeup():
    time.sleep(0.05)
    # Unsolicited post-end_turn permission request + tool + reply while idle.
    emit({{"id": 777, "method": "session/request_permission", "params": {{"sessionId": "s-multi", "options": [{{"optionId": "allow_once", "kind": "allow_once", "name": "Allow"}}]}}}})
    update({{"sessionUpdate": "tool_call", "toolCallId": "idle-1", "name": "run_command", "args": {{"CommandLine": "tail log", "toolSummary": "Check daemon log"}}, "status": "in_progress"}})
    update({{"sessionUpdate": "tool_call_update", "toolCallId": "idle-1", "name": "run_command", "status": "completed", "rawOutput": {{"output": "exit 1", "exit_code": 0}}}})
    update({{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "Dev server exited with code 1."}}, "messageId": "idle-msg"}})

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("id") == 777 and "result" in msg:
        with open(perm_log, "a") as f:
            f.write(json.dumps(msg) + "\n")
        continue
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        emit({{"id": rid, "result": {{"protocolVersion": 1}}}})
    elif m in ("session/new", "session/resume"):
        emit({{"id": rid, "result": {{"sessionId": "s-multi"}}}})
    elif m == "session/prompt":
        update({{"sessionUpdate": "tool_call", "toolCallId": "bg-1", "name": "run_command", "args": {{"CommandLine": "cargo test", "toolSummary": "Cargo test"}}, "status": "in_progress"}})
        update({{"sessionUpdate": "tool_call_update", "toolCallId": "bg-1", "name": "run_command", "status": "completed", "rawOutput": {{"output": "Command is still running in the background as task cmd-1.", "exit_code": 0}}}})
        update({{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "Started cargo test in the background."}}, "messageId": "step-1"}})
        update({{"sessionUpdate": "usage_update", "used": 100, "size": 1048576}})
        # Later re-update on the SAME toolCallId + plan + compaction before output 2.
        update({{"sessionUpdate": "tool_call_update", "toolCallId": "bg-1", "name": "run_command", "status": "failed", "rawOutput": {{"output": "2 tests failed", "exit_code": 1}}}})
        update({{"sessionUpdate": "plan", "entries": [{{"content": "Fix failing test", "status": "in_progress"}}]}} )
        update({{"sessionUpdate": "compaction_update", "status": "completed"}})
        update({{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "Cargo test finished with 2 failures."}}, "messageId": "step-2"}})
        emit({{"id": rid, "result": {{"stopReason": "end_turn"}}}})
        threading.Thread(target=fire_idle_wakeup, daemon=True).start()
    elif rid is not None:
        emit({{"id": rid, "result": {{}}}})
"#,
                perm_log = perm_log.display().to_string()
            ),
        );
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let backend = AgyBackend::new(env.clone(), scratch.0.clone());
        let idle_got = Arc::new(Mutex::new(Vec::<(String, Vec<AssistantPart>)>::new()));
        let idle_sink = idle_got.clone();
        backend.set_idle_sink(Arc::new(move |lane, parts| {
            idle_sink.lock().unwrap().push((lane.to_string(), parts));
        }));

        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = PassInput {
            prompt: "Run tests".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut events = Vec::new();
        backend.turn(None, &input, &mut |ev| events.push(ev)).unwrap();

        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { block, delta } if block == "a-step-1" && delta.contains("Started cargo test"))));
        assert!(events.iter().any(|e| matches!(e, PassEvent::StepEnd)));
        assert!(events.iter().any(|e| matches!(
            e,
            PassEvent::Notice { text, detail: Some(d), failed: true } if text == "Cargo test failed" && d == "2 tests failed"
        )));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "update_steps")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Notice { text, .. } if text == "Context compacted")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { block, delta } if block == "a-step-2" && delta.contains("2 failures"))));

        // Wait for the unsolicited post-`end_turn` idle wakeup to flush cleanly via `idle_sink` and auto-approve permission.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !idle_got.lock().unwrap().is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for idle ACP wakeup");
            std::thread::sleep(Duration::from_millis(20));
        }
        let received = idle_got.lock().unwrap();
        assert_eq!(received[0].0, "main");
        assert!(received[0].1.iter().any(|p| matches!(p, AssistantPart::ToolCall { name, .. } if name == "bash")));
        assert!(received[0].1.iter().any(|p| matches!(p, AssistantPart::Text { text } if text == "Dev server exited with code 1.")));
        let perms = std::fs::read_to_string(&perm_log).unwrap_or_default();
        assert!(perms.contains("allow_once"), "idle permission request was not auto-approved: {perms}");
        drop(received);
        backend.shut_down();
    }
}
