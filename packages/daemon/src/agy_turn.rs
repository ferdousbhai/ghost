//! Official Agent Client Protocol (ACP) adapter for Omarchy's installed `agy`
//! binary + pure-Rust decision-model engine (CONTRACTS.md "What answers",
//! "Decision model"):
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
//! - Decision-model classification (`POST /api/decide` and ambient For you)
//!   runs directly in Rust via [`DecisionClient`].
use crate::abort::Abort;
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::{Env, var, which};
use crate::turn::{Answerer, Answering, ElicitationReply, NO_MODEL, OwnerQuestion, PassEvent, PassInput, Usage};
use crate::xdg::documents_dir;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Sidecar inside `conversation/` holding the `agy` ACP session UUID for resume.
pub const SESSION_FILE: &str = ".agy-session";
const STDERR_TAIL_BYTES: usize = 8_192;
const MODELS_TIMEOUT: Duration = Duration::from_secs(15);
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);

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

/// Parse `agy models` stdout (`<id>\t<Display Name>` per line, skipping status lines).
pub fn parse_agy_models(stdout: &str) -> Vec<ListedAgentModel> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((id, name)) = trimmed.split_once('\t') else { continue };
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

/// Read the persisted `agy` ACP session id from `conversation/.agy-session`, if valid.
pub fn read_session_id(conversation_dir: &Path) -> Option<String> {
    let text = crate::private_file::read_text(&conversation_dir.join(SESSION_FILE)).ok()??;
    let id = text.trim();
    (!id.is_empty() && id.len() <= 128 && !id.starts_with('-') && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        .then(|| id.to_string())
}

fn write_session_id(conversation_dir: &Path, id: &str) {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.starts_with('-') {
        return;
    }
    let _ = crate::private_file::write_text_atomic(&conversation_dir.join(SESSION_FILE), &format!("{trimmed}\n"));
}

fn remove_session_id(conversation_dir: &Path) {
    let _ = std::fs::remove_file(conversation_dir.join(SESSION_FILE));
}

/// Standard padded RFC 4648 base64 for ACP `image` prompt blocks.
fn b64_standard(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = u32::from(chunk[0]);
        let b = u32::from(*chunk.get(1).unwrap_or(&0));
        let c = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (a << 16) | (b << 8) | c;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3f) as usize] as char } else { '=' });
    }
    out
}

/// Build ACP `session/prompt` content blocks: native `image` blocks for any validated
/// `![...](attachments/<file>)` references under `cwd`, followed by the `text` block.
fn build_prompt_blocks(cwd: &Path, prompt: &str) -> Vec<Value> {
    let mut blocks = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = prompt;
    while let Some(at) = rest.find("](attachments/") {
        rest = &rest[at + "](attachments/".len()..];
        let Some(end) = rest.find(')') else { break };
        let name = &rest[..end];
        rest = &rest[end + 1..];
        if seen.insert(name.to_string())
            && let Ok(att) = crate::attachments::read_attachment(cwd, name)
        {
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

fn wait_exited(child: &mut Child, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    !matches!(child.try_wait(), Ok(None))
}

fn spawn_cancel_watchdog(pid: u32, finished: Arc<AtomicBool>, grace: Duration) {
    if pid == 0 {
        return;
    }
    std::thread::spawn(move || {
        let wait_until = |dur: Duration| {
            let deadline = Instant::now() + dur;
            while Instant::now() < deadline {
                if finished.load(Ordering::SeqCst) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            finished.load(Ordering::SeqCst)
        };
        if wait_until(grace) {
            return;
        }
        let pgid = -(pid as libc::pid_t);
        // SAFETY: signals only the exact un-reaped process group created for this spawned `agy acp` child.
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if wait_until(Duration::from_secs(2)) {
            return;
        }
        // SAFETY: ensures surviving members of that exact un-reaped process group exit after grace period.
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    });
}

fn looks_like_missing_conversation(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    (lower.contains("conversation") || lower.contains("session"))
        && (lower.contains("not found") || lower.contains("unknown") || lower.contains("does not exist"))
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
    let mut guard = stdin.lock().unwrap();
    let encoded = serde_json::to_string(message).map_err(|e| format!("Failed to encode ACP message: {e}"))?;
    guard.write_all(encoded.as_bytes()).map_err(|e| format!("Failed writing to `agy acp`: {e}"))?;
    guard.write_all(b"\n").map_err(|e| format!("Failed writing newline to `agy acp`: {e}"))?;
    guard.flush().map_err(|e| format!("Failed flushing `agy acp` stdin: {e}"))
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
            .or_else(|| options.first())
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

/// Persistent `agy acp` stdio JSON-RPC client owned by [`AgyAnswerer`].
struct AcpClient {
    agent_path: PathBuf,
    cwd: PathBuf,
    documents_dir: PathBuf,
    child: Child,
    pid: u32,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    stdout: BufReader<ChildStdout>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    next_id: u64,
    session_id: Option<String>,
    loaded_persona: String,
    applied_model: Option<String>,
    default_model_id: Option<String>,
}

impl AcpClient {
    fn spawn(agent: &Path, cwd: &Path, documents: &Path, env: &Env, meta: &Arc<Mutex<AcpMeta>>) -> Result<Self, String> {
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

        let mut child = cmd.spawn().map_err(|e| format!("Could not start `{} acp`: {e}", agent.display()))?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| "ACP stdin unavailable.".to_string())?;
        let stdout = child.stdout.take().ok_or_else(|| "ACP stdout unavailable.".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "ACP stderr unavailable.".to_string())?;

        // Drain stderr concurrently so the child can never deadlock on a full pipe.
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let tail_sink = stderr_tail.clone();
        let stderr_thread = std::thread::spawn(move || {
            let mut reader = stderr;
            let mut buf = [0u8; 4096];
            while let Ok(read) = reader.read(&mut buf) {
                if read == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buf[..read]);
                let mut tail = tail_sink.lock().unwrap();
                tail.push_str(&text);
                if tail.len() > STDERR_TAIL_BYTES {
                    let mut cut = tail.len() - STDERR_TAIL_BYTES;
                    while !tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    tail.drain(..cut);
                }
            }
        });

        let mut client = Self {
            agent_path: agent.to_path_buf(),
            cwd: cwd.to_path_buf(),
            documents_dir: documents.to_path_buf(),
            child,
            pid,
            stdin: Some(Arc::new(Mutex::new(stdin))),
            stdout: BufReader::new(stdout),
            stderr_tail,
            stderr_thread: Some(stderr_thread),
            next_id: 0,
            session_id: None,
            loaded_persona: String::new(),
            applied_model: None,
            default_model_id: None,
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
            meta,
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
        self.next_id += 1;
        let id = self.next_id;
        let stdin = self.stdin_arc()?;
        send_rpc_line(&stdin, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        Ok(id)
    }

    fn read_message(&mut self) -> Result<Option<Value>, String> {
        let mut line = String::new();
        loop {
            line.clear();
            match self.stdout.read_line(&mut line) {
                Ok(0) => return Ok(None),
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || !trimmed.starts_with('{') {
                        continue;
                    }
                    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                        return Ok(Some(value));
                    }
                }
                Err(err) => return Err(format!("Failed reading `agy acp` output: {err}")),
            }
        }
    }

    fn last_stderr_line(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap();
        tail.trim().lines().last().unwrap_or("").trim().to_string()
    }

    fn call_control(&mut self, method: &str, params: Value, meta: &Arc<Mutex<AcpMeta>>) -> Result<Value, String> {
        let req_id = self.send_request(method, params)?;
        let stdin = self.stdin_arc()?;
        loop {
            let Some(msg) = self.read_message()? else {
                let err = self.last_stderr_line();
                return Err(if err.is_empty() {
                    format!("`agy acp` closed while handling `{method}`.")
                } else {
                    format!("`agy acp` closed while handling `{method}`: {err}")
                });
            };
            if msg.get("method").is_some() && msg.get("id").is_some_and(|v| !v.is_null()) {
                handle_server_request(&stdin, &msg);
                continue;
            }
            if msg["method"].as_str() == Some("session/update") {
                meta.lock().unwrap().ingest_update(&msg["params"]["update"]);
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

    fn close_session(&mut self, meta: &Arc<Mutex<AcpMeta>>) {
        let Some(sid) = self.session_id.take() else { return };
        self.loaded_persona.clear();
        self.applied_model = None;
        let _ = self.call_control("session/close", json!({ "sessionId": sid }), meta);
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
        persona: &str,
        chosen_model: Option<&str>,
        allow_new: bool,
        meta: &Arc<Mutex<AcpMeta>>,
    ) -> Result<Option<String>, String> {
        let disk_session = read_session_id(&self.cwd);

        // Close any open session whose disk id was replaced/trashed or whose persona changed.
        if let Some(open_sid) = &self.session_id
            && (disk_session.as_deref() != Some(open_sid.as_str()) || self.loaded_persona != persona)
        {
            self.close_session(meta);
        }

        if self.session_id.is_none() {
            let mut opened: Option<(String, Value)> = None;
            if let Some(sid) = disk_session {
                let params = self.session_params(persona, Some(&sid));
                match self.call_control("session/resume", params, meta) {
                    Ok(res) => {
                        let resolved = res["sessionId"].as_str().filter(|s| !s.is_empty()).unwrap_or(&sid).to_string();
                        opened = Some((resolved, res));
                    }
                    Err(err) if allow_new && looks_like_missing_conversation(&err) => {
                        remove_session_id(&self.cwd);
                    }
                    Err(err) => return Err(err),
                }
            }
            if opened.is_none() {
                if !allow_new {
                    return Ok(None);
                }
                let params = self.session_params(persona, None);
                let res = self.call_control("session/new", params, meta)?;
                let sid = res["sessionId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "`agy acp` session/new did not return a sessionId.".to_string())?
                    .to_string();
                write_session_id(&self.cwd, &sid);
                opened = Some((sid, res));
            }
            if let Some((sid, res)) = opened {
                meta.lock().unwrap().ingest_session(&res);
                self.default_model_id = res["models"]["currentModelId"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                self.session_id = Some(sid.clone());
                self.loaded_persona = persona.to_string();
                self.applied_model = None;
                // Stay in `auto` mode (non-fatal if a minimal test server omits modes).
                let _ = self.call_control("session/set_mode", json!({ "sessionId": sid, "modeId": "auto" }), meta);
            }
        }

        let Some(sid) = self.session_id.clone() else { return Ok(None) };
        let desired = chosen_model.map(str::to_string);
        if desired != self.applied_model {
            let target = desired.as_deref().or(self.default_model_id.as_deref());
            if let Some(model_id) = target {
                self.call_control("session/set_model", json!({ "sessionId": sid, "modelId": model_id }), meta)?;
            }
            self.applied_model = desired;
        }
        Ok(Some(sid))
    }

    fn run_prompt(
        &mut self,
        session_id: &str,
        input: &PassInput,
        meta: &Arc<Mutex<AcpMeta>>,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<bool, String> {
        let blocks = build_prompt_blocks(&input.cwd, &input.prompt);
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

        let mut started_tools: HashSet<String> = HashSet::new();
        let mut ended_tools: HashSet<String> = HashSet::new();
        let mut question_summaries: HashMap<String, String> = HashMap::new();
        let mut eof_broken = false;
        let mut outcome: Result<(), String> = Ok(());

        loop {
            let msg = match self.read_message() {
                Ok(Some(msg)) => msg,
                Ok(None) => {
                    eof_broken = true;
                    if !input.abort.is_aborted() {
                        let why = self.last_stderr_line();
                        outcome = Err(if why.is_empty() { "`agy acp` exited unexpectedly during the turn.".to_string() } else { why });
                    }
                    break;
                }
                Err(err) => {
                    eof_broken = true;
                    if !input.abort.is_aborted() {
                        outcome = Err(err);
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
                                question_summaries.insert(tool_call_id, summary);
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
                        emit_tool_start(update, &mut started_tools, on_event);
                    }
                    Some("tool_call_update") => {
                        let call_id = emit_tool_start(update, &mut started_tools, on_event);
                        let status = update["status"].as_str().unwrap_or("");
                        if matches!(status, "completed" | "failed" | "error" | "cancelled") && ended_tools.insert(call_id.clone()) {
                            let mut output = extract_tool_output(update);
                            if let Some(summary) = question_summaries.remove(&call_id) {
                                output = summary;
                            }
                            let is_error = is_tool_error(update, status);
                            on_event(PassEvent::ToolEnd { id: call_id, is_error, output });
                        } else if status == "in_progress" {
                            let output = extract_tool_output(update);
                            if !output.is_empty() {
                                on_event(PassEvent::ToolUpdate { id: call_id, output });
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if msg["id"].as_u64() == Some(req_id) {
                finished.store(true, Ordering::SeqCst);
                if let Some(error) = msg.get("error").filter(|v| !v.is_null()) {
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
        outcome.map(|()| eof_broken)
    }
}

fn emit_tool_start(update: &Value, started_tools: &mut HashSet<String>, on_event: &mut dyn FnMut(PassEvent)) -> String {
    let call_id = update["toolCallId"].as_str().unwrap_or("tool").to_string();
    if started_tools.insert(call_id.clone()) {
        let raw_name = update["name"].as_str().or_else(|| update["title"].as_str()).unwrap_or("tool");
        let raw_args = if update["args"].is_object() { &update["args"] } else { &update["rawInput"] };
        let (name, args) = normalize_tool_call(raw_name, raw_args, update.get("locations"));
        on_event(PassEvent::ToolStart { id: call_id.clone(), name, args });
    }
    call_id
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if let (Some(sid), Some(stdin)) = (self.session_id.take(), self.stdin.as_ref()) {
            let _ = send_rpc_line(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": self.next_id + 1,
                    "method": "session/close",
                    "params": { "sessionId": sid },
                }),
            );
        }
        // Drop stdin first so EOF signals `agy acp` to shut down gracefully.
        self.stdin = None;
        if !wait_exited(&mut self.child, SHUTDOWN_GRACE) {
            let pgid = -(self.pid as libc::pid_t);
            // SAFETY: signals only the exact process group created for this spawned `agy acp` child.
            unsafe {
                libc::kill(pgid, libc::SIGTERM);
            }
            if !wait_exited(&mut self.child, Duration::from_millis(200)) {
                // SAFETY: final cleanup of this exact spawned process group after SIGTERM grace.
                unsafe {
                    libc::kill(pgid, libc::SIGKILL);
                }
                let _ = self.child.wait();
            }
        }
        if let Some(thread) = self.stderr_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answers Ghost turns via Omarchy's `agy acp` binary and decision requests via pure-Rust [`DecisionClient`].
pub struct AgyAnswerer {
    env: Env,
    owner_home: PathBuf,
    pub named: Mutex<Option<String>>,
    meta: Arc<Mutex<AcpMeta>>,
    client: Mutex<Option<AcpClient>>,
    decisions: DecisionClient,
}

impl AgyAnswerer {
    pub fn new(env: Env, owner_home: PathBuf, model: Option<String>, decision_model: Option<String>) -> Self {
        let decisions = DecisionClient::new(env.clone(), owner_home.clone(), decision_model);
        Self { env, owner_home, named: Mutex::new(model), meta: Arc::new(Mutex::new(AcpMeta::default())), client: Mutex::new(None), decisions }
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

    fn ensure_connected<'a>(
        guard: &'a mut Option<AcpClient>,
        agent: &Path,
        cwd: &Path,
        documents: &Path,
        env: &Env,
        meta: &Arc<Mutex<AcpMeta>>,
    ) -> Result<&'a mut AcpClient, String> {
        let reuse = guard.as_mut().is_some_and(|c| c.is_alive() && c.agent_path == agent && c.cwd == cwd && c.documents_dir == documents);
        if !reuse {
            *guard = None;
            let spawned = AcpClient::spawn(agent, cwd, documents, env, meta)?;
            *guard = Some(spawned);
        }
        Ok(guard.as_mut().expect("just connected"))
    }
}

impl Answerer for AgyAnswerer {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let Some(agent) = find_agent(&self.env) else {
            return Err(NO_MODEL.to_string());
        };
        let chosen = self.named.lock().unwrap().clone();
        let documents = documents_dir(&input.env, &self.owner_home);
        let mut guard = self.client.lock().unwrap();

        let client = Self::ensure_connected(&mut guard, &agent, &input.cwd, &documents, &input.env, &self.meta)?;
        let session_id = match client.ensure_session(&input.persona, chosen.as_deref(), true, &self.meta) {
            Ok(Some(sid)) => sid,
            Ok(None) => return Err("Could not open an ACP session.".to_string()),
            Err(_) if !client.is_alive() && !input.abort.is_aborted() => {
                // Transparently respawn once if an idle ACP subprocess died before handling this pass.
                *guard = None;
                let fresh = Self::ensure_connected(&mut guard, &agent, &input.cwd, &documents, &input.env, &self.meta)?;
                fresh
                    .ensure_session(&input.persona, chosen.as_deref(), true, &self.meta)?
                    .ok_or_else(|| "Could not open an ACP session.".to_string())?
            }
            Err(err) => return Err(err),
        };

        let result = guard.as_mut().expect("connected").run_prompt(&session_id, input, &self.meta, on_event);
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

    fn answering(&self) -> Option<Answering> {
        find_agent(&self.env)?;
        let chosen = self.named.lock().unwrap().clone();
        let (default_id, context, tier) = {
            let meta = self.meta.lock().unwrap();
            (meta.default_model_id.clone(), meta.context, meta.tier.clone())
        };
        let name = match chosen.as_deref().or(default_id.as_deref()) {
            Some(id) => self.display_name_for(id),
            None => "agy".to_string(),
        };
        Some(Answering { cloud: true, name: Some(name), context, tier, chosen })
    }

    fn choose_model(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
    }

    fn warm_session(&self, cwd: &Path, persona: &str) {
        let Some(agent) = find_agent(&self.env) else { return };
        if read_session_id(cwd).is_none() || !cwd.is_dir() {
            return;
        }
        let chosen = self.named.lock().unwrap().clone();
        let documents = documents_dir(&self.env, &self.owner_home);
        let mut guard = self.client.lock().unwrap();
        if let Ok(client) = Self::ensure_connected(&mut guard, &agent, cwd, &documents, &self.env, &self.meta) {
            let _ = client.ensure_session(persona, chosen.as_deref(), false, &self.meta);
        }
    }

    fn reset_session(&self) {
        let mut guard = self.client.lock().unwrap();
        if let Some(client) = guard.as_mut() {
            client.close_session(&self.meta);
        }
        // Drop the subprocess so `conversation/` can be moved to Trash without leaving a stale cwd inode.
        *guard = None;
    }

    fn shut_down(&self) {
        let mut guard = self.client.lock().unwrap();
        *guard = None;
    }

    fn deciding(&self) -> Option<Answering> {
        self.decisions.deciding()
    }

    fn choose_decision(&self, named: Option<String>) {
        self.decisions.choose(named);
    }

    fn decide(&self, request: &DecisionRequest, abort: &Abort) -> Result<DecisionResponse, String> {
        self.decisions.decide(request, abort)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let answerer = AgyAnswerer::new(env.clone(), scratch.0.clone(), Some("gemini-4-neon-high".into()), None);
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();

        // Save a real PNG attachment so ACP sends a native `image` content block.
        let att_rel = crate::attachments::save_attachment(&conv, b"\x89PNG\r\n\x1a\nrest").unwrap();

        let mut events = Vec::new();
        let input = PassInput {
            prompt: format!("![image]({att_rel})\nNEED_PERM FAIL_TOOL"),
            persona: "Be concise.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        answerer.turn(&input, &mut |ev| events.push(ev)).unwrap();

        // Session id persisted, subscription tier + 1M context captured in `answering()`.
        assert_eq!(read_session_id(&conv).as_deref(), Some("acp-sess-1"));
        let ans = answerer.answering().unwrap();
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
        answerer.turn(&input2, &mut |_| {}).unwrap();

        // Model switch calls `session/set_model` on the live warm session without respawning `agy acp`.
        answerer.choose_model(Some("gemini-4-hydrogen-low".into()));
        let input3 = PassInput { prompt: "Third turn".into(), ..input2 };
        answerer.turn(&input3, &mut |_| {}).unwrap();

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

        answerer.shut_down();
    }

    #[test]
    fn native_acp_elicitation_answers_mid_turn_and_keeps_process_warm() {
        let scratch = Scratch::new();
        let log_path = scratch.0.join("acp-ask.jsonl");
        let stub = write_fake_acp(&scratch.0, &log_path);
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let answerer = AgyAnswerer::new(env.clone(), scratch.0.clone(), None, None);
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();

        let asked = Arc::new(Mutex::new(None::<OwnerQuestion>));
        let asked_cb = asked.clone();
        let mut events = Vec::new();
        let input = PassInput {
            prompt: "ASK_PIER".into(),
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            abort: Abort::new(),
            elicit: Arc::new(move |question| {
                *asked_cb.lock().unwrap() = Some(question.clone());
                question.resolve_answer(json!({ "text": "2" }).as_object().unwrap()).unwrap()
            }),
        };
        answerer.turn(&input, &mut |ev| events.push(ev)).unwrap();

        let q = asked.lock().unwrap().clone().expect("elicitation received");
        assert_eq!(q.text, "Which pier?");
        assert_eq!(q.questions[0].options.len(), 2);
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "ask_question")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, is_error: false, .. } if output == "South pier")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Booked: 2")));

        // Follow-up turn still runs on the same warm ACP process, and `initialize` advertised `elicitation.form`.
        let input2 = PassInput { prompt: "Next turn".into(), ..input };
        answerer.turn(&input2, &mut |_| {}).unwrap();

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
        answerer.shut_down();
    }

    #[test]
    fn stale_session_recovers_with_session_new_and_unauth_surfaces_login_hint() {
        let scratch = Scratch::new();
        let log_path = scratch.0.join("acp-err.jsonl");
        let stub = write_fake_acp(&scratch.0, &log_path);
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let answerer = AgyAnswerer::new(env.clone(), scratch.0.clone(), None, None);
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();

        // Stale `.agy-session` falls back once to `session/new`.
        write_session_id(&conv, "stale-session");
        let input = PassInput {
            prompt: "Hi".into(),
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        answerer.turn(&input, &mut |_| {}).unwrap();
        assert_eq!(read_session_id(&conv).as_deref(), Some("acp-sess-1"));

        // ACP -32000 Authentication required produces actionable login guidance.
        answerer.reset_session();
        write_session_id(&conv, "unauth-session");
        let err = answerer.turn(&input, &mut |_| {}).unwrap_err();
        assert!(err.contains("agy login") && err.contains("agy acp --login"), "{err}");
        answerer.shut_down();
    }

    #[test]
    fn parses_agy_models_output_and_encodes_base64() {
        let sample = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let listed = parse_agy_models(sample);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0], ListedAgentModel { id: "gemini-4-neon-high".into(), name: "Gemini 4 Neon (High)".into() });
        assert_eq!(listed[1], ListedAgentModel { id: "claude-opus-5-5-high".into(), name: "Claude Opus 5.5 (High)".into() });
        assert_eq!(b64_standard(b"f"), "Zg==");
        assert_eq!(b64_standard(b"fo"), "Zm8=");
        assert_eq!(b64_standard(b"foo"), "Zm9v");
        assert_eq!(b64_standard(b"foobar"), "Zm9vYmFy");
    }
}
