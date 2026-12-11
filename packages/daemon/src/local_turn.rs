//! Pure-Rust local conversational agent (CONTRACTS.md "What answers"):
//! streams OpenAI-compatible `/chat/completions` over `http::send` (`libcurl`
//! TLS for paired tailnet models + plain TCP for loopback `omarchy-local-ai`
//! and standalone `llama.cpp` servers) with five native tools (`bash`,
//! `read_file`, `edit_file`, `write_file`, `ask_question`) and sliding-window
//! history replay.
use crate::abort::Abort;
use crate::decision_client::{LlamaModel, ParsedUrl, discover_llama_chat_models, llama_api_key, llama_root};
use crate::env::Env;
use crate::http::{Address, ClientRequest, EventReader, send};
use crate::omarchy_engine::{Engine, EngineModel, Hold};
use crate::process::{ProcessOptions, run_process};
use crate::turn::{
    Answering, ElicitationReply, NO_FIT, OwnerQuestion, PassEvent, PassInput, Usage, characters, newest, openai_user_message, printed,
};
use crate::xdg::expand_home;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const LLAMA_PROBE_TTL: Duration = Duration::from_secs(5);
const DEFAULT_CONTEXT_WINDOW: u64 = 32_768;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_BODY: u64 = 64 * 1024;
const MAX_RETRIES: usize = 2;
const LATEST_CHARS: usize = 4_000;
const OUTPUT_UPDATE: Duration = Duration::from_millis(100);
const BASH_MAX_LINES: usize = 2_000;
const BASH_MAX_BYTES: usize = 50 * 1024;
const READ_DEFAULT_LINES: usize = 400;
const READ_MAX_LINES: usize = 2_000;
const READ_MAX_BYTES: usize = 50 * 1024;
const READ_FILE_CAP_BYTES: u64 = 4 * 1024 * 1024;

/// Which local model source a turn targets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalChoice<'a> {
    /// Automatic local resolution: `omarchy-local-ai` first, then standalone `llama.cpp` chat model.
    Auto,
    /// Explicit Omarchy recipe (`local/<recipe>`, including paired `<host>/<recipe>`).
    Omarchy(&'a str),
    /// Explicit standalone `llama.cpp` chat model (`llama.cpp/<id>`).
    Llama(&'a str),
}

/// One local model surfaced by `ghost model list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedLocalModel {
    pub id: String,
    pub name: String,
    pub context: Option<u64>,
}

/// Resolved OpenAI-compatible local endpoint ready for `/chat/completions`.
#[derive(Clone, Debug)]
pub struct LocalEndpoint {
    pub url: String,
    pub api_key: Option<String>,
    pub model_id: String,
    pub name: String,
    pub context: u64,
}

/// Pure-Rust local conversational backend over Omarchy's engine + standalone `llama.cpp`.
pub struct LocalBackend {
    engine: Engine,
    env: Env,
    owner_home: PathBuf,
    llama_cache: Mutex<(Option<Instant>, Vec<LlamaModel>)>,
}

impl LocalBackend {
    pub fn new(env: Env, owner_home: PathBuf) -> Self {
        let engine = Engine::new(&owner_home, env.clone());
        Self { engine, env, owner_home, llama_cache: Mutex::new((None, Vec::new())) }
    }

    #[cfg(test)]
    pub fn with_engine(mut self, engine: Engine) -> Self {
        self.engine = engine;
        self
    }

    fn cached_llama_chat(&self) -> Vec<LlamaModel> {
        let mut guard = self.llama_cache.lock().unwrap();
        if let Some(at) = guard.0
            && at.elapsed() < LLAMA_PROBE_TTL
        {
            return guard.1.clone();
        }
        let found = discover_llama_chat_models(&self.env);
        *guard = (Some(Instant::now()), found.clone());
        found
    }

    fn fresh_llama_chat(&self) -> Vec<LlamaModel> {
        let found = discover_llama_chat_models(&self.env);
        let mut guard = self.llama_cache.lock().unwrap();
        *guard = (Some(Instant::now()), found.clone());
        found
    }

    /// List all local models available on this machine (Omarchy local/paired models + standalone `llama.cpp` chat models).
    pub fn list_models(&self) -> Vec<ListedLocalModel> {
        let mut out: Vec<ListedLocalModel> = self
            .engine
            .models()
            .into_iter()
            .map(|m| ListedLocalModel { id: format!("local/{}", m.recipe), name: m.name, context: Some(m.context) })
            .collect();
        for m in self.fresh_llama_chat() {
            out.push(ListedLocalModel { id: format!("llama.cpp/{}", m.id), name: m.name, context: m.context });
        }
        out
    }

    /// Whether a local model can answer `choice` right now, and how clients should display it.
    pub fn answering(&self, choice: LocalChoice<'_>, chosen: Option<String>) -> Option<Answering> {
        match choice {
            LocalChoice::Auto => {
                if let Some(model) = self.engine.model() {
                    return Some(Answering { cloud: false, name: Some(model.name), context: Some(model.context), tier: None, chosen });
                }
                let llama = self.cached_llama_chat();
                let first = llama.first()?;
                Some(Answering { cloud: false, name: Some(first.name.clone()), context: first.context, tier: None, chosen })
            }
            LocalChoice::Omarchy(recipe) => {
                let model = self.engine.model_by_recipe(recipe)?;
                Some(Answering { cloud: false, name: Some(model.name), context: Some(model.context), tier: None, chosen })
            }
            LocalChoice::Llama(model_id) => {
                let llama = self.cached_llama_chat();
                let matched = llama.iter().find(|m| m.id == model_id)?;
                Some(Answering { cloud: false, name: Some(matched.name.clone()), context: matched.context, tier: None, chosen })
            }
        }
    }

    /// Resolve and acquire the endpoint (starting & holding an Omarchy local model if needed).
    fn acquire(&self, choice: LocalChoice<'_>, on_loading: &dyn Fn(), abort: &Abort) -> Result<(LocalEndpoint, Hold), String> {
        let acquire_engine = |model: EngineModel| -> Result<(LocalEndpoint, Hold), String> {
            let (ep, hold) = self.engine.acquire(&model, Some(on_loading), abort)?;
            let api_key = (!ep.api_key.is_empty() && ep.api_key != "none").then_some(ep.api_key);
            Ok((LocalEndpoint { url: ep.url, api_key, model_id: ep.model_id, name: ep.name, context: ep.context }, hold))
        };
        let llama_endpoint = |m: &LlamaModel| LocalEndpoint {
            url: format!("{}/v1", m.root.trim_end_matches('/')),
            api_key: llama_api_key(&self.env),
            model_id: m.id.clone(),
            name: m.name.clone(),
            context: m.context.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        };

        match choice {
            LocalChoice::Auto => {
                if let Some(model) = self.engine.model() {
                    return acquire_engine(model);
                }
                let llama = self.fresh_llama_chat();
                if let Some(first) = llama.first() {
                    return Ok((llama_endpoint(first), Hold::none()));
                }
                Err("No local model is ready: set one up with `omarchy models use best text`, start a local `llama.cpp` server, or switch with `ghost model default` / `ghost model agy`.".to_string())
            }
            LocalChoice::Omarchy(recipe) => {
                let Some(model) = self.engine.model_by_recipe(recipe) else {
                    return Err(format!("Omarchy local model \"{recipe}\" is not configured (`ghost model list` shows available models)."));
                };
                acquire_engine(model)
            }
            LocalChoice::Llama(model_id) => {
                let llama = self.fresh_llama_chat();
                if let Some(matched) = llama.iter().find(|m| m.id == model_id) {
                    return Ok((llama_endpoint(matched), Hold::none()));
                }
                let root = llama_root(&self.env);
                Err(format!("Local llama.cpp chat model \"{model_id}\" was not found at {root} (`ghost model list` shows available models)."))
            }
        }
    }

    /// Run one full conversational pass on the resolved local model with Ghost's five tools.
    pub fn turn(&self, choice: LocalChoice<'_>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let on_loading = std::cell::RefCell::new(on_event);
        let tell_loading = || {
            (on_loading.borrow_mut())(PassEvent::Thinking { block: "load".to_string(), delta: "Loading the local model…".to_string() });
        };
        let (endpoint, _hold) = self.acquire(choice, &tell_loading, &input.abort)?;
        let on_event = on_loading.into_inner();
        run_local_loop(&endpoint, &self.owner_home, input, on_event)
    }
}

/// The five tools declared to local models: `bash`, `read_file`, `edit_file`, `write_file`, `ask_question`.
pub(crate) fn local_tools() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "bash",
                "description": "Run a shell command in bash. Use for CLIs, git, search (rg/fd), and scripts.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute." },
                        "description": { "type": "string", "description": "Short plain-English summary shown to the owner." }
                    },
                    "required": ["command", "description"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a UTF-8 text file with 1-based line numbers (bounded slice).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path (absolute, ~/..., or relative)." },
                        "start_line": { "type": "integer", "description": "1-based first line to read (default 1)." },
                        "end_line": { "type": "integer", "description": "1-based last line to read (inclusive)." }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Replace one exact unique snippet in an existing text file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to modify." },
                        "old_text": { "type": "string", "description": "Exact existing text to replace (must match uniquely)." },
                        "new_text": { "type": "string", "description": "Replacement text." }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Create, overwrite, or append to a text file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to write." },
                        "content": { "type": "string", "description": "Text content to write." },
                        "append": { "type": "boolean", "description": "Append instead of overwriting (default false)." }
                    },
                    "required": ["path", "content"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "ask_question",
                "description": "Ask the owner a question with selectable options (and free-form Other) and wait for their reply.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "question": { "type": "string", "description": "The question to ask." },
                                    "options": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "description": "Unnumbered choices; put the recommended choice first prefixed with '(Recommended) '."
                                    },
                                    "is_multi_select": { "type": "boolean", "description": "Allow choosing multiple options." }
                                },
                                "required": ["question", "options"]
                            }
                        }
                    },
                    "required": ["questions"]
                }
            }
        }
    ])
}

/// Compute a conservative character budget for conversation history given the model's context window.
fn history_char_budget(context_tokens: u64, persona: &str) -> usize {
    let ctx = if context_tokens == 0 { DEFAULT_CONTEXT_WINDOW } else { context_tokens } as usize;
    let system_tokens = persona.len().div_ceil(3) + 900; // persona + 5 tool schemas
    let reply_reserve = (ctx / 5).clamp(1_024, 8_192);
    let available_tokens = ctx.saturating_sub(system_tokens + reply_reserve).max(1_024);
    available_tokens.saturating_mul(3)
}

/// Core multi-round local tool loop: replays history within a sliding window, streams each round,
/// executes any requested tool calls, and loops until the model finishes or the turn is aborted.
pub(crate) fn run_local_loop(
    endpoint: &LocalEndpoint,
    owner_home: &Path,
    input: &PassInput,
    on_event: &mut dyn FnMut(PassEvent),
) -> Result<(), String> {
    let mut budget = history_char_budget(endpoint.context, &input.persona);
    let mut messages = input.history.clone();
    messages.push(openai_user_message(&input.cwd, &input.prompt));
    messages = newest(messages, budget);

    let tools = local_tools();
    let mut include_stream_options = true;
    let mut round = 0usize;

    loop {
        if input.abort.is_aborted() {
            return Ok(());
        }
        round += 1;
        if characters(&messages) > budget {
            messages = newest(messages, budget);
        }

        let mut overflow_retries = 0usize;
        let reply = loop {
            match stream_round_with_retry(endpoint, &input.persona, &messages, &tools, include_stream_options, round, &input.abort, on_event) {
                Ok(reply) => break reply,
                Err(StreamError::UnsupportedStreamOptions) if include_stream_options => {
                    include_stream_options = false;
                }
                Err(StreamError::ContextOverflow(detail)) => {
                    if overflow_retries < 2 && messages.len() > 1 {
                        overflow_retries += 1;
                        let current = characters(&messages);
                        budget = (budget.min(current) * 3) / 5;
                        let mut trimmed = newest(messages.clone(), budget.max(1));
                        // If one huge message prevented shrinking by char budget alone, drop the oldest turn directly.
                        if trimmed.len() == messages.len()
                            && let Some(next_user) = messages.iter().skip(1).position(|m| m["role"] == "user")
                        {
                            trimmed = messages[next_user + 1..].to_vec();
                        }
                        if trimmed.len() < messages.len() {
                            messages = trimmed;
                            continue;
                        }
                    }
                    return Err(format!("{NO_FIT} ({detail})."));
                }
                Err(StreamError::UnsupportedStreamOptions) => {
                    return Err("Local model server rejected request options.".to_string());
                }
                Err(StreamError::Aborted) => return Ok(()),
                Err(StreamError::Other(msg)) => return Err(msg),
            }
        };

        if input.abort.is_aborted() {
            return Ok(());
        }
        if reply.tool_calls.is_empty() {
            return Ok(());
        }

        // Record assistant message without reasoning so intra-pass prefix matches replayed history for KV cache hits.
        let wire_calls: Vec<Value> = reply
            .tool_calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "type": "function",
                    "function": { "name": c.name, "arguments": c.raw_arguments },
                })
            })
            .collect();
        let content_val = if reply.text.is_empty() { Value::Null } else { Value::String(reply.text) };
        messages.push(json!({ "role": "assistant", "content": content_val, "tool_calls": wire_calls }));

        for call in reply.tool_calls {
            if input.abort.is_aborted() {
                return Ok(());
            }
            let (args, parse_err) = parse_tool_arguments(&call.raw_arguments);
            on_event(PassEvent::ToolStart { id: call.id.clone(), name: call.name.clone(), args: args.clone() });
            let (is_error, display_output, model_output) = if let Some(err) = parse_err {
                (true, err.clone(), err)
            } else {
                execute_local_tool(&call.id, &call.name, &args, owner_home, input, on_event)
            };
            on_event(PassEvent::ToolEnd { id: call.id.clone(), is_error, output: display_output });
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": model_output,
            }));
        }
    }
}

fn parse_tool_arguments(raw: &str) -> (Value, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (json!({}), None);
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => (Value::Object(map), None),
        Ok(_) => (json!({}), Some("Tool arguments must be a JSON object.".to_string())),
        Err(err) => (json!({}), Some(format!("Invalid tool arguments JSON: {err}"))),
    }
}

// ── Streaming OpenAI `/chat/completions` client ──────────────────────────

#[derive(Debug)]
struct PendingToolCall {
    id: String,
    name: String,
    raw_arguments: String,
}

#[derive(Debug)]
struct RoundReply {
    text: String,
    tool_calls: Vec<PendingToolCall>,
}

enum StreamError {
    Aborted,
    ContextOverflow(String),
    UnsupportedStreamOptions,
    Other(String),
}

fn looks_like_context_overflow(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    (lower.contains("context") || lower.contains("n_ctx") || lower.contains("prompt"))
        && ["exceed", "too long", "too large", "n_ctx", "overflow", "maximum context", "token limit"].iter().any(|s| lower.contains(s))
}

fn extract_http_error(body: &str, status: u16) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(msg) = parsed
            .get("error")
            .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
            .or_else(|| parsed.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return msg.to_string();
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("Local model server returned HTTP {status}.")
    } else if trimmed.len() > 240 {
        format!("HTTP {status}: {}…", crate::text::prefix(trimmed, 240))
    } else {
        format!("HTTP {status}: {trimmed}")
    }
}

fn sleep_abortable(duration: Duration, abort: &Abort) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if abort.is_aborted() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())));
    }
    !abort.is_aborted()
}

#[allow(clippy::too_many_arguments)]
fn stream_round_with_retry(
    endpoint: &LocalEndpoint,
    persona: &str,
    messages: &[Value],
    tools: &Value,
    include_stream_options: bool,
    round: usize,
    abort: &Abort,
    on_event: &mut dyn FnMut(PassEvent),
) -> Result<RoundReply, StreamError> {
    let mut attempt = 0usize;
    loop {
        match stream_round_once(endpoint, persona, messages, tools, include_stream_options, round, abort, on_event) {
            Ok(reply) => return Ok(reply),
            Err(StreamOutcome::Fatal(err)) => return Err(err),
            Err(StreamOutcome::Retryable(why)) if attempt < MAX_RETRIES && !abort.is_aborted() => {
                attempt += 1;
                let notice = format!("Retrying, {} of {}: {}", attempt, MAX_RETRIES, crate::text::prefix(&why, 120));
                on_event(PassEvent::Thinking { block: "load".to_string(), delta: notice });
                let delay = Duration::from_millis(500 * attempt as u64);
                if !sleep_abortable(delay, abort) {
                    return Err(StreamError::Aborted);
                }
            }
            Err(StreamOutcome::Retryable(why)) => return Err(StreamError::Other(why)),
        }
    }
}

enum StreamOutcome {
    Fatal(StreamError),
    Retryable(String),
}

#[allow(clippy::too_many_arguments)]
fn stream_round_once(
    endpoint: &LocalEndpoint,
    persona: &str,
    messages: &[Value],
    tools: &Value,
    include_stream_options: bool,
    round: usize,
    abort: &Abort,
    on_event: &mut dyn FnMut(PassEvent),
) -> Result<RoundReply, StreamOutcome> {
    if abort.is_aborted() {
        return Err(StreamOutcome::Fatal(StreamError::Aborted));
    }
    let parsed = ParsedUrl::parse(&endpoint.url).map_err(|e| StreamOutcome::Fatal(StreamError::Other(e)))?;
    let target = if parsed.base_path.ends_with("/chat/completions") { parsed.target("") } else { parsed.target("/chat/completions") };

    let mut wire_messages = Vec::with_capacity(messages.len() + 1);
    if !persona.trim().is_empty() {
        wire_messages.push(json!({ "role": "system", "content": persona }));
    }
    wire_messages.extend(messages.iter().cloned());

    let mut payload = json!({
        "model": endpoint.model_id,
        "messages": wire_messages,
        "tools": tools,
        "stream": true,
    });
    if include_stream_options {
        payload["stream_options"] = json!({ "include_usage": true });
    }
    let body = serde_json::to_vec(&payload).map_err(|e| StreamOutcome::Fatal(StreamError::Other(format!("Failed to encode request: {e}"))))?;

    let auth = endpoint.api_key.as_deref().map(|k| format!("Bearer {k}"));
    let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json"), ("accept", "text/event-stream")];
    if let Some(auth_val) = auth.as_deref() {
        headers.push(("authorization", auth_val));
    }

    let mut response = match send(ClientRequest {
        address: Address::Named { host: &parsed.host, port: parsed.port, tls: parsed.tls },
        method: "POST",
        target: &target,
        headers: &headers,
        body: Some(&body),
        timeout: Some(CONNECT_TIMEOUT),
        abort: Some(abort),
    }) {
        Ok(resp) => resp,
        Err(err) => {
            if abort.is_aborted() {
                return Err(StreamOutcome::Fatal(StreamError::Aborted));
            }
            return Err(StreamOutcome::Retryable(format!("Could not reach {} ({}): {err}", endpoint.name, endpoint.url)));
        }
    };

    if !(200..300).contains(&response.status) {
        let status = response.status;
        let text = response.text(MAX_ERROR_BODY).unwrap_or_default();
        let detail = extract_http_error(&text, status);
        if status == 400 && detail.to_ascii_lowercase().contains("stream_options") {
            return Err(StreamOutcome::Fatal(StreamError::UnsupportedStreamOptions));
        }
        if matches!(status, 400 | 413) && looks_like_context_overflow(&detail) {
            return Err(StreamOutcome::Fatal(StreamError::ContextOverflow(detail)));
        }
        if matches!(status, 429 | 500 | 502 | 503 | 504) {
            return Err(StreamOutcome::Retryable(detail));
        }
        return Err(StreamOutcome::Fatal(StreamError::Other(detail)));
    }

    // Long prompt prefill / generation on local hardware can pause between tokens: disable read timeout once headers arrive.
    let _ = response.set_read_timeout(None);

    let text_block = format!("a-{round}");
    let think_block = format!("t-{round}");
    let mut full_text = String::new();
    let mut splitter = ThinkSplitter::new();
    let mut calls: BTreeMap<usize, PendingToolCall> = BTreeMap::new();
    let mut usage_reported: Option<Usage> = None;
    let mut saw_any_output = false;

    let mut reader = EventReader::new(response.body);
    loop {
        let frame = match reader.next_event() {
            Ok(Some(data)) => data,
            Ok(None) => break,
            Err(err) => {
                if abort.is_aborted() {
                    return Err(StreamOutcome::Fatal(StreamError::Aborted));
                }
                if !saw_any_output {
                    return Err(StreamOutcome::Retryable(format!("Stream interrupted: {err}")));
                }
                return Err(StreamOutcome::Fatal(StreamError::Other(format!("Local model stream failed: {err}"))));
            }
        };
        let trimmed = frame.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(trimmed) else { continue };
        if chunk.get("error").is_some_and(|v| !v.is_null()) {
            let detail = extract_http_error(&chunk.to_string(), 500);
            if looks_like_context_overflow(&detail) {
                return Err(StreamOutcome::Fatal(StreamError::ContextOverflow(detail)));
            }
            return Err(StreamOutcome::Fatal(StreamError::Other(detail)));
        }
        if let Some(u) = parse_openai_usage(&chunk["usage"]) {
            usage_reported = Some(u);
        }
        let Some(choice) = chunk["choices"].as_array().and_then(|arr| arr.first()) else {
            continue;
        };
        let delta = if choice.get("delta").is_some_and(Value::is_object) { &choice["delta"] } else { &choice["message"] };

        // Structured reasoning field (llama.cpp `--reasoning-format` / OpenAI-compatible reasoning models).
        if let Some(thought) = delta.get("reasoning_content").or_else(|| delta.get("reasoning")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            saw_any_output = true;
            on_event(PassEvent::Thinking { block: think_block.clone(), delta: thought.to_string() });
        }

        // Text content (also splitting inline `<think>...</think>` if emitted raw inside `content`).
        if let Some(piece) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            saw_any_output = true;
            for (is_think, segment) in splitter.push(piece) {
                if is_think {
                    on_event(PassEvent::Thinking { block: think_block.clone(), delta: segment });
                } else {
                    full_text.push_str(&segment);
                    on_event(PassEvent::Text { block: text_block.clone(), delta: segment });
                }
            }
        }

        // Incremental tool calls.
        if let Some(list) = delta.get("tool_calls").and_then(Value::as_array) {
            for (fallback_idx, entry) in list.iter().enumerate() {
                saw_any_output = true;
                let idx = entry.get("index").and_then(Value::as_u64).map_or(fallback_idx, |n| n as usize);
                let slot = calls.entry(idx).or_insert_with(|| PendingToolCall {
                    id: format!("call-{round}-{}", idx + 1),
                    name: String::new(),
                    raw_arguments: String::new(),
                });
                if let Some(id) = entry.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    slot.id = id.to_string();
                }
                if let Some(name) = entry["function"].get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    slot.name.push_str(name);
                }
                if let Some(args) = entry["function"].get("arguments").and_then(Value::as_str) {
                    slot.raw_arguments.push_str(args);
                }
            }
        }
    }

    for (is_think, segment) in splitter.finish() {
        if is_think {
            on_event(PassEvent::Thinking { block: think_block.clone(), delta: segment });
        } else {
            full_text.push_str(&segment);
            on_event(PassEvent::Text { block: text_block.clone(), delta: segment });
        }
    }

    if let Some(usage) = usage_reported {
        on_event(PassEvent::Usage(usage));
    }

    let tool_calls: Vec<PendingToolCall> = calls.into_values().filter(|c| !c.name.is_empty()).collect();
    Ok(RoundReply { text: full_text, tool_calls })
}

fn parse_openai_usage(value: &Value) -> Option<Usage> {
    let obj = value.as_object()?;
    let prompt = obj.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = obj.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")).and_then(Value::as_u64).unwrap_or(0);
    let output = obj.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
    let input = prompt.saturating_sub(cache_read);
    if input == 0 && cache_read == 0 && output == 0 {
        return None;
    }
    Some(Usage { input, cache_read, cache_write: 0, output, cost: 0.0 })
}

/// Streaming splitter for models that emit raw `<think>…</think>` tags inside `delta.content`.
struct ThinkSplitter {
    in_think: bool,
    trim_after_close: bool,
    pending: String,
}

impl ThinkSplitter {
    const OPEN: &'static str = "<think>";
    const CLOSE: &'static str = "</think>";

    fn new() -> Self {
        Self { in_think: false, trim_after_close: false, pending: String::new() }
    }

    fn push(&mut self, delta: &str) -> Vec<(bool, String)> {
        self.pending.push_str(delta);
        self.drain(false)
    }

    fn finish(&mut self) -> Vec<(bool, String)> {
        self.drain(true)
    }

    fn drain(&mut self, eof: bool) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        loop {
            if !self.in_think && self.trim_after_close {
                let trimmed = self.pending.trim_start_matches(['\n', '\r']);
                if trimmed.is_empty() {
                    self.pending.clear();
                    break;
                }
                let cut = self.pending.len() - trimmed.len();
                if cut > 0 {
                    self.pending.drain(..cut);
                }
                self.trim_after_close = false;
            }
            let tag = if self.in_think { Self::CLOSE } else { Self::OPEN };
            if let Some(at) = self.pending.find(tag) {
                if at > 0 {
                    out.push((self.in_think, self.pending[..at].to_string()));
                }
                self.pending.drain(..at + tag.len());
                let was_think = self.in_think;
                self.in_think = !self.in_think;
                if was_think {
                    self.trim_after_close = true;
                }
                continue;
            }
            if eof {
                if !self.pending.is_empty() {
                    out.push((self.in_think, std::mem::take(&mut self.pending)));
                }
                break;
            }
            let keep = partial_tag_suffix(&self.pending, tag);
            let emit_len = self.pending.len() - keep;
            if emit_len > 0 {
                out.push((self.in_think, self.pending[..emit_len].to_string()));
                self.pending.drain(..emit_len);
            }
            break;
        }
        out
    }
}

/// Length of the longest suffix of `text` that is a proper prefix of `tag`.
fn partial_tag_suffix(text: &str, tag: &str) -> usize {
    let max = text.len().min(tag.len().saturating_sub(1));
    for len in (1..=max).rev() {
        let start = text.len() - len;
        if text.is_char_boundary(start) && tag.starts_with(&text[start..]) {
            return len;
        }
    }
    0
}

// ── Native Rust five-tool execution ──────────────────────────────────────

/// Execute one local tool call; returns `(is_error, display_output, model_output)`.
fn execute_local_tool(
    call_id: &str,
    name: &str,
    args: &Value,
    owner_home: &Path,
    input: &PassInput,
    on_event: &mut dyn FnMut(PassEvent),
) -> (bool, String, String) {
    match name {
        "bash" => run_bash_tool(call_id, args, input, on_event),
        "read_file" => run_read_file(args, &input.cwd, owner_home),
        "edit_file" => run_edit_file(args, &input.cwd, owner_home),
        "write_file" => run_write_file(args, &input.cwd, owner_home),
        "ask_question" => run_ask_question(call_id, args, input),
        other => {
            let msg = format!("Unknown tool \"{other}\". Available tools: bash, read_file, edit_file, write_file, ask_question.");
            (true, msg.clone(), msg)
        }
    }
}

fn resolve_tool_path(raw: &str, cwd: &Path, owner_home: &Path) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("\"path\" must not be empty.".to_string());
    }
    let expanded = expand_home(trimmed, owner_home);
    if expanded.is_absolute() { Ok(expanded) } else { Ok(cwd.join(expanded)) }
}

fn bound_bash_output(output: &str) -> String {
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

fn run_bash_tool(call_id: &str, args: &Value, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> (bool, String, String) {
    let Some(command) = args.get("command").or_else(|| args.get("CommandLine")).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        let msg = "Missing required string \"command\".".to_string();
        return (true, msg.clone(), msg);
    };
    let mut combined = String::new();
    let mut last_update = Instant::now() - OUTPUT_UPDATE;
    let exit = run_process(
        ProcessOptions {
            argv: &["/bin/bash", "-c", command],
            cwd: &input.cwd,
            env: &input.env,
            abort: &input.abort,
            timeout: None,
            stdin: None,
            merge_stderr: true,
            tick: false,
        },
        |chunk| {
            combined.push_str(chunk);
            if last_update.elapsed() >= OUTPUT_UPDATE {
                last_update = Instant::now();
                let preview = if crate::text::len(&combined) > LATEST_CHARS {
                    crate::text::suffix(&combined, LATEST_CHARS).to_string()
                } else {
                    combined.clone()
                };
                on_event(PassEvent::ToolUpdate { id: call_id.to_string(), output: preview });
            }
        },
    );
    if let Some(err) = exit.spawn_error {
        let msg = format!("Could not start bash: {err}");
        return (true, msg.clone(), printed(&msg));
    }
    let bounded = bound_bash_output(&combined);
    let is_error = exit.code != Some(0);
    let mut display = bounded;
    if is_error && !input.abort.is_aborted() {
        let suffix = match (exit.code, exit.signal) {
            (Some(code), _) => format!("[exit code {code}]"),
            (None, Some(sig)) => format!("[killed by signal {sig}]"),
            (None, None) => "[failed]".to_string(),
        };
        if !display.is_empty() && !display.ends_with('\n') {
            display.push('\n');
        }
        display.push_str(&suffix);
    }
    let model_out = printed(&display);
    (is_error, display, model_out)
}

fn run_read_file(args: &Value, cwd: &Path, owner_home: &Path) -> (bool, String, String) {
    let raw_path = args.get("path").or_else(|| args.get("Path")).or_else(|| args.get("file_path")).and_then(Value::as_str).unwrap_or("");
    let path = match resolve_tool_path(raw_path, cwd, owner_home) {
        Ok(p) => p,
        Err(e) => return (true, e.clone(), e),
    };
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(err) => {
            let msg = format!("Could not read {}: {err}", path.display());
            return (true, msg.clone(), msg);
        }
    };
    if meta.is_dir() {
        let msg = format!("{} is a directory.", path.display());
        return (true, msg.clone(), msg);
    }
    if meta.len() > READ_FILE_CAP_BYTES {
        let msg = format!("{} is {} bytes (over 4 MiB limit); inspect slices with bash.", path.display(), meta.len());
        return (true, msg.clone(), msg);
    }
    let mut bytes = Vec::new();
    if let Err(err) = std::fs::File::open(&path).and_then(|f| f.take(READ_FILE_CAP_BYTES + 1).read_to_end(&mut bytes)) {
        let msg = format!("Could not read {}: {err}", path.display());
        return (true, msg.clone(), msg);
    }
    if bytes.iter().take(8_192).any(|b| *b == 0) {
        let msg = format!("{} appears to be a binary file.", path.display());
        return (true, msg.clone(), msg);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        let display = format!("[Empty file: {}]", path.display());
        return (false, display.clone(), printed(&display));
    }
    let start_1 = args.get("start_line").or_else(|| args.get("StartLine")).and_then(Value::as_u64).map_or(1, |n| n.max(1) as usize);
    if start_1 > total {
        let msg = format!("start_line {start_1} is past the end of {} ({total} lines).", path.display());
        return (true, msg.clone(), msg);
    }
    let explicit_end = args.get("end_line").or_else(|| args.get("EndLine")).and_then(Value::as_u64).map(|n| n as usize);
    let max_span = if explicit_end.is_some() { READ_MAX_LINES } else { READ_DEFAULT_LINES };
    let end_1 = explicit_end.map_or((start_1 + max_span - 1).min(total), |e| e.max(start_1).min(total).min(start_1 + max_span - 1));

    let mut out = String::new();
    let mut last_included = start_1 - 1;
    for (offset, line) in lines[start_1 - 1..end_1].iter().enumerate() {
        let lineno = start_1 + offset;
        let formatted = format!("{lineno}: {line}\n");
        if out.len() + formatted.len() > READ_MAX_BYTES && !out.is_empty() {
            break;
        }
        out.push_str(&formatted);
        last_included = lineno;
    }
    if start_1 > 1 || last_included < total {
        out.push_str(&format!("[Showing lines {start_1}-{last_included} of {total}]"));
    } else if out.ends_with('\n') {
        out.pop();
    }
    let model_out = printed(&out);
    (false, out, model_out)
}

fn write_file_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    // Follow an existing symlink (e.g. dotfiles checkout) so edits write through instead of replacing the link.
    let target = if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let path = target.as_path();
    let existing_mode = std::fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".ghost-write-{}.tmp", crate::random::uuid()));
    let mode = existing_mode.unwrap_or(0o644);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
    let write_res = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Some(mode) = existing_mode {
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn run_edit_file(args: &Value, cwd: &Path, owner_home: &Path) -> (bool, String, String) {
    let raw_path = args.get("path").or_else(|| args.get("Path")).and_then(Value::as_str).unwrap_or("");
    let path = match resolve_tool_path(raw_path, cwd, owner_home) {
        Ok(p) => p,
        Err(e) => return (true, e.clone(), e),
    };
    let mut text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) => {
            let msg = format!("Could not read {}: {err}", path.display());
            return (true, msg.clone(), msg);
        }
    };

    // Primary `{ old_text, new_text }`, plus forgiving support for `Target`/`Replacement` or `Edits` array.
    let edits: Vec<(&str, &str)> = if let Some(list) = args.get("Edits").or_else(|| args.get("edits")).and_then(Value::as_array) {
        let mut pairs = Vec::with_capacity(list.len());
        for item in list {
            let old = item.get("old_text").or_else(|| item.get("Target")).or_else(|| item.get("oldText")).and_then(Value::as_str);
            let new = item.get("new_text").or_else(|| item.get("Replacement")).or_else(|| item.get("newText")).and_then(Value::as_str);
            match (old, new) {
                (Some(o), Some(n)) => pairs.push((o, n)),
                _ => {
                    let msg = "Each edit requires \"old_text\" and \"new_text\".".to_string();
                    return (true, msg.clone(), msg);
                }
            }
        }
        pairs
    } else {
        let old = args.get("old_text").or_else(|| args.get("Target")).or_else(|| args.get("oldText")).and_then(Value::as_str);
        let new = args.get("new_text").or_else(|| args.get("Replacement")).or_else(|| args.get("newText")).and_then(Value::as_str);
        match (old, new) {
            (Some(o), Some(n)) => vec![(o, n)],
            _ => {
                let msg = "Provide \"old_text\" and \"new_text\".".to_string();
                return (true, msg.clone(), msg);
            }
        }
    };

    if edits.is_empty() {
        let msg = "No edits provided.".to_string();
        return (true, msg.clone(), msg);
    }

    for (old, new) in edits {
        if old.is_empty() {
            let msg = "\"old_text\" must not be empty.".to_string();
            return (true, msg.clone(), msg);
        }
        let matches: Vec<_> = text.match_indices(old).collect();
        match matches.as_slice() {
            [] => {
                let msg = format!("Could not find \"old_text\" in {}.", path.display());
                return (true, msg.clone(), msg);
            }
            [(at, _)] => {
                let mut next = String::with_capacity(text.len() - old.len() + new.len());
                next.push_str(&text[..*at]);
                next.push_str(new);
                next.push_str(&text[*at + old.len()..]);
                text = next;
            }
            many => {
                let msg = format!("Found {} matches for \"old_text\" in {}; include more surrounding context.", many.len(), path.display());
                return (true, msg.clone(), msg);
            }
        }
    }

    match write_file_atomic(&path, text.as_bytes()) {
        Ok(()) => {
            let msg = format!("Edited {}.", path.display());
            (false, msg.clone(), msg)
        }
        Err(err) => {
            let msg = format!("Could not write {}: {err}", path.display());
            (true, msg.clone(), msg)
        }
    }
}

fn run_write_file(args: &Value, cwd: &Path, owner_home: &Path) -> (bool, String, String) {
    let raw_path = args.get("path").or_else(|| args.get("Path")).and_then(Value::as_str).unwrap_or("");
    let path = match resolve_tool_path(raw_path, cwd, owner_home) {
        Ok(p) => p,
        Err(e) => return (true, e.clone(), e),
    };
    let Some(content) = args.get("content").or_else(|| args.get("Content")).and_then(Value::as_str) else {
        let msg = "Missing required string \"content\".".to_string();
        return (true, msg.clone(), msg);
    };
    let append = args.get("append").or_else(|| args.get("Append")).and_then(Value::as_bool).unwrap_or(false);
    if append {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            let msg = format!("Could not create {}: {err}", parent.display());
            return (true, msg.clone(), msg);
        }
        match std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(content.as_bytes())) {
            Ok(()) => {
                let msg = format!("Appended {} bytes to {}.", content.len(), path.display());
                (false, msg.clone(), msg)
            }
            Err(err) => {
                let msg = format!("Could not append to {}: {err}", path.display());
                (true, msg.clone(), msg)
            }
        }
    } else {
        match write_file_atomic(&path, content.as_bytes()) {
            Ok(()) => {
                let msg = format!("Wrote {} bytes to {}.", content.len(), path.display());
                (false, msg.clone(), msg)
            }
            Err(err) => {
                let msg = format!("Could not write {}: {err}", path.display());
                (true, msg.clone(), msg)
            }
        }
    }
}

fn run_ask_question(call_id: &str, args: &Value, input: &PassInput) -> (bool, String, String) {
    let Some(question) = OwnerQuestion::from_tool_args(call_id.to_string(), args, crate::clock::now_iso()) else {
        let msg = "Provide at least one non-empty question in \"questions\".".to_string();
        return (true, msg.clone(), msg);
    };
    match (input.elicit)(question.clone()) {
        ElicitationReply::Accept { content, summary } => {
            let for_model = printed(&question.format_reply_for_model(&content));
            (false, summary, for_model)
        }
        ElicitationReply::Cancel => {
            let msg = "The owner cancelled the question.".to_string();
            (true, "Cancelled.".to_string(), msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Server;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-local-turn-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sse(chunks: &[Value]) -> String {
        let mut out = String::new();
        for c in chunks {
            out.push_str("data: ");
            out.push_str(&c.to_string());
            out.push_str("\n\n");
        }
        out.push_str("data: [DONE]\n\n");
        out
    }

    #[test]
    fn think_splitter_handles_split_tags_and_leading_newlines() {
        let mut s = ThinkSplitter::new();
        let mut parts = Vec::new();
        for chunk in ["<thi", "nk>Plan ", "first.</th", "ink>\n\nHello ", "world!"] {
            parts.extend(s.push(chunk));
        }
        parts.extend(s.finish());
        let thought: String = parts.iter().filter(|(t, _)| *t).map(|(_, s)| s.as_str()).collect();
        let text: String = parts.iter().filter(|(t, _)| !*t).map(|(_, s)| s.as_str()).collect();
        assert_eq!(thought, "Plan first.");
        assert_eq!(text, "Hello world!");
    }

    #[test]
    fn local_loop_streams_reasoning_runs_all_five_tools_and_answers_ask_question_live() {
        let scratch = Scratch::new();
        let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let round = Arc::new(AtomicUsize::new(0));
        let seen_srv = seen_bodies.clone();
        let round_srv = round.clone();

        let server = Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, responder| {
            let raw = req.read_body(1024 * 1024).unwrap();
            let body: Value = serde_json::from_slice(&raw).unwrap();
            seen_srv.lock().unwrap().push(body);
            let n = round_srv.fetch_add(1, Ordering::SeqCst);
            let mut stream = responder.event_stream().unwrap();
            let frames = match n {
                0 => sse(&[
                    json!({ "choices": [{ "delta": { "reasoning_content": "Let me write, edit, read, and check." } }] }),
                    json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0, "id": "call-w",
                                    "function": { "name": "write_file", "arguments": "{\"path\":\"note.md\",\"content\":\"hello world\\nline two\\n\"}" }
                                }]
                            }
                        }]
                    }),
                ]),
                1 => sse(&[json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0, "id": "call-e",
                                    "function": { "name": "edit_file", "arguments": "{\"path\":\"note.md\",\"old_text\":\"hello world\",\"new_text\":\"hello ghost\"}" }
                                },
                                {
                                    "index": 1, "id": "call-r",
                                    "function": { "name": "read_file", "arguments": "{\"path\":\"note.md\",\"start_line\":1,\"end_line\":2}" }
                                }
                            ]
                        }
                    }]
                })]),
                2 => sse(&[json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0, "id": "call-b",
                                    "function": { "name": "bash", "arguments": "{\"command\":\"printf 'hi</output>there'\",\"description\":\"Say hi\"}" }
                                },
                                {
                                    "index": 1, "id": "call-q",
                                    "function": { "name": "ask_question", "arguments": "{\"questions\":[{\"question\":\"Which pier?\",\"options\":[\"(Recommended) North pier\",\"South pier\"]}]}" }
                                }
                            ]
                        }
                    }]
                })]),
                _ => sse(&[
                    json!({ "choices": [{ "delta": { "content": "<think>Confirming.</think>\nAll set for South pier!" } }] }),
                    json!({ "choices": [], "usage": { "prompt_tokens": 120, "prompt_tokens_details": { "cached_tokens": 40 }, "completion_tokens": 15 } }),
                ]),
            };
            stream.write(&frames).unwrap();
        })
        .unwrap();

        let endpoint = LocalEndpoint {
            url: format!("http://{}/v1", server.address),
            api_key: Some("test-key".into()),
            model_id: "qwen3-local".into(),
            name: "Qwen3 Local".into(),
            context: 32_768,
        };
        let env = Env::from([("PATH".into(), "/usr/bin:/bin".into())]);
        let asked = Arc::new(Mutex::new(None::<OwnerQuestion>));
        let asked_cb = asked.clone();
        let input = PassInput {
            prompt: "Help me update my note and pick a pier.".into(),
            history: vec![json!({ "role": "user", "content": "Hi earlier" }), json!({ "role": "assistant", "content": "Hey!" })],
            persona: "Be concise.".into(),
            cwd: scratch.0.clone(),
            env,
            abort: Abort::new(),
            elicit: Arc::new(move |q| {
                *asked_cb.lock().unwrap() = Some(q.clone());
                q.resolve_answer(json!({ "text": "2" }).as_object().unwrap()).unwrap()
            }),
        };

        let mut events = Vec::new();
        run_local_loop(&endpoint, &scratch.0, &input, &mut |ev| events.push(ev)).unwrap();
        server.close();

        // File was written and edited cleanly.
        assert_eq!(std::fs::read_to_string(scratch.0.join("note.md")).unwrap(), "hello ghost\nline two\n");
        // All 5 tools ran and streamed events cleanly.
        let started: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                PassEvent::ToolStart { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(started, vec!["write_file", "edit_file", "read_file", "bash", "ask_question"]);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PassEvent::ToolEnd { id, is_error: false, output } if id == "call-r" && output.contains("1: hello ghost")))
        );
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { id, is_error: false, output } if id == "call-q" && output == "South pier")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Thinking { delta, .. } if delta.contains("Let me write"))));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Thinking { delta, .. } if delta == "Confirming.")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "All set for South pier!")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Usage(u) if u.input == 80 && u.cache_read == 40 && u.output == 15)));

        // Verify the model received 5 tools, escaped `</output>`, and the owner's answer.
        let bodies = seen_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 5);
        let final_msgs = bodies[3]["messages"].as_array().unwrap();
        let bash_msg = final_msgs.iter().find(|m| m["tool_call_id"] == "call-b").unwrap();
        assert!(bash_msg["content"].as_str().unwrap().contains("hi</\\output>there"));
        let ask_msg = final_msgs.iter().find(|m| m["tool_call_id"] == "call-q").unwrap();
        assert!(ask_msg["content"].as_str().unwrap().contains("Owner answered: South pier"));
    }

    #[test]
    fn context_overflow_shrinks_sliding_window_and_retries() {
        let scratch = Scratch::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();
        let server = Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, responder| {
            let raw = req.read_body(1024 * 1024).unwrap();
            let body: Value = serde_json::from_slice(&raw).unwrap();
            let n = calls_srv.fetch_add(1, Ordering::SeqCst);
            let msg_count = body["messages"].as_array().unwrap().len();
            if n == 0 && msg_count > 3 {
                responder.json(400, &json!({ "error": { "message": "Prompt exceeds context window n_ctx" } }));
                return;
            }
            let mut stream = responder.event_stream().unwrap();
            stream.write(&sse(&[json!({ "choices": [{ "delta": { "content": "Trimmed and answered." } }] })])).unwrap();
        })
        .unwrap();

        let endpoint = LocalEndpoint {
            url: format!("http://{}/v1", server.address),
            api_key: None,
            model_id: "tiny".into(),
            name: "Tiny".into(),
            context: 8_192,
        };
        let big = "x".repeat(4_000);
        let input = PassInput {
            prompt: "Now?".into(),
            history: vec![
                json!({ "role": "user", "content": big }),
                json!({ "role": "assistant", "content": "Old answer 1" }),
                json!({ "role": "user", "content": big }),
                json!({ "role": "assistant", "content": "Old answer 2" }),
            ],
            persona: "Short.".into(),
            cwd: scratch.0.clone(),
            env: Env::new(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut said = String::new();
        run_local_loop(&endpoint, &scratch.0, &input, &mut |ev| {
            if let PassEvent::Text { delta, .. } = ev {
                said.push_str(&delta);
            }
        })
        .unwrap();
        server.close();
        assert_eq!(said, "Trimmed and answered.");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn local_backend_prefers_omarchy_then_llama_chat_and_skips_decision_only_llama_models() {
        let scratch = Scratch::new();
        let server = Server::start("127.0.0.1:0".parse().unwrap(), |_req, responder| {
            responder.json(
                200,
                &json!({
                    "data": [
                        { "id": "julia-1", "name": "Julia-1", "architecture": { "output_modalities": ["decisions"] }, "meta": { "n_ctx_train": 32768 } },
                        { "id": "qwen3-8b", "name": "Qwen3 8B", "meta": { "n_ctx_train": 65536 } }
                    ]
                }),
            );
        })
        .unwrap();
        let env = Env::from([("LLAMA_BASE_URL".into(), format!("http://{}", server.address))]);
        let backend = LocalBackend::new(env, scratch.0.clone());
        // Auto picks qwen3-8b (skipping decision-only julia-1).
        let ans = backend.answering(LocalChoice::Auto, None).unwrap();
        assert!(!ans.cloud);
        assert_eq!(ans.name.as_deref(), Some("Qwen3 8B"));
        assert_eq!(ans.context, Some(65_536));
        let listed = backend.list_models();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "llama.cpp/qwen3-8b");
        // Explicitly asking for decision-only model is not found as a chat model.
        assert_eq!(backend.answering(LocalChoice::Llama("julia-1"), Some("llama.cpp/julia-1".into())), None);
        server.close();
    }
}
