//! One turn answered through pi, the agent harness Omarchy installs
//! (CONTRACTS.md "What answers"): one `pi` process a pass, given the ghost's
//! whole prompt, its two tools and the conversation so far, and nothing of
//! pi's own (`pi_extension.ts`). It answers on a model
//! Omarchy's engine has set up on this machine; or, where the owner chose a
//! cloud model, on the model pi is set to. Ghost keeps the
//! conversation; pi is handed it anew each pass and keeps nothing.
use crate::abort::Abort;
use crate::omarchy_engine::Engine;
use crate::process::{ProcessOptions, run_process};
use crate::sidecars::QuestionOption;
use crate::turn::{Answerer, Answering, NO_MODEL, PassEvent, PassInput, PassTools, characters, local_tools};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const EXTENSION: &str = include_str!("pi_extension.ts");
/// The latest output a running command shows: more than any card displays.
const LATEST_CHARS: usize = 4_000;
/// pi with nothing of its own: no extensions but the ghost's, no skills,
/// context files, prompt templates, servers, themes or start-up fetches, and no
/// tools but those the extension declares.
const BARE: [&str; 8] =
    ["--no-extensions", "--no-skills", "--no-context-files", "--no-prompt-templates", "--no-mcp", "--no-themes", "--offline", "--no-builtin-tools"];

/// pi's settings where a model on this machine answers, in place of the owner's own for pi, which it then needs none of: a
/// long conversation is read for minutes before the first token, and pi gives a request five; and a request this
/// machine's own server failed is not asked again, as one a provider far away dropped is.
/// Where a pass's extension says which model pi answers on.
const SEEN: &str = "model.json";
/// What pi is started on when a pass has no prompt of its own; the model is not sent it.
const RESUME: &str = "Continue.";
const LOCAL_SETTINGS: &str = r#"{"httpIdleTimeoutMs":"disabled","retry":{"enabled":false}}"#;

/// The cloud model pi last said it answers on, tied to a generation counter that
/// advances whenever `choose_cloud` changes the owner's model choice.
struct Seen {
    generation: u64,
    /// None until pi is asked, and after the choice changes; `Some(None)` when pi named none.
    model: Option<Option<(String, u64)>>,
}

/// pi, as what answers turns.
pub struct PiAnswerer {
    /// The owner chose a cloud model: pi answers on the model it is set to, and what a turn holds leaves the machine.
    pub cloud: AtomicBool,
    /// The cloud model the owner named, given to pi as its own `--model`; None, pi answers on the model it is set to.
    pub named: Mutex<Option<String>>,
    /// Omarchy's engine: a text model set up with it is the model on this machine.
    pub engine: Option<Engine>,
    /// The pi executable.
    pi: String,
    /// Where each pass keeps its files while it runs; they hold the prompt and the conversation.
    scratch: PathBuf,
    /// What a completion runs with; a turn brings its own.
    env: crate::env::Env,
    /// Cached model name and context from pi, guarded against stale passes after a mid-turn switch.
    seen: Mutex<Seen>,
}

/// A model on this machine, as pi is pointed at it.
struct Served {
    /// pi's way to it, as Omarchy's engine gives it: the extension, the provider and the model.
    overlay: crate::omarchy_engine::Overlay,
}

/// A pass's files, gone with it.
struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a command printed, out of the `<output>` the extension put it in (`turn::printed`, undone).
fn unprinted(text: &str) -> String {
    let Some(inner) = text.strip_prefix("<output>\n").and_then(|text| text.strip_suffix("\n</output>")) else { return text.to_string() };
    let mut plain = String::with_capacity(inner.len());
    let mut from = 0;
    for (at, _) in inner.match_indices("<\\/") {
        if inner.as_bytes()[at + 3..].get(..6).is_some_and(|tag| tag.eq_ignore_ascii_case(b"output")) {
            plain.push_str(&inner[from..at]);
            plain.push_str("</");
            from = at + 3;
        }
    }
    plain.push_str(&inner[from..]);
    plain
}

/// The text of a tool's result, or of a message's content.
fn said(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|part| part["text"].as_str()).collect(),
        _ => String::new(),
    }
}

/// The conversation so far as a pi session (pi's docs/session-format.md), from
/// the chat messages it is kept as (`turn::conversation_messages`). Each
/// message is written as pi itself holds one, so that pi sends the model the
/// same bytes it sent when the message was new, and the model's server reads
/// only what it has not read.
pub(crate) fn session(history: &[Value], cwd: &Path) -> String {
    const WHEN: &str = "2000-01-01T00:00:00.000Z";
    let text = |text: &str| json!([{ "type": "text", "text": text }]);
    let nothing = json!({ "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } });
    let mut lines = vec![json!({ "type": "session", "version": 3, "id": "ghost", "timestamp": WHEN, "cwd": cwd })];
    // The tool each call named, for its result.
    let mut named: HashMap<String, String> = HashMap::new();
    for message in history {
        let content = message["content"].as_str().unwrap_or_default();
        let entry = match message["role"].as_str() {
            Some("user") => json!({ "role": "user", "content": text(content), "timestamp": 0 }),
            Some("assistant") => {
                let mut parts = if content.is_empty() { Vec::new() } else { vec![json!({ "type": "text", "text": content })] };
                let calls = message.get("tool_calls").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
                for call in calls {
                    let (id, name) = (call["id"].as_str().unwrap_or_default(), call["function"]["name"].as_str().unwrap_or_default());
                    named.insert(id.to_string(), name.to_string());
                    let arguments =
                        call["function"]["arguments"].as_str().and_then(|raw| serde_json::from_str::<Value>(raw).ok()).unwrap_or_else(|| json!({}));
                    parts.push(json!({ "type": "toolCall", "id": id, "name": name, "arguments": arguments }));
                }
                json!({
                    "role": "assistant", "content": parts, "api": "openai-completions", "provider": "ghost", "model": "ghost",
                    "usage": nothing, "stopReason": if calls.is_empty() { "stop" } else { "toolUse" }, "timestamp": 0,
                })
            }
            Some("tool") => {
                let id = message["tool_call_id"].as_str().unwrap_or_default();
                json!({ "role": "toolResult", "toolCallId": id, "toolName": named.get(id).map_or("bash", String::as_str), "content": text(content), "isError": false, "timestamp": 0 })
            }
            _ => continue,
        };
        let parent = if lines.len() == 1 { Value::Null } else { json!(format!("{:08x}", lines.len() - 2)) };
        lines.push(json!({ "type": "message", "id": format!("{:08x}", lines.len() - 1), "parentId": parent, "timestamp": WHEN, "message": entry }));
    }
    lines.iter().map(|line| format!("{line}\n")).collect()
}

/// What pi said went wrong, as a turn reports it: a request that was more
/// than the model's context starts as `turn::NO_FIT` does, so the next
/// turn starts with a handoff. Otherwise the provider's own explanation is
/// said where it gave one, and pi's words where it did not, without a stack.
fn failure(message: &str) -> String {
    let lower = message.to_lowercase();
    let message = message.split("; stack=").next().unwrap_or(message).trim();
    if lower.contains("context") && ["exceed", "too long", "too large", "n_ctx", "overflow"].iter().any(|sign| lower.contains(sign)) {
        format!("{} ({message}).", crate::turn::NO_FIT)
    } else {
        // A provider's refusal comes as its status and a JSON body: what it says is in the body's `message`.
        let said = message.find('{').and_then(|at| serde_json::from_str::<Value>(&message[at..]).ok()).and_then(|body| {
            let text = body["error"]["message"].as_str().or_else(|| body["message"].as_str())?.trim().to_string();
            (!text.is_empty()).then_some(text)
        });
        said.unwrap_or_else(|| message.to_string())
    }
}

/// What a cloud model's failure is followed by: the model and the sign in are pi's, so the way out is pi's commands.
/// A conversation that is too long is not helped by either, and a model on this machine is Omarchy's to set up.
pub(crate) const WAY_OUT: &str = "To use another model, run `ghost model <provider>/<model>` (`ghost model list` shows them). To sign in to a provider, run `ghost model login <provider>`.";

fn with_way_out(failed: String, cloud: bool) -> String {
    if cloud && !failed.starts_with(crate::turn::NO_FIT) { format!("{failed}\n\n{WAY_OUT}") } else { failed }
}

/// pi's word that it is asking again (`auto_retry_start`), as a turn says it: "Retrying, 2 of 3: 529 overloaded".
fn retrying(event: &Value) -> String {
    let count = match (event["attempt"].as_u64(), event["maxAttempts"].as_u64()) {
        (Some(attempt), Some(most)) => format!(", {attempt} of {most}"),
        (Some(attempt), None) => format!(", {attempt}"),
        _ => String::new(),
    };
    let why = failure(event["errorMessage"].as_str().unwrap_or_default().trim());
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    if why.is_empty() { format!("Retrying{count}…") } else { format!("Retrying{count}: {}", crate::text::prefix(&why, 160)) }
}

/// How many tokens a request was, in a llama.cpp server's refusal of one longer than its context, as pi passes it on.
fn asked_tokens(error: &str) -> Option<u64> {
    let refusal = serde_json::from_str::<Value>(&error[error.find('{')?..]).ok()?;
    refusal["n_prompt_tokens"].as_u64().or_else(|| refusal["error"]["n_prompt_tokens"].as_u64())
}

/// What a pass has come to, as pi's events tell it.
struct Reading<'a> {
    input: &'a PassInput,
    /// Ends pi alone: a question put to the owner ends the turn.
    stop: Abort,
    /// A line still arriving.
    partial: String,
    /// The assistant messages so far: each is a round.
    round: usize,
    /// Each call's name and arguments, from its start to its end.
    calls: HashMap<String, (String, Value)>,
    /// The size of everything the model has been sent and has said, in characters.
    characters: usize,
    /// The error the last assistant message ended in.
    error: Option<String>,
    asked: bool,
    /// A `question` call the model is still writing: its arguments so far.
    writing: Option<String>,
    /// The question's block in the reply, and what of it was shown while it was written.
    shown: Option<(String, String)>,
}

/// What a `question` call shows the owner, as far as its arguments have been written: what they must read to
/// decide, where the call has any, and under it the question.
///
/// Nothing is shown before it is known what comes first. A preview is shown above its question, so a question
/// written first waits for the call to end: a preview may still follow it.
fn asked_so_far(arguments: &str) -> String {
    match (key(arguments, "preview"), key(arguments, "question")) {
        (Some(preview), question) if question.is_none_or(|question| preview < question) => {
            asked(&written_so_far(arguments, "preview"), &written_so_far(arguments, "question"))
        }
        _ => String::new(),
    }
}

/// Where an argument's value starts, after its key and colon: the key, and not the same word inside another value.
fn key(arguments: &str, name: &str) -> Option<usize> {
    let quoted = format!("\"{name}\"");
    arguments.match_indices(&quoted).find_map(|(at, _)| {
        let after = &arguments[at + quoted.len()..];
        let value = after.trim_start().strip_prefix(':')?;
        Some(arguments.len() - value.len())
    })
}

/// A question under its preview, as the reply shows them.
fn asked(preview: &str, question: &str) -> String {
    match (preview.trim().is_empty(), question.is_empty()) {
        (true, _) => question.to_string(),
        // Space at its end is held back until what follows it is known.
        (false, true) => preview.trim_end().to_string(),
        (false, false) => format!("{}\n\n{question}", preview.trim_end()),
    }
}

/// The question in a `question` call's arguments as far as they have been written: JSON that may stop anywhere.
#[cfg(test)]
fn question_so_far(arguments: &str) -> String {
    written_so_far(arguments, "question")
}

/// A string argument of a call as far as it has been written: JSON that may stop anywhere.
fn written_so_far(arguments: &str, name: &str) -> String {
    let Some(value) = key(arguments, name).and_then(|at| arguments[at..].trim_start().strip_prefix('"')) else { return String::new() };
    // Up to the quote that ends it, or to where the writing has got.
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
    // An escape cut short is not text yet: back off to before it until what is left reads.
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

impl Reading<'_> {
    fn chunk(&mut self, chunk: &str, on_event: &mut dyn FnMut(PassEvent)) {
        self.partial.push_str(chunk);
        let buf = std::mem::take(&mut self.partial);
        let mut pos = 0;
        while let Some(rel) = buf[pos..].find('\n') {
            let line = buf[pos..pos + rel].trim_end();
            if !line.is_empty()
                && let Ok(event) = serde_json::from_str::<Value>(line)
            {
                self.event(&event, on_event);
            }
            pos += rel + 1;
        }
        if pos < buf.len() {
            self.partial.push_str(&buf[pos..]);
        }
    }

    fn finish(&mut self, on_event: &mut dyn FnMut(PassEvent)) {
        let tail = std::mem::take(&mut self.partial);
        let line = tail.trim();
        if !line.is_empty()
            && let Ok(event) = serde_json::from_str::<Value>(line)
        {
            self.event(&event, on_event);
        }
    }

    fn event(&mut self, event: &Value, on_event: &mut dyn FnMut(PassEvent)) {
        // Whatever pi goes on to do after a question was put is not the turn's.
        if self.asked {
            return;
        }
        let id = || event["toolCallId"].as_str().unwrap_or_default().to_string();
        match event["type"].as_str().unwrap_or_default() {
            "message_start" if event["message"]["role"] == "assistant" => self.round += 1,
            // pi asks again by itself after a failure that may pass (overloaded, a rate limit, a dropped connection),
            // waiting longer each time. It says so, and so does the turn: a notice, as the model's loading is.
            "auto_retry_start" => on_event(PassEvent::Thinking { block: "load".to_string(), delta: retrying(event) }),
            "message_update" => {
                let update = &event["assistantMessageEvent"];
                // A question's preview is shown as it is written, like anything else the ghost says, and the question under it.
                if update["type"] == "toolcall_start" {
                    self.writing = (update["toolName"] == "question").then(String::new);
                    if self.writing.is_some() {
                        self.shown = Some((format!("q{}-{}", self.round, update["contentIndex"]), String::new()));
                    }
                }
                let Some(delta) = update["delta"].as_str().filter(|delta| !delta.is_empty()) else { return };
                if update["type"] == "toolcall_delta" {
                    if let (Some(written), Some((block, shown))) = (&mut self.writing, &mut self.shown) {
                        written.push_str(delta);
                        let asked = asked_so_far(written);
                        if let Some(more) = asked.strip_prefix(shown.as_str()).filter(|more| !more.is_empty()) {
                            on_event(PassEvent::Text { block: block.clone(), delta: more.to_string() });
                            *shown = asked;
                        }
                    }
                    return;
                }
                let block = format!("r{}", self.round);
                match update["type"].as_str() {
                    Some("text_delta") => {
                        self.characters += delta.len();
                        on_event(PassEvent::Text { block, delta: delta.to_string() });
                    }
                    Some("thinking_delta") => on_event(PassEvent::Thinking { block, delta: delta.to_string() }),
                    _ => {}
                }
            }
            "message_end" if event["message"]["role"] == "assistant" => {
                let message = &event["message"];
                self.error = (message["stopReason"] == "error").then(|| message["errorMessage"].as_str().unwrap_or("The model failed.").to_string());
                // A request refused for its length is counted too, so the next turn starts with a handoff.
                if let Some(tokens) = self.error.as_deref().and_then(asked_tokens) {
                    on_event(PassEvent::Context { tokens, characters: self.characters });
                }
                if let Some(tokens) = message["usage"]["totalTokens"].as_u64().filter(|tokens| *tokens > 0) {
                    on_event(PassEvent::Context { tokens, characters: self.characters });
                    let count = |field: &str| message["usage"][field].as_u64().unwrap_or(0);
                    on_event(PassEvent::Usage(crate::turn::Usage {
                        input: count("input"),
                        cache_read: count("cacheRead"),
                        cache_write: count("cacheWrite"),
                        output: count("output"),
                        cost: message["usage"]["cost"]["total"].as_f64().unwrap_or(0.0),
                    }));
                }
            }
            "tool_execution_start" => {
                let name = event["toolName"].as_str().unwrap_or_default().to_string();
                let args = if event["args"].is_object() { event["args"].clone() } else { json!({}) };
                self.characters += args.to_string().len();
                self.calls.insert(id(), (name.clone(), args.clone()));
                on_event(PassEvent::ToolStart { id: id(), name, args });
            }
            "tool_execution_update" => {
                let output = said(&event["partialResult"]["content"]);
                if !output.is_empty() {
                    on_event(PassEvent::ToolUpdate { id: id(), output: crate::text::suffix(&output, LATEST_CHARS).to_string() });
                }
            }
            "tool_execution_end" => {
                let Some((name, args)) = self.calls.remove(&id()) else { return };
                let returned = said(&event["result"]["content"]);
                self.characters += returned.len();
                let mut is_error = event["isError"].as_bool().unwrap_or(false);
                let mut output = unprinted(&returned);
                if name == "question" && !is_error {
                    // The extension has seen to the question's shape; putting it to the owner is ghostd's.
                    let question = args["question"].as_str().unwrap_or_default().trim().to_string();
                    let options: Vec<QuestionOption> =
                        args["options"].as_array().into_iter().flatten().filter_map(QuestionOption::from_json).collect();
                    match (self.input.ask)(&question, &options) {
                        Ok(()) => {
                            // Whatever of the question was not shown as it was written, then its answers, numbered.
                            let (block, shown) = self.shown.take().unwrap_or_else(|| (format!("q-{}", id()), String::new()));
                            let preview = args["preview"].as_str().unwrap_or_default().trim();
                            let whole = asked(preview, &question);
                            let rest = whole.strip_prefix(shown.trim_start()).unwrap_or(if shown.is_empty() { &whole } else { "" });
                            let offered: Vec<String> = options.iter().enumerate().map(|(index, option)| option.line(index)).collect();
                            // The list is a paragraph of its own under the question, which a call between them has already ended.
                            let between = if rest.is_empty() { "" } else { "\n\n" };
                            on_event(PassEvent::Text { block, delta: format!("{rest}{between}{}", offered.join("\n")) });
                        }
                        Err(message) => (is_error, output) = (true, format!("Nothing was asked: {message}")),
                    }
                    self.asked = true;
                    self.stop.abort();
                }
                on_event(PassEvent::ToolEnd { id: id(), is_error, output });
            }
            _ => {}
        }
    }
}

impl PiAnswerer {
    /// Serialized tool declarations, computed once and shared across passes.
    fn tools_json() -> &'static str {
        static TOOLS: OnceLock<String> = OnceLock::new();
        TOOLS.get_or_init(|| local_tools().to_string())
    }

    /// A pass's files, in a directory only the owner reads: the extension, the prompt, the tools as declared, and the conversation so far.
    fn files(&self, persona: &str, history: &[Value], cwd: &Path) -> Result<Files, String> {
        let files = Files(self.scratch.join(crate::random::uuid()));
        let write = |name: &str, text: &str| std::fs::write(files.0.join(name), text);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&files.0)
            .and_then(|()| write("ghost.ts", EXTENSION))
            .and_then(|()| write("prompt", persona))
            .and_then(|()| write("tools.json", Self::tools_json()))
            .and_then(|()| write("session.jsonl", &session(history, cwd)))
            .and_then(|()| std::fs::create_dir(files.0.join("agent")))
            .and_then(|()| write("agent/settings.json", LOCAL_SETTINGS))
            .map_err(|error| format!("pi's files could not be written in {}: {error}", self.scratch.display()))?;
        Ok(files)
    }

    pub fn new(pi: &str, scratch: PathBuf, env: crate::env::Env) -> Self {
        Self {
            cloud: AtomicBool::new(false),
            named: Mutex::new(None),
            engine: None,
            pi: pi.to_string(),
            scratch,
            env,
            seen: Mutex::new(Seen { generation: 0, model: None }),
        }
    }

    /// Run pi once on `prompt`, in `cwd`, until it ends or `abort` ends it; `on_output` gets what it prints.
    /// `served` is the model on this machine that answers; None, pi answers on the model it is set to.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        files: &Files,
        tools: bool,
        prompt: &str,
        cwd: &Path,
        env: &crate::env::Env,
        served: Option<&Served>,
        abort: &Abort,
        on_output: impl FnMut(&str),
    ) -> Result<(), String> {
        let file = |name: &str| files.0.join(name).to_string_lossy().into_owned();
        let (extension, session, agent) = (file("ghost.ts"), file("session.jsonl"), file("agent"));
        // The owner's named cloud model is pi's to find: its own `--model`, by its own name for it.
        let named = served.is_none().then(|| self.named.lock().unwrap().clone()).flatten();
        let mut argv =
            vec![self.pi.as_str(), "--print", "--mode", if tools { "json" } else { "text" }, "--extension", &extension, "--session", &session];
        argv.extend(BARE);
        if !tools {
            argv.push("--no-tools");
        }
        let mut env = env.clone();
        env.insert("GHOST_PI_PROMPT".to_string(), file("prompt"));
        env.insert("GHOST_PI_TOOLS".to_string(), file("tools.json"));
        env.insert("GHOST_PI_SEEN".to_string(), file(SEEN));
        if let Some(Served { overlay }) = served {
            // Ghost's extension is told only that the model is on the owner's own machines; the engine's wires pi to it.
            env.insert("GHOST_PI_LOCAL".to_string(), "1".to_string());
            argv.extend(["--extension", &overlay.extension, "--provider", &overlay.provider, "--model", &overlay.model, "--agent-dir", &agent]);
        }
        if let Some(named) = &named {
            argv.extend(["--model", named]);
        }
        // The prompt goes in by stdin: an argument has a length it cannot pass.
        let exit = run_process(
            ProcessOptions { argv: &argv, cwd, env: &env, abort, timeout: None, stdin: Some(prompt), merge_stderr: false, tick: false },
            on_output,
        );
        if let Some(error) = exit.spawn_error {
            return Err(format!("pi could not start ({}): {error}", self.pi));
        }
        if exit.code != Some(0) && !abort.is_aborted() {
            let stderr = exit.stderr.trim();
            return Err(if stderr.is_empty() { format!("pi ended with status {:?}.", exit.code.or(exit.signal)) } else { failure(stderr) });
        }
        Ok(())
    }

    /// What answers, held for as long as `answer` takes: None where the owner chose a cloud model; else the model
    /// Omarchy's engine has set up. `on_loading` is told when a model has to load first.
    /// A cloud model is never fallen back to: with no model here and none chosen, nothing answers.
    fn with_model<T>(
        &self,
        on_loading: Option<&dyn Fn()>,
        abort: &Abort,
        answer: impl FnOnce(Option<&Served>) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.cloud.load(Ordering::SeqCst) {
            return answer(None);
        }
        if let Some((engine, model)) = self.engine.as_ref().and_then(|engine| Some((engine, engine.model()?))) {
            let (overlay, _held) = engine.acquire(&model, on_loading, abort)?;
            return answer(Some(&Served { overlay }));
        }
        Err(NO_MODEL.to_string())
    }

    /// The model pi said it answers on, in the file a pass's extension leaves.
    fn said(files: &Files) -> Option<(String, u64)> {
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(files.0.join(SEEN)).ok()?).ok()?;
        Some((seen["name"].as_str().filter(|name| !name.is_empty())?.to_string(), seen["context"].as_u64()?))
    }

    /// The cloud model pi is set to, asked of pi once (it starts, says, and ends, with no request made) and
    /// kept until a pass says otherwise or the owner's choice changes.
    fn cloud_model(&self) -> Option<(String, u64)> {
        let generation = {
            let seen = self.seen.lock().unwrap();
            if let Some(model) = &seen.model {
                return model.clone();
            }
            seen.generation
        };
        let files = self.files("", &[], &self.scratch).ok()?;
        let mut env = self.env.clone();
        env.insert("GHOST_PI_PROBE".to_string(), "1".to_string());
        let asked = self.run(&files, false, "", &files.0, &env, None, &Abort::new(), |_| {});
        let probed = Self::said(&files);
        // A pi that could not start is asked again next time; ignore results superseded by `choose_cloud`.
        if asked.is_ok() || probed.is_some() {
            let mut seen = self.seen.lock().unwrap();
            if seen.generation == generation {
                seen.model = Some(probed.clone());
            } else {
                return seen.model.clone().flatten();
            }
        }
        probed
    }
}

impl Answerer for PiAnswerer {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let files = self.files(input.persona.trim_end(), &input.history, &input.cwd)?;
        let (stop, _linked) = input.abort.child();
        let mut reading = Reading {
            input,
            stop: stop.clone(),
            partial: String::new(),
            round: 0,
            calls: HashMap::new(),
            characters: input.persona.len() + characters(&input.history) + input.prompt.len(),
            error: None,
            asked: false,
            writing: None,
            shown: None,
        };
        // Said before the wait, so the owner sees why nothing is happening yet.
        let events = std::cell::RefCell::new(on_event);
        let loading = || (events.borrow_mut())(PassEvent::Thinking { block: "load".to_string(), delta: "Loading the local model…".to_string() });
        // With no prompt the pass goes on from the conversation's last message, the owner's answer to a question
        // as that call's result: pi starts only on a prompt, so it is given one the extension keeps from the model.
        let (prompt, mut env) = (if input.prompt.is_empty() { RESUME } else { &input.prompt }, input.env.clone());
        if input.prompt.is_empty() {
            env.insert("GHOST_PI_RESUME".to_string(), RESUME.to_string());
        }
        match &input.tools {
            PassTools::Turn => drop(env.insert("GHOST_PI_HINT".to_string(), "1".to_string())),
            PassTools::Notes(dir) => drop(env.insert("GHOST_PI_NOTES".to_string(), dir.to_string_lossy().into_owned())),
        }
        let mut was_cloud = false;
        let ran = self.with_model(Some(&loading), &stop, |served| {
            was_cloud = served.is_none();
            let generation = self.seen.lock().unwrap().generation;
            let ran = self.run(&files, true, prompt, &input.cwd, &env, served, &stop, |chunk| reading.chunk(chunk, &mut **events.borrow_mut()));
            reading.finish(&mut **events.borrow_mut());
            // The owner may have set pi to another model since it was last asked;
            // keep what this pass saw only if the choice did not change while it ran.
            if served.is_none()
                && let Some(said) = Self::said(&files)
            {
                let mut seen = self.seen.lock().unwrap();
                if seen.generation == generation {
                    seen.model = Some(Some(said));
                }
            }
            ran
        });
        if reading.asked {
            return Ok(());
        }
        ran?;
        reading.error.map_or(Ok(()), |error| Err(with_way_out(failure(&error), was_cloud)))
    }

    fn complete(&self, prompt: &str, abort: &Abort) -> Result<String, String> {
        const MAX_COMPLETE_BYTES: usize = 2 * 1024 * 1024;
        let files = self.files("", &[], &self.scratch)?;
        let mut answer = String::new();
        self.with_model(None, abort, |served| {
            self.run(&files, false, prompt, &files.0, &self.env, served, abort, |chunk| {
                if answer.len() < MAX_COMPLETE_BYTES {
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
            })
        })?;
        Ok(answer.trim().to_string())
    }

    fn answering(&self) -> Option<Answering> {
        if self.cloud.load(Ordering::SeqCst) {
            let (name, context) = self.cloud_model().unzip();
            return Some(Answering { cloud: true, name, context, chosen: self.named.lock().unwrap().clone() });
        }
        if let Some(model) = self.engine.as_ref().and_then(Engine::model) {
            return Some(Answering { cloud: false, name: Some(model.name), context: Some(model.context), chosen: None });
        }
        None
    }

    fn choose_cloud(&self, cloud: bool, named: Option<String>) {
        let mut seen = self.seen.lock().unwrap();
        self.cloud.store(cloud, Ordering::SeqCst);
        *self.named.lock().unwrap() = named.filter(|_| cloud);
        seen.generation += 1;
        seen.model = None;
    }
}

#[cfg(test)]
#[path = "pi_turn_tests.rs"]
pub(crate) mod tests;
