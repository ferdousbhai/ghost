//! Official headless `stream-json` adapter for Omarchy's installed Claude Code
//! binary (`claude`):
//!
//! - Runs `claude -p --input-format stream-json --output-format stream-json
//!   --verbose --include-partial-messages --permission-prompt-tool stdio
//!   --system-prompt-snapshot off` as a persistent subprocess, persisting
//!   `session_id` in `conversation/.claude-session` so `claude` owns its own
//!   sign-in, caching, compaction, skills, and tools.
//! - Delivers Ghost's rendered persona via `--append-system-prompt` and grants
//!   access to `Documents` via `--add-dir`.
//! - Sends validated conversation image attachments as native Anthropic base64
//!   `image` blocks, maps `AskUserQuestion` `can_use_tool` control requests to
//!   Ghost's live mid-turn elicitation flow (auto-allowing other tools), and
//!   normalizes tool events into Ghost's shared UI/Sources contract.
use crate::abort::Abort;
use crate::clock;
use crate::env::{Env, var, which};
use crate::turn::{
    Answering, CANCEL_GRACE, CONTROL_TIMEOUT, ElicitationReply, IdleCollector, IdleSink, LanePool, MODELS_TIMEOUT, NO_MODEL, NOTICE_DETAIL_MAX,
    OwnerQuestion, PassEvent, PassInput, StdioRouter, Usage, b64_standard, extract_attachment_names, read_session_file, remove_session_file,
    shutdown_child_group, spawn_cancel_watchdog, spawn_json_stdout_reader, spawn_retry, spawn_stderr_drain, write_ndjson_line, write_session_file,
};
use crate::xdg::documents_dir;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Sidecar inside `conversation/` holding the Claude Code `session_id` for `--resume`.
pub const SESSION_FILE: &str = ".claude-session";

/// Locate the Claude Code binary (`$GHOST_CLAUDE` override, else `claude` on `PATH`).
pub fn find_claude(env: &Env) -> Option<PathBuf> {
    if let Some(explicit) = var(env, "GHOST_CLAUDE") {
        let p = PathBuf::from(explicit);
        return p.is_file().then_some(p);
    }
    which("claude", env)
}

pub fn has_session_for(cwd: &Path, lane: &str) -> bool {
    read_session_file(cwd, &crate::lanes::session_file(SESSION_FILE, lane)).is_some()
}

/// One selectable Claude model reported by `initialize`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedClaudeModel {
    pub id: String,
    pub name: String,
}

/// Query installed `claude` for its available models via the `stream-json` `initialize` control handshake.
pub fn list_claude_models(env: &Env) -> Result<Vec<ListedClaudeModel>, String> {
    let Some(claude) = find_claude(env) else {
        return Err("`claude` is not installed on this machine.".to_string());
    };
    let mut cmd = Command::new(&claude);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompt-tool",
        "stdio",
        "--system-prompt-snapshot",
        "off",
    ])
    .env_clear()
    .envs(env)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .process_group(0);

    let mut child = spawn_retry(&mut cmd).map_err(|e| format!("Could not start `claude`: {e}"))?;
    let pid = child.id();
    let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| "Claude stdin unavailable.".to_string())?));
    let stdout = child.stdout.take().ok_or_else(|| "Claude stdout unavailable.".to_string())?;

    let req_id = "list-models";
    let init_req = json!({
        "type": "control_request",
        "request_id": req_id,
        "request": { "subtype": "initialize" },
    });
    if let Err(err) = write_ndjson_line(&stdin, "claude", &init_req) {
        drop(stdin);
        shutdown_child_group(&mut child, pid, &mut None);
        return Err(err);
    }

    let (tx, rx) = mpsc::channel::<Result<Vec<ListedClaudeModel>, String>>();
    let reader = std::thread::spawn(move || {
        let mut buf = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match buf.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(Err("`claude` closed before listing models.".to_string()));
                    return;
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                    if msg["type"].as_str() == Some("control_response") && msg["response"]["request_id"].as_str() == Some(req_id) {
                        let resp = &msg["response"];
                        if resp["subtype"].as_str() != Some("success") {
                            let err = resp["error"].as_str().unwrap_or("initialize failed").to_string();
                            let _ = tx.send(Err(format!("Could not list `claude` models: {err}")));
                            return;
                        }
                        let models = parse_init_models(&resp["response"]);
                        let _ = tx.send(Ok(models));
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("Failed reading `claude` output: {e}")));
                    return;
                }
            }
        }
    });

    let outcome = match rx.recv_timeout(MODELS_TIMEOUT) {
        Ok(res) => res,
        Err(_) => Err("Timed out listing `claude` models.".to_string()),
    };
    drop(stdin);
    shutdown_child_group(&mut child, pid, &mut None);
    let _ = reader.join();
    outcome
}

fn parse_init_models(response: &Value) -> Vec<ListedClaudeModel> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(list) = response["models"].as_array() {
        for entry in list {
            let Some(val) = entry["value"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
            if val == "default" || !seen.insert(val.to_string()) {
                continue;
            }
            let name =
                entry["displayName"].as_str().or_else(|| entry["resolvedModel"].as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(val);
            out.push(ListedClaudeModel { id: format!("claude/{val}"), name: name.to_string() });
        }
    }
    out
}

/// Build Anthropic `user` message content blocks: base64 `image` blocks for validated
/// `![...](attachments/<file>)` references under `cwd`, followed by the `text` block.
fn build_user_content(cwd: &Path, prompt: &str) -> Vec<Value> {
    let mut blocks = Vec::new();
    for name in extract_attachment_names(prompt) {
        if let Ok(att) = crate::attachments::read_attachment(cwd, &name) {
            blocks.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": att.content_type,
                    "data": b64_standard(&att.bytes),
                }
            }));
        }
    }
    blocks.push(json!({ "type": "text", "text": prompt }));
    blocks
}

/// Normalize Claude Code tool names & arguments into Ghost's shared UI/Sources/Documents contract.
fn normalize_tool_call(tool_name: &str, input: &Value) -> (String, Value) {
    match tool_name {
        "Bash" => {
            let mut obj = Map::new();
            if let Some(cmd) = input["command"].as_str() {
                obj.insert("command".to_string(), json!(cmd));
            }
            if let Some(desc) = input["description"].as_str() {
                obj.insert("description".to_string(), json!(desc));
            }
            if input["run_in_background"].as_bool() == Some(true) {
                obj.insert("run_in_background".to_string(), json!(true));
            }
            ("bash".to_string(), Value::Object(obj))
        }
        "Read" => {
            let mut obj = Map::new();
            if let Some(path) = input["file_path"].as_str().or_else(|| input["path"].as_str()) {
                obj.insert("path".to_string(), json!(path));
            }
            if let Some(offset) = input["offset"].as_u64() {
                obj.insert("start_line".to_string(), json!(offset));
                if let Some(limit) = input["limit"].as_u64().filter(|l| *l > 0) {
                    obj.insert("end_line".to_string(), json!(offset.saturating_add(limit).saturating_sub(1)));
                }
            }
            ("read_file".to_string(), Value::Object(obj))
        }
        "Edit" | "MultiEdit" => {
            let mut obj = if input.is_object() { input.as_object().cloned().unwrap_or_default() } else { Map::new() };
            if !obj.contains_key("path")
                && let Some(path) = input["file_path"].as_str()
            {
                obj.insert("path".to_string(), json!(path));
            }
            if tool_name == "MultiEdit"
                && let Some(edits) = input["edits"].as_array()
            {
                obj.insert("Edits".to_string(), Value::Array(edits.clone()));
            }
            ("edit_file".to_string(), Value::Object(obj))
        }
        "NotebookEdit" => {
            let mut obj = Map::new();
            if let Some(path) = input["notebook_path"].as_str().or_else(|| input["path"].as_str()) {
                obj.insert("path".to_string(), json!(path));
            }
            ("edit_file".to_string(), Value::Object(obj))
        }
        "Write" => {
            let mut obj = Map::new();
            if let Some(path) = input["file_path"].as_str().or_else(|| input["path"].as_str()) {
                obj.insert("path".to_string(), json!(path));
            }
            ("write_file".to_string(), Value::Object(obj))
        }
        "WebSearch" => {
            let mut obj = Map::new();
            if let Some(q) = input["query"].as_str() {
                obj.insert("query".to_string(), json!(q));
            }
            ("search_web".to_string(), Value::Object(obj))
        }
        "AskUserQuestion" => ("ask_question".to_string(), if input.is_object() { input.clone() } else { json!({}) }),
        "TodoWrite" => {
            if let Some(todos) = input["todos"].as_array() {
                let steps: Vec<Value> = todos
                    .iter()
                    .filter_map(|t| {
                        let title = t["content"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
                        let status = match t["status"].as_str().unwrap_or("pending") {
                            "completed" => "done",
                            "in_progress" => "in_progress",
                            "cancelled" => "skipped",
                            _ => "pending",
                        };
                        Some(json!({ "title": title, "status": status }))
                    })
                    .collect();
                if !steps.is_empty() {
                    return ("update_steps".to_string(), json!({ "steps": steps }));
                }
            }
            ("update_steps".to_string(), json!({}))
        }
        "Task" | "Agent" => {
            let mut obj = Map::new();
            if let Some(desc) = input["description"].as_str() {
                obj.insert("description".to_string(), json!(desc));
            }
            if let Some(kind) = input["subagent_type"].as_str() {
                obj.insert("role".to_string(), json!(kind));
            }
            ("invoke_subagent".to_string(), Value::Object(obj))
        }
        "ListAgents" => ("manage_subagents".to_string(), json!({ "action": "list" })),
        "TaskStop" => {
            let mut obj = Map::new();
            obj.insert("action".to_string(), json!("kill"));
            if let Some(id) = input["task_id"].as_str().or_else(|| input["shell_id"].as_str()) {
                obj.insert("task_id".to_string(), json!(id));
            }
            ("manage_task".to_string(), Value::Object(obj))
        }
        "TaskCreate" | "TaskUpdate" | "TaskList" | "TaskGet" => {
            let action = match tool_name {
                "TaskCreate" => "create",
                "TaskUpdate" => "update",
                "TaskList" => "list",
                _ => "get",
            };
            let mut obj = if input.is_object() { input.as_object().cloned().unwrap_or_default() } else { Map::new() };
            obj.insert("action".to_string(), json!(action));
            ("manage_task".to_string(), Value::Object(obj))
        }
        "SendMessage" => {
            let mut obj = if input.is_object() { input.as_object().cloned().unwrap_or_default() } else { Map::new() };
            if !obj.contains_key("recipient")
                && let Some(to) = input["to"].as_str()
            {
                obj.insert("recipient".to_string(), json!(to));
            }
            ("send_message".to_string(), Value::Object(obj))
        }
        "CronCreate" => {
            let mut obj = Map::new();
            if let Some(c) = input["cron"].as_str() {
                obj.insert("cron_expression".to_string(), json!(c));
            }
            if let Some(p) = input["prompt"].as_str() {
                obj.insert("prompt".to_string(), json!(p));
            }
            ("schedule".to_string(), Value::Object(obj))
        }
        "CronList" => ("schedule".to_string(), json!({ "action": "list" })),
        "CronDelete" => {
            let mut obj = Map::new();
            obj.insert("action".to_string(), json!("delete"));
            if let Some(id) = input["id"].as_str() {
                obj.insert("id".to_string(), json!(id));
            }
            ("schedule".to_string(), Value::Object(obj))
        }
        "ScheduleWakeup" => {
            let mut obj = Map::new();
            if let Some(secs) = input["delaySeconds"].as_u64() {
                obj.insert("duration_seconds".to_string(), json!(secs));
            }
            if let Some(reason) = input["reason"].as_str() {
                obj.insert("prompt".to_string(), json!(reason));
            }
            ("schedule".to_string(), Value::Object(obj))
        }
        "Workflow" => {
            let mut obj = if input.is_object() { input.as_object().cloned().unwrap_or_default() } else { Map::new() };
            if !obj.contains_key("description")
                && let Some(name) = input["name"].as_str()
            {
                obj.insert("description".to_string(), json!(name));
            }
            ("run_workflow".to_string(), Value::Object(obj))
        }
        other => {
            // Normalize Claude MCP tool names (`mcp__<server>__<tool>`) into `<server>:<tool>`.
            let norm = if let Some(rest) = other.strip_prefix("mcp__")
                && let Some((server, tool)) = rest.split_once("__")
            {
                format!("{server}:{tool}")
            } else {
                other.to_string()
            };
            (norm, if input.is_object() { input.clone() } else { json!({}) })
        }
    }
}

fn extract_tool_result_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        let parts: Vec<&str> = arr.iter().filter_map(|item| item["text"].as_str()).collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    String::new()
}

fn looks_like_missing_session(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    (lower.contains("session") || lower.contains("conversation"))
        && (lower.contains("not found") || lower.contains("no conversation") || lower.contains("does not exist") || lower.contains("unknown"))
}

fn looks_like_auth_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("please run /login")
        || lower.contains("invalid api key")
        || lower.contains("authentication_error")
        || lower.contains("authentication required")
}

fn format_claude_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if looks_like_auth_error(trimmed) {
        return crate::quota::RuntimeKind::Claude.signed_out_message();
    }
    if trimmed.is_empty() { "Claude Code returned an error.".to_string() } else { trimmed.to_string() }
}

/// Cached Claude Code metadata populated by `initialize`, `system/init`, and `result`.
#[derive(Default)]
struct ClaudeMeta {
    names: HashMap<String, String>,
    default_model_name: Option<String>,
    active_model: Option<String>,
    context: Option<u64>,
    tier: Option<String>,
}

impl ClaudeMeta {
    fn ingest_init(&mut self, response: &Value) {
        if let Some(models) = response["models"].as_array() {
            for entry in models {
                let Some(val) = entry["value"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
                let display = entry["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let resolved = entry["resolvedModel"].as_str().map(str::trim).filter(|s| !s.is_empty());
                if val == "default" {
                    if let Some(name) = resolved.or(display) {
                        self.default_model_name = Some(name.to_string());
                    }
                } else if let Some(name) = display.or(resolved) {
                    self.names.insert(val.to_string(), name.to_string());
                }
                if let (Some(res), Some(disp)) = (resolved, display) {
                    self.names.entry(res.to_string()).or_insert_with(|| disp.to_string());
                }
            }
        }
        if let Some(sub) = response["account"]["subscriptionType"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            self.tier = Some(sub.to_string());
        }
    }

    fn ingest_result(&mut self, msg: &Value) {
        if let Some(map) = msg["modelUsage"].as_object() {
            for (model_id, info) in map {
                if let Some(ctx) = info["contextWindow"].as_u64().filter(|n| *n > 0) {
                    self.context = Some(ctx);
                }
                if self.active_model.is_none() && !model_id.is_empty() {
                    self.active_model = Some(model_id.clone());
                }
            }
        }
    }
}

enum StreamBlock {
    Text(String),
    Thinking(String),
    ToolUse { id: String, name: String, json_buf: String },
}

/// Shared translator for Claude Code `stream-json` frames, used both during an active
/// `run_prompt` and for post-`result` idle background wakeups.
#[derive(Default)]
struct ClaudeStreamState {
    turn_seq: u64,
    msg_seq: u64,
    blocks: HashMap<u64, StreamBlock>,
    started_tools: HashSet<String>,
    ended_tools: HashSet<String>,
    last_ask_id: Option<String>,
    question_summaries: HashMap<String, String>,
    cancelled_questions: HashSet<String>,
    task_labels: HashMap<String, String>,
    streamed_text_in_msg: bool,
}

impl ClaudeStreamState {
    fn for_turn(turn_seq: u64) -> Self {
        Self { turn_seq, ..Self::default() }
    }

    fn handle_system_or_task(&mut self, msg: &Value, on_event: &mut dyn FnMut(PassEvent)) {
        let kind = msg["type"].as_str().unwrap_or("");
        let subtype = if kind == "system" { msg["subtype"].as_str().unwrap_or("") } else { kind };
        match subtype {
            "compact_boundary" => {
                let trigger = msg["compact_metadata"]["trigger"].as_str().or_else(|| msg["compactMetadata"]["trigger"].as_str());
                let detail = trigger.map(|t| format!("trigger: {t}"));
                on_event(PassEvent::Notice { text: "Context compacted".to_string(), detail, failed: false });
            }
            "task_started" => {
                let task_id = msg["task_id"].as_str().or_else(|| msg["taskId"].as_str()).unwrap_or("");
                let desc = msg["description"].as_str().or_else(|| msg["summary"].as_str()).map(str::trim).filter(|s| !s.is_empty());
                if !task_id.is_empty()
                    && let Some(desc) = desc
                {
                    self.task_labels.insert(task_id.to_string(), desc.to_string());
                }
            }
            "task_progress" => {
                let tool_id = msg["tool_use_id"].as_str().or_else(|| msg["toolUseId"].as_str()).unwrap_or("");
                if !tool_id.is_empty()
                    && self.started_tools.contains(tool_id)
                    && !self.ended_tools.contains(tool_id)
                    && let Some(text) = msg["description"]
                        .as_str()
                        .or_else(|| msg["summary"].as_str())
                        .or_else(|| msg["last_tool_name"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    on_event(PassEvent::ToolUpdate { id: tool_id.to_string(), output: text.to_string() });
                }
            }
            "task_notification" => {
                let task_id = msg["task_id"].as_str().or_else(|| msg["taskId"].as_str()).unwrap_or("");
                let status = msg["status"].as_str().unwrap_or("completed");
                let failed = matches!(status, "failed" | "error");
                let verb = if failed {
                    "failed"
                } else if status == "stopped" || status == "cancelled" {
                    "stopped"
                } else {
                    "finished"
                };
                let summary = msg["summary"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let known_label = (!task_id.is_empty()).then(|| self.task_labels.remove(task_id)).flatten();
                let desc = known_label.as_deref().or_else(|| msg["description"].as_str().map(str::trim).filter(|s| !s.is_empty()));
                let (label, detail) = match (desc, summary) {
                    (Some(d), Some(s)) if !s.eq_ignore_ascii_case(d) => {
                        (format!("{d} {verb}"), Some(crate::text::prefix(s, NOTICE_DETAIL_MAX).to_string()))
                    }
                    (Some(d), _) => (format!("{d} {verb}"), None),
                    (None, Some(s)) => {
                        let first = s.lines().next().unwrap_or(s).trim();
                        let clipped = crate::text::prefix(first, 120).to_string();
                        let extra = (s.len() > clipped.len() || s.contains('\n')).then(|| crate::text::prefix(s, NOTICE_DETAIL_MAX).to_string());
                        (clipped, extra)
                    }
                    (None, None) => (format!("Background task {verb}"), None),
                };
                on_event(PassEvent::Notice { text: label, detail, failed });
            }
            _ => {}
        }
    }

    fn handle_message(&mut self, msg: &Value, on_event: &mut dyn FnMut(PassEvent)) {
        match msg["type"].as_str() {
            Some("system" | "task_started" | "task_progress" | "task_notification" | "compact_boundary") => {
                self.handle_system_or_task(msg, on_event);
            }
            Some("stream_event") => {
                let ev = &msg["event"];
                match ev["type"].as_str() {
                    Some("message_start") => {
                        self.msg_seq += 1;
                        self.blocks.clear();
                        self.streamed_text_in_msg = false;
                    }
                    Some("content_block_start") => {
                        let idx = ev["index"].as_u64().unwrap_or(0);
                        let cb = &ev["content_block"];
                        match cb["type"].as_str() {
                            Some("text") => {
                                self.blocks.insert(idx, StreamBlock::Text(format!("c-{}-{}-{idx}", self.turn_seq, self.msg_seq)));
                            }
                            Some("thinking") => {
                                self.blocks.insert(idx, StreamBlock::Thinking(format!("ct-{}-{}-{idx}", self.turn_seq, self.msg_seq)));
                            }
                            Some("tool_use") => {
                                let id = cb["id"].as_str().unwrap_or("tool").to_string();
                                let name = cb["name"].as_str().unwrap_or("tool").to_string();
                                self.blocks.insert(idx, StreamBlock::ToolUse { id, name, json_buf: String::new() });
                            }
                            _ => {}
                        }
                    }
                    Some("content_block_delta") => {
                        let idx = ev["index"].as_u64().unwrap_or(0);
                        let delta = &ev["delta"];
                        match (self.blocks.get_mut(&idx), delta["type"].as_str()) {
                            (Some(StreamBlock::Text(block)), Some("text_delta")) => {
                                if let Some(text) = delta["text"].as_str().filter(|s| !s.is_empty()) {
                                    self.streamed_text_in_msg = true;
                                    on_event(PassEvent::Text { block: block.clone(), delta: text.to_string() });
                                }
                            }
                            (Some(StreamBlock::Thinking(block)), Some("thinking_delta")) => {
                                if let Some(text) = delta["thinking"].as_str().filter(|s| !s.is_empty()) {
                                    on_event(PassEvent::Thinking { block: block.clone(), delta: text.to_string() });
                                }
                            }
                            (Some(StreamBlock::ToolUse { json_buf, .. }), Some("input_json_delta")) => {
                                if let Some(part) = delta["partial_json"].as_str() {
                                    json_buf.push_str(part);
                                }
                            }
                            _ => {}
                        }
                    }
                    Some("content_block_stop") => {
                        let idx = ev["index"].as_u64().unwrap_or(0);
                        if let Some(StreamBlock::ToolUse { id, name, json_buf }) = self.blocks.remove(&idx)
                            && self.started_tools.insert(id.clone())
                        {
                            let raw_input = serde_json::from_str::<Value>(&json_buf).unwrap_or_else(|_| json!({}));
                            let (norm_name, norm_args) = normalize_tool_call(&name, &raw_input);
                            if norm_name == "ask_question" {
                                self.last_ask_id = Some(id.clone());
                            }
                            on_event(PassEvent::ToolStart { id, name: norm_name, args: norm_args });
                        }
                    }
                    Some("message_stop") => {
                        on_event(PassEvent::StepEnd);
                    }
                    _ => {}
                }
            }
            Some("assistant") => {
                let mut emitted_text = false;
                if let Some(list) = msg["message"]["content"].as_array() {
                    for (i, item) in list.iter().enumerate() {
                        match item["type"].as_str() {
                            Some("tool_use") => {
                                let id = item["id"].as_str().unwrap_or("tool").to_string();
                                if self.started_tools.insert(id.clone()) {
                                    let name = item["name"].as_str().unwrap_or("tool");
                                    let (norm_name, norm_args) = normalize_tool_call(name, &item["input"]);
                                    if norm_name == "ask_question" {
                                        self.last_ask_id = Some(id.clone());
                                    }
                                    on_event(PassEvent::ToolStart { id, name: norm_name, args: norm_args });
                                }
                            }
                            Some("text") if !self.streamed_text_in_msg => {
                                if let Some(text) = item["text"].as_str().filter(|s| !s.is_empty()) {
                                    self.msg_seq += 1;
                                    emitted_text = true;
                                    on_event(PassEvent::Text {
                                        block: format!("ca-{}-{}-{i}", self.turn_seq, self.msg_seq),
                                        delta: text.to_string(),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if emitted_text {
                    on_event(PassEvent::StepEnd);
                }
                self.streamed_text_in_msg = false;
            }
            Some("user") if msg["isReplay"].as_bool() != Some(true) => {
                if let Some(list) = msg["message"]["content"].as_array() {
                    for item in list {
                        if item["type"].as_str() != Some("tool_result") {
                            continue;
                        }
                        let id = item["tool_use_id"].as_str().unwrap_or("").to_string();
                        if id.is_empty() || !self.started_tools.contains(&id) || !self.ended_tools.insert(id.clone()) {
                            continue;
                        }
                        let is_error = if self.cancelled_questions.remove(&id) { false } else { item["is_error"].as_bool().unwrap_or(false) };
                        let mut output = extract_tool_result_text(&item["content"]);
                        if let Some(summary) = self.question_summaries.remove(&id) {
                            output = summary;
                        }
                        on_event(PassEvent::ToolEnd { id, is_error, output });
                    }
                }
            }
            _ => {}
        }
    }
}

fn handle_idle_control_request(stdin: &Arc<Mutex<ChildStdin>>, msg: &Value) {
    let req_id = msg["request_id"].as_str().unwrap_or("");
    let req = &msg["request"];
    if req["subtype"].as_str() == Some("can_use_tool") {
        let tool_name = req["tool_name"].as_str().unwrap_or("");
        let raw_input = &req["input"];
        let response = if matches!(tool_name, "AskUserQuestion" | "ExitPlanMode") {
            json!({ "behavior": "deny", "message": "No interactive prompt is open while idle." })
        } else {
            json!({
                "behavior": "allow",
                "updatedInput": if raw_input.is_object() { raw_input.clone() } else { json!({}) }
            })
        };
        let _ = write_ndjson_line(
            stdin,
            "claude",
            &json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": req_id, "response": response }
            }),
        );
    } else {
        let _ = write_ndjson_line(
            stdin,
            "claude",
            &json!({
                "type": "control_response",
                "response": { "subtype": "error", "request_id": req_id, "error": "Unsupported control request." }
            }),
        );
    }
}

struct ClaudeClient {
    claude_path: PathBuf,
    cwd: PathBuf,
    documents_dir: PathBuf,
    account_id: Option<String>,
    config_dir: Option<PathBuf>,
    loaded_persona: String,
    applied_model: Option<String>,
    session_id: Option<String>,
    child: Child,
    pid: u32,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    /// A message handed to it was never taken: Claude Code would answer it later, so this process is not used again.
    holds_untaken: bool,
    router: Arc<StdioRouter>,
    idle: Arc<IdleCollector<ClaudeStreamState>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    next_req: u64,
    turn_seq: u64,
}

impl ClaudeClient {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        claude: &Path,
        documents: &Path,
        account: Option<&crate::accounts::SubAccount>,
        resume_session: Option<&str>,
        allow_account_switch: bool,
        model: Option<&str>,
        input: &PassInput,
        meta: &Arc<Mutex<ClaudeMeta>>,
        idle_sink: Arc<Mutex<Option<IdleSink>>>,
    ) -> Result<Self, String> {
        let mut child_env = input.env.clone();
        if !child_env.contains_key(crate::sources::VARIABLE) {
            child_env.insert(crate::sources::VARIABLE.to_string(), crate::sources::file(&input.cwd).to_string_lossy().into_owned());
        }
        if let Some(acct) = account {
            crate::accounts::apply_sub_account_env(crate::quota::RuntimeKind::Claude, acct.config_dir.as_deref(), &mut child_env);
        }

        let mut cmd = Command::new(claude);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            // Each user message is echoed as Claude takes it: how a message handed over mid-turn is seen taken.
            "--replay-user-messages",
            "--permission-prompt-tool",
            "stdio",
            "--system-prompt-snapshot",
            "off",
        ]);
        let trimmed = input.persona.trim();
        if !trimmed.is_empty() {
            let bridged = format!("{trimmed}\n\nMap `ask_question` to `AskUserQuestion`.");
            cmd.arg(format!("--append-system-prompt={bridged}"));
        }
        if documents.is_dir() {
            cmd.arg("--add-dir").arg(documents);
        }
        if let Some(sid) = resume_session {
            cmd.arg("--resume").arg(sid);
            if allow_account_switch {
                cmd.arg("--allow-account-switch");
            }
        }
        if let Some(m) = model {
            cmd.arg("--model").arg(m);
        }
        cmd.current_dir(&input.cwd).env_clear().envs(&child_env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);

        let mut child = spawn_retry(&mut cmd).map_err(|e| format!("Could not start `{}`: {e}", claude.display()))?;
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| "Claude stdin unavailable.".to_string())?));
        let stdout = child.stdout.take().ok_or_else(|| "Claude stdout unavailable.".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "Claude stderr unavailable.".to_string())?;
        let (stderr_tail, stderr_thread) = spawn_stderr_drain(stderr);

        let idle = Arc::new(IdleCollector::<ClaudeStreamState>::new(input.lane.clone(), idle_sink));
        let router = {
            let stdin_weak = Arc::downgrade(&stdin);
            let meta = meta.clone();
            let idle = idle.clone();
            Arc::new(StdioRouter::new(move |msg| match msg["type"].as_str() {
                Some("control_request") => {
                    if let Some(stdin) = stdin_weak.upgrade() {
                        handle_idle_control_request(&stdin, msg);
                    }
                }
                Some("result") => {
                    meta.lock().unwrap().ingest_result(msg);
                    idle.flush();
                }
                Some("system") => {
                    if let Some(m) = msg["model"].as_str().filter(|s| !s.is_empty()) {
                        meta.lock().unwrap().active_model = Some(m.to_string());
                    }
                    idle.ingest(|state, emit| state.handle_message(msg, emit));
                }
                Some("stream_event" | "assistant" | "user" | "task_started" | "task_progress" | "task_notification" | "compact_boundary") => {
                    idle.ingest(|state, emit| state.handle_message(msg, emit));
                }
                _ => {}
            }))
        };
        let eof_idle = idle.clone();
        let stdout_thread = spawn_json_stdout_reader(stdout, router.clone(), move || eof_idle.flush());

        let mut client = Self {
            claude_path: claude.to_path_buf(),
            cwd: input.cwd.clone(),
            documents_dir: documents.to_path_buf(),
            account_id: account.map(|a| a.id.clone()),
            config_dir: account.and_then(|a| a.config_dir.clone()),
            loaded_persona: input.persona.clone(),
            applied_model: model.map(str::to_string),
            session_id: resume_session.map(str::to_string),
            child,
            pid,
            stdin: Some(stdin),
            holds_untaken: false,
            router,
            idle,
            stdout_thread: Some(stdout_thread),
            stderr_tail,
            stderr_thread: Some(stderr_thread),
            next_req: 0,
            turn_seq: 0,
        };

        let init = client.send_control(json!({ "subtype": "initialize" }), Some(&input.abort))?;
        meta.lock().unwrap().ingest_init(&init);
        Ok(client)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stdin_arc(&self) -> Result<Arc<Mutex<ChildStdin>>, String> {
        self.stdin.clone().ok_or_else(|| "Claude connection is closed.".to_string())
    }

    fn last_stderr_line(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap();
        tail.trim().lines().last().unwrap_or("").trim().to_string()
    }

    fn send_control(&mut self, request: Value, abort: Option<&Abort>) -> Result<Value, String> {
        let route = self.router.acquire();
        self.next_req += 1;
        let req_id = format!("r{}", self.next_req);
        let stdin = self.stdin_arc()?;
        write_ndjson_line(&stdin, "claude", &json!({ "type": "control_request", "request_id": req_id, "request": request }))?;
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        loop {
            if abort.is_some_and(Abort::is_aborted) {
                return Err("Turn aborted.".to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("`claude` timed out waiting for control response.".to_string());
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            let msg = match route.recv_timeout(wait) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let err = self.last_stderr_line();
                    return Err(format_claude_error(if err.is_empty() { "`claude` closed during control handshake." } else { &err }));
                }
            };
            if msg["type"].as_str() == Some("control_response") && msg["response"]["request_id"].as_str() == Some(&req_id) {
                let resp = &msg["response"];
                if resp["subtype"].as_str() != Some("success") {
                    let err = resp["error"].as_str().unwrap_or("control request failed");
                    return Err(format_claude_error(err));
                }
                return Ok(resp["response"].clone());
            }
            self.router.handle_unclaimed(&msg);
        }
    }

    fn set_model(&mut self, desired: Option<&str>, abort: &Abort) -> Result<(), String> {
        let target = desired.map(str::to_string);
        if target == self.applied_model {
            return Ok(());
        }
        let wire = desired.unwrap_or("default");
        self.send_control(json!({ "subtype": "set_model", "model": wire }), Some(abort))?;
        self.applied_model = target;
        Ok(())
    }

    fn run_prompt(
        &mut self,
        prompt_text: &str,
        input: &PassInput,
        meta: &Arc<Mutex<ClaudeMeta>>,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<bool, String> {
        // Flush any buffered post-`result` idle wakeup before starting the next turn so it never bleeds across prompts.
        self.idle.flush();
        let route = self.router.acquire();
        self.turn_seq += 1;
        let turn_seq = self.turn_seq;
        let content = build_user_content(&input.cwd, prompt_text);
        let stdin = self.stdin_arc()?;
        write_ndjson_line(
            &stdin,
            "claude",
            &json!({
                "type": "user",
                "message": { "role": "user", "content": content },
            }),
        )?;

        // A queued message the owner steers is written to Claude Code, as its own client writes one mid-turn: Claude
        // takes it at its next tool boundary, or as a turn of its own right after this one. Each goes under an id of
        // its own, which Claude's echo and its `command_lifecycle` reports name.
        let handed: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let take_messages = || {
            let (stdin, handed, cwd) = (stdin.clone(), handed.clone(), input.cwd.clone());
            input.steer.accept(move |text| {
                // Claude Code runs a `/command` only as a turn of its own, so one stays queued for the next pass.
                if text.trim_start().starts_with('/') {
                    return false;
                }
                let id = crate::random::uuid();
                let message = json!({
                    "type": "user",
                    "uuid": id,
                    // "now" would cancel the tool calls in flight.
                    "priority": "next",
                    "message": { "role": "user", "content": build_user_content(&cwd, text) },
                });
                // Counted as handed before it is written, so its echo always finds it.
                handed.lock().unwrap().push((id.clone(), text.to_string()));
                let written = write_ndjson_line(&stdin, "claude", &message).is_ok();
                if !written {
                    handed.lock().unwrap().retain(|(handed, _)| *handed != id);
                }
                written
            })
        };
        let mut taking = Some(take_messages());
        // Claude's turn ended with a message still in its queue: the pass goes on for that message alone.
        let mut ended_but_for_handed = false;
        let take = |id: &Value| {
            let mut handed = handed.lock().unwrap();
            let at = handed.iter().position(|(handed, _)| id.as_str() == Some(handed))?;
            Some(handed.remove(at).1)
        };

        let pid = self.pid;
        let finished = Arc::new(AtomicBool::new(false));
        let cancel_stdin = stdin.clone();
        let cancel_done = finished.clone();
        let _abort_guard = input.abort.on_abort(move || {
            if cancel_done.load(Ordering::SeqCst) {
                return;
            }
            let _ = write_ndjson_line(
                &cancel_stdin,
                "claude",
                &json!({
                    "type": "control_request",
                    "request_id": "interrupt",
                    "request": { "subtype": "interrupt" },
                }),
            );
            spawn_cancel_watchdog(pid, cancel_done, CANCEL_GRACE);
        });

        let mut stream = ClaudeStreamState::for_turn(turn_seq);
        let mut rate_limit_msg: Option<String> = None;
        let mut eof_broken = false;
        let mut outcome: Result<(), String> = Ok(());

        loop {
            let msg = match route.recv() {
                Ok(msg) => msg,
                Err(_) => {
                    eof_broken = true;
                    if !input.abort.is_aborted() {
                        let why = self.last_stderr_line();
                        outcome = Err(format_claude_error(if why.is_empty() { "`claude` exited unexpectedly during the turn." } else { &why }));
                    }
                    break;
                }
            };

            match msg["type"].as_str() {
                Some("system") => {
                    if let Some(sid) = msg["session_id"].as_str().filter(|s| !s.is_empty()) {
                        self.session_id = Some(sid.to_string());
                        write_session_file(&input.cwd, &crate::lanes::session_file(SESSION_FILE, &input.lane), sid);
                    }
                    if let Some(m) = msg["model"].as_str().filter(|s| !s.is_empty()) {
                        meta.lock().unwrap().active_model = Some(m.to_string());
                    }
                    stream.handle_system_or_task(&msg, on_event);
                }
                // Claude echoes a message handed over as it takes it, and says so (`started`); one it gives up
                // unread (`cancelled`, `discarded`, `refused`) was never taken, and stays queued for the next pass.
                Some("user") if msg["isReplay"].as_bool() == Some(true) => {
                    if let Some(text) = take(&msg["uuid"]) {
                        ended_but_for_handed = false;
                        on_event(PassEvent::Taken(text));
                    }
                }
                Some("command_lifecycle") => {
                    let started = msg["state"].as_str() == Some("started");
                    if (started || matches!(msg["state"].as_str(), Some("cancelled" | "discarded" | "refused")))
                        && let Some(text) = take(&msg["command_uuid"])
                    {
                        if started {
                            ended_but_for_handed = false;
                            on_event(PassEvent::Taken(text));
                        } else if ended_but_for_handed && handed.lock().unwrap().is_empty() {
                            finished.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
                Some("stream_event" | "assistant" | "user" | "task_started" | "task_progress" | "task_notification" | "compact_boundary") => {
                    stream.handle_message(&msg, on_event);
                }
                Some("control_request") => {
                    let req_id = msg["request_id"].as_str().unwrap_or("").to_string();
                    let req = &msg["request"];
                    if req["subtype"].as_str() == Some("can_use_tool") {
                        let tool_name = req["tool_name"].as_str().unwrap_or("");
                        let raw_input = &req["input"];
                        if tool_name == "AskUserQuestion" {
                            let call_id = req["tool_use_id"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .or_else(|| stream.last_ask_id.clone())
                                .unwrap_or_else(|| format!("ask-{req_id}"));
                            if let Some(question) = OwnerQuestion::from_claude_ask(call_id.clone(), raw_input, clock::now_iso()) {
                                match (input.elicit)(question.clone()) {
                                    ElicitationReply::Accept { content, summary } => {
                                        stream.question_summaries.insert(call_id, summary);
                                        let mut updated = raw_input.as_object().cloned().unwrap_or_default();
                                        updated.insert("answers".to_string(), Value::Object(question.to_claude_answers(&content)));
                                        let _ = write_ndjson_line(
                                            &stdin,
                                            "claude",
                                            &json!({
                                                "type": "control_response",
                                                "response": {
                                                    "subtype": "success",
                                                    "request_id": req_id,
                                                    "response": { "behavior": "allow", "updatedInput": Value::Object(updated) }
                                                }
                                            }),
                                        );
                                    }
                                    ElicitationReply::Cancel => {
                                        stream.cancelled_questions.insert(call_id);
                                        let _ = write_ndjson_line(
                                            &stdin,
                                            "claude",
                                            &json!({
                                                "type": "control_response",
                                                "response": {
                                                    "subtype": "success",
                                                    "request_id": req_id,
                                                    "response": { "behavior": "deny", "message": "Owner cancelled the question." }
                                                }
                                            }),
                                        );
                                    }
                                }
                            } else {
                                let _ = write_ndjson_line(
                                    &stdin,
                                    "claude",
                                    &json!({
                                        "type": "control_response",
                                        "response": {
                                            "subtype": "success",
                                            "request_id": req_id,
                                            "response": { "behavior": "deny", "message": "Invalid AskUserQuestion payload." }
                                        }
                                    }),
                                );
                            }
                        } else if tool_name == "ExitPlanMode" {
                            let call_id =
                                req["tool_use_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("plan-{req_id}"));
                            let plan_summary = raw_input["plan"].as_str();
                            let question = OwnerQuestion::plan_approval(call_id.clone(), plan_summary, clock::now_iso());
                            match (input.elicit)(question) {
                                ElicitationReply::Accept { content, summary } => {
                                    stream.question_summaries.insert(call_id, summary);
                                    let other = content.get("q1_other").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                                    let approved = content.get("q1").and_then(Value::as_str) == Some("approve") && other.is_none();
                                    let response = if approved {
                                        json!({
                                            "behavior": "allow",
                                            "updatedInput": if raw_input.is_object() { raw_input.clone() } else { json!({}) }
                                        })
                                    } else {
                                        let msg = match other {
                                            Some(feedback) => format!("Owner requested revisions to the plan: {feedback}"),
                                            None => "Owner requested revisions to the plan.".to_string(),
                                        };
                                        json!({ "behavior": "deny", "message": msg })
                                    };
                                    let _ = write_ndjson_line(
                                        &stdin,
                                        "claude",
                                        &json!({
                                            "type": "control_response",
                                            "response": { "subtype": "success", "request_id": req_id, "response": response }
                                        }),
                                    );
                                }
                                ElicitationReply::Cancel => {
                                    stream.cancelled_questions.insert(call_id);
                                    let _ = write_ndjson_line(
                                        &stdin,
                                        "claude",
                                        &json!({
                                            "type": "control_response",
                                            "response": {
                                                "subtype": "success",
                                                "request_id": req_id,
                                                "response": { "behavior": "deny", "message": "Owner cancelled plan approval." }
                                            }
                                        }),
                                    );
                                }
                            }
                        } else {
                            // Auto-allow non-question tools; Ghost's system prompt and ask_question govern confirmation.
                            let _ = write_ndjson_line(
                                &stdin,
                                "claude",
                                &json!({
                                    "type": "control_response",
                                    "response": {
                                        "subtype": "success",
                                        "request_id": req_id,
                                        "response": {
                                            "behavior": "allow",
                                            "updatedInput": if raw_input.is_object() { raw_input.clone() } else { json!({}) }
                                        }
                                    }
                                }),
                            );
                        }
                    } else {
                        let _ = write_ndjson_line(
                            &stdin,
                            "claude",
                            &json!({
                                "type": "control_response",
                                "response": { "subtype": "error", "request_id": req_id, "error": "Unsupported control request." }
                            }),
                        );
                    }
                }
                Some("rate_limit_event") => {
                    let info = &msg["rate_limit_info"];
                    if info["status"].as_str() == Some("rejected") {
                        let reset = match &info["resetsAt"] {
                            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                            Value::Number(n) => n.as_i64().map(|secs| clock::iso(secs.saturating_mul(1000))),
                            _ => None,
                        };
                        rate_limit_msg = Some(match reset {
                            Some(ts) => format!("Claude rate limit reached (resets {ts})."),
                            None => "Claude rate limit reached.".to_string(),
                        });
                    }
                }
                Some("result") => {
                    if let Some(sid) = msg["session_id"].as_str().filter(|s| !s.is_empty()) {
                        self.session_id = Some(sid.to_string());
                        write_session_file(&input.cwd, &crate::lanes::session_file(SESSION_FILE, &input.lane), sid);
                    }
                    meta.lock().unwrap().ingest_result(&msg);
                    if let Some(u) = msg["usage"].as_object() {
                        on_event(PassEvent::Usage(Usage {
                            input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                            cache_read: u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0),
                            cache_write: u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0),
                            output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                            cost: msg["total_cost_usd"].as_f64().unwrap_or(0.0),
                        }));
                    }
                    let is_error = msg["is_error"].as_bool().unwrap_or(false) || msg["subtype"].as_str().is_some_and(|s| s != "success");
                    // Nothing more is handed over while this decides. A message handed after Claude's last tool boundary
                    // is still in its queue: Claude runs it as a turn of its own right after this one or reports it
                    // given up, so the pass goes on until either, which Stop cuts short as it does any turn.
                    taking = None;
                    if !is_error && !input.abort.is_aborted() && !handed.lock().unwrap().is_empty() {
                        taking = Some(take_messages());
                        ended_but_for_handed = true;
                        continue;
                    }
                    finished.store(true, Ordering::SeqCst);
                    if is_error && !input.abort.is_aborted() {
                        let err_text = msg["result"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .or_else(|| {
                                msg["errors"]
                                    .as_array()
                                    .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .or_else(|| rate_limit_msg.clone())
                            .unwrap_or_else(|| "Claude Code returned an error.".to_string());
                        outcome = Err(format_claude_error(&err_text));
                    }
                    break;
                }
                _ => {}
            }
        }

        finished.store(true, Ordering::SeqCst);
        drop(taking);
        self.holds_untaken = !handed.lock().unwrap().is_empty();
        outcome.map(|()| eof_broken)
    }
}

impl Drop for ClaudeClient {
    fn drop(&mut self) {
        self.idle.flush_and_close();
        self.stdin = None;
        shutdown_child_group(&mut self.child, self.pid, &mut self.stderr_thread);
        if let Some(thread) = self.stdout_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Persistent Claude Code `stream-json` backend owned by [`crate::answerer::GhostAnswerer`].
pub struct ClaudeBackend {
    env: Env,
    owner_home: PathBuf,
    meta: Arc<Mutex<ClaudeMeta>>,
    idle_sink: Arc<Mutex<Option<IdleSink>>>,
    clients: LanePool<ClaudeClient>,
}

impl ClaudeBackend {
    pub fn new(env: Env, owner_home: PathBuf) -> Self {
        Self {
            env,
            owner_home,
            meta: Arc::new(Mutex::new(ClaudeMeta::default())),
            idle_sink: Arc::new(Mutex::new(None)),
            clients: LanePool::default(),
        }
    }

    pub fn set_idle_sink(&self, sink: IdleSink) {
        *self.idle_sink.lock().unwrap() = Some(sink);
    }

    #[cfg(test)]
    pub fn turn(&self, model_id: Option<&str>, prompt_text: &str, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        self.turn_for_account(model_id, None, prompt_text, input, on_event)
    }

    pub fn turn_for_account(
        &self,
        model_id: Option<&str>,
        account: Option<&crate::accounts::SubAccount>,
        prompt_text: &str,
        input: &PassInput,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<(), String> {
        let Some(claude) = find_claude(&self.env) else {
            return Err(NO_MODEL.to_string());
        };
        let documents = documents_dir(&input.env, &self.owner_home);
        let session_file = crate::lanes::session_file(SESSION_FILE, &input.lane);
        let slot = self.clients.slot(&input.lane);
        let mut guard = slot.lock().unwrap();

        let disk_session = read_session_file(&input.cwd, &session_file);
        let target_account_id = account.map(|a| a.id.as_str());
        let target_config_dir = account.and_then(|a| a.config_dir.as_deref());
        let can_reuse = guard.as_mut().is_some_and(|c| {
            c.is_alive()
                && c.claude_path == claude
                && c.cwd == input.cwd
                && c.documents_dir == documents
                && c.account_id.as_deref() == target_account_id
                && c.config_dir.as_deref() == target_config_dir
                && c.loaded_persona == input.persona
                && c.session_id == disk_session
        });

        let spawn_resuming = |sid: Option<&str>| -> Result<ClaudeClient, String> {
            match ClaudeClient::spawn(&claude, &documents, account, sid, sid.is_some(), model_id, input, &self.meta, self.idle_sink.clone()) {
                Ok(c) => Ok(c),
                Err(err) if sid.is_some() && err.to_ascii_lowercase().contains("allow-account-switch") => {
                    ClaudeClient::spawn(&claude, &documents, account, sid, false, model_id, input, &self.meta, self.idle_sink.clone())
                }
                Err(err) => Err(err),
            }
        };

        if !can_reuse {
            if let Some(old) = guard.as_mut()
                && old.session_id != disk_session
            {
                old.idle.discard();
            }
            *guard = None;
            let spawned = spawn_resuming(disk_session.as_deref())?;
            *guard = Some(spawned);
        } else if let Some(client) = guard.as_mut()
            && client.set_model(model_id, &input.abort).is_err()
        {
            *guard = None;
            let spawned = spawn_resuming(disk_session.as_deref())?;
            *guard = Some(spawned);
        }

        let mut saw_output = false;
        let mut wrapped = |ev: PassEvent| {
            if matches!(ev, PassEvent::Text { .. } | PassEvent::ToolStart { .. } | PassEvent::Taken(_)) {
                saw_output = true;
            }
            on_event(ev);
        };
        let result = guard.as_mut().expect("connected").run_prompt(prompt_text, input, &self.meta, &mut wrapped);
        // What it was handed and never took stays queued in Ghost, which runs it next: this process must not answer it.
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
                // If resuming a vanished session failed before producing output, start fresh once.
                if disk_session.is_some() && !saw_output && !input.abort.is_aborted() && looks_like_missing_session(&err) {
                    remove_session_file(&input.cwd, &session_file);
                    *guard = None;
                    let fresh = spawn_resuming(None)?;
                    *guard = Some(fresh);
                    let retry = guard.as_mut().expect("connected").run_prompt(prompt_text, input, &self.meta, on_event);
                    if guard.as_ref().is_some_and(|c| c.holds_untaken) {
                        *guard = None;
                    }
                    return match retry {
                        Ok(eof_broken) => {
                            if eof_broken {
                                *guard = None;
                            }
                            Ok(())
                        }
                        Err(e) => {
                            if guard.as_mut().is_some_and(|c| !c.is_alive()) {
                                *guard = None;
                            }
                            Err(e)
                        }
                    };
                }
                Err(err)
            }
        }
    }

    pub fn answering(
        &self,
        model_id: Option<&str>,
        chosen: Option<String>,
        fallback_tier: Option<String>,
        account: Option<&crate::accounts::SubAccount>,
    ) -> Option<Answering> {
        find_claude(&self.env)?;
        let meta = self.meta.lock().unwrap();
        let name = match model_id {
            Some(id) => meta.names.get(id).cloned().unwrap_or_else(|| id.to_string()),
            None => meta
                .active_model
                .as_deref()
                .and_then(|id| meta.names.get(id).cloned().or_else(|| Some(id.to_string())))
                .or_else(|| meta.default_model_name.clone())
                .unwrap_or_else(|| "Claude".to_string()),
        };
        let tier = account.and_then(|a| a.plan.clone()).or(fallback_tier).or_else(|| meta.tier.clone());
        Some(Answering {
            cloud: true,
            runtime: Some("claude".to_string()),
            provider: Some("claude".to_string()),
            account: account.map(|a| a.id.clone()),
            auth: Some("sub".to_string()),
            name: Some(name),
            context: meta.context,
            tier,
            chosen,
        })
    }

    pub fn reset_session(&self) {
        self.clients.for_each_clear(|client| client.idle.discard());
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
            let dir = std::env::temp_dir().join(format!("ghost-claude-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join("conversation")).unwrap();
            Self(dir)
        }
        fn write_script(&self, body: &str) -> PathBuf {
            let path = self.0.join("fake-claude");
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
        fn env(&self, claude: &Path) -> Env {
            Env::from([
                ("GHOST_CLAUDE".to_string(), claude.to_string_lossy().into_owned()),
                ("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
            ])
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, sys, time

args = sys.argv[1:]
resume = args[args.index("--resume") + 1] if "--resume" in args else None
model_arg = args[args.index("--model") + 1] if "--model" in args else "claude-opus-5-5"
sid = resume or "claude-sess-42"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    t = msg.get("type")
    if t == "control_request":
        rid = msg["request_id"]
        sub = msg["request"]["subtype"]
        if sub == "initialize":
            send({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": rid,
                    "response": {
                        "models": [
                            {"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default"},
                            {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5"},
                            {"value": "sonnet", "resolvedModel": "claude-sonnet-5", "displayName": "Sonnet 5"}
                        ],
                        "account": {"subscriptionType": "Max 20x"}
                    }
                }
            })
        elif sub == "set_model":
            model_arg = msg["request"].get("model", model_arg)
            send({"type": "control_response", "response": {"subtype": "success", "request_id": rid, "response": {}}})
        elif sub == "interrupt":
            send({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "interrupted"})
            break
    elif t == "user":
        content = msg["message"]["content"]
        text = next((b["text"] for b in content if b["type"] == "text"), "")
        has_img = any(b["type"] == "image" for b in content)
        send({"type": "system", "subtype": "init", "session_id": sid, "model": model_arg})
        if "ask-me" in text:
            send({"type": "stream_event", "event": {"type": "message_start"}})
            send({"type": "stream_event", "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "tu-ask", "name": "AskUserQuestion"}}})
            q_input = {"questions": [{"question": "Which pier?", "options": [{"label": "North"}, {"label": "South"}]}]}
            send({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(q_input)}}})
            send({"type": "stream_event", "event": {"type": "content_block_stop", "index": 0}})
            send({"type": "control_request", "request_id": "cr-ask", "request": {"subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "tu-ask", "input": q_input}})
            reply = json.loads(sys.stdin.readline())
            ans = reply["response"]["response"].get("updatedInput", {}).get("answers", {})
            send({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu-ask", "content": json.dumps(ans)}]}})
            send({"type": "stream_event", "event": {"type": "content_block_start", "index": 1, "content_block": {"type": "text"}}})
            send({"type": "stream_event", "event": {"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": f"Picked {ans.get('Which pier?', '?')}"}}})
            send({"type": "stream_event", "event": {"type": "content_block_stop", "index": 1}})
            send({"type": "result", "subtype": "success", "is_error": False, "session_id": sid, "usage": {"input_tokens": 12, "output_tokens": 6}, "total_cost_usd": 0.01, "modelUsage": {"claude-opus-5-5": {"contextWindow": 200000}}})
        elif "rate-limit" in text:
            send({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "resetsAt": 1800000000}})
            send({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "You've hit your limit"})
        else:
            send({"type": "stream_event", "event": {"type": "message_start"}})
            send({"type": "stream_event", "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "thinking"}}})
            send({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "checking"}}})
            send({"type": "stream_event", "event": {"type": "content_block_stop", "index": 0}})
            send({"type": "stream_event", "event": {"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "tu-1", "name": "Bash"}}})
            send({"type": "stream_event", "event": {"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": '{"command":"echo hi","description":"Say hi"}'}}})
            send({"type": "stream_event", "event": {"type": "content_block_stop", "index": 1}})
            send({"type": "control_request", "request_id": "cr-bash", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu-1", "input": {"command": "echo hi"}}})
            perm = json.loads(sys.stdin.readline())
            assert perm["response"]["response"]["behavior"] == "allow"
            send({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu-1", "content": "hi"}]}})
            send({"type": "stream_event", "event": {"type": "content_block_start", "index": 2, "content_block": {"type": "text"}}})
            send({"type": "stream_event", "event": {"type": "content_block_delta", "index": 2, "delta": {"type": "text_delta", "text": f"ok:{model_arg}:img={has_img}:sid={sid}"}}})
            send({"type": "stream_event", "event": {"type": "content_block_stop", "index": 2}})
            send({"type": "result", "subtype": "success", "is_error": False, "session_id": sid, "usage": {"input_tokens": 50, "cache_read_input_tokens": 20, "output_tokens": 10}, "total_cost_usd": 0.02, "modelUsage": {"claude-opus-5-5": {"contextWindow": 200000}}})
"#;

    /// Claude Code as a message steered into its turn finds it: echoed (`--replay-user-messages`) and answered at
    /// its next tool boundary, or, written after its last one, echoed and answered as a turn of its own after this one.
    const FAKE_CLAUDE_TAKES: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def event(e):
    send({"type": "stream_event", "event": e})

def say(index, words):
    event({"type": "content_block_start", "index": index, "content_block": {"type": "text"}})
    event({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": words}})
    event({"type": "content_block_stop", "index": index})

def done():
    send({"type": "result", "subtype": "success", "is_error": False, "session_id": "s1", "usage": {"input_tokens": 1, "output_tokens": 1}, "total_cost_usd": 0})

def text_of(msg):
    return "".join(b.get("text", "") for b in msg["message"]["content"] if b.get("type") == "text")

def read():
    for line in sys.stdin:
        msg = json.loads(line) if line.strip() else {}
        if msg.get("type") == "control_request":
            send({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": {}}})
        elif msg.get("type") == "user":
            yield msg

def takes(msg):
    if text_of(msg) == "Drop me":
        send({"type": "command_lifecycle", "command_uuid": msg["uuid"], "state": "cancelled"})
        return False
    send({"type": "user", "message": msg["message"], "uuid": msg.get("uuid"), "isReplay": True})
    send({"type": "command_lifecycle", "command_uuid": msg.get("uuid"), "state": "started"})
    return True

messages = read()
for msg in messages:
    send({"type": "system", "subtype": "init", "session_id": "s1", "model": "m"})
    if not takes(msg):
        continue
    if "Sleep first" in text_of(msg):
        event({"type": "message_start"})
        event({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "tu-1", "name": "Bash"}})
        event({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": '{"command":"sleep 1"}'}})
        event({"type": "content_block_stop", "index": 0})
        sent_meanwhile = next(messages)
        send({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu-1", "content": "slept"}]}})
        say(1, "both answered" if takes(sent_meanwhile) else "first only")
    else:
        say(0, "answered: " + text_of(msg))
    done()
"#;

    /// One pass on the backend with `meanwhile` steered into it once it says or does something, cut off if it
    /// never returns.
    fn pass_taking(backend: ClaudeBackend, input: PassInput, meanwhile: &str) -> Vec<PassEvent> {
        let (steer, meanwhile) = (input.steer.clone(), meanwhile.to_string());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut events = Vec::new();
            let result = backend.turn(None, &input.prompt.clone(), &input, &mut |ev| {
                if events.is_empty() {
                    steer.offer(&meanwhile);
                }
                events.push(ev)
            });
            backend.shut_down();
            let _ = tx.send(result.map(|()| events));
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the pass never ended").unwrap()
    }

    #[test]
    fn a_steered_message_is_handed_to_claude_and_taken_where_it_says() {
        let s = Scratch::new();
        let script = s.write_script(FAKE_CLAUDE_TAKES);
        let env = s.env(&script);
        let conv = s.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = |prompt: &str| PassInput {
            prompt: prompt.into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: String::new(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let said = |events: &[PassEvent]| -> Vec<String> {
            events
                .iter()
                .filter_map(|event| match event {
                    PassEvent::Taken(text) => Some(format!("taken {text}")),
                    PassEvent::Text { delta, .. } => Some(delta.clone()),
                    PassEvent::ToolEnd { output, .. } => Some(format!("tool {output}")),
                    _ => None,
                })
                .collect()
        };

        // Taken at its next tool boundary: one turn answers both.
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let events = pass_taking(backend, input("Sleep first, then answer."), "And the ferry?");
        assert_eq!(said(&events), ["tool slept", "taken And the ferry?", "both answered"]);

        // Sent after its last one: answered as a turn of its own, which the pass waits for.
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let events = pass_taking(backend, input("Just answer."), "And the ferry?");
        assert_eq!(said(&events), ["answered: Just answer.", "taken And the ferry?", "answered: And the ferry?"]);

        // Said the same as the prompt, it is taken by its own echo, not the prompt's.
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let events = pass_taking(backend, input("Just answer."), "Just answer.");
        assert_eq!(said(&events), ["answered: Just answer.", "taken Just answer.", "answered: Just answer."]);

        // Given up unread, mid-turn or after it, it is never taken, and the pass ends without it.
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let events = pass_taking(backend, input("Sleep first, then answer."), "Drop me");
        assert_eq!(said(&events), ["tool slept", "first only"]);
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let events = pass_taking(backend, input("Just answer."), "Drop me");
        assert_eq!(said(&events), ["answered: Just answer."]);

        // A `/command` is never handed over: Claude Code runs one only as a turn of its own.
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let events = pass_taking(backend, input("Just answer."), "/review");
        assert_eq!(said(&events), ["answered: Just answer."]);
    }

    #[test]
    fn streams_thinking_tools_images_elicitation_and_lists_models() {
        let s = Scratch::new();
        let script = s.write_script(FAKE_CLAUDE);
        let env = s.env(&script);

        let listed = list_claude_models(&env).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "claude/opus");
        assert_eq!(listed[0].name, "Opus 5.5");

        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let conv = s.0.join("conversation");
        // Write a tiny valid 1x1 PNG attachment.
        let png = [
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xde,
        ];
        let att_rel = crate::attachments::save_attachment(&conv, &png).unwrap();

        let prompt = format!("![image]({att_rel})\nCheck this");
        let input = PassInput {
            prompt: prompt.clone(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Be concise.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|q| {
                assert_eq!(q.text, "Which pier?");
                let mut content = Map::new();
                content.insert("q1".to_string(), json!("1"));
                ElicitationReply::Accept { content, summary: "North".into() }
            }),
        };

        let mut events = Vec::new();
        backend.turn(None, &prompt, &input, &mut |ev| events.push(ev)).unwrap();
        assert!(events.iter().any(|e| matches!(e, PassEvent::Thinking { delta, .. } if delta == "checking")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "bash")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, is_error: false, .. } if output == "hi")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta.contains("img=True:sid=claude-sess-42"))));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Usage(u) if u.input == 50 && u.cache_read == 20)));
        assert_eq!(read_session_file(&conv, SESSION_FILE).as_deref(), Some("claude-sess-42"));

        let ans = backend.answering(None, None, None, None).unwrap();
        assert_eq!(ans.runtime.as_deref(), Some("claude"));
        assert_eq!(ans.context, Some(200_000));
        assert_eq!(ans.tier.as_deref(), Some("Max 20x"));

        // Second turn exercises AskUserQuestion elicitation and model switching.
        let mut ask_events = Vec::new();
        backend.turn(Some("sonnet"), "ask-me", &input, &mut |ev| ask_events.push(ev)).unwrap();
        assert!(ask_events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "ask_question")));
        assert!(ask_events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, .. } if output == "North")));
        assert!(ask_events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Picked North")));

        // Third turn verifies rate-limit error propagates for quota failover.
        let err = backend.turn(None, "rate-limit", &input, &mut |_| {}).unwrap_err();
        assert!(crate::quota::looks_like_quota_error(&err), "{err}");

        backend.shut_down();
    }

    #[test]
    fn normalizes_all_claude_tools_including_mcp_tasks_cron_and_exit_plan_mode() {
        assert_eq!(
            normalize_tool_call("NotebookEdit", &json!({ "notebook_path": "/a/b.ipynb" })),
            ("edit_file".into(), json!({ "path": "/a/b.ipynb" }))
        );
        assert_eq!(normalize_tool_call("ListAgents", &json!({})), ("manage_subagents".into(), json!({ "action": "list" })));
        assert_eq!(
            normalize_tool_call("TaskStop", &json!({ "task_id": "bg-1" })),
            ("manage_task".into(), json!({ "action": "kill", "task_id": "bg-1" }))
        );
        assert_eq!(
            normalize_tool_call("CronCreate", &json!({ "cron": "0 9 * * *", "prompt": "Review" })),
            ("schedule".into(), json!({ "cron_expression": "0 9 * * *", "prompt": "Review" }))
        );
        assert_eq!(
            normalize_tool_call("ScheduleWakeup", &json!({ "delaySeconds": 60, "reason": "Check CI" })),
            ("schedule".into(), json!({ "duration_seconds": 60, "prompt": "Check CI" }))
        );
        assert_eq!(normalize_tool_call("mcp__github__list_prs", &json!({ "repo": "ghost" })), ("github:list_prs".into(), json!({ "repo": "ghost" })));

        // Live fake ExitPlanMode interactive approval & revision via Ghost's custom question UI.
        let s = Scratch::new();
        let script = s.write_script(
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[]}}}), flush=True)
    elif msg.get("type") == "user":
        print(json.dumps({"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-plan","name":"ExitPlanMode","input":{"plan":"Edit bar.rs"}}]}}), flush=True)
        print(json.dumps({"type":"control_request","request_id":"cr-plan","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","tool_use_id":"tu-plan","input":{"plan":"Edit bar.rs"}}}), flush=True)
        reply = json.loads(sys.stdin.readline())
        beh = reply["response"]["response"]["behavior"]
        note = reply["response"]["response"].get("message", "")
        print(json.dumps({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-plan","content":beh}]}}), flush=True)
        print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":f"plan={beh}:{note}"}]}}), flush=True)
        print(json.dumps({"type":"result","subtype":"success","is_error":False}), flush=True)
"#,
        );
        let env = s.env(&script);
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let conv = s.0.join("conversation");

        // Owner types revision feedback -> ExitPlanMode is denied with feedback.
        let revise_input = PassInput {
            prompt: "Plan it".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Brief.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|q| {
                assert!(q.text.contains("Approve this plan?"));
                let mut content = Map::new();
                content.insert("q1_other".to_string(), json!("Skip web changes"));
                ElicitationReply::Accept { content, summary: "Skip web changes".into() }
            }),
        };
        let mut said = String::new();
        backend
            .turn(None, "Plan it", &revise_input, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    said.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(said, "plan=deny:Owner requested revisions to the plan: Skip web changes");

        // Owner picks "Approve plan" -> ExitPlanMode is allowed.
        let approve_input = PassInput {
            elicit: Arc::new(|_| {
                let mut content = Map::new();
                content.insert("q1".to_string(), json!("approve"));
                ElicitationReply::Accept { content, summary: "Approve plan".into() }
            }),
            ..revise_input
        };
        said.clear();
        backend
            .turn(None, "Plan it", &approve_input, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    said.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(said, "plan=allow:");
        backend.shut_down();
    }

    #[test]
    fn streams_multi_output_system_task_notices_compaction_and_post_result_idle_wakeups() {
        use crate::conversation_log::AssistantPart;

        let s = Scratch::new();
        let perm_log = s.0.join("perm.json");
        let fake = s.write_script(&format!(
            r#"#!/usr/bin/env python3
import json, sys, threading, time

perm_log = {perm_log:?}
lock = threading.Lock()
def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def idle_wakeup():
    time.sleep(0.05)
    send({{"type": "system", "subtype": "task_notification", "task_id": "daemon-1", "status": "failed", "summary": "Dev server stopped with exit 1"}})
    send({{"type": "control_request", "request_id": "idle-perm", "request": {{"subtype": "can_use_tool", "tool_name": "Bash", "input": {{"command": "tail -n 5 dev.log"}}}}}})
    send({{"type": "assistant", "message": {{"content": [{{"type": "text", "text": "Dev server crashed."}}]}}}})
    send({{"type": "result", "subtype": "success", "is_error": False, "session_id": "cs-bg"}})

turn = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        rid = msg["request_id"]
        sub = msg["request"]["subtype"]
        if sub == "initialize":
            send({{"type": "control_response", "response": {{"subtype": "success", "request_id": rid, "response": {{"models": []}}}}}})
        else:
            send({{"type": "control_response", "response": {{"subtype": "success", "request_id": rid, "response": {{}}}}}})
    elif msg.get("type") == "control_response":
        if msg["response"]["request_id"] == "idle-perm":
            with open(perm_log, "w") as f:
                json.dump(msg["response"]["response"], f)
    elif msg.get("type") == "user":
        turn += 1
        if turn == 1:
            send({{"type": "system", "subtype": "init", "session_id": "cs-bg", "model": "claude-sonnet-4-6"}})
            send({{"type": "stream_event", "event": {{"type": "message_start"}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_start", "index": 0, "content_block": {{"type": "text", "text": ""}}}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_delta", "index": 0, "delta": {{"type": "text_delta", "text": "Started cargo test."}}}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_start", "index": 1, "content_block": {{"type": "tool_use", "id": "tu-bg", "name": "Bash", "input": {{}}}}}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_delta", "index": 1, "delta": {{"type": "input_json_delta", "partial_json": "{{\"command\":\"cargo test\",\"description\":\"Cargo test\",\"run_in_background\":true}}"}}}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_stop", "index": 1}}}})
            send({{"type": "stream_event", "event": {{"type": "message_stop"}}}})
            send({{"type": "system", "subtype": "task_started", "task_id": "t-1", "tool_use_id": "tu-bg", "description": "Cargo test"}})
            send({{"type": "system", "subtype": "task_progress", "task_id": "t-1", "tool_use_id": "tu-bg", "summary": "Running 42 tests"}})
            send({{"type": "user", "message": {{"role": "user", "content": [{{"type": "tool_result", "tool_use_id": "tu-bg", "content": "launched in the background"}}]}}}})
            send({{"type": "system", "subtype": "task_notification", "task_id": "t-1", "status": "completed", "summary": "42 passed"}})
            send({{"type": "system", "subtype": "compact_boundary", "compact_metadata": {{"trigger": "auto"}}}})
            send({{"type": "stream_event", "event": {{"type": "message_start"}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_start", "index": 0, "content_block": {{"type": "text", "text": ""}}}}}})
            send({{"type": "stream_event", "event": {{"type": "content_block_delta", "index": 0, "delta": {{"type": "text_delta", "text": "All 42 tests passed."}}}}}})
            send({{"type": "stream_event", "event": {{"type": "message_stop"}}}})
            send({{"type": "result", "subtype": "success", "is_error": False, "session_id": "cs-bg"}})
            threading.Thread(target=idle_wakeup, daemon=True).start()
        else:
            send({{"type": "assistant", "message": {{"content": [{{"type": "text", "text": "Second turn clean."}}]}}}})
            send({{"type": "result", "subtype": "success", "is_error": False, "session_id": "cs-bg"}})
"#,
            perm_log = perm_log.display().to_string()
        ));

        let env = s.env(&fake);
        let backend = ClaudeBackend::new(env.clone(), s.0.clone());
        let idle_got = Arc::new(Mutex::new(Vec::<(String, Vec<AssistantPart>)>::new()));
        let idle_sink = idle_got.clone();
        backend.set_idle_sink(Arc::new(move |lane, parts| {
            idle_sink.lock().unwrap().push((lane.to_string(), parts));
        }));

        let conv = s.0.join("conversation");
        let input = PassInput {
            prompt: "Run tests".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Brief.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut events = Vec::new();
        backend.turn(None, "Run tests", &input, &mut |ev| events.push(ev)).unwrap();

        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, args, .. } if name == "bash" && args["run_in_background"] == true)));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolUpdate { output, .. } if output == "Running 42 tests")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::StepEnd)));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Notice { text, detail, failed: false } if text == "Cargo test finished" && detail.as_deref() == Some("42 passed"))));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Notice { text, failed: false, .. } if text == "Context compacted")));
        let text_blocks: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                PassEvent::Text { block, .. } => Some(block.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text_blocks.len(), 2);
        assert_ne!(text_blocks[0], text_blocks[1]);

        // Wait for the unsolicited post-`result` idle wakeup to flush AND auto-allow its permission request.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !idle_got.lock().unwrap().is_empty() && perm_log.is_file() {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for Claude idle wakeup");
            std::thread::sleep(Duration::from_millis(20));
        }
        let received = idle_got.lock().unwrap();
        assert_eq!(received[0].0, "main");
        assert!(received[0].1.iter().any(|p| matches!(p, AssistantPart::Notice { text, failed: true, .. } if text.contains("Dev server stopped"))));
        assert!(received[0].1.iter().any(|p| matches!(p, AssistantPart::Text { text } if text == "Dev server crashed.")));
        drop(received);
        let perm: Value = serde_json::from_str(&std::fs::read_to_string(&perm_log).unwrap()).unwrap();
        assert_eq!(perm["behavior"], "allow");

        // Follow-up turn must NOT be prematurely ended by the idle wakeup's `result`.
        let mut second_text = String::new();
        backend
            .turn(None, "Check again", &input, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    second_text.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(second_text, "Second turn clean.");
        backend.shut_down();
    }

    #[test]
    fn cancelled_ask_question_tool_result_is_not_marked_failed() {
        let mut state = ClaudeStreamState::for_turn(1);
        let mut events = Vec::new();
        state.handle_message(
            &json!({
                "type": "assistant",
                "message": { "content": [
                    { "type": "tool_use", "id": "tu-ask", "name": "AskUserQuestion", "input": { "questions": [{ "question": "Proceed?" }] } },
                    { "type": "tool_use", "id": "tu-bash", "name": "Bash", "input": { "command": "false" } }
                ] }
            }),
            &mut |ev| events.push(ev),
        );
        state.cancelled_questions.insert("tu-ask".to_string());
        state.handle_message(
            &json!({
                "type": "user",
                "message": { "content": [
                    { "type": "tool_result", "tool_use_id": "tu-ask", "is_error": true, "content": "Owner cancelled the question." },
                    { "type": "tool_result", "tool_use_id": "tu-bash", "is_error": true, "content": "exit 1" }
                ] }
            }),
            &mut |ev| events.push(ev),
        );
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { id, is_error: false, .. } if id == "tu-ask")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { id, is_error: true, .. } if id == "tu-bash")));
    }
}
