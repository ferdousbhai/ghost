//! Thin `agy` agent backend + pure-Rust decision-model engine
//! (CONTRACTS.md "What answers", "Decision model"):
//!
//! - Conversational turns delegate to `agy --output-format stream-json --mode auto`
//!   (or `$GHOST_AGENT` in tests), persisting `agy`'s `conversation_id` in
//!   `conversation/.agy-session` so `agy` owns history, caching, compaction,
//!   auth, skills, subagents, and tools.
//! - Interactive owner questions flow through `$GHOST_QUESTION` (`ghost ask`),
//!   preserving 1-click question buttons across `ghost-bar`, the Omarchy
//!   widget, and `summonghost.com`.
//! - Decision-model classification (`POST /api/decide` and ambient For you)
//!   runs directly in Rust via [`DecisionClient`].
use crate::abort::Abort;
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::{Env, var, which};
use crate::sidecars::QuestionOption;
use crate::turn::{Answerer, Answering, NO_MODEL, PassEvent, PassInput, Usage};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Sidecar inside `conversation/` holding the `agy` conversation UUID for session resume.
pub const SESSION_FILE: &str = ".agy-session";
/// Temporary file inside `conversation/` written by `ghost ask` during a turn.
pub const QUESTION_ENV: &str = "GHOST_QUESTION";
const QUESTION_PENDING_FILE: &str = ".question-pending.json";
const STDERR_TAIL_BYTES: usize = 8_192;
const MODELS_TIMEOUT: Duration = Duration::from_secs(15);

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

/// Read the persisted `agy` conversation id from `conversation/.agy-session`, if valid.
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

struct PendingQuestion {
    text: String,
    preview: Option<String>,
    options: Vec<QuestionOption>,
}

fn read_pending_question(path: &Path) -> Option<PendingQuestion> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let text = parsed["text"].as_str()?.trim().to_string();
    if text.is_empty() {
        return None;
    }
    let preview = parsed["preview"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let options: Vec<QuestionOption> = parsed["options"].as_array()?.iter().filter_map(QuestionOption::from_json).collect();
    if options.is_empty() {
        return None;
    }
    Some(PendingQuestion { text, preview, options })
}

/// Format a question's preview, prompt, and numbered options as Markdown for the conversation transcript.
/// Uses `QuestionOption::line` so `ghost-bar` strips the numbered lines cleanly when showing buttons.
fn format_question_markdown(q: &PendingQuestion) -> String {
    let mut out = String::new();
    if let Some(preview) = &q.preview {
        out.push_str(preview);
        out.push_str("\n\n");
    }
    out.push_str(&q.text);
    out.push_str("\n\n");
    let lines: Vec<String> = q.options.iter().enumerate().map(|(index, opt)| opt.line(index)).collect();
    out.push_str(&lines.join("\n"));
    out
}

/// Normalize `agy` tool calls into the shape Ghost's bar, widget, and phone page display cleanly.
fn normalize_tool_call(tool_name: &str, params: &Value) -> (String, Value) {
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
    (tool_name.to_string(), normalized)
}

fn kill_process_group(pid: u32) {
    if pid == 0 {
        return;
    }
    let pgid = -(pid as libc::pid_t);
    // SAFETY: signals only the exact process group created for this spawned `agy` child.
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        // SAFETY: ensures surviving members of that exact process group exit after grace period.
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

/// Answers Ghost turns by running `agy` and decision requests via pure-Rust [`DecisionClient`].
pub struct AgyAnswerer {
    env: Env,
    pub named: Mutex<Option<String>>,
    /// Cached display name for the currently selected model (updated from `agy models` / `init`).
    seen_name: Mutex<HashMap<String, String>>,
    decisions: DecisionClient,
}

impl AgyAnswerer {
    pub fn new(env: Env, home: PathBuf, model: Option<String>, decision_model: Option<String>) -> Self {
        let decisions = DecisionClient::new(env.clone(), home, decision_model);
        Self { env, named: Mutex::new(model), seen_name: Mutex::new(HashMap::new()), decisions }
    }

    fn display_name_for(&self, id: &str) -> String {
        if let Some(cached) = self.seen_name.lock().unwrap().get(id).cloned() {
            return cached;
        }
        let listed = list_agent_models(&self.env, &[]).unwrap_or_default();
        let mut cache = self.seen_name.lock().unwrap();
        for m in listed {
            cache.insert(m.id, m.name);
        }
        // Cache misses as their own id so `publish()` never spawns `agy models` every 30s for an unknown id.
        cache.entry(id.to_string()).or_insert_with(|| id.to_string()).clone()
    }

    fn run_once(
        &self,
        agent: &Path,
        chosen_model: Option<&str>,
        session_id: Option<&str>,
        prompt_text: &str,
        input: &PassInput,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<bool, String> {
        // Prepare an empty private file for `ghost ask` so `agy` can put a structured question to the owner.
        let question_path = input.cwd.join(QUESTION_PENDING_FILE);
        let _ = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&question_path);
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _clean_question = RemoveOnDrop(question_path.clone());

        let mut env = input.env.clone();
        env.insert(QUESTION_ENV.to_string(), question_path.to_string_lossy().into_owned());

        let mut cmd = Command::new(agent);
        cmd.arg("--output-format").arg("stream-json").arg("--mode").arg("auto");
        if let Some(model) = chosen_model {
            cmd.arg("--model").arg(model);
        }
        if let Some(cid) = session_id {
            cmd.arg("--conversation").arg(cid);
        }
        // Attach the prompt via `--print=<text>` so prompts starting with `-` are never parsed as flags.
        cmd.arg(format!("--print={prompt_text}"));
        cmd.current_dir(&input.cwd).env_clear().envs(&env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);

        let mut child = cmd.spawn().map_err(|e| format!("Could not start `{}`: {e}", agent.display()))?;
        let pid = child.id();
        let _abort_guard = input.abort.on_abort(move || kill_process_group(pid));

        let stdout = child.stdout.take().ok_or_else(|| "Agent stdout unavailable.".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "Agent stderr unavailable.".to_string())?;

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

        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut started_tools: HashSet<String> = HashSet::new();
        let mut streamed_text = false;
        let mut saw_question = false;
        let mut result_error: Option<String> = None;
        let mut step_usage_emitted = false;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) => {
                    if input.abort.is_aborted() {
                        break;
                    }
                    result_error = Some(format!("Failed reading agent output: {err}"));
                    break;
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.starts_with('{') {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(trimmed) else { continue };
            match event["event"].as_str() {
                Some("init") => {
                    if let Some(cid) = event["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                        write_session_id(&input.cwd, cid);
                    }
                }
                Some("step_update") => {
                    let su = &event["step_update"];
                    if let Some(cid) = su["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                        write_session_id(&input.cwd, cid);
                    }
                    let step_idx = su["step_index"].as_u64().unwrap_or(0);
                    let state = su["state"].as_str().unwrap_or("");
                    match su["step_type"].as_str() {
                        Some("agent_response") => {
                            if let Some(delta) = su["thinking_delta"]
                                .as_str()
                                .or_else(|| su["thought_delta"].as_str())
                                .or_else(|| su["reasoning_delta"].as_str())
                                .filter(|s| !s.is_empty())
                            {
                                on_event(PassEvent::Thinking { block: format!("t{step_idx}"), delta: delta.to_string() });
                            }
                            if let Some(delta) = su["text_delta"].as_str().filter(|s| !s.is_empty()) {
                                streamed_text = true;
                                on_event(PassEvent::Text { block: format!("a{step_idx}"), delta: delta.to_string() });
                            }
                            if state == "DONE"
                                && let Some(u) = su["usage"].as_object()
                            {
                                step_usage_emitted = true;
                                on_event(PassEvent::Usage(Usage {
                                    input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                                    cache_read: u.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0),
                                    cache_write: u.get("cache_write_tokens").and_then(Value::as_u64).unwrap_or(0),
                                    output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                                    cost: u.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                                }));
                            }
                        }
                        Some("tool") => {
                            let call_id = format!("tool-{step_idx}");
                            let raw_name = su["tool_name"].as_str().or_else(|| su["tool_info"]["name"].as_str()).unwrap_or("tool");
                            let (name, args) = normalize_tool_call(raw_name, &su["tool_info"]["parameters"]);
                            if started_tools.insert(call_id.clone()) {
                                on_event(PassEvent::ToolStart { id: call_id.clone(), name: name.clone(), args: args.clone() });
                            }
                            if state == "DONE" {
                                let output = su["tool_info"]["output"].as_str().unwrap_or("").to_string();
                                let is_error =
                                    su["tool_info"]["is_error"].as_bool().unwrap_or(false) || su["error"].as_str().is_some_and(|e| !e.is_empty());
                                on_event(PassEvent::ToolEnd { id: call_id, is_error, output });

                                // If the tool invoked `ghost ask`, register the question and end this turn cleanly.
                                if let Some(q) = read_pending_question(&question_path)
                                    && (input.ask)(&q.text, &q.options).is_ok()
                                {
                                    let formatted = format_question_markdown(&q);
                                    on_event(PassEvent::Text { block: format!("q{step_idx}"), delta: formatted });
                                    saw_question = true;
                                    kill_process_group(pid);
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some("result") => {
                    let res = &event["result"];
                    if let Some(cid) = res["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                        write_session_id(&input.cwd, cid);
                    }
                    if !step_usage_emitted && let Some(u) = res["usage"].as_object() {
                        on_event(PassEvent::Usage(Usage {
                            input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                            cache_read: u.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0),
                            cache_write: u.get("cache_write_tokens").and_then(Value::as_u64).unwrap_or(0),
                            output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                            cost: u.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                        }));
                    }
                    let status = res["status"].as_str().unwrap_or("SUCCESS");
                    if status != "SUCCESS" {
                        let msg = res["error"]
                            .as_str()
                            .or_else(|| res["message"].as_str())
                            .or_else(|| res["response"].as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("The agent turn failed.");
                        result_error = Some(msg.to_string());
                    } else if !streamed_text && let Some(resp) = res["response"].as_str().filter(|s| !s.is_empty()) {
                        streamed_text = true;
                        on_event(PassEvent::Text { block: "final".to_string(), delta: resp.to_string() });
                    }
                }
                Some("error") => {
                    let msg = event["error"]
                        .as_str()
                        .or_else(|| event["error"]["message"].as_str())
                        .or_else(|| event["message"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("The agent returned an error.");
                    result_error = Some(msg.to_string());
                }
                _ => {}
            }
        }

        let exit = child.wait();
        let _ = stderr_thread.join();

        if saw_question || input.abort.is_aborted() {
            return Ok(saw_question);
        }
        if let Some(err) = result_error {
            return Err(err);
        }
        // Final check in case `ghost ask` was written just before exit without a tool step.
        if let Some(q) = read_pending_question(&question_path)
            && (input.ask)(&q.text, &q.options).is_ok()
        {
            let formatted = format_question_markdown(&q);
            on_event(PassEvent::Text { block: "q-final".to_string(), delta: formatted });
            return Ok(true);
        }
        match exit {
            Ok(status) if status.success() => Ok(false),
            Ok(status) => {
                let err_text = stderr_tail.lock().unwrap().trim().to_string();
                let why = if !err_text.is_empty() {
                    err_text.lines().last().unwrap_or(&err_text).trim().to_string()
                } else {
                    format!("`agy` exited with status {}.", status.code().map_or_else(|| "signal".to_string(), |c| c.to_string()))
                };
                Err(why)
            }
            Err(e) => Err(format!("Failed waiting for `agy`: {e}")),
        }
    }
}

impl Answerer for AgyAnswerer {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let Some(agent) = find_agent(&self.env) else {
            return Err(NO_MODEL.to_string());
        };
        let chosen = self.named.lock().unwrap().clone();
        let existing_session = read_session_id(&input.cwd);
        let build_prompt = |include_persona: bool| -> String {
            if include_persona && !input.persona.trim().is_empty() {
                format!("<ghost-instructions>\n{}\n</ghost-instructions>\n\n{}", input.persona.trim(), input.prompt)
            } else {
                input.prompt.clone()
            }
        };
        let prompt = build_prompt(existing_session.is_none());
        match self.run_once(&agent, chosen.as_deref(), existing_session.as_deref(), &prompt, input, on_event) {
            Ok(_) => Ok(()),
            Err(err) if existing_session.is_some() && looks_like_missing_conversation(&err) && !input.abort.is_aborted() => {
                // Stale or cleaned `agy` conversation id: start fresh transparently once.
                remove_session_id(&input.cwd);
                let fresh_prompt = build_prompt(true);
                self.run_once(&agent, chosen.as_deref(), None, &fresh_prompt, input, on_event).map(|_| ())
            }
            Err(err) => Err(err),
        }
    }

    fn answering(&self) -> Option<Answering> {
        find_agent(&self.env)?;
        let chosen = self.named.lock().unwrap().clone();
        let name = match &chosen {
            Some(id) => self.display_name_for(id),
            None => "agy".to_string(),
        };
        Some(Answering { cloud: true, name: Some(name), context: None, chosen })
    }

    fn choose_model(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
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
            let dir = std::env::temp_dir().join(format!("ghost-agy-turn-{}", crate::random::uuid()));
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

    #[test]
    fn streams_agy_events_persists_session_and_resumes_next_turn() {
        let scratch = Scratch::new();
        let args_log = scratch.0.join("args.log");
        let stub = write_script(
            &scratch.0,
            "fake-agy",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
if [ "$1" = "models" ]; then
  printf 'gemini-4-neon-high\tGemini 4 Neon (High)\n'
  exit 0
fi
printf '%s\n' '{{"event":"init","conversation_id":"conv-123"}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"conversation_id":"conv-123","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"echo hi","toolSummary":"Say hi"}}}}}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"conversation_id":"conv-123","step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"echo hi","toolSummary":"Say hi"}},"output":"hi\n"}}}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"conversation_id":"conv-123","step_index":2,"state":"ACTIVE","step_type":"agent_response","thinking_delta":"Checking. ","text_delta":"Hello "}}}}'
printf '%s\n' '{{"event":"step_update","step_update":{{"conversation_id":"conv-123","step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"world!","usage":{{"input_tokens":100,"cache_read_tokens":40,"output_tokens":12}}}}}}'
printf '%s\n' '{{"event":"result","result":{{"conversation_id":"conv-123","status":"SUCCESS","response":"Hello world!"}}}}'
"#,
                args_log.display()
            ),
        );

        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let answerer = AgyAnswerer::new(env.clone(), scratch.0.clone(), Some("gemini-4-neon-high".into()), None);
        let ans = answerer.answering().unwrap();
        assert!(ans.cloud);
        assert_eq!(ans.name.as_deref(), Some("Gemini 4 Neon (High)"));
        assert_eq!(ans.chosen.as_deref(), Some("gemini-4-neon-high"));

        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let mut events = Vec::new();
        let input = PassInput {
            prompt: "First turn".into(),
            persona: "Be concise.".into(),
            cwd: conv.clone(),
            env: env.clone(),
            abort: Abort::new(),
            ask: Arc::new(|_, _| Ok(())),
        };
        answerer.turn(&input, &mut |ev| events.push(ev)).unwrap();
        assert_eq!(read_session_id(&conv).as_deref(), Some("conv-123"));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolStart { name, .. } if name == "bash")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::ToolEnd { output, is_error: false, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Thinking { delta, .. } if delta == "Checking. ")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "Hello ")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Text { delta, .. } if delta == "world!")));
        assert!(events.iter().any(|e| matches!(e, PassEvent::Usage(u) if u.input == 100 && u.cache_read == 40 && u.output == 12)));

        // Second turn resumes `conv-123` without resending `<ghost-instructions>`.
        let input2 = PassInput { prompt: "-leading-dash".into(), ..input };
        answerer.turn(&input2, &mut |_| {}).unwrap();
        let logged = std::fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("<ghost-instructions>"), "{logged}");
        assert!(logged.contains("--conversation conv-123 --print=-leading-dash"), "{logged}");
    }

    #[test]
    fn picks_up_ghost_question_file_and_ends_turn_cleanly() {
        let scratch = Scratch::new();
        let stub = write_script(
            &scratch.0,
            "fake-agy-ask",
            r#"#!/bin/sh
printf '%s\n' '{"event":"init","conversation_id":"conv-ask"}'
printf '%s\n' '{"text":"Which pier?","options":[{"label":"North pier","description":"Fast ferry"},{"label":"South pier"}]}' > "$GHOST_QUESTION"
printf '%s\n' '{"event":"step_update","step_update":{"conversation_id":"conv-ask","step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ghost ask"},"output":"ok"}}}'
sleep 5
"#,
        );
        let env = Env::from([("GHOST_AGENT".into(), stub.to_string_lossy().into_owned()), ("PATH".into(), "/usr/bin:/bin".into())]);
        let answerer = AgyAnswerer::new(env.clone(), scratch.0.clone(), None, None);
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let asked = Arc::new(Mutex::new(None::<(String, Vec<QuestionOption>)>));
        let asked_cb = asked.clone();
        let mut texts = String::new();
        let input = PassInput {
            prompt: "Which pier?".into(),
            persona: String::new(),
            cwd: conv,
            env,
            abort: Abort::new(),
            ask: Arc::new(move |text, opts| {
                *asked_cb.lock().unwrap() = Some((text.to_string(), opts.to_vec()));
                Ok(())
            }),
        };
        answerer
            .turn(&input, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    texts.push_str(&delta);
                }
            })
            .unwrap();
        let (q_text, opts) = asked.lock().unwrap().clone().expect("question recorded");
        assert_eq!(q_text, "Which pier?");
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].label, "North pier");
        assert!(texts.contains("Which pier?") && texts.contains("1. North pier: Fast ferry"));
    }

    #[test]
    fn parses_agy_models_output() {
        let sample = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let listed = parse_agy_models(sample);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0], ListedAgentModel { id: "gemini-4-neon-high".into(), name: "Gemini 4 Neon (High)".into() });
        assert_eq!(listed[1], ListedAgentModel { id: "claude-opus-5-5-high".into(), name: "Claude Opus 5.5 (High)".into() });
    }
}
