//! What a turn is made of, whatever answers it (CONTRACTS.md "What answers"):
//! a pass's input and events, the ghost's two tools as they are declared, and
//! the conversation so far as the chat messages it is handed on as. Ghost runs
//! the pass over `@earendil-works/pi-ai` (`provider_turn.rs`).
use crate::abort::Abort;
use crate::conversation_log::{AssistantPart, LogEntry, Origin};
use crate::env::Env;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// What a pass says and does, as it happens.
#[derive(Clone, Debug, PartialEq)]
pub enum PassEvent {
    Text {
        block: String,
        delta: String,
    },
    Thinking {
        block: String,
        delta: String,
    },
    ToolStart {
        id: String,
        name: String,
        args: Value,
    },
    /// The latest of what a still-running tool has printed.
    ToolUpdate {
        id: String,
        output: String,
    },
    /// A call ended: all it returned, as the model is given it.
    ToolEnd {
        id: String,
        is_error: bool,
        output: String,
    },
    /// How much of the model's context the conversation fills after a round,
    /// as the server counted it, and how many characters those tokens were.
    Context {
        tokens: u64,
        characters: usize,
    },
    /// What a request to the model cost, as its server counted it.
    Usage(Usage),
}

/// The tokens of one request to the model, or of several added up: read new, read from the provider's cache,
/// written to it, and written by the model; and what they cost in dollars, where the catalog knows the model's prices.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub cost: f64,
}

pub struct PassInput {
    /// What this pass answers: the owner's message, or a hook's feedback.
    pub prompt: String,
    /// The conversation before it, as chat messages (`conversation_messages`).
    pub history: Vec<Value>,
    /// The ghost's whole system prompt.
    pub persona: String,
    /// The conversation's directory, where commands run.
    pub cwd: PathBuf,
    pub env: Env,
    pub abort: Abort,
    /// Puts a question to the owner in this conversation (the `question` tool).
    pub ask: Ask,
    /// The tools the pass has.
    pub tools: PassTools,
}

/// The tools a pass has: a handoff's own has no shell and no question.
#[derive(Clone, Debug, PartialEq)]
pub enum PassTools {
    /// A turn's: the shell and the question.
    Turn,
    /// A handoff's: `read`, `edit` and `write`, on the files of this directory alone.
    Notes(PathBuf),
}

/// The question and the answers offered; an error is said to the model.
pub type Ask = std::sync::Arc<dyn Fn(&str, &[crate::sidecars::QuestionOption]) -> Result<(), String> + Send + Sync>;

/// What a turn would be answered by, for a client to name and the conversation to be bound by.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answering {
    /// A cloud model: what a turn holds leaves the machine.
    pub cloud: bool,
    /// What the model is called, where that is known.
    pub name: Option<String>,
    /// Its context in tokens, where that is known.
    pub context: Option<u64>,
    /// The cloud model the owner named (`<provider>/<model>`); None when a model on this machine answers.
    pub chosen: Option<String>,
}

/// What a turn ends in where nothing can answer it.
pub const NO_MODEL: &str = "No model answers on this machine: set one up with `omarchy models use best text`, or choose a cloud model with `ghost model <provider>/<model>` (`ghost model login` to sign in).";

/// What answers a ghost's turns and its hooks' completions.
pub trait Answerer: Send + Sync {
    /// One pass; an error is the message the turn reports.
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String>;
    /// One completion with no persona, conversation, or tools.
    fn complete(&self, prompt: &str, abort: &Abort) -> Result<String, String>;
    /// What a turn would be answered by now; None, nothing here can answer one.
    fn answering(&self) -> Option<Answering> {
        Some(Answering::default())
    }
    /// The owner's choice: `None` for a model on this machine, or `Some("<provider>/<model>")` for a cloud model.
    fn choose_cloud(&self, _named: Option<String>) {}
    /// What decision model would classify requests now; None, none is available.
    fn deciding(&self) -> Option<Answering> {
        None
    }
    /// The owner's decision model choice: `None` for local auto-detection, or `Some("<provider>/<model>")`.
    fn choose_decision(&self, _named: Option<String>) {}
    /// Run a structured decision-model classification over one item or a batch.
    fn decide(&self, _request: &crate::decision::DecisionRequest, _abort: &Abort) -> Result<crate::decision::DecisionResponse, String> {
        Err(crate::decision::NO_DECISION_MODEL.to_string())
    }
}

/// The tools, as the chat API is told of them: `bash` with no description,
/// since its name and its `command` say what it is, and a `description` of the
/// call that the bar and the page show the owner in place of the command (the
/// command stays in `ghost show`), and `question` in the
/// name and shape of pi's own, which models have met, with one description: where the recommendation goes. Every description is
/// sent with every request, so each is in the prompt budget (`prompt_policy.rs`).
pub(crate) fn local_tools() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": "bash",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "description": { "type": "string", "description": "What it does, in a few plain words" },
                },
                "required": ["command", "description"],
            },
        },
    }, {
        "type": "function",
        "function": {
            "name": "question",
            "parameters": {
                "type": "object",
                "properties": {
                    "preview": { "type": "string", "description": "The exact text or change to approve" },
                    "question": { "type": "string" },
                    "options": {
                        "type": "array",
                        "description": "Your recommendation first",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string" },
                                "description": { "type": "string" },
                            },
                            "required": ["label"],
                        },
                    },
                },
                "required": ["question", "options"],
            },
        },
    }])
}

/// A call as the owner is shown it while it runs: a `bash` call's
/// description, or else `$` and its command's first line; any other by name.
pub(crate) fn call_shown(name: &str, args: &Value) -> String {
    let line = |key: &str| args.get(key).and_then(Value::as_str).and_then(|text| text.trim().lines().next()).filter(|line| !line.trim().is_empty());
    match (line("description"), line("command")) {
        (Some(description), _) => description.trim().to_string(),
        (None, Some(command)) => format!("$ {command}"),
        (None, None) => name.to_string(),
    }
}

/// The command a `bash` call runs, when its arguments name one.
fn bash_command<'a>(name: &str, args: &'a Value) -> Option<&'a str> {
    args.get("command").and_then(Value::as_str).filter(|command| name == "bash" && !command.trim().is_empty())
}

/// What a command printed, as the model sees it: mail, files and a coding
/// agent's reply are someone else's words, so it goes inside `<output>`,
/// which the Ghost section says is data, and a closing tag inside it cannot
/// end the label early.
pub(crate) fn printed(text: &str) -> String {
    let mut inner = String::with_capacity(text.len());
    let mut from = 0;
    for (at, _) in text.match_indices("</") {
        if text.as_bytes()[at + 2..].get(..6).is_some_and(|tag| tag.eq_ignore_ascii_case(b"output")) {
            inner.push_str(&text[from..at]);
            inner.push_str("<\\/");
            from = at + 2;
        }
    }
    inner.push_str(&text[from..]);
    format!("<output>\n{inner}\n</output>")
}

/// What a call returned, as a chat message: what a command printed is data;
/// what ghostd itself says of a call (no such tool, bad arguments, a question
/// asked or refused, a call with no end recorded) is said bare. The log keeps
/// a call's name and arguments, so a replayed result is the bytes it was
/// first sent as.
fn tool_message(id: &str, name: &str, args: &Value, output: Option<&str>) -> Value {
    let content = match output {
        Some(output) if bash_command(name, args).is_some() => printed(output),
        Some(output) => output.to_string(),
        None => NOT_RECORDED.to_string(),
    };
    json!({ "role": "tool", "tool_call_id": id, "content": content })
}

/// What a handoff's writer is asked, in the background: to bring the ghost's
/// notes (`notes.rs`) up to date, then to write the handoff note that, with
/// them, replaces the conversation. It is sent as the conversation's next
/// message, so a model that keeps what it has read has already read
/// everything before it. `listing` is the notes there are, which the writer
/// has no way to list.
pub fn handoff_prompt(notes_dir: &Path, listing: Option<&str>) -> String {
    let have = listing.map_or_else(|| " ".to_string(), |listing| format!(" The notes are:\n{listing}\n"));
    format!(
        "This conversation is being handed off. Your notes and the handoff note that you write now replace it. First, update your notes with read, edit and write, which work only on the files of {}. The owner reads them too. Record what matters: what the owner asked for and decided, what you did and found, what is still open, and what you were told to remember. Give exact names, paths, numbers and dates. Update the note that covers a subject; do not write a second. To delete a note, write its file empty.{have}Then reply with only a short handoff note: what you were doing, and what the owner waits for.",
        crate::persona::quoted_path(notes_dir)
    )
}
const HANDOFF_OPENING: &str = "The conversation before this was handed off; `ghost show` prints all of it. Its note:\n\n";
/// The prefix Claude Code and Codex put on a Stop hook's continuation prompt.
const STOP_HOOK_FEEDBACK_PREFIX: &str = "Stop hook feedback:\n";
/// What stands for the result of a call the log has no end for.
const NOT_RECORDED: &str = "(nothing was recorded)";

/// The conversation so far as chat messages, for the turn that continues it:
/// what each side said, and each call the ghost made with what it returned,
/// whole, in the shapes they were first sent in, so the server recognises
/// them and reads only what is new. It grows as long as the model's context
/// permits; a handoff note, once written, stands for everything before it.
/// After a handoff the first message is its note and which notes it wrote, as
/// the log recorded them when the note was written: never as they are now,
/// which would change what the server has already read.
/// Reasoning is not handed on, nor a question's text as the owner was shown
/// it: the `question` call before it already says it. The owner's answer to a
/// question is that call's result.
/// Nothing says what time it is (a model runs `date` unprompted), so no
/// message changes between turns.
pub fn conversation_messages(entries: &[LogEntry]) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::new();
    // The newest handoff note, then everything it does not cover: what was said while it was being written, and since.
    let note = entries.iter().enumerate().rev().find_map(|(index, entry)| match entry {
        LogEntry::Assistant { content, .. } => content.iter().find_map(|part| match part {
            AssistantPart::Handoff { text, covers, notes } => Some(((*covers).min(index), text.as_str(), notes.as_deref())),
            _ => None,
        }),
        _ => None,
    });
    let entries = match note {
        Some((covers, text, notes)) => {
            let notes = notes.map_or_else(String::new, |notes| format!("\n\n{notes}"));
            messages.push(json!({ "role": "user", "content": format!("{HANDOFF_OPENING}{text}{notes}") }));
            &entries[covers..]
        }
        None => entries,
    };
    let say = |messages: &mut Vec<Value>, role: &str, text: String| {
        // Two messages in a row from one side are one message: some chat templates refuse anything else.
        match messages.last_mut().filter(|last| last["role"] == role && last.get("tool_calls").is_none()) {
            Some(last) => last["content"] = json!(format!("{}\n\n{text}", last["content"].as_str().unwrap_or_default())),
            None => messages.push(json!({ "role": role, "content": text })),
        }
    };
    // A question still waiting for its answer: where its call's result is, and what it offered.
    let mut awaiting: Option<(usize, &Value)> = None;
    for entry in entries {
        let waiting = awaiting.take();
        match entry {
            // The owner's next message answers the question the ghost ended on: it is that call's result, as the
            // model expects of the tool, and not a message beside it.
            // What arrived while the owner was away answers nothing: the question still waits for their own words.
            LogEntry::User { text, origin: Some(Origin::Inbox), .. } => {
                awaiting = waiting;
                say(&mut messages, "user", text.clone());
            }
            LogEntry::User { text, origin, .. } if waiting.is_some() && *origin != Some(Origin::Hook) => {
                let (at, arguments) = waiting.expect("a question waits");
                messages[at]["content"] = json!(answered(arguments, text));
            }
            LogEntry::User { text, origin, .. } => {
                say(&mut messages, "user", if *origin == Some(Origin::Hook) { format!("{STOP_HOOK_FEEDBACK_PREFIX}{text}") } else { text.clone() });
            }
            LogEntry::Command { command, output, excluded: false, .. } => {
                say(&mut messages, "user", format!("I ran this myself:\n$ {command}\n{output}"))
            }
            // A handoff's own pass is not handed on: the note stands for it, and what it did only kept the notes.
            LogEntry::Assistant { content, .. } if content.iter().any(|part| matches!(part, AssistantPart::Handoff { .. })) => {}
            LogEntry::Assistant { content, .. } => {
                // One pass may hold several rounds: text, then the calls it made, then text again.
                let mut text = String::new();
                type Call<'a> = (&'a str, &'a str, &'a Value, Option<&'a str>);
                let mut calls: Vec<Call> = Vec::new();
                // The last part was a question put to the owner.
                let mut asked = false;
                let mut open: Option<(&str, &Value)> = None;
                let flush = |messages: &mut Vec<Value>, text: &mut String, calls: &mut Vec<Call>| {
                    if calls.is_empty() {
                        if !text.trim().is_empty() {
                            say(messages, "assistant", std::mem::take(text));
                        }
                        return;
                    }
                    let made: Vec<Value> = calls
                        .iter()
                        .map(|(id, name, arguments, _)| json!({ "id": id, "type": "function", "function": { "name": name, "arguments": arguments.to_string() } }))
                        .collect();
                    messages.push(json!({ "role": "assistant", "content": std::mem::take(text), "tool_calls": made }));
                    for (id, name, arguments, output) in calls.drain(..) {
                        messages.push(tool_message(id, name, arguments, output));
                    }
                };
                for part in content {
                    match part {
                        AssistantPart::Text { .. } if std::mem::take(&mut asked) => {}
                        AssistantPart::Text { text: said } => {
                            open = None;
                            if !calls.is_empty() {
                                flush(&mut messages, &mut text, &mut calls);
                            }
                            if !text.is_empty() {
                                text.push_str("\n\n");
                            }
                            text.push_str(said);
                        }
                        AssistantPart::ToolCall { id, name, arguments, output, failed } => {
                            asked = name == "question" && !failed && output.is_some();
                            open = None;
                            if asked {
                                // The question was shown as it was written, under its preview; the call already says both.
                                for said in ["question", "preview"] {
                                    let said = arguments[said].as_str().unwrap_or_default().trim();
                                    if let Some(before) = text.trim_end().strip_suffix(said).filter(|_| !said.is_empty()) {
                                        text = before.trim_end().to_string();
                                    }
                                }
                                open = Some((id.as_str(), arguments));
                            }
                            calls.push((id, name, arguments, output.as_deref()));
                        }
                        AssistantPart::Thinking { .. }
                        | AssistantPart::Handoff { .. }
                        | AssistantPart::Change { .. }
                        | AssistantPart::Sources { .. } => {}
                    }
                }
                flush(&mut messages, &mut text, &mut calls);
                // The question a pass ended on waits for its answer: the owner's next message.
                awaiting = open.and_then(|(id, arguments)| Some((messages.iter().rposition(|message| message["tool_call_id"] == id)?, arguments)));
            }
            _ => {}
        }
    }
    messages
}

/// What a `question` call returns once the owner has answered, in the words pi's own tool uses.
fn answered(arguments: &Value, answer: &str) -> String {
    let answer = answer.trim();
    let labels = arguments["options"].as_array().into_iter().flatten().filter_map(crate::sidecars::QuestionOption::from_json);
    // An option by its label, as a button gives it, or by its number in the list the owner was shown.
    let numbered = answer.parse::<usize>().ok();
    match labels.enumerate().find(|(index, option)| option.label == answer || numbered == Some(index + 1)) {
        Some((index, option)) => format!("User selected: {}. {}", index + 1, option.label),
        None => format!("User wrote: {answer}"),
    }
}

fn size(message: &Value) -> usize {
    message["content"].as_str().map_or(0, str::len) + message.get("tool_calls").map_or(0, |calls| calls.to_string().len())
}

/// How a refusal for length starts: a request that was more than the model's context.
pub const NO_FIT: &str = "The conversation no longer fits the model's context";

/// The messages' size in characters. How many tokens that is varies with what
/// they hold (prose about four characters to a token, columns of numbers
/// little more than one), so the server's own count is what is trusted.
pub fn characters(messages: &[Value]) -> usize {
    messages.iter().map(size).sum()
}

/// The newest messages within `budget` characters, from where a turn
/// starts: what is left to do when a handoff note could not be written.
pub fn newest(mut messages: Vec<Value>, budget: usize) -> Vec<Value> {
    let sizes: Vec<usize> = messages.iter().map(size).collect();
    let mut kept: usize = sizes.iter().sum();
    let mut from = 0;
    while from + 1 < messages.len() && (kept > budget || messages[from]["role"] != "user") {
        kept -= sizes[from];
        from += 1;
    }
    messages.drain(..from);
    messages
}

#[cfg(test)]
#[path = "turn_tests.rs"]
pub(crate) mod tests;
