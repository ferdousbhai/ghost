//! Official stdio `app-server` JSON-RPC adapter for Omarchy's installed Codex
//! CLI binary (`codex`):
//!
//! - Runs `codex app-server --stdio` as a persistent subprocess, persisting
//!   `thread.id` in `conversation/.codex-session` so `codex` owns its sign-in,
//!   caching, compaction, skills, and tools.
//! - Delivers Ghost's rendered persona via `developerInstructions` on
//!   `thread/start` and `thread/resume` (re-resuming whenever `instructions.md`
//!   or the active decision model changes).
//! - Sends validated conversation image attachments as native `localImage` turn
//!   inputs, maps `item/tool/requestUserInput`, `mcpServer/elicitation/request`,
//!   and `delivery: "async"` `agentMessage.questions` (answered via `turn/steer`)
//!   to Ghost's live mid-turn elicitation flow, maps `turn/plan/updated` to
//!   Ghost's `update_steps` checklist, auto-accepts approval requests, and
//!   normalizes all tool items into Ghost's shared UI/Sources contract.
use crate::abort::Abort;
use crate::clock;
use crate::env::{Env, var, which};
use crate::turn::{
    Answering, CANCEL_GRACE, CONTROL_TIMEOUT, ElicitationReply, IdleCollector, IdleSink, LanePool, MODELS_TIMEOUT, NO_MODEL, NOTICE_DETAIL_MAX,
    OwnerQuestion, PassEvent, PassInput, StdioRouter, Usage, extract_attachment_names, read_session_file, remove_session_file, shutdown_child_group,
    spawn_cancel_watchdog, spawn_json_stdout_reader, spawn_retry, spawn_stderr_drain, write_ndjson_line, write_session_file,
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Sidecar inside `conversation/` holding the Codex `app-server` `thread.id` for `thread/resume`.
pub const SESSION_FILE: &str = ".codex-session";

/// Locate the Codex CLI binary (`$GHOST_CODEX` override, else `codex` on `PATH`).
pub fn find_codex(env: &Env) -> Option<PathBuf> {
    if let Some(explicit) = var(env, "GHOST_CODEX") {
        let p = PathBuf::from(explicit);
        return p.is_file().then_some(p);
    }
    which("codex", env)
}

pub fn has_session_for(cwd: &Path, lane: &str) -> bool {
    read_session_file(cwd, &crate::lanes::session_file(SESSION_FILE, lane)).is_some()
}

/// One selectable Codex model reported by `model/list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedCodexModel {
    pub id: String,
    pub name: String,
}

/// Query installed `codex` for its available models via `codex app-server --stdio` `model/list`.
pub fn list_codex_models(env: &Env) -> Result<Vec<ListedCodexModel>, String> {
    let Some(codex) = find_codex(env) else {
        return Err("`codex` is not installed on this machine.".to_string());
    };
    let mut cmd = Command::new(&codex);
    cmd.args(["app-server", "--stdio"]).env_clear().envs(env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);

    let mut child = spawn_retry(&mut cmd).map_err(|e| format!("Could not start `codex app-server`: {e}"))?;
    let pid = child.id();
    let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| "Codex stdin unavailable.".to_string())?));
    let stdout = child.stdout.take().ok_or_else(|| "Codex stdout unavailable.".to_string())?;

    let send = |msg: &Value| write_ndjson_line(&stdin, "codex app-server", msg);
    if let Err(err) = send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "clientInfo": { "name": "ghost", "version": crate::VERSION } }
    })) {
        drop(stdin);
        shutdown_child_group(&mut child, pid, &mut None);
        return Err(err);
    }

    let (tx, rx) = mpsc::channel::<Result<Vec<ListedCodexModel>, String>>();
    let writer_stdin = stdin.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match buf.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(Err("`codex app-server` closed before listing models.".to_string()));
                    return;
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                    if msg["id"].as_u64() == Some(1) {
                        if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                            let _ = tx.send(Err(format_rpc_error(err)));
                            return;
                        }
                        let _ =
                            write_ndjson_line(&writer_stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
                        let _ = write_ndjson_line(
                            &writer_stdin,
                            "codex app-server",
                            &json!({ "jsonrpc": "2.0", "id": 2, "method": "model/list", "params": {} }),
                        );
                    } else if msg["id"].as_u64() == Some(2) {
                        if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                            let _ = tx.send(Err(format_rpc_error(err)));
                            return;
                        }
                        let models = parse_model_list(&msg["result"]);
                        let _ = tx.send(Ok(models));
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("Failed reading `codex app-server` output: {e}")));
                    return;
                }
            }
        }
    });

    let outcome = match rx.recv_timeout(MODELS_TIMEOUT) {
        Ok(res) => res,
        Err(_) => Err("Timed out listing `codex` models.".to_string()),
    };
    drop(stdin);
    shutdown_child_group(&mut child, pid, &mut None);
    let _ = reader.join();
    outcome
}

fn parse_model_list(result: &Value) -> Vec<ListedCodexModel> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(list) = result["data"].as_array() {
        for entry in list {
            if entry["hidden"].as_bool() == Some(true) {
                continue;
            }
            let Some(id) = entry["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
            if !seen.insert(id.to_string()) {
                continue;
            }
            let name = entry["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(id);
            out.push(ListedCodexModel { id: format!("codex/{id}"), name: name.to_string() });
        }
    }
    out
}

/// Build Codex `turn/start` input items: `localImage` for validated conversation attachments, then `text`.
fn build_turn_input(cwd: &Path, prompt: &str) -> Vec<Value> {
    let mut items = Vec::new();
    for name in extract_attachment_names(prompt) {
        if crate::attachments::read_attachment(cwd, &name).is_ok() {
            let path = cwd.join("attachments").join(&name);
            items.push(json!({ "type": "localImage", "path": path.to_string_lossy() }));
        }
    }
    items.push(json!({ "type": "text", "text": prompt }));
    items
}

/// Normalize Codex `app-server` tool items into Ghost's shared UI/Sources/Documents contract.
/// Returns `None` for non-tool items (`userMessage`, `agentMessage`, `reasoning`, `plan`, etc.).
fn normalize_codex_item(item: &Value) -> Option<(String, String, Value)> {
    let kind = item["type"].as_str()?;
    let id = item["id"].as_str().filter(|s| !s.is_empty()).unwrap_or("tool").to_string();
    match kind {
        "userMessage" | "agentMessage" | "reasoning" | "plan" | "contextCompaction" | "hookPrompt" | "functionCallOutput" => None,
        "commandExecution" => {
            let mut obj = Map::new();
            if let Some(cmd) = item["command"].as_str() {
                obj.insert("command".to_string(), json!(cmd));
            }
            Some((id, "bash".to_string(), Value::Object(obj)))
        }
        "fileChange" => {
            let mut obj = Map::new();
            if let Some(changes) = item["changes"].as_array() {
                if let Some(first_path) = changes.first().and_then(|c| c["path"].as_str()) {
                    obj.insert("path".to_string(), json!(first_path));
                }
                if changes.len() > 1 {
                    obj.insert("Edits".to_string(), Value::Array(changes.clone()));
                }
            }
            Some((id, "edit_file".to_string(), Value::Object(obj)))
        }
        "webSearch" => {
            let mut obj = Map::new();
            if let Some(q) = item["query"].as_str() {
                obj.insert("query".to_string(), json!(q));
            }
            Some((id, "search_web".to_string(), Value::Object(obj)))
        }
        "imageView" => {
            let mut obj = Map::new();
            if let Some(p) = item["path"].as_str() {
                obj.insert("path".to_string(), json!(p));
            }
            Some((id, "read_file".to_string(), Value::Object(obj)))
        }
        "collabAgentToolCall" => {
            let tool = item["tool"].as_str().unwrap_or("");
            let prompt = item["prompt"].as_str().map(str::trim).filter(|s| !s.is_empty());
            match tool {
                "listAgents" => Some((id, "manage_subagents".to_string(), json!({ "action": "list" }))),
                "closeAgent" | "interruptAgent" => Some((id, "manage_subagents".to_string(), json!({ "action": "kill" }))),
                "wait" => Some((id, "manage_subagents".to_string(), json!({ "action": "wait" }))),
                "sendInput" | "sendMessage" => {
                    let mut obj = Map::new();
                    let recipient = item["receiverThreadIds"]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .or_else(|| item["receiverAgentPath"].as_str())
                        .unwrap_or("subagent");
                    obj.insert("recipient".to_string(), json!(recipient));
                    if let Some(p) = prompt {
                        obj.insert("description".to_string(), json!(p));
                    }
                    Some((id, "send_message".to_string(), Value::Object(obj)))
                }
                _ => {
                    let mut obj = Map::new();
                    let role = match tool {
                        "spawnAgent" | "" => "subagent",
                        "resumeAgent" => "resume subagent",
                        "followupTask" => "follow-up task",
                        other => other,
                    };
                    obj.insert("role".to_string(), json!(role));
                    if let Some(p) = prompt {
                        obj.insert("description".to_string(), json!(p));
                    }
                    Some((id, "invoke_subagent".to_string(), Value::Object(obj)))
                }
            }
        }
        "subAgentActivity" => {
            let mut obj = Map::new();
            let path = item["agentPath"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let activity = item["kind"].as_str().map(str::trim).filter(|s| !s.is_empty());
            match (path, activity) {
                (Some(p), Some(k)) => {
                    obj.insert("description".to_string(), json!(format!("{p}: {k}")));
                }
                (Some(p), None) => {
                    obj.insert("role".to_string(), json!(p));
                }
                (None, Some(k)) => {
                    obj.insert("description".to_string(), json!(k));
                }
                (None, None) => {
                    obj.insert("role".to_string(), json!("subagent"));
                }
            }
            Some((id, "invoke_subagent".to_string(), Value::Object(obj)))
        }
        "imageGeneration" => {
            let mut obj = Map::new();
            if let Some(p) = item["revisedPrompt"].as_str().or_else(|| item["prompt"].as_str()) {
                obj.insert("prompt".to_string(), json!(p));
            }
            Some((id, "image_generation".to_string(), Value::Object(obj)))
        }
        "sleep" => {
            let mut obj = Map::new();
            if let Some(ms) = item["durationMs"].as_u64() {
                obj.insert("duration_ms".to_string(), json!(ms));
            }
            Some((id, "sleep".to_string(), Value::Object(obj)))
        }
        "enteredReviewMode" => {
            let mut obj = Map::new();
            if let Some(r) = item["review"].as_str() {
                obj.insert("review".to_string(), json!(r));
            }
            obj.insert("exited".to_string(), json!(false));
            Some((id, "review_mode".to_string(), Value::Object(obj)))
        }
        "exitedReviewMode" => {
            let mut obj = Map::new();
            if let Some(r) = item["review"].as_str() {
                obj.insert("review".to_string(), json!(r));
            }
            obj.insert("exited".to_string(), json!(true));
            Some((id, "review_mode".to_string(), Value::Object(obj)))
        }
        "mcpToolCall" => {
            let server = item["server"].as_str().unwrap_or("mcp");
            let tool = item["tool"].as_str().unwrap_or("tool");
            let args = if item["arguments"].is_object() { item["arguments"].clone() } else { json!({}) };
            Some((id, format!("{server}:{tool}"), args))
        }
        "dynamicToolCall" => {
            let tool = item["tool"].as_str().unwrap_or("tool").to_string();
            let args = if item["arguments"].is_object() { item["arguments"].clone() } else { json!({}) };
            Some((id, tool, args))
        }
        other => Some((id, other.to_string(), if item.is_object() { item.clone() } else { json!({}) })),
    }
}

fn extract_async_questions(item: &Value) -> Option<&[Value]> {
    if item["type"].as_str() != Some("agentMessage") {
        return None;
    }
    item["questions"].as_array().filter(|q| !q.is_empty()).map(Vec::as_slice)
}

fn normalize_codex_plan_steps(params: &Value) -> Option<Vec<Value>> {
    let items = params["plan"].as_array()?;
    let steps: Vec<Value> = items
        .iter()
        .filter_map(|entry| {
            let title = entry["step"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
            let status = match entry["status"].as_str().unwrap_or("pending") {
                "inProgress" | "in_progress" => "in_progress",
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

fn extract_completed_item_output(item: &Value, streamed_output: Option<&str>) -> (String, bool) {
    let status = item["status"].as_str().unwrap_or("");
    let failed_status = matches!(status, "failed" | "declined" | "error");
    match item["type"].as_str() {
        Some("commandExecution") => {
            let out = item["aggregatedOutput"].as_str().map(str::to_string).or_else(|| streamed_output.map(str::to_string)).unwrap_or_default();
            let exit_err = item["exitCode"].as_i64().is_some_and(|c| c != 0);
            (out, failed_status || exit_err)
        }
        Some("fileChange") => {
            let out = streamed_output.filter(|s| !s.trim().is_empty()).map(str::to_string).unwrap_or_else(|| {
                item["changes"].as_array().map(|arr| arr.iter().filter_map(|c| c["path"].as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default()
            });
            (out, failed_status)
        }
        Some("mcpToolCall") => {
            let err = item["error"]["message"].as_str().or_else(|| item["error"].as_str());
            if let Some(err) = err {
                return (err.to_string(), true);
            }
            let out = item["result"]["content"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"))
                .or_else(|| item["result"].as_str().map(str::to_string))
                .unwrap_or_default();
            (out, failed_status)
        }
        Some("dynamicToolCall") => {
            let out = item["contentItems"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            let ok = item["success"].as_bool().unwrap_or(!failed_status);
            (out, !ok || failed_status)
        }
        Some("imageGeneration") => {
            let out = item["revisedPrompt"].as_str().or_else(|| item["result"].as_str()).unwrap_or("").to_string();
            (out, failed_status)
        }
        Some("enteredReviewMode" | "exitedReviewMode") => {
            let out = item["review"].as_str().unwrap_or("").to_string();
            (out, failed_status)
        }
        _ => (streamed_output.unwrap_or("").to_string(), failed_status),
    }
}

fn looks_like_missing_thread(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    (lower.contains("thread") || lower.contains("session") || lower.contains("conversation"))
        && (lower.contains("not found") || lower.contains("unknown") || lower.contains("does not exist") || lower.contains("no rollout"))
}

fn looks_like_auth_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("unauthorized")
        || lower.contains("authentication required")
        || lower.contains("invalid api key")
        || lower.contains("sign in")
}

fn format_codex_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if looks_like_auth_error(trimmed) {
        return crate::quota::RuntimeKind::Codex.signed_out_message();
    }
    if trimmed.is_empty() { "Codex returned an error.".to_string() } else { trimmed.to_string() }
}

fn format_rpc_error(error: &Value) -> String {
    let msg = error["message"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    let data = error["data"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let joined = match (msg.is_empty(), data) {
        (false, Some(d)) if !msg.contains(d) => format!("{msg}: {d}"),
        (false, _) => msg.to_string(),
        (true, Some(d)) => d.to_string(),
        (true, None) => String::new(),
    };
    format_codex_error(&joined)
}

fn handle_approval_request(stdin: &Arc<Mutex<ChildStdin>>, msg: &Value) {
    let Some(id) = msg.get("id").filter(|v| !v.is_null()) else { return };
    let method = msg["method"].as_str().unwrap_or("");
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" | "execCommandApproval" | "applyPatchApproval" => {
            let _ = write_ndjson_line(stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": id, "result": { "decision": "accept" } }));
        }
        "item/permissions/requestApproval" => {
            let perms = msg["params"].get("permissions").cloned().unwrap_or_else(|| json!({}));
            let _ = write_ndjson_line(stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": id, "result": { "permissions": perms } }));
        }
        "item/tool/requestUserInput" => {
            let _ = write_ndjson_line(stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": id, "result": { "answers": {} } }));
        }
        "mcpServer/elicitation/request" => {
            let _ = write_ndjson_line(stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": id, "result": { "action": "decline" } }));
        }
        _ => {
            let _ = write_ndjson_line(
                stdin,
                "codex app-server",
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Method not supported: {method}") }
                }),
            );
        }
    }
}

/// Cached Codex metadata populated by `model/list`, `thread/tokenUsage/updated`, and `account/updated`.
#[derive(Default)]
struct CodexMeta {
    names: HashMap<String, String>,
    default_model_id: Option<String>,
    context: Option<u64>,
    tier: Option<String>,
}

impl CodexMeta {
    fn ingest_models(&mut self, result: &Value) {
        if let Some(list) = result["data"].as_array() {
            for entry in list {
                let Some(id) = entry["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
                let name = entry["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(id);
                self.names.insert(id.to_string(), name.to_string());
                if entry["isDefault"].as_bool() == Some(true) || self.default_model_id.is_none() {
                    self.default_model_id = Some(id.to_string());
                }
            }
        }
    }

    fn ingest_notification(&mut self, method: &str, params: &Value) {
        if method == "account/updated"
            && let Some(plan) = params["planType"].as_str().map(str::trim).filter(|s| !s.is_empty())
        {
            self.tier = Some(plan.to_string());
        } else if method == "thread/tokenUsage/updated"
            && let Some(ctx) = params["tokenUsage"]["modelContextWindow"].as_u64().filter(|n| *n > 0)
        {
            self.context = Some(ctx);
        }
    }
}

fn append_bounded_tool_output<'a>(tool_outputs: &'a mut HashMap<String, String>, item_id: &str, delta: &str) -> &'a str {
    const MARKER: &str = "[...earlier output omitted...]\n";
    let max_chars = crate::conversation_log::MAX_LOG_TEXT;
    let entry = tool_outputs.entry(item_id.to_string()).or_default();
    entry.push_str(delta);
    if entry.len() > max_chars && crate::text::len(entry) > max_chars {
        let body = entry.strip_prefix(MARKER).unwrap_or(entry.as_str());
        let budget = max_chars.saturating_sub(crate::text::len(MARKER));
        let tail = crate::text::suffix(body, budget).to_string();
        entry.clear();
        entry.push_str(MARKER);
        entry.push_str(&tail);
    }
    entry.as_str()
}

/// Emit chronological notices for Codex background/lifecycle notifications shared by active and idle paths.
fn handle_codex_notice_notification(method: &str, params: &Value, compaction_noted: &mut bool, on_event: &mut dyn FnMut(PassEvent)) -> bool {
    match method {
        "thread/compacted" => {
            if !*compaction_noted {
                *compaction_noted = true;
                on_event(PassEvent::Notice { text: "Context compacted".to_string(), detail: None, failed: false });
            }
            true
        }
        "process/exited" => {
            let code = params["exitCode"].as_i64().unwrap_or(0);
            let failed = code != 0;
            let handle = params["processHandle"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let text = match (handle, failed) {
                (Some(h), true) => format!("Background process {h} failed (exit {code})"),
                (Some(h), false) => format!("Background process {h} finished"),
                (None, true) => format!("Background process failed (exit {code})"),
                (None, false) => "Background process finished".to_string(),
            };
            let stdout = params["stdout"].as_str().map(str::trim).unwrap_or("");
            let stderr = params["stderr"].as_str().map(str::trim).unwrap_or("");
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (false, false) => format!("{stdout}\n{stderr}"),
                (false, true) => stdout.to_string(),
                (true, false) => stderr.to_string(),
                (true, true) => String::new(),
            };
            let detail = (!combined.is_empty()).then(|| crate::text::suffix(&combined, NOTICE_DETAIL_MAX).to_string());
            on_event(PassEvent::Notice { text, detail, failed });
            true
        }
        "model/rerouted" => {
            if let Some(to_model) = params["toModel"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let reason = params["reason"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                on_event(PassEvent::Notice { text: format!("Switched to {to_model}"), detail: reason, failed: false });
            }
            true
        }
        _ => false,
    }
}

/// Shared translator for unsolicited post-`turn/completed` Codex `app-server` notifications.
#[derive(Default)]
struct CodexIdleState {
    started_tools: HashSet<String>,
    ended_tools: HashSet<String>,
    streamed_text_items: HashSet<String>,
    tool_outputs: HashMap<String, String>,
    plan_seq: u64,
    compaction_noted: bool,
}

impl CodexIdleState {
    fn handle_notification(&mut self, method: &str, params: &Value, on_event: &mut dyn FnMut(PassEvent)) {
        if handle_codex_notice_notification(method, params, &mut self.compaction_noted, on_event) {
            return;
        }
        match method {
            "turn/started" => {
                self.compaction_noted = false;
            }
            "turn/plan/updated" => {
                if let Some(steps) = normalize_codex_plan_steps(params) {
                    self.plan_seq += 1;
                    let id = format!("codex-idle-plan-{}", self.plan_seq);
                    on_event(PassEvent::ToolStart { id: id.clone(), name: "update_steps".to_string(), args: json!({ "steps": steps }) });
                    on_event(PassEvent::ToolEnd { id, is_error: false, output: String::new() });
                }
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) {
                    let item_id = params["itemId"].as_str().unwrap_or("msg").to_string();
                    self.streamed_text_items.insert(item_id.clone());
                    on_event(PassEvent::Text { block: format!("xi-{item_id}"), delta: delta.to_string() });
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                if let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) {
                    let item_id = params["itemId"].as_str().unwrap_or("reason");
                    on_event(PassEvent::Thinking { block: format!("xri-{item_id}"), delta: delta.to_string() });
                }
            }
            "item/started" => {
                let item = &params["item"];
                if let Some((id, name, args)) = normalize_codex_item(item)
                    && self.started_tools.insert(id.clone())
                {
                    on_event(PassEvent::ToolStart { id, name, args });
                }
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let item_id = params["itemId"].as_str().unwrap_or("");
                if !item_id.is_empty()
                    && let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty())
                {
                    append_bounded_tool_output(&mut self.tool_outputs, item_id, delta);
                }
            }
            "item/completed" => {
                let item = &params["item"];
                let item_id = item["id"].as_str().unwrap_or("").to_string();
                if item["type"].as_str() == Some("agentMessage") {
                    if !self.streamed_text_items.contains(&item_id)
                        && let Some(text) = item["text"].as_str().filter(|s| !s.is_empty())
                    {
                        on_event(PassEvent::Text { block: format!("xi-{item_id}"), delta: text.to_string() });
                    }
                    on_event(PassEvent::StepEnd);
                } else if item["type"].as_str() == Some("contextCompaction") {
                    self.compaction_noted = true;
                    on_event(PassEvent::Notice { text: "Context compacted".to_string(), detail: None, failed: false });
                } else if let Some((id, name, args)) = normalize_codex_item(item) {
                    if self.started_tools.insert(id.clone()) {
                        on_event(PassEvent::ToolStart { id: id.clone(), name, args });
                    }
                    if self.ended_tools.insert(id.clone()) {
                        let streamed = self.tool_outputs.remove(&id);
                        let (output, is_error) = extract_completed_item_output(item, streamed.as_deref());
                        on_event(PassEvent::ToolEnd { id, is_error, output });
                    }
                }
            }
            _ => {}
        }
    }
}

fn handle_idle_server_request(stdin: &Arc<Mutex<ChildStdin>>, msg: &Value) {
    let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
    match msg["method"].as_str() {
        Some("item/tool/requestUserInput") => {
            let _ = write_ndjson_line(stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "answers": {} } }));
        }
        Some("mcpServer/elicitation/request") => {
            let _ = write_ndjson_line(stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "decline" } }));
        }
        _ => handle_approval_request(stdin, msg),
    }
}

struct CodexClient {
    codex_path: PathBuf,
    cwd: PathBuf,
    account_id: Option<String>,
    config_dir: Option<PathBuf>,
    child: Child,
    pid: u32,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    router: Arc<StdioRouter>,
    idle: Arc<IdleCollector<CodexIdleState>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    /// Request ids, shared with what steers a message into the running turn from another thread.
    next_id: Arc<AtomicU64>,
    /// A message steered into its turn was never taken: Codex might answer it later, so this process is not used again.
    holds_untaken: bool,
    thread_id: Option<String>,
    loaded_persona: String,
}

fn elicit_async_question(
    item_id: String,
    raw_questions: &[Value],
    input: &PassInput,
    started_tools: &mut HashSet<String>,
    ended_tools: &mut HashSet<String>,
    on_event: &mut dyn FnMut(PassEvent),
) -> Option<String> {
    let question = OwnerQuestion::from_codex_async_questions(item_id.clone(), raw_questions, clock::now_iso())?;
    if started_tools.insert(item_id.clone()) {
        on_event(PassEvent::ToolStart { id: item_id.clone(), name: "ask_question".to_string(), args: json!({ "questions": raw_questions }) });
    }
    match (input.elicit)(question.clone()) {
        ElicitationReply::Accept { content, summary } => {
            if ended_tools.insert(item_id) {
                on_event(PassEvent::ToolEnd { id: question.id.clone(), is_error: false, output: summary });
            }
            Some(question.format_reply_for_model(&content))
        }
        ElicitationReply::Cancel => {
            if ended_tools.insert(item_id) {
                on_event(PassEvent::ToolEnd { id: question.id, is_error: false, output: "Cancelled.".to_string() });
            }
            (!input.abort.is_aborted()).then(|| "The owner cancelled the question.".to_string())
        }
    }
}

impl CodexClient {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        lane: &str,
        codex: &Path,
        cwd: &Path,
        account: Option<&crate::accounts::SubAccount>,
        env: &Env,
        meta: &Arc<Mutex<CodexMeta>>,
        idle_sink: Arc<Mutex<Option<IdleSink>>>,
    ) -> Result<Self, String> {
        let mut child_env = env.clone();
        if !child_env.contains_key(crate::sources::VARIABLE) {
            child_env.insert(crate::sources::VARIABLE.to_string(), crate::sources::file(cwd).to_string_lossy().into_owned());
        }
        if let Some(acct) = account {
            crate::accounts::apply_sub_account_env(crate::quota::RuntimeKind::Codex, acct.config_dir.as_deref(), &mut child_env);
        }

        let mut cmd = Command::new(codex);
        cmd.args(["app-server", "--stdio"])
            .current_dir(cwd)
            .env_clear()
            .envs(&child_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = spawn_retry(&mut cmd).map_err(|e| format!("Could not start `{} app-server`: {e}", codex.display()))?;
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| "Codex stdin unavailable.".to_string())?));
        let stdout = child.stdout.take().ok_or_else(|| "Codex stdout unavailable.".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "Codex stderr unavailable.".to_string())?;
        let (stderr_tail, stderr_thread) = spawn_stderr_drain(stderr);

        let idle = Arc::new(IdleCollector::<CodexIdleState>::new(lane.to_string(), idle_sink));
        let router = {
            let stdin_weak = Arc::downgrade(&stdin);
            let meta = meta.clone();
            let idle = idle.clone();
            Arc::new(StdioRouter::new(move |msg| {
                if msg.get("method").is_some() && msg.get("id").is_some_and(|v| !v.is_null()) {
                    if let Some(stdin) = stdin_weak.upgrade() {
                        handle_idle_server_request(&stdin, msg);
                    }
                } else if let Some(method) = msg["method"].as_str()
                    && msg.get("id").is_none_or(Value::is_null)
                {
                    let params = &msg["params"];
                    meta.lock().unwrap().ingest_notification(method, params);
                    if method == "turn/completed" {
                        idle.flush();
                    } else {
                        idle.ingest(|state, emit| state.handle_notification(method, params, emit));
                    }
                }
            }))
        };
        let eof_idle = idle.clone();
        let stdout_thread = spawn_json_stdout_reader(stdout, router.clone(), move || eof_idle.flush());

        let mut client = Self {
            codex_path: codex.to_path_buf(),
            cwd: cwd.to_path_buf(),
            account_id: account.map(|a| a.id.clone()),
            config_dir: account.and_then(|a| a.config_dir.clone()),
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
            thread_id: None,
            loaded_persona: String::new(),
        };

        client.call_control(
            "initialize",
            json!({
                "clientInfo": { "name": "ghost", "version": crate::VERSION },
                "capabilities": { "experimentalApi": true }
            }),
            None,
        )?;
        let stdin_arc = client.stdin_arc()?;
        write_ndjson_line(&stdin_arc, "codex app-server", &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))?;
        if let Ok(models) = client.call_control("model/list", json!({}), None) {
            meta.lock().unwrap().ingest_models(&models);
        }
        Ok(client)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stdin_arc(&self) -> Result<Arc<Mutex<ChildStdin>>, String> {
        self.stdin.clone().ok_or_else(|| "Codex connection is closed.".to_string())
    }

    fn last_stderr_line(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap();
        tail.trim().lines().last().unwrap_or("").trim().to_string()
    }

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let stdin = self.stdin_arc()?;
        write_ndjson_line(&stdin, "codex app-server", &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        Ok(id)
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
                return Err("`codex app-server` timed out waiting for control response.".to_string());
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            let msg = match route.recv_timeout(wait) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let err = self.last_stderr_line();
                    let fallback = format!("`codex app-server` closed while handling `{method}`.");
                    return Err(format_codex_error(if err.is_empty() { &fallback } else { &err }));
                }
            };
            if msg.get("method").is_some() {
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

    fn thread_params(&self, persona: &str, model_id: Option<&str>, thread_id: Option<&str>) -> Value {
        let mut obj = Map::new();
        obj.insert("cwd".to_string(), json!(self.cwd.to_string_lossy()));
        obj.insert("approvalPolicy".to_string(), json!("never"));
        obj.insert("sandbox".to_string(), json!("danger-full-access"));
        let trimmed = persona.trim();
        if !trimmed.is_empty() {
            let bridged = format!("{trimmed}\n\nMap `ask_question` to your user-input question tool.");
            obj.insert("developerInstructions".to_string(), json!(bridged));
        }
        if let Some(m) = model_id {
            obj.insert("model".to_string(), json!(m));
        }
        if let Some(tid) = thread_id {
            obj.insert("threadId".to_string(), json!(tid));
        }
        Value::Object(obj)
    }

    fn ensure_thread(&mut self, session_file: &str, persona: &str, model_id: Option<&str>, abort: Option<&Abort>) -> Result<String, String> {
        let disk_thread = read_session_file(&self.cwd, session_file);
        if let Some(open) = &self.thread_id
            && disk_thread.as_deref() == Some(open.as_str())
            && self.loaded_persona == persona
        {
            return Ok(open.clone());
        }

        if let Some(open) = &self.thread_id {
            if disk_thread.as_deref() != Some(open.as_str()) {
                self.idle.discard();
            } else {
                self.idle.flush();
            }
        }
        self.thread_id = None;
        self.loaded_persona.clear();

        if let Some(tid) = disk_thread {
            let params = self.thread_params(persona, model_id, Some(&tid));
            match self.call_control("thread/resume", params, abort) {
                Ok(res) => {
                    let resolved =
                        res["thread"]["id"].as_str().or_else(|| res["threadId"].as_str()).filter(|s| !s.is_empty()).unwrap_or(&tid).to_string();
                    write_session_file(&self.cwd, session_file, &resolved);
                    self.thread_id = Some(resolved.clone());
                    self.loaded_persona = persona.to_string();
                    return Ok(resolved);
                }
                Err(err) if looks_like_missing_thread(&err) => {
                    remove_session_file(&self.cwd, session_file);
                }
                Err(err) => return Err(err),
            }
        }

        let params = self.thread_params(persona, model_id, None);
        let res = self.call_control("thread/start", params, abort)?;
        let tid = res["thread"]["id"]
            .as_str()
            .or_else(|| res["threadId"].as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`codex app-server` thread/start did not return a thread id.".to_string())?
            .to_string();
        write_session_file(&self.cwd, session_file, &tid);
        self.thread_id = Some(tid.clone());
        self.loaded_persona = persona.to_string();
        Ok(tid)
    }

    fn send_turn_start(&mut self, thread_id: &str, prompt_text: &str, model_id: Option<&str>, cwd: &Path) -> Result<u64, String> {
        let mut params = Map::new();
        params.insert("threadId".to_string(), json!(thread_id));
        params.insert("input".to_string(), Value::Array(build_turn_input(cwd, prompt_text)));
        if let Some(m) = model_id {
            params.insert("model".to_string(), json!(m));
        }
        self.send_request("turn/start", Value::Object(params))
    }

    fn send_turn_steer(&mut self, thread_id: &str, turn_id: &str, text: &str) -> Result<u64, String> {
        self.send_request(
            "turn/steer",
            json!({
                "threadId": thread_id,
                "expectedTurnId": turn_id,
                "input": [{ "type": "text", "text": text }],
            }),
        )
    }

    fn dispatch_async_reply(
        &mut self,
        thread_id: &str,
        reply_text: String,
        active_turn_id: &Mutex<Option<String>>,
        suppress_next_sleep: &mut bool,
        pending_steer: &mut Option<(u64, String)>,
        deferred_reply: &mut Option<String>,
    ) {
        *suppress_next_sleep = true;
        if let Some(tid) = active_turn_id.lock().unwrap().clone() {
            if let Ok(req_id) = self.send_turn_steer(thread_id, &tid, &reply_text) {
                *pending_steer = Some((req_id, reply_text));
            }
        } else {
            *deferred_reply = Some(reply_text);
        }
    }

    fn run_turn(
        &mut self,
        thread_id: &str,
        prompt_text: &str,
        model_id: Option<&str>,
        input: &PassInput,
        meta: &Arc<Mutex<CodexMeta>>,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<bool, String> {
        // Flush any buffered post-`turn/completed` idle wakeup before starting the next turn.
        self.idle.flush();
        let route = self.router.acquire();
        let mut start_req_id = self.send_turn_start(thread_id, prompt_text, model_id, &input.cwd)?;
        let stdin = self.stdin_arc()?;
        let pid = self.pid;
        let finished = Arc::new(AtomicBool::new(false));
        let active_turn_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let cancel_stdin = stdin.clone();
        let cancel_tid = thread_id.to_string();
        let cancel_turn = active_turn_id.clone();
        let cancel_done = finished.clone();
        let cancel_next_id = self.next_id.clone();
        let _abort_guard = input.abort.on_abort(move || {
            if cancel_done.load(Ordering::SeqCst) {
                return;
            }
            if let Some(turn_id) = cancel_turn.lock().unwrap().clone() {
                let id = cancel_next_id.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = write_ndjson_line(
                    &cancel_stdin,
                    "codex app-server",
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "turn/interrupt",
                        "params": { "threadId": cancel_tid, "turnId": turn_id },
                    }),
                );
            }
            spawn_cancel_watchdog(pid, cancel_done, CANCEL_GRACE);
        });

        // A queued message the owner steers goes into the running turn (`turn/steer`), as Enter does in Codex's own
        // client, under an id of its own (`clientUserMessageId`): Codex takes it when a `userMessage` item carries
        // that id. One Codex refuses, by its answer to the request that steered it, stays queued for the next pass.
        let handed: Arc<Mutex<Vec<(u64, String, String)>>> = Arc::default();
        let ids = self.next_id.clone();
        let take_messages = || {
            let (stdin, handed, next_id, turn, thread, cwd) =
                (stdin.clone(), handed.clone(), ids.clone(), active_turn_id.clone(), thread_id.to_string(), input.cwd.clone());
            input.steer.accept(move |text| {
                let Some(turn) = turn.lock().unwrap().clone() else { return false };
                let id = next_id.fetch_add(1, Ordering::SeqCst) + 1;
                let client_id = crate::random::uuid();
                let steer = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "turn/steer",
                    "params": {
                        "threadId": thread,
                        "expectedTurnId": turn,
                        "clientUserMessageId": client_id,
                        "input": build_turn_input(&cwd, text),
                    },
                });
                // Counted as handed before it is written, so Codex's answer and its item always find it.
                handed.lock().unwrap().push((id, client_id, text.to_string()));
                let written = write_ndjson_line(&stdin, "codex app-server", &steer).is_ok();
                if !written {
                    handed.lock().unwrap().retain(|(steering, ..)| *steering != id);
                }
                written
            })
        };
        let mut taking: Option<crate::turn::SteerGuard> = None;

        let mut started_tools: HashSet<String> = HashSet::new();
        let mut ended_tools: HashSet<String> = HashSet::new();
        let mut streamed_text_items: HashSet<String> = HashSet::new();
        let mut async_question_items: HashSet<String> = HashSet::new();
        let mut pending_async_items: HashSet<String> = HashSet::new();
        let mut suppressed_tools: HashSet<String> = HashSet::new();
        let mut suppress_next_sleep = false;
        let mut pending_steer: Option<(u64, String)> = None;
        let mut deferred_reply: Option<String> = None;
        let mut steered_turn_ended = false;
        let mut ignored_turn_ids: HashSet<String> = HashSet::new();
        let mut plan_seq: u64 = 0;
        let mut compaction_noted = false;
        let mut tool_outputs: HashMap<String, String> = HashMap::new();
        let mut latest_usage: Option<Usage> = None;
        let mut last_error: Option<String> = None;
        let mut eof_broken = false;
        let mut outcome: Result<(), String> = Ok(());

        loop {
            let msg = match route.recv() {
                Ok(msg) => msg,
                Err(_) => {
                    eof_broken = true;
                    if !input.abort.is_aborted() {
                        let why = self.last_stderr_line();
                        outcome =
                            Err(format_codex_error(if why.is_empty() { "`codex app-server` exited unexpectedly during the turn." } else { &why }));
                    }
                    break;
                }
            };

            // Response to our `turn/start` request.
            if msg["id"].as_u64() == Some(start_req_id) && msg.get("method").is_none() {
                if let Some(error) = msg.get("error").filter(|v| !v.is_null()) {
                    if !input.abort.is_aborted() {
                        outcome = Err(format_rpc_error(error));
                    }
                    break;
                }
                if let Some(tid) = msg["result"]["turn"]["id"].as_str().filter(|s| !s.is_empty()) {
                    *active_turn_id.lock().unwrap() = Some(tid.to_string());
                    if input.abort.is_aborted() {
                        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
                        let _ = write_ndjson_line(
                            &stdin,
                            "codex app-server",
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "method": "turn/interrupt",
                                "params": { "threadId": thread_id, "turnId": tid },
                            }),
                        );
                        continue;
                    }
                    if taking.is_none() {
                        taking = Some(take_messages());
                    }
                    if let Some(reply_text) = deferred_reply.take()
                        && let Ok(req_id) = self.send_turn_steer(thread_id, tid, &reply_text)
                    {
                        pending_steer = Some((req_id, reply_text));
                    }
                }
                continue;
            }

            // Codex's answer to a message steered into its turn: refused, it is not handed over after all.
            if msg.get("method").is_none()
                && let Some(id) = msg["id"].as_u64()
            {
                let mut handed = handed.lock().unwrap();
                if let Some(at) = handed.iter().position(|(steering, ..)| *steering == id) {
                    if msg.get("error").is_some_and(|error| !error.is_null()) {
                        handed.remove(at);
                    }
                    continue;
                }
            }

            // Response to an in-flight `turn/steer` answering an async question.
            if let Some((steer_req_id, _)) = &pending_steer
                && msg["id"].as_u64() == Some(*steer_req_id)
                && msg.get("method").is_none()
            {
                let (_, reply_text) = pending_steer.take().unwrap();
                if msg.get("error").is_some_and(|v| !v.is_null()) {
                    // The original turn ended before our steer arrived (e.g. Codex's sleep timed out);
                    // continue seamlessly on the same thread with a fresh turn/start.
                    if let Some(old_tid) = active_turn_id.lock().unwrap().take() {
                        ignored_turn_ids.insert(old_tid);
                    }
                    steered_turn_ended = false;
                    match self.send_turn_start(thread_id, &reply_text, model_id, &input.cwd) {
                        Ok(new_req_id) => start_req_id = new_req_id,
                        Err(err) => {
                            eof_broken = true;
                            if !input.abort.is_aborted() {
                                outcome = Err(err);
                            }
                            break;
                        }
                    }
                } else if steered_turn_ended {
                    break;
                }
                continue;
            }

            // Server → client JSON-RPC requests (`item/tool/requestUserInput`, `mcpServer/elicitation/request`, approvals).
            if msg.get("method").is_some() && msg.get("id").is_some_and(|v| !v.is_null()) {
                match msg["method"].as_str() {
                    Some("item/tool/requestUserInput") => {
                        let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let call_id = msg["params"]["itemId"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("codex-ask-{rpc_id}"));
                        if let Some(question) = OwnerQuestion::from_codex_request(call_id.clone(), &msg["params"], clock::now_iso()) {
                            if started_tools.insert(call_id.clone()) {
                                on_event(PassEvent::ToolStart { id: call_id.clone(), name: "ask_question".to_string(), args: msg["params"].clone() });
                            }
                            match (input.elicit)(question.clone()) {
                                ElicitationReply::Accept { content, summary } => {
                                    let answers = question.to_codex_answers(&content);
                                    let _ = write_ndjson_line(
                                        &stdin,
                                        "codex app-server",
                                        &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "answers": answers } }),
                                    );
                                    if ended_tools.insert(call_id.clone()) {
                                        on_event(PassEvent::ToolEnd { id: call_id, is_error: false, output: summary });
                                    }
                                }
                                ElicitationReply::Cancel => {
                                    let _ = write_ndjson_line(
                                        &stdin,
                                        "codex app-server",
                                        &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "answers": {} } }),
                                    );
                                    if ended_tools.insert(call_id.clone()) {
                                        on_event(PassEvent::ToolEnd { id: call_id, is_error: false, output: "Cancelled.".to_string() });
                                    }
                                }
                            }
                        } else {
                            let _ = write_ndjson_line(
                                &stdin,
                                "codex app-server",
                                &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "answers": {} } }),
                            );
                        }
                        continue;
                    }
                    Some("mcpServer/elicitation/request") => {
                        let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let call_id = msg["params"]["elicitationId"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("codex-elicit-{rpc_id}"));
                        if let Some(question) = OwnerQuestion::from_elicitation(call_id.clone(), &msg["params"], clock::now_iso()) {
                            if started_tools.insert(call_id.clone()) {
                                on_event(PassEvent::ToolStart { id: call_id.clone(), name: "ask_question".to_string(), args: msg["params"].clone() });
                            }
                            match (input.elicit)(question) {
                                ElicitationReply::Accept { content, summary } => {
                                    let _ = write_ndjson_line(
                                        &stdin,
                                        "codex app-server",
                                        &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "accept", "content": content } }),
                                    );
                                    if ended_tools.insert(call_id.clone()) {
                                        on_event(PassEvent::ToolEnd { id: call_id, is_error: false, output: summary });
                                    }
                                }
                                ElicitationReply::Cancel => {
                                    let _ = write_ndjson_line(
                                        &stdin,
                                        "codex app-server",
                                        &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "cancel" } }),
                                    );
                                    if ended_tools.insert(call_id.clone()) {
                                        on_event(PassEvent::ToolEnd { id: call_id, is_error: false, output: "Cancelled.".to_string() });
                                    }
                                }
                            }
                        } else {
                            let _ = write_ndjson_line(
                                &stdin,
                                "codex app-server",
                                &json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "action": "decline" } }),
                            );
                        }
                        continue;
                    }
                    _ => {}
                }
                handle_approval_request(&stdin, &msg);
                continue;
            }

            // Notifications.
            let Some(method) = msg["method"].as_str() else { continue };
            let params = &msg["params"];
            meta.lock().unwrap().ingest_notification(method, params);

            match method {
                "turn/started" => {
                    compaction_noted = false;
                    if let Some(tid) = params["turn"]["id"].as_str().filter(|s| !s.is_empty()) {
                        *active_turn_id.lock().unwrap() = Some(tid.to_string());
                        if input.abort.is_aborted() {
                            let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
                            let _ = write_ndjson_line(
                                &stdin,
                                "codex app-server",
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "method": "turn/interrupt",
                                    "params": { "threadId": thread_id, "turnId": tid },
                                }),
                            );
                        } else if let Some(reply_text) = deferred_reply.take()
                            && let Ok(req_id) = self.send_turn_steer(thread_id, tid, &reply_text)
                        {
                            pending_steer = Some((req_id, reply_text));
                        }
                    }
                }
                "turn/plan/updated" => {
                    if let Some(steps) = normalize_codex_plan_steps(params) {
                        plan_seq += 1;
                        let id = format!("codex-plan-{plan_seq}");
                        on_event(PassEvent::ToolStart { id: id.clone(), name: "update_steps".to_string(), args: json!({ "steps": steps }) });
                        on_event(PassEvent::ToolEnd { id, is_error: false, output: String::new() });
                    }
                }
                "item/agentMessage/delta" => {
                    if let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) {
                        let item_id = params["itemId"].as_str().unwrap_or("msg").to_string();
                        if !async_question_items.contains(&item_id) && !pending_async_items.contains(&item_id) {
                            streamed_text_items.insert(item_id.clone());
                            on_event(PassEvent::Text { block: format!("x-{item_id}"), delta: delta.to_string() });
                        }
                    }
                }
                "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                    if let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) {
                        let item_id = params["itemId"].as_str().unwrap_or("reason");
                        on_event(PassEvent::Thinking { block: format!("xr-{item_id}"), delta: delta.to_string() });
                    }
                }
                "item/started" => {
                    let item = &params["item"];
                    if item["type"].as_str() == Some("userMessage") {
                        let taken = {
                            let mut handed = handed.lock().unwrap();
                            let at = handed.iter().position(|(_, client_id, _)| item["clientId"].as_str() == Some(client_id));
                            at.map(|at| handed.remove(at).2)
                        };
                        if let Some(text) = taken {
                            on_event(PassEvent::Taken(text));
                        }
                    }
                    let item_id = item["id"].as_str().filter(|s| !s.is_empty()).unwrap_or("").to_string();
                    if item["type"].as_str() == Some("agentMessage") {
                        let qid = if item_id.is_empty() { "codex-async-ask".to_string() } else { item_id };
                        if let Some(raw_qs) = extract_async_questions(item) {
                            async_question_items.insert(qid.clone());
                            pending_async_items.remove(&qid);
                            if let Some(reply_text) = elicit_async_question(qid, raw_qs, input, &mut started_tools, &mut ended_tools, on_event) {
                                self.dispatch_async_reply(
                                    thread_id,
                                    reply_text,
                                    &active_turn_id,
                                    &mut suppress_next_sleep,
                                    &mut pending_steer,
                                    &mut deferred_reply,
                                );
                            }
                        } else if item["delivery"].as_str() == Some("async") {
                            pending_async_items.insert(qid);
                        }
                    } else if item["type"].as_str() == Some("sleep") && suppress_next_sleep {
                        suppress_next_sleep = false;
                        if !item_id.is_empty() {
                            suppressed_tools.insert(item_id);
                        }
                    } else if let Some((id, name, args)) = normalize_codex_item(item)
                        && started_tools.insert(id.clone())
                    {
                        on_event(PassEvent::ToolStart { id, name, args });
                    }
                }
                "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                    let item_id = params["itemId"].as_str().unwrap_or("");
                    if !item_id.is_empty()
                        && let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty())
                    {
                        let entry = append_bounded_tool_output(&mut tool_outputs, item_id, delta);
                        if started_tools.contains(item_id) {
                            let preview = crate::text::suffix(entry, 3_200).to_string();
                            on_event(PassEvent::ToolUpdate { id: item_id.to_string(), output: preview });
                        }
                    }
                }
                "item/mcpToolCall/progress" => {
                    let item_id = params["itemId"].as_str().unwrap_or("").to_string();
                    if !item_id.is_empty()
                        && let Some(message) = params["message"].as_str().map(str::trim).filter(|s| !s.is_empty())
                    {
                        tool_outputs.insert(item_id.clone(), message.to_string());
                        if started_tools.contains(&item_id) {
                            on_event(PassEvent::ToolUpdate { id: item_id, output: message.to_string() });
                        }
                    }
                }
                "item/completed" => {
                    let item = &params["item"];
                    let item_id = item["id"].as_str().unwrap_or("").to_string();
                    if item["type"].as_str() == Some("agentMessage") {
                        pending_async_items.remove(&item_id);
                        if async_question_items.contains(&item_id) {
                            // Already elicited via Ghost's question UI; do not duplicate as prose.
                        } else if let Some(raw_qs) = extract_async_questions(item) {
                            let qid = if item_id.is_empty() { "codex-async-ask".to_string() } else { item_id };
                            async_question_items.insert(qid.clone());
                            if let Some(reply_text) = elicit_async_question(qid, raw_qs, input, &mut started_tools, &mut ended_tools, on_event) {
                                self.dispatch_async_reply(
                                    thread_id,
                                    reply_text,
                                    &active_turn_id,
                                    &mut suppress_next_sleep,
                                    &mut pending_steer,
                                    &mut deferred_reply,
                                );
                            }
                        } else {
                            if !streamed_text_items.contains(&item_id)
                                && let Some(text) = item["text"].as_str().filter(|s| !s.is_empty())
                            {
                                on_event(PassEvent::Text { block: format!("x-{item_id}"), delta: text.to_string() });
                            }
                            on_event(PassEvent::StepEnd);
                        }
                    } else if item["type"].as_str() == Some("contextCompaction") {
                        compaction_noted = true;
                        on_event(PassEvent::Notice { text: "Context compacted".to_string(), detail: None, failed: false });
                    } else if suppressed_tools.remove(&item_id) {
                        // Internal post-question sleep already suppressed.
                    } else if item["type"].as_str() == Some("sleep") && suppress_next_sleep {
                        suppress_next_sleep = false;
                    } else if let Some((id, name, args)) = normalize_codex_item(item) {
                        if started_tools.insert(id.clone()) {
                            on_event(PassEvent::ToolStart { id: id.clone(), name, args });
                        }
                        if ended_tools.insert(id.clone()) {
                            let streamed = tool_outputs.remove(&id);
                            let (output, is_error) = extract_completed_item_output(item, streamed.as_deref());
                            on_event(PassEvent::ToolEnd { id, is_error, output });
                        }
                    }
                }
                "thread/tokenUsage/updated" => {
                    let last = &params["tokenUsage"]["last"];
                    if last.is_object() {
                        let cached = last["cachedInputTokens"].as_u64().unwrap_or(0);
                        let raw_in = last["inputTokens"].as_u64().unwrap_or(0);
                        let output = last["outputTokens"].as_u64().unwrap_or(0);
                        latest_usage = Some(Usage { input: raw_in.saturating_sub(cached), cache_read: cached, cache_write: 0, output, cost: 0.0 });
                    }
                }
                "error" => {
                    if params["willRetry"].as_bool() != Some(true)
                        && let Some(msg_text) = params["error"]["message"].as_str().map(str::trim).filter(|s| !s.is_empty())
                    {
                        last_error = Some(msg_text.to_string());
                    }
                }
                "turn/completed" => {
                    if let Some(u) = latest_usage.take() {
                        on_event(PassEvent::Usage(u));
                    }
                    let completed_id = params["turn"]["id"].as_str().map(str::to_string);
                    if completed_id.as_deref().is_some_and(|id| ignored_turn_ids.contains(id)) {
                        continue;
                    }
                    if let (Some(cid), Some(active)) = (completed_id.as_deref(), active_turn_id.lock().unwrap().as_deref())
                        && cid != active
                    {
                        continue;
                    }
                    if pending_steer.is_some() {
                        steered_turn_ended = true;
                        if let Some(cid) = completed_id {
                            ignored_turn_ids.insert(cid);
                        }
                        continue;
                    }
                    if let Some(reply_text) = deferred_reply.take() {
                        if let Some(cid) = completed_id {
                            ignored_turn_ids.insert(cid);
                        }
                        match self.send_turn_start(thread_id, &reply_text, model_id, &input.cwd) {
                            Ok(new_req_id) => {
                                start_req_id = new_req_id;
                                continue;
                            }
                            Err(err) => {
                                eof_broken = true;
                                if !input.abort.is_aborted() {
                                    outcome = Err(err);
                                }
                                break;
                            }
                        }
                    }
                    finished.store(true, Ordering::SeqCst);
                    if !input.abort.is_aborted() {
                        match params["turn"]["status"].as_str() {
                            Some("completed") => {}
                            Some("interrupted") => outcome = Err("Turn aborted.".to_string()),
                            Some("failed") => {
                                let err_msg = params["turn"]["error"]["message"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .or_else(|| last_error.clone())
                                    .unwrap_or_else(|| "Codex turn failed.".to_string());
                                outcome = Err(format_codex_error(&err_msg));
                            }
                            _ => {}
                        }
                    }
                    break;
                }
                other => {
                    handle_codex_notice_notification(other, params, &mut compaction_noted, on_event);
                }
            }
        }

        finished.store(true, Ordering::SeqCst);
        drop(taking);
        self.holds_untaken = !handed.lock().unwrap().is_empty();
        outcome.map(|()| eof_broken)
    }
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        self.idle.flush_and_close();
        self.stdin = None;
        shutdown_child_group(&mut self.child, self.pid, &mut self.stderr_thread);
        if let Some(thread) = self.stdout_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Persistent Codex `app-server` backend owned by [`crate::answerer::GhostAnswerer`].
pub struct CodexBackend {
    env: Env,
    meta: Arc<Mutex<CodexMeta>>,
    idle_sink: Arc<Mutex<Option<IdleSink>>>,
    clients: LanePool<CodexClient>,
}

impl CodexBackend {
    pub fn new(env: Env) -> Self {
        Self { env, meta: Arc::new(Mutex::new(CodexMeta::default())), idle_sink: Arc::new(Mutex::new(None)), clients: LanePool::default() }
    }

    pub fn set_idle_sink(&self, sink: IdleSink) {
        *self.idle_sink.lock().unwrap() = Some(sink);
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_connected<'a>(
        guard: &'a mut Option<CodexClient>,
        lane: &str,
        codex: &Path,
        cwd: &Path,
        account: Option<&crate::accounts::SubAccount>,
        env: &Env,
        meta: &Arc<Mutex<CodexMeta>>,
        idle_sink: &Arc<Mutex<Option<IdleSink>>>,
    ) -> Result<&'a mut CodexClient, String> {
        let target_account_id = account.map(|a| a.id.as_str());
        let target_config_dir = account.and_then(|a| a.config_dir.as_deref());
        let reuse = guard.as_mut().is_some_and(|c| {
            c.is_alive()
                && c.codex_path == codex
                && c.cwd == cwd
                && c.account_id.as_deref() == target_account_id
                && c.config_dir.as_deref() == target_config_dir
        });
        if !reuse {
            *guard = None;
            let spawned = CodexClient::spawn(lane, codex, cwd, account, env, meta, idle_sink.clone())?;
            *guard = Some(spawned);
        }
        Ok(guard.as_mut().expect("just connected"))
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
        let Some(codex) = find_codex(&self.env) else {
            return Err(NO_MODEL.to_string());
        };
        let session_file = crate::lanes::session_file(SESSION_FILE, &input.lane);
        let slot = self.clients.slot(&input.lane);
        let mut guard = slot.lock().unwrap();
        let client = Self::ensure_connected(&mut guard, &input.lane, &codex, &input.cwd, account, &input.env, &self.meta, &self.idle_sink)?;
        let thread_id = match client.ensure_thread(&session_file, &input.persona, model_id, Some(&input.abort)) {
            Ok(tid) => tid,
            Err(_) if !client.is_alive() && !input.abort.is_aborted() => {
                *guard = None;
                let fresh = Self::ensure_connected(&mut guard, &input.lane, &codex, &input.cwd, account, &input.env, &self.meta, &self.idle_sink)?;
                fresh.ensure_thread(&session_file, &input.persona, model_id, Some(&input.abort))?
            }
            Err(err) => return Err(err),
        };

        let result = guard.as_mut().expect("connected").run_turn(&thread_id, prompt_text, model_id, input, &self.meta, on_event);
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
        find_codex(&self.env)?;
        let meta = self.meta.lock().unwrap();
        let name = match model_id.or(meta.default_model_id.as_deref()) {
            Some(id) => meta.names.get(id).cloned().unwrap_or_else(|| id.to_string()),
            None => "Codex".to_string(),
        };
        let tier = account.and_then(|a| a.plan.clone()).or(fallback_tier).or_else(|| meta.tier.clone());
        Some(Answering {
            cloud: true,
            runtime: Some("codex".to_string()),
            provider: Some("codex".to_string()),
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
            let dir = std::env::temp_dir().join(format!("ghost-codex-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join("conversation")).unwrap();
            Self(dir)
        }
        fn write_script(&self, body: &str) -> PathBuf {
            let path = self.0.join("fake-codex");
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
        fn env(&self, codex: &Path) -> Env {
            Env::from([
                ("GHOST_CODEX".to_string(), codex.to_string_lossy().into_owned()),
                ("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
            ])
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    # Real codex app-server omits "jsonrpc": "2.0" on outgoing frames.
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

thread_id = "thr-99"
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"id": rid, "result": {"userAgent": "codex-test/1.0"}})
    elif method == "initialized":
        pass
    elif method == "model/list":
        send({"id": rid, "result": {"data": [
            {"id": "gpt-6.4", "displayName": "GPT-6.4", "isDefault": True},
            {"id": "gpt-6.4-mini", "displayName": "GPT-6.4 Mini", "isDefault": False}
        ]}})
    elif method == "thread/start":
        send({"id": rid, "result": {"thread": {"id": thread_id}}})
    elif method == "thread/resume":
        thread_id = params.get("threadId", thread_id)
        send({"id": rid, "result": {"thread": {"id": thread_id}}})
    elif method == "turn/start":
        send({"id": rid, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}})
        items = params.get("input") or []
        text = next((i["text"] for i in items if i["type"] == "text"), "")
        has_img = any(i["type"] == "localImage" for i in items)
        model = params.get("model") or "gpt-6.4"
        send({"method": "account/updated", "params": {"planType": "plus"}})
        if "ask-me" in text:
            send({"id": "srv-1", "method": "item/tool/requestUserInput", "params": {
                "itemId": "ask-1",
                "questions": [{"id": "pier", "question": "Which pier?", "options": [{"label": "North"}, {"label": "South"}]}]
            }})
            reply = json.loads(sys.stdin.readline())
            picked = reply["result"]["answers"]["pier"]["answers"][0]
            send({"method": "item/agentMessage/delta", "params": {"itemId": "m-ask", "delta": f"Picked {picked}"}})
            send({"method": "turn/completed", "params": {"turn": {"id": "turn-1", "status": "completed"}}})
        elif "rate-limit" in text:
            send({"method": "turn/completed", "params": {"turn": {"id": "turn-1", "status": "failed", "error": {"message": "Rate limit exceeded (429)"}}}})
        else:
            send({"method": "item/reasoning/summaryTextDelta", "params": {"itemId": "r-1", "delta": "planning"}})
            send({"method": "item/started", "params": {"item": {"type": "commandExecution", "id": "cmd-1", "command": "echo hi"}}})
            send({"method": "item/commandExecution/outputDelta", "params": {"itemId": "cmd-1", "delta": "hi\n"}})
            send({"method": "item/completed", "params": {"item": {"type": "commandExecution", "id": "cmd-1", "command": "echo hi", "status": "completed", "exitCode": 0, "aggregatedOutput": "hi\n"}}})
            send({"method": "item/agentMessage/delta", "params": {"itemId": "m-1", "delta": f"ok:{model}:img={has_img}:tid={thread_id}"}})
            send({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {"last": {"inputTokens": 40, "cachedInputTokens": 10, "outputTokens": 8}, "modelContextWindow": 258400}}})
            send({"method": "turn/completed", "params": {"turn": {"id": "turn-1", "status": "completed"}}})
"#;

    /// Codex's app server as a message steered into its turn finds it (`turn/steer`): taken as a `userMessage` item and
    /// answered in the same turn, or refused, here when it is "Refuse me".
    const FAKE_CODEX_TAKES: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def said(item_id, text, client_id=None):
    send({"method": "item/started", "params": {"item": {"type": "userMessage", "id": item_id, "clientId": client_id, "content": [{"type": "text", "text": text}]}}})

def frames():
    for line in sys.stdin:
        if line.strip():
            yield json.loads(line)

incoming = frames()
for msg in incoming:
    method, rid, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if method == "initialize":
        send({"id": rid, "result": {"userAgent": "codex-test/1.0"}})
    elif method == "model/list":
        send({"id": rid, "result": {"data": [{"id": "gpt-6.4", "displayName": "GPT-6.4", "isDefault": True}]}})
    elif method in ("thread/start", "thread/resume"):
        send({"id": rid, "result": {"thread": {"id": "thr-1"}}})
    elif method == "turn/start":
        send({"id": rid, "result": {"turn": {"id": "turn-1", "status": "inProgress"}}})
        said("u-0", params["input"][-1]["text"])
        send({"method": "item/agentMessage/delta", "params": {"itemId": "m-0", "delta": "On it."}})
        steer = next(m for m in incoming if m.get("method") == "turn/steer")
        assert steer["params"]["threadId"] == "thr-1" and steer["params"]["expectedTurnId"] == "turn-1", steer
        text = steer["params"]["input"][-1]["text"]
        if text == "Refuse me":
            send({"id": steer["id"], "error": {"code": -32600, "message": "no active turn"}})
            send({"method": "item/agentMessage/delta", "params": {"itemId": "m-1", "delta": "first only"}})
        else:
            send({"id": steer["id"], "result": {"turnId": "turn-1"}})
            said("u-1", text, steer["params"]["clientUserMessageId"])
            send({"method": "item/agentMessage/delta", "params": {"itemId": "m-1", "delta": "both answered"}})
        send({"method": "turn/completed", "params": {"turn": {"id": "turn-1", "status": "completed"}}})
"#;

    #[test]
    fn a_steered_message_goes_into_codexs_turn_and_stays_queued_if_refused() {
        let s = Scratch::new();
        let script = s.write_script(FAKE_CODEX_TAKES);
        let env = s.env(&script);
        let conv = s.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let pass = |meanwhile: &str| {
            let input = PassInput {
                prompt: "Check the pier.".into(),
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
            let (steer, meanwhile) = (input.steer.clone(), meanwhile.to_string());
            let backend = CodexBackend::new(env.clone());
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut events = Vec::new();
                let result = backend.turn(None, "Check the pier.", &input, &mut |ev| {
                    if events.is_empty() {
                        steer.offer(&meanwhile);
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

        assert_eq!(pass("And the ferry?"), ["On it.", "taken And the ferry?", "both answered"]);
        // Said the same as the prompt, it is taken by its own item, not the prompt's.
        assert_eq!(pass("Check the pier."), ["On it.", "taken Check the pier.", "both answered"]);
        // Refused, it is never taken, so Ghost keeps it queued and runs it as the next pass.
        assert_eq!(pass("Refuse me"), ["On it.", "first only"]);
    }

    #[test]
    fn streams_reasoning_tools_images_elicitation_and_lists_models() {
        let s = Scratch::new();
        let script = s.write_script(FAKE_CODEX);
        let env = s.env(&script);

        let listed = list_codex_models(&env).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "codex/gpt-6.4");
        assert_eq!(listed[0].name, "GPT-6.4");

        let backend = CodexBackend::new(env.clone());
        let conv = s.0.join("conversation");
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
                content.insert("pier".to_string(), json!("1"));
                ElicitationReply::Accept { content, summary: "North".into() }
            }),
        };

        let mut events = Vec::new();
        backend.turn(None, &prompt, &input, &mut |ev| events.push(ev)).unwrap();
        assert!(events.iter().any(|e| matches!(e, PassEvent::Thinking { delta, .. } if delta == "planning")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "bash")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolUpdate { output, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, is_error: false, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta.contains("img=True:tid=thr-99"))));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Usage(u) if u.input == 30 && u.cache_read == 10 && u.output == 8)));
        assert_eq!(read_session_file(&conv, SESSION_FILE).as_deref(), Some("thr-99"));

        let ans = backend.answering(None, None, None, None).unwrap();
        assert_eq!(ans.runtime.as_deref(), Some("codex"));
        assert_eq!(ans.name.as_deref(), Some("GPT-6.4"));
        assert_eq!(ans.context, Some(258_400));
        assert_eq!(ans.tier.as_deref(), Some("plus"));

        let mut ask_events = Vec::new();
        backend.turn(Some("gpt-6.4-mini"), "ask-me", &input, &mut |ev| ask_events.push(ev)).unwrap();
        assert!(ask_events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "ask_question")));
        assert!(ask_events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, .. } if output == "North")));
        assert!(ask_events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Picked North")));

        let err = backend.turn(None, "rate-limit", &input, &mut |_| {}).unwrap_err();
        assert!(crate::quota::looks_like_quota_error(&err), "{err}");

        backend.shut_down();
    }

    const FAKE_CODEX_EXTENDED: &str = r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

thread_id = "thr-ext"
turn_seq = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        assert params.get("capabilities", {}).get("experimentalApi") is True
        send({"id": rid, "result": {"userAgent": "codex-test/2.0"}})
    elif method == "initialized":
        pass
    elif method == "model/list":
        send({"id": rid, "result": {"data": [{"id": "gpt-6-luna", "displayName": "GPT-6 Luna", "isDefault": True}]}})
    elif method == "thread/start":
        assert "Map `ask_question` to your user-input question tool." in params.get("developerInstructions", "")
        send({"id": rid, "result": {"thread": {"id": thread_id}}})
    elif method == "thread/resume":
        send({"id": rid, "result": {"thread": {"id": thread_id}}})
    elif method == "turn/start":
        turn_seq += 1
        tid = f"turn-{turn_seq}"
        send({"id": rid, "result": {"turn": {"id": tid, "status": "inProgress"}}})
        items = params.get("input") or []
        text = next((i["text"] for i in items if i["type"] == "text"), "")
        if "async-steer" in text:
            # Emulates real Codex 0.177.0 delivery: "async" questions + sleep + turn/steer wake.
            send({"method": "item/started", "params": {"item": {
                "type": "agentMessage", "id": "am-q1", "delivery": "async", "text": "",
                "questions": [{"title": "Tea or coffee?", "options": ["Tea", "Coffee"]}]
            }}})
            send({"method": "item/agentMessage/delta", "params": {"itemId": "am-q1", "delta": "Tea or coffee?\n- Tea\n- Coffee"}})
            send({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "am-q1", "delivery": "async",
                "text": "Tea or coffee?\n- Tea\n- Coffee",
                "questions": [{"title": "Tea or coffee?", "options": ["Tea", "Coffee"]}]
            }}})
            send({"method": "item/started", "params": {"item": {"type": "sleep", "id": "slp-1", "durationMs": 30000}}})
            steer = json.loads(sys.stdin.readline())
            assert steer["method"] == "turn/steer"
            assert steer["params"]["expectedTurnId"] == tid
            picked = steer["params"]["input"][0]["text"]
            send({"id": steer["id"], "result": {"turnId": tid}})
            send({"method": "item/completed", "params": {"item": {"type": "sleep", "id": "slp-1", "durationMs": 30000}}})
            send({"method": "item/agentMessage/delta", "params": {"itemId": "am-ans", "delta": f"Brewing {picked}!"}})
            send({"method": "turn/completed", "params": {"turn": {"id": tid, "status": "completed"}}})
        elif "async-timeout" in text:
            # Sleep expires and turn/completed fires BEFORE turn/steer arrives; client must fall back to turn/start.
            send({"method": "item/started", "params": {"item": {
                "type": "agentMessage", "id": "am-q2", "delivery": "async", "text": "",
                "questions": [{"title": "Tea or coffee?", "options": ["Tea", "Coffee"]}]
            }}})
            send({"method": "item/completed", "params": {"item": {
                "type": "agentMessage", "id": "am-q2", "delivery": "async",
                "text": "Tea or coffee?", "questions": [{"title": "Tea or coffee?", "options": ["Tea", "Coffee"]}]
            }}})
            send({"method": "turn/completed", "params": {"turn": {"id": tid, "status": "completed"}}})
        elif text == "Coffee":
            # Continuation turn/start after failed turn/steer!
            send({"method": "item/agentMessage/delta", "params": {"itemId": "am-cont", "delta": "Continued with Coffee!"}})
            send({"method": "turn/completed", "params": {"turn": {"id": tid, "status": "completed"}}})
        elif "plan-and-mcp" in text:
            send({"method": "turn/plan/updated", "params": {
                "threadId": thread_id, "turnId": tid,
                "plan": [
                    {"step": "Check files", "status": "completed"},
                    {"step": "Run search", "status": "inProgress"},
                    {"step": "Summarize", "status": "pending"}
                ]
            }})
            send({"method": "item/started", "params": {"item": {
                "type": "mcpToolCall", "id": "mcp-1", "server": "docs", "tool": "search", "arguments": {"q": "rust"}
            }}})
            send({"method": "item/mcpToolCall/progress", "params": {"itemId": "mcp-1", "message": "Indexing 50%"}})
            send({"id": "el-1", "method": "mcpServer/elicitation/request", "params": {
                "elicitationId": "e-1", "mode": "form", "message": "Choose region",
                "requestedSchema": {"type": "object", "properties": {"region": {"type": "string", "title": "Region", "enum": ["us", "eu"]}}}
            }})
            reply = json.loads(sys.stdin.readline())
            assert reply["result"]["action"] == "accept"
            picked_region = reply["result"]["content"]["region"]
            send({"method": "item/completed", "params": {"item": {
                "type": "mcpToolCall", "id": "mcp-1", "server": "docs", "tool": "search", "status": "completed",
                "result": {"content": [{"type": "text", "text": f"region={picked_region}"}]}
            }}})
            send({"method": "item/agentMessage/delta", "params": {"itemId": "am-done", "delta": f"Done ({picked_region})"}})
            send({"method": "turn/completed", "params": {"turn": {"id": tid, "status": "completed"}}})
    elif method == "turn/steer":
        # Reached in the async-timeout scenario because turn-1 already completed.
        send({"id": rid, "error": {"code": -32000, "message": "No active turn to steer"}})
"#;

    #[test]
    fn handles_async_questions_steer_fallback_plans_and_mcp_elicitation() {
        let s = Scratch::new();
        let script = s.write_script(FAKE_CODEX_EXTENDED);
        let env = s.env(&script);
        let backend = CodexBackend::new(env.clone());
        let conv = s.0.join("conversation");

        // 1. Live async question answered via turn/steer (no duplicate prose, post-question sleep suppressed).
        let input_tea = PassInput {
            prompt: "async-steer".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Be brief.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|q| {
                assert_eq!(q.text, "Tea or coffee?");
                assert_eq!(q.questions[0].options.len(), 2);
                let mut content = Map::new();
                content.insert("q1".to_string(), json!("1"));
                ElicitationReply::Accept { content, summary: "Tea".into() }
            }),
        };
        let mut events = Vec::new();
        backend.turn(None, "async-steer", &input_tea, &mut |ev| events.push(ev)).unwrap();
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "ask_question")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, .. } if output == "Tea")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Brewing Tea!")));
        assert!(!events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta.contains("Tea or coffee?"))));
        assert!(!events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "sleep")));

        // 2. Async question when Codex's sleep timed out before turn/steer -> continuation turn/start.
        let input_coffee = PassInput {
            prompt: "async-timeout".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Be brief.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| {
                let mut content = Map::new();
                content.insert("q1".to_string(), json!("2"));
                ElicitationReply::Accept { content, summary: "Coffee".into() }
            }),
        };
        let mut cont_events = Vec::new();
        backend.turn(None, "async-timeout", &input_coffee, &mut |ev| cont_events.push(ev)).unwrap();
        assert!(cont_events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Continued with Coffee!")));

        // 3. turn/plan/updated -> update_steps checklist, item/mcpToolCall/progress -> ToolUpdate, mcpServer/elicitation/request -> ask_question.
        let input_mcp = PassInput {
            prompt: "plan-and-mcp".into(),
            lane: "main".into(),
            route: crate::turn::RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Be brief.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|q| {
                assert_eq!(q.questions[0].id, "region");
                let mut content = Map::new();
                content.insert("region".to_string(), json!("eu"));
                ElicitationReply::Accept { content, summary: "eu".into() }
            }),
        };
        let mut mcp_events = Vec::new();
        backend.turn(None, "plan-and-mcp", &input_mcp, &mut |ev| mcp_events.push(ev)).unwrap();
        assert!(mcp_events.iter().any(|e| matches!(
            e,
            PassEvent::ToolStart { name, args, .. }
            if name == "update_steps"
                && args["steps"][0]["status"] == "done"
                && args["steps"][1]["status"] == "in_progress"
                && args["steps"][2]["status"] == "pending"
        )));
        assert!(mcp_events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "docs:search")));
        assert!(mcp_events.iter().any(|e| matches!(e, PassEvent::ToolUpdate { output, .. } if output == "Indexing 50%")));
        assert!(mcp_events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "ask_question")));
        assert!(mcp_events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Done (eu)")));

        backend.shut_down();
    }

    #[test]
    fn normalizes_all_codex_thread_items() {
        assert!(normalize_codex_item(&json!({"type": "hookPrompt", "id": "h1"})).is_none());
        assert!(normalize_codex_item(&json!({"type": "functionCallOutput", "id": "f1"})).is_none());

        let (_, name, args) = normalize_codex_item(&json!({"type": "collabAgentToolCall", "id": "c1", "tool": "listAgents"})).unwrap();
        assert_eq!(name, "manage_subagents");
        assert_eq!(args["action"], "list");

        let (_, name, args) = normalize_codex_item(&json!({"type": "collabAgentToolCall", "id": "c2", "tool": "wait"})).unwrap();
        assert_eq!(name, "manage_subagents");
        assert_eq!(args["action"], "wait");

        let (_, name, args) = normalize_codex_item(&json!({"type": "collabAgentToolCall", "id": "c3", "tool": "closeAgent"})).unwrap();
        assert_eq!(name, "manage_subagents");
        assert_eq!(args["action"], "kill");

        let (_, name, args) = normalize_codex_item(&json!({
            "type": "collabAgentToolCall", "id": "c4", "tool": "sendInput", "receiverThreadIds": ["worker-2"], "prompt": "check logs"
        }))
        .unwrap();
        assert_eq!(name, "send_message");
        assert_eq!(args["recipient"], "worker-2");

        let (_, name, args) = normalize_codex_item(&json!({
            "type": "subAgentActivity", "id": "sa1", "agentPath": "reviewer", "kind": "reading"
        }))
        .unwrap();
        assert_eq!(name, "invoke_subagent");
        assert_eq!(args["description"], "reviewer: reading");

        let (_, name, args) = normalize_codex_item(&json!({
            "type": "imageGeneration", "id": "ig1", "revisedPrompt": "sunset pier"
        }))
        .unwrap();
        assert_eq!(name, "image_generation");
        assert_eq!(args["prompt"], "sunset pier");

        let (_, name, args) = normalize_codex_item(&json!({"type": "sleep", "id": "s1", "durationMs": 5000})).unwrap();
        assert_eq!(name, "sleep");
        assert_eq!(args["duration_ms"], 5000);

        let (_, name, args) = normalize_codex_item(&json!({"type": "enteredReviewMode", "id": "r1", "review": "PR #9"})).unwrap();
        assert_eq!(name, "review_mode");
        assert_eq!(args["exited"], false);

        let (_, name, args) = normalize_codex_item(&json!({"type": "exitedReviewMode", "id": "r2", "review": "PR #9"})).unwrap();
        assert_eq!(name, "review_mode");
        assert_eq!(args["exited"], true);
    }

    #[test]
    fn streams_multi_output_compaction_process_exit_reroute_and_post_turn_idle_wakeups() {
        use crate::conversation_log::AssistantPart;

        let s = Scratch::new();
        let approval_log = s.0.join("approval.json");
        let fake = s.write_script(&format!(
            r#"#!/usr/bin/env python3
import json, sys, threading, time

approval_log = {approval_log:?}
lock = threading.Lock()
def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def idle_wakeup():
    time.sleep(0.05)
    send({{"method": "process/exited", "params": {{"processHandle": "dev-server", "exitCode": 1, "stderr": "port 3000 in use"}}}})
    send({{"id": "appr-idle", "method": "item/commandExecution/requestApproval", "params": {{"command": "lsof -i :3000"}}}})
    send({{"method": "item/agentMessage/delta", "params": {{"itemId": "idle-msg", "delta": "Dev server stopped on port 3000."}}}})
    send({{"method": "item/completed", "params": {{"item": {{"id": "idle-msg", "type": "agentMessage", "text": "Dev server stopped on port 3000."}}}}}})
    send({{"method": "turn/completed", "params": {{"turn": {{"id": "turn-idle", "status": "completed"}}}}}})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    if method is None and rid == "appr-idle":
        with open(approval_log, "w") as f:
            json.dump(msg.get("result"), f)
    elif method == "initialize":
        send({{"id": rid, "result": {{"userAgent": "codex-test/1.0"}}}})
    elif method == "model/list":
        send({{"id": rid, "result": {{"data": [{{"id": "gpt-6.4", "displayName": "GPT-6.4", "isDefault": True}}]}}}})
    elif method in ("thread/start", "thread/resume"):
        send({{"id": rid, "result": {{"thread": {{"id": "thr-bg"}}}}}})
    elif method == "turn/start":
        send({{"id": rid, "result": {{"turn": {{"id": "turn-main"}}}}}})
        send({{"method": "turn/started", "params": {{"turn": {{"id": "turn-main"}}}}}})
        send({{"method": "item/agentMessage/delta", "params": {{"itemId": "m1", "delta": "Checking build."}}}})
        send({{"method": "item/completed", "params": {{"item": {{"id": "m1", "type": "agentMessage", "text": "Checking build."}}}}}})
        send({{"method": "item/completed", "params": {{"item": {{"id": "c1", "type": "contextCompaction"}}}}}})
        send({{"method": "thread/compacted", "params": {{"threadId": "thr-bg", "turnId": "turn-main"}}}})
        send({{"method": "process/exited", "params": {{"processHandle": "build", "exitCode": 2, "stderr": "compile error"}}}})
        send({{"method": "model/rerouted", "params": {{"fromModel": "gpt-6.4", "toModel": "gpt-6.4-mini", "reason": "capacity"}}}})
        # Stray completion from a different turn id must not end `turn-main`.
        send({{"method": "turn/completed", "params": {{"turn": {{"id": "turn-other", "status": "completed"}}}}}})
        send({{"method": "item/agentMessage/delta", "params": {{"itemId": "m2", "delta": "Build failed with exit 2."}}}})
        send({{"method": "item/completed", "params": {{"item": {{"id": "m2", "type": "agentMessage", "text": "Build failed with exit 2."}}}}}})
        send({{"method": "turn/completed", "params": {{"turn": {{"id": "turn-main", "status": "completed"}}}}}})
        threading.Thread(target=idle_wakeup, daemon=True).start()
"#,
            approval_log = approval_log.display().to_string()
        ));

        let env = s.env(&fake);
        let backend = CodexBackend::new(env.clone());
        let idle_got = Arc::new(Mutex::new(Vec::<(String, Vec<AssistantPart>)>::new()));
        let idle_sink = idle_got.clone();
        backend.set_idle_sink(Arc::new(move |lane, parts| {
            idle_sink.lock().unwrap().push((lane.to_string(), parts));
        }));

        let conv = s.0.join("conversation");
        let input = PassInput {
            prompt: "Check build".into(),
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
        backend.turn(None, "Check build", &input, &mut |ev| events.push(ev)).unwrap();

        // Both outputs preserved (stray `turn-other` completion ignored), plus StepEnd and deduped notices.
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { block, delta } if block == "x-m1" && delta == "Checking build.")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { block, delta } if block == "x-m2" && delta == "Build failed with exit 2.")));
        assert!(events.iter().filter(|e| matches!(e, PassEvent::StepEnd)).count() >= 2);
        assert_eq!(
            events.iter().filter(|e| matches!(e, PassEvent::Notice { text, .. } if text == "Context compacted")).count(),
            1,
            "contextCompaction item + legacy thread/compacted should dedupe to one notice"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            PassEvent::Notice { text, detail, failed: true }
                if text == "Background process build failed (exit 2)" && detail.as_deref() == Some("compile error")
        )));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Notice { text, detail, failed: false } if text == "Switched to gpt-6.4-mini" && detail.as_deref() == Some("capacity"))));

        // Wait for the post-`turn/completed` idle wakeup to flush AND auto-accept the approval request.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !idle_got.lock().unwrap().is_empty() && approval_log.is_file() {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for Codex idle wakeup");
            std::thread::sleep(Duration::from_millis(20));
        }
        let received = idle_got.lock().unwrap();
        assert_eq!(received[0].0, "main");
        assert!(
            received[0]
                .1
                .iter()
                .any(|p| matches!(p, AssistantPart::Notice { text, failed: true, .. } if text.contains("dev-server failed (exit 1)")))
        );
        assert!(received[0].1.iter().any(|p| matches!(p, AssistantPart::Text { text } if text == "Dev server stopped on port 3000.")));
        let appr: Value = serde_json::from_str(&std::fs::read_to_string(&approval_log).unwrap()).unwrap();
        assert_eq!(appr["decision"], "accept");
        backend.shut_down();
    }

    #[test]
    fn append_bounded_tool_output_marks_omission_and_shares_max_log_text() {
        let mut map = HashMap::new();
        let big = "a".repeat(crate::conversation_log::MAX_LOG_TEXT + 5_000);
        let first = append_bounded_tool_output(&mut map, "t1", &big).to_string();
        assert!(first.starts_with("[...earlier output omitted...]\n"));
        assert_eq!(crate::text::len(&first), crate::conversation_log::MAX_LOG_TEXT);
        let second = append_bounded_tool_output(&mut map, "t1", "TAIL_END");
        assert!(second.starts_with("[...earlier output omitted...]\n"));
        assert!(second.ends_with("TAIL_END"));
        assert_eq!(second.matches("[...earlier output omitted...]\n").count(), 1);
        assert_eq!(crate::text::len(second), crate::conversation_log::MAX_LOG_TEXT);
    }
}
