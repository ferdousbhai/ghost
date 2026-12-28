//! Pure-Rust HTTP API-key conversational backend (zero new dependencies).
//!
//! Runs Anthropic (`/v1/messages` SSE), OpenAI, Gemini (`v1beta/openai`),
//! OpenRouter, DeepSeek, Fireworks, and custom OpenAI/Anthropic-compatible
//! API-key accounts directly over `http::KeepAlive` (`libcurl` TLS), reusing
//! Ghost's battle-tested 3-tool loop (`bash`, `edit_file`, `ask_question`),
//! `tool_guard`, sliding-window context management, and image attachment pipeline.
use crate::abort::Abort;
use crate::accounts::{ApiAccount, ApiProtocol, find_api_account, list_api_accounts, resolve_api_key};
use crate::decision_client::{DecisionClient, ParsedUrl};
use crate::env::Env;
use crate::http::{Address, EventReader, KeepAlive, parse_retry_after, retry_delay, send_pooled_text};
use crate::local_turn::{
    LocalEndpoint, PendingToolCall, RoundReply, StreamError, StreamOutcome, extract_http_error, looks_like_context_overflow, run_tool_loop,
};
use crate::turn::{Answering, PassEvent, PassInput, Usage};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_DEFAULT_MAX_TOKENS: u64 = 16_384;
const ANTHROPIC_FALLBACK_MAX_TOKENS: u64 = 4_096;
const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const API_MODELS_TIMEOUT: Duration = Duration::from_secs(8);
const API_MODELS_TTL: Duration = Duration::from_secs(60);
const MAX_ERROR_BODY: u64 = 64 * 1024;
const MAX_MODELS_BODY: u64 = 2 * 1_048_576;
const MAX_RETRIES: usize = 2;

/// One model entry discovered from an API-key account's `/models` endpoint (or its default model).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedApiModel {
    pub id: String,
    pub name: String,
    pub runtime: String,
    pub context: Option<u64>,
}

/// Convert Ghost's OpenAI-format conversation messages into Anthropic `/v1/messages` format,
/// preserving strict alternating `user` / `assistant` roles and native base64 image blocks.
pub(crate) fn openai_messages_to_anthropic(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());

    let push_blocks = |out: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last["role"].as_str() == Some(role)
            && let Some(arr) = last["content"].as_array_mut()
        {
            arr.append(&mut blocks);
            return;
        }
        out.push(json!({ "role": role, "content": blocks }));
    };

    for msg in messages {
        match msg["role"].as_str() {
            Some("user") => {
                let mut blocks = Vec::new();
                if let Some(text) = msg["content"].as_str() {
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                } else if let Some(parts) = msg["content"].as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = part["text"].as_str().filter(|s| !s.is_empty()) {
                                    blocks.push(json!({ "type": "text", "text": t }));
                                }
                            }
                            Some("image_url") => {
                                if let Some(url) = part["image_url"]["url"].as_str()
                                    && let Some((media_type, data)) = parse_data_image_url(url)
                                {
                                    blocks.push(json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": media_type,
                                            "data": data,
                                        }
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": " " }));
                }
                push_blocks(&mut out, "user", blocks);
            }
            Some("assistant") => {
                let mut blocks = Vec::new();
                if let Some(text) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                if let Some(calls) = msg["tool_calls"].as_array() {
                    for call in calls {
                        let id = call["id"].as_str().unwrap_or("tool");
                        let name = call["function"]["name"].as_str().unwrap_or("tool");
                        let input = match call["function"]["arguments"].as_str() {
                            Some(raw) => serde_json::from_str::<Value>(raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({})),
                            None => json!({}),
                        };
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": input,
                        }));
                    }
                }
                if !blocks.is_empty() {
                    push_blocks(&mut out, "assistant", blocks);
                }
            }
            Some("tool") => {
                let tool_use_id = msg["tool_call_id"].as_str().unwrap_or("tool");
                let content = msg["content"].as_str().unwrap_or("");
                push_blocks(
                    &mut out,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": content,
                    })],
                );
            }
            _ => {}
        }
    }
    out
}

fn parse_data_image_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media_type = meta.strip_suffix(";base64")?;
    (!media_type.is_empty() && !data.is_empty()).then_some((media_type, data))
}

/// Convert OpenAI-format tool definitions from `local_tools()` into Anthropic `tools` format
/// with prompt-cache breakpoint on the final tool.
fn openai_tools_to_anthropic(tools: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(arr) = tools.as_array() {
        for entry in arr {
            let func = &entry["function"];
            let Some(name) = func["name"].as_str() else { continue };
            let mut obj = serde_json::Map::new();
            obj.insert("name".to_string(), json!(name));
            if let Some(desc) = func["description"].as_str().filter(|s| !s.is_empty()) {
                obj.insert("description".to_string(), json!(desc));
            }
            obj.insert(
                "input_schema".to_string(),
                if func["parameters"].is_object() { func["parameters"].clone() } else { json!({ "type": "object", "properties": {} }) },
            );
            out.push(Value::Object(obj));
        }
    }
    if let Some(last) = out.last_mut().and_then(Value::as_object_mut) {
        last.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_anthropic_round_with_retry(
    conn: &mut KeepAlive,
    parsed: &ParsedUrl,
    endpoint: &LocalEndpoint,
    persona: &str,
    messages: &[Value],
    tools: &Value,
    round: usize,
    abort: &Abort,
    on_event: &mut dyn FnMut(PassEvent),
) -> Result<RoundReply, StreamError> {
    let mut max_tokens = ANTHROPIC_DEFAULT_MAX_TOKENS;
    let mut attempt = 0usize;
    loop {
        match stream_anthropic_round_once(conn, parsed, endpoint, persona, messages, tools, max_tokens, round, abort, on_event) {
            Ok(reply) => return Ok(reply),
            Err(StreamOutcome::Fatal(StreamError::Other(msg)))
                if max_tokens > ANTHROPIC_FALLBACK_MAX_TOKENS && msg.to_ascii_lowercase().contains("max_tokens") =>
            {
                max_tokens = ANTHROPIC_FALLBACK_MAX_TOKENS;
            }
            Err(StreamOutcome::Fatal(err)) => return Err(err),
            Err(StreamOutcome::Retryable { why, retry_after }) if attempt < MAX_RETRIES && !abort.is_aborted() => {
                attempt += 1;
                let notice = format!("Retrying, {} of {}: {}", attempt, MAX_RETRIES, crate::text::prefix(&why, 120));
                on_event(PassEvent::Thinking { block: "load".to_string(), delta: notice });
                let delay = retry_delay(Duration::from_millis(500 * attempt as u64), retry_after, API_CONNECT_TIMEOUT);
                if abort.wait(delay) {
                    return Err(StreamError::Aborted);
                }
            }
            Err(StreamOutcome::Retryable { why, .. }) => return Err(StreamError::Other(why)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_anthropic_round_once(
    conn: &mut KeepAlive,
    parsed: &ParsedUrl,
    endpoint: &LocalEndpoint,
    persona: &str,
    messages: &[Value],
    tools: &Value,
    max_tokens: u64,
    round: usize,
    abort: &Abort,
    on_event: &mut dyn FnMut(PassEvent),
) -> Result<RoundReply, StreamOutcome> {
    if abort.is_aborted() {
        return Err(StreamOutcome::Fatal(StreamError::Aborted));
    }
    let api_key = endpoint
        .api_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StreamOutcome::Fatal(StreamError::Other(format!("Missing API key for {}.", endpoint.name))))?;
    let target = if parsed.base_path.ends_with("/messages") { parsed.target("") } else { parsed.target("/messages") };

    let mut req_obj = serde_json::Map::new();
    req_obj.insert("model".to_string(), json!(endpoint.model_id));
    req_obj.insert("max_tokens".to_string(), json!(max_tokens));
    req_obj.insert("stream".to_string(), json!(true));
    if !persona.trim().is_empty() {
        req_obj.insert("system".to_string(), json!([{ "type": "text", "text": persona, "cache_control": { "type": "ephemeral" } }]));
    }
    req_obj.insert("messages".to_string(), Value::Array(openai_messages_to_anthropic(messages)));
    let anth_tools = openai_tools_to_anthropic(tools);
    if !anth_tools.is_empty() {
        req_obj.insert("tools".to_string(), Value::Array(anth_tools));
    }
    let body = serde_json::to_vec(&Value::Object(req_obj))
        .map_err(|err| StreamOutcome::Fatal(StreamError::Other(format!("Failed to encode Anthropic request: {err}"))))?;

    let headers =
        [("content-type", "application/json"), ("accept", "text/event-stream"), ("x-api-key", api_key), ("anthropic-version", ANTHROPIC_VERSION)];

    let mut response = match conn.send_stream("POST", &target, &headers, Some(&body), Some(API_CONNECT_TIMEOUT), Some(abort)) {
        Ok(resp) => resp,
        Err(err) => {
            if abort.is_aborted() {
                return Err(StreamOutcome::Fatal(StreamError::Aborted));
            }
            return Err(StreamOutcome::Retryable { why: format!("Could not reach {} ({}): {err}", endpoint.name, endpoint.url), retry_after: None });
        }
    };

    if !(200..300).contains(&response.status) {
        let status = response.status;
        let retry_after = parse_retry_after(response.headers());
        let text = response.text(MAX_ERROR_BODY).unwrap_or_default();
        let mut detail = extract_http_error(&text, status);
        if status == 429 && !crate::quota::looks_like_quota_error(&detail) {
            detail = format!("HTTP 429 rate limit: {detail}");
        }
        if matches!(status, 400 | 413) && looks_like_context_overflow(&detail) {
            return Err(StreamOutcome::Fatal(StreamError::ContextOverflow(detail)));
        }
        if matches!(status, 429 | 500 | 502 | 503 | 504 | 529) {
            return Err(StreamOutcome::Retryable { why: detail, retry_after });
        }
        return Err(StreamOutcome::Fatal(StreamError::Other(detail)));
    }

    let _ = response.set_read_timeout(None);

    let text_block = format!("a-{round}");
    let think_block = format!("t-{round}");
    let mut full_text = String::new();
    let mut calls: BTreeMap<usize, PendingToolCall> = BTreeMap::new();
    let mut usage = Usage::default();
    let mut saw_usage = false;
    let mut saw_any_output = false;

    let mut reader = EventReader::new(response.body_mut());
    loop {
        let frame = match reader.next_event() {
            Ok(Some(data)) => data,
            Ok(None) => break,
            Err(err) => {
                if abort.is_aborted() {
                    return Err(StreamOutcome::Fatal(StreamError::Aborted));
                }
                if !saw_any_output {
                    return Err(StreamOutcome::Retryable { why: format!("Stream interrupted: {err}"), retry_after: None });
                }
                return Err(StreamOutcome::Fatal(StreamError::Other(format!("API stream failed: {err}"))));
            }
        };
        let trimmed = frame.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(trimmed) else { continue };
        match chunk["type"].as_str() {
            Some("error") => {
                let detail = extract_http_error(&chunk.to_string(), 500);
                if looks_like_context_overflow(&detail) {
                    return Err(StreamOutcome::Fatal(StreamError::ContextOverflow(detail)));
                }
                return Err(StreamOutcome::Fatal(StreamError::Other(detail)));
            }
            Some("message_start") => {
                if let Some(u) = chunk["message"]["usage"].as_object() {
                    usage.input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    usage.cache_read = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    usage.cache_write = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    usage.output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    saw_usage = true;
                }
            }
            Some("content_block_start") => {
                let idx = chunk["index"].as_u64().unwrap_or(0) as usize;
                let cb = &chunk["content_block"];
                if cb["type"].as_str() == Some("tool_use") {
                    saw_any_output = true;
                    let id = cb["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("call-{round}-{}", idx + 1));
                    let name = cb["name"].as_str().unwrap_or("").to_string();
                    let initial_args = cb
                        .get("input")
                        .and_then(Value::as_object)
                        .filter(|m| !m.is_empty())
                        .map(|m| Value::Object(m.clone()).to_string())
                        .unwrap_or_default();
                    calls.insert(idx, PendingToolCall { id, name, raw_arguments: initial_args });
                }
            }
            Some("content_block_delta") => {
                let idx = chunk["index"].as_u64().unwrap_or(0) as usize;
                let delta = &chunk["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str().filter(|s| !s.is_empty()) {
                            saw_any_output = true;
                            full_text.push_str(text);
                            on_event(PassEvent::Text { block: text_block.clone(), delta: text.to_string() });
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(thought) = delta["thinking"].as_str().filter(|s| !s.is_empty()) {
                            saw_any_output = true;
                            on_event(PassEvent::Thinking { block: think_block.clone(), delta: thought.to_string() });
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(part) = delta["partial_json"].as_str()
                            && let Some(slot) = calls.get_mut(&idx)
                        {
                            saw_any_output = true;
                            slot.raw_arguments.push_str(part);
                        }
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(u) = chunk["usage"].as_object() {
                    if let Some(out) = u.get("output_tokens").and_then(Value::as_u64) {
                        usage.output = out;
                        saw_usage = true;
                    }
                    if let Some(inp) = u.get("input_tokens").and_then(Value::as_u64) {
                        usage.input = inp;
                        saw_usage = true;
                    }
                    if let Some(cr) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
                        usage.cache_read = cr;
                        saw_usage = true;
                    }
                    if let Some(cw) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
                        usage.cache_write = cw;
                        saw_usage = true;
                    }
                }
            }
            _ => {}
        }
    }

    let reported_usage = (saw_usage && (usage.input > 0 || usage.cache_read > 0 || usage.cache_write > 0 || usage.output > 0)).then_some(usage);
    if let Some(u) = reported_usage {
        on_event(PassEvent::Usage(u));
    }

    let tool_calls: Vec<PendingToolCall> = calls.into_values().filter(|c| !c.name.is_empty()).collect();
    Ok(RoundReply { text: full_text, tool_calls, usage: reported_usage })
}

/// Probe an API account's `/models` endpoint to verify credentials and list available models.
pub fn fetch_account_models(account: &ApiAccount, api_key: &str) -> Result<Vec<ListedApiModel>, String> {
    let parsed = ParsedUrl::parse(&account.base_url)?;
    let target = if parsed.base_path.ends_with("/models") { parsed.target("") } else { parsed.target("/models") };
    let auth = format!("Bearer {api_key}");
    let headers: Vec<(&str, &str)> = match account.protocol {
        ApiProtocol::Anthropic => vec![("accept", "application/json"), ("x-api-key", api_key), ("anthropic-version", ANTHROPIC_VERSION)],
        ApiProtocol::OpenAi => vec![("accept", "application/json"), ("authorization", &auth)],
    };
    let addr = Address::Named { tls: parsed.tls, host: &parsed.host, port: parsed.port };
    let (status, _, body) = send_pooled_text(addr, "GET", &target, &headers, None, Some(API_MODELS_TIMEOUT), None, MAX_MODELS_BODY)
        .map_err(|e| format!("Could not reach {} ({}): {e}", account.label, account.base_url))?;
    if !(200..300).contains(&status) {
        let detail = extract_http_error(&body, status);
        return Err(format!("{} rejected credentials or models probe (HTTP {status}): {detail}", account.label));
    }
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let runtime = account.target();
    if let Ok(doc) = serde_json::from_str::<Value>(&body) {
        let list = doc["data"].as_array().or_else(|| doc["models"].as_array());
        if let Some(entries) = list {
            for entry in entries {
                let Some(raw_id) = entry["id"].as_str().or_else(|| entry["name"].as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let id = raw_id.strip_prefix("models/").unwrap_or(raw_id);
                if id.is_empty() || !seen.insert(id.to_string()) {
                    continue;
                }
                let display = entry["display_name"]
                    .as_str()
                    .or_else(|| entry["name"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != raw_id)
                    .unwrap_or(id);
                let context = entry["context_length"].as_u64().or_else(|| entry["context_window"].as_u64()).filter(|n| *n >= 1_024);
                models.push(ListedApiModel { id: format!("{runtime}/{id}"), name: display.to_string(), runtime: runtime.clone(), context });
            }
        }
    }
    if let Some(default_model) = account.default_model.as_deref().filter(|s| !s.is_empty())
        && seen.insert(default_model.to_string())
    {
        models.insert(
            0,
            ListedApiModel {
                id: format!("{runtime}/{default_model}"),
                name: default_model.to_string(),
                runtime,
                context: Some(account.effective_context()),
            },
        );
    }
    Ok(models)
}

/// List models across all configured API-key accounts (probing `/models` in parallel with bounded timeout,
/// always falling back gracefully to each account's `default_model` if offline).
pub fn list_all_api_models(env: &Env, home: &Path) -> Vec<ListedApiModel> {
    let accounts = list_api_accounts(env, home);
    if accounts.is_empty() {
        return Vec::new();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = accounts
            .into_iter()
            .filter_map(|acct| {
                let key = resolve_api_key(env, home, &acct)?;
                Some(scope.spawn(move || {
                    match fetch_account_models(&acct, &key) {
                        Ok(mut list) => {
                            // Cap noisy catalogs (like OpenRouter's 300+ models) only to valid model ids, keeping default first.
                            if let Some(def) = acct.default_model.as_deref() {
                                let target_id = format!("{}/{def}", acct.target());
                                if let Some(pos) = list.iter().position(|m| m.id == target_id)
                                    && pos > 0
                                {
                                    let item = list.remove(pos);
                                    list.insert(0, item);
                                }
                            }
                            list
                        }
                        Err(_) => acct
                            .default_model
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(|m| {
                                vec![ListedApiModel {
                                    id: format!("{}/{m}", acct.target()),
                                    name: m.to_string(),
                                    runtime: acct.target(),
                                    context: Some(acct.effective_context()),
                                }]
                            })
                            .unwrap_or_default(),
                    }
                }))
            })
            .collect();
        let mut out = Vec::new();
        for h in handles {
            if let Ok(list) = h.join() {
                out.extend(list);
            }
        }
        out
    })
}

/// Pure-Rust API-key backend owned by [`crate::answerer::GhostAnswerer`].
pub struct ApiBackend {
    env: Env,
    owner_home: PathBuf,
    decisions: Option<Arc<DecisionClient>>,
    models_cache: Mutex<HashMap<String, (Instant, Vec<ListedApiModel>)>>,
}

impl ApiBackend {
    pub fn new(env: Env, owner_home: PathBuf) -> Self {
        Self { env, owner_home, decisions: None, models_cache: Mutex::new(HashMap::new()) }
    }

    pub fn with_decisions(mut self, decisions: Arc<DecisionClient>) -> Self {
        self.decisions = Some(decisions);
        self
    }

    pub fn answering(&self, account_id: &str, model_id: Option<&str>, chosen: Option<String>) -> Option<Answering> {
        let account = find_api_account(&self.env, &self.owner_home, account_id)?;
        resolve_api_key(&self.env, &self.owner_home, &account)?;
        let resolved_model = model_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| account.default_model.clone())
            .unwrap_or_else(|| account.label.clone());
        Some(Answering {
            cloud: true,
            runtime: Some(account.target()),
            provider: Some(account.provider.clone()),
            account: Some(account.id.clone()),
            auth: Some("api".to_string()),
            name: Some(resolved_model),
            context: Some(account.effective_context()),
            tier: Some(format!("{} · API", account.label)),
            chosen,
        })
    }

    fn resolve_model_id(&self, account: &ApiAccount, explicit: Option<&str>, api_key: &str) -> Result<String, String> {
        if let Some(m) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(m.to_string());
        }
        if let Some(def) = account.default_model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(def.to_string());
        }
        // Check cached or live `/models` when no default model was pinned.
        {
            let cache = self.models_cache.lock().unwrap();
            if let Some((at, list)) = cache.get(&account.id)
                && at.elapsed() < API_MODELS_TTL
                && let Some(first) = list.first()
                && let Some((_, mid)) = first.id.split_once('/')
            {
                return Ok(mid.to_string());
            }
        }
        let fetched = fetch_account_models(account, api_key)?;
        let first = fetched.first().and_then(|m| m.id.split_once('/').map(|(_, mid)| mid.to_string())).ok_or_else(|| {
            format!("API account `{}` has no default model configured: pass `api:{}/<model>` or set a default model.", account.id, account.id)
        })?;
        self.models_cache.lock().unwrap().insert(account.id.clone(), (Instant::now(), fetched));
        Ok(first)
    }

    pub fn turn(&self, account_id: &str, model_id: Option<&str>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let Some(account) = find_api_account(&self.env, &self.owner_home, account_id) else {
            return Err(format!("No API account named \"{account_id}\" (`ghost account list` shows configured accounts)."));
        };
        let Some(api_key) = resolve_api_key(&self.env, &self.owner_home, &account) else {
            return Err(format!(
                "API account \"{}\" has no key configured (`ghost account add {} --api` to set one).",
                account.label, account.provider
            ));
        };
        let resolved_model = self.resolve_model_id(&account, model_id, &api_key)?;
        let endpoint = LocalEndpoint {
            url: account.base_url.clone(),
            api_key: Some(api_key),
            model_id: resolved_model,
            name: account.label.clone(),
            context: account.effective_context(),
        };
        run_tool_loop(&endpoint, account.protocol, true, &self.owner_home, self.decisions.as_deref(), input, on_event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{SaveApiAccountInput, save_api_account};
    use crate::http::Server;
    use crate::turn::{ElicitationReply, RoutePreference, Steer};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-api-turn-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join("conversation")).unwrap();
            Self(dir)
        }
        fn env(&self) -> Env {
            Env::from([
                ("XDG_CONFIG_HOME".to_string(), self.0.join("config").to_string_lossy().into_owned()),
                ("XDG_STATE_HOME".to_string(), self.0.join("state").to_string_lossy().into_owned()),
                ("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
            ])
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn converts_openai_history_and_images_into_strict_alternating_anthropic_messages() {
        let msgs = vec![
            json!({
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                    { "type": "text", "text": "Look at this" }
                ]
            }),
            json!({
                "role": "assistant",
                "content": "Checking.",
                "tool_calls": [
                    { "id": "t1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"echo hi\"}" } },
                    { "id": "t2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"pwd\"}" } }
                ]
            }),
            json!({ "role": "tool", "tool_call_id": "t1", "content": "hi" }),
            json!({ "role": "tool", "tool_call_id": "t2", "content": "/tmp" }),
            json!({ "role": "user", "content": "And also check git" }),
        ];
        let anth = openai_messages_to_anthropic(&msgs);
        assert_eq!(anth.len(), 3, "tool results + steered user merge into one user message: {anth:?}");
        assert_eq!(anth[0]["role"], "user");
        assert_eq!(anth[0]["content"][0]["type"], "image");
        assert_eq!(anth[0]["content"][0]["source"]["media_type"], "image/png");
        assert_eq!(anth[1]["role"], "assistant");
        assert_eq!(anth[1]["content"][1]["type"], "tool_use");
        assert_eq!(anth[1]["content"][1]["input"]["command"], "echo hi");
        assert_eq!(anth[2]["role"], "user");
        assert_eq!(anth[2]["content"].as_array().unwrap().len(), 3);
        assert_eq!(anth[2]["content"][0]["type"], "tool_result");
        assert_eq!(anth[2]["content"][1]["type"], "tool_result");
        assert_eq!(anth[2]["content"][2]["type"], "text");
    }

    #[test]
    fn anthropic_api_key_backend_streams_thinking_tools_and_text_end_to_end() {
        let s = Scratch::new();
        let env = s.env();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();
        let server = Server::start("127.0.0.1:0".parse().unwrap(), move |req, responder| {
            assert_eq!(req.header("x-api-key"), Some("sk-ant-test"));
            assert_eq!(req.header("anthropic-version"), Some(ANTHROPIC_VERSION));
            if req.path == "/v1/models" {
                responder.json(200, &json!({ "data": [{ "id": "claude-sonnet-4-6", "display_name": "Claude Sonnet 4.6" }] }));
                return;
            }
            assert_eq!(req.path, "/v1/messages");
            let round = calls_srv.fetch_add(1, Ordering::SeqCst);
            let mut stream = responder.event_stream().unwrap();
            if round == 0 {
                stream
                    .write(concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":40,\"cache_creation_input_tokens\":10,\"output_tokens\":0}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Checking.\"}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash\",\"input\":{}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"printf hello\\\"}\"}}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ))
                    .unwrap();
            } else {
                stream
                    .write(concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":80,\"output_tokens\":0}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Said hello!\"}}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ))
                    .unwrap();
            }
        })
        .unwrap();

        let saved = save_api_account(
            &env,
            &s.0,
            SaveApiAccountInput {
                id: Some("anth".into()),
                label: "Anthropic API".into(),
                provider: "anthropic".into(),
                protocol: Some(ApiProtocol::Anthropic),
                base_url: Some(format!("http://127.0.0.1:{}/v1", server.local_port())),
                default_model: Some("claude-sonnet-4-6".into()),
                context: None,
                env_var: None,
                api_key: Some("sk-ant-test".into()),
            },
        )
        .unwrap();
        assert_eq!(saved.id, "anth");

        let listed = list_all_api_models(&env, &s.0);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "api:anth/claude-sonnet-4-6");

        let backend = ApiBackend::new(env.clone(), s.0.clone());
        let input = PassInput {
            prompt: "Run printf hello".into(),
            lane: "main".into(),
            route: RoutePreference::Cloud,
            history: Vec::new(),
            log: None,
            persona: "Be concise.".into(),
            cwd: s.0.join("conversation"),
            env,
            steer: Steer::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut texts = Vec::new();
        let mut thoughts = Vec::new();
        let mut tool_outputs = Vec::new();
        let mut usages = Vec::new();
        backend
            .turn("anth", None, &input, &mut |ev| match ev {
                PassEvent::Text { delta, .. } => texts.push(delta),
                PassEvent::Thinking { delta, .. } => thoughts.push(delta),
                PassEvent::ToolEnd { output, .. } => tool_outputs.push(output),
                PassEvent::Usage(u) => usages.push(u),
                _ => {}
            })
            .unwrap();
        assert_eq!(thoughts.join(""), "Checking.");
        assert_eq!(tool_outputs, vec!["hello"]);
        assert_eq!(texts.join(""), "Said hello!");
        assert_eq!(usages.len(), 2);
        assert_eq!(usages[0].cache_read, 40);
        server.close();
    }
}
