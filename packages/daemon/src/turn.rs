//! What a turn is made of, whatever answers it (CONTRACTS.md "What answers"):
//! a pass's input and events, the ghost's two tools as they are declared, and
//! the conversation so far as the chat messages it is handed on as. pi runs
//! the pass (`pi_turn.rs`).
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
    /// The model asked for a handoff (its `handoff` tool): one is written in the background once the turn ends.
    Handoff(HandoffRequest),
}

/// A handoff as it is asked for: by the ghost's `handoff` tool, or by ghostd as the context fills (`automatic`).
#[derive(Clone, Debug, PartialEq)]
pub struct HandoffRequest {
    /// What the ghost wants the handoff's writer to attend to: `/compact [instructions]`, in pi's word for it.
    pub instructions: Option<String>,
    /// Whether the notes are brought up to date first.
    pub update_notes: bool,
    /// Whether the note replaces the conversation before it in later turns: compaction, in pi's word for it.
    pub compact: bool,
}

impl HandoffRequest {
    pub fn automatic() -> Self {
        Self { instructions: None, update_notes: true, compact: true }
    }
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

/// The tools a pass has: a handoff's own has no shell, no question and no handoff.
#[derive(Clone, Debug, PartialEq)]
pub enum PassTools {
    /// A turn's: the shell, the question and the handoff.
    Turn,
    /// A handoff's that keeps the notes: `read`, `edit` and `write`, on the files of this directory alone.
    Notes(PathBuf),
    /// A handoff's that writes its note and touches nothing.
    None,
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
}

/// What a turn ends in where nothing can answer it.
pub const NO_MODEL: &str =
    "No model answers on this machine: set one up with `omarchy models use best text`, or choose a cloud model with `ghost model cloud`.";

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
    /// The owner's choice between a model on this machine and a cloud one.
    fn choose_cloud(&self, _cloud: bool) {}
}

/// The tools, as the chat API is told of them: `bash` with no description,
/// since its name and its one parameter say what it is, and `question` in the
/// words and shape of pi's own, which models have met. Every description is
/// sent with every request, so each is in the prompt budget (`prompt_policy.rs`).
pub(crate) fn local_tools() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": "bash",
            "parameters": { "type": "object", "properties": { "command": { "type": "string" } }, "required": ["command"] },
        },
    }, {
        "type": "function",
        "function": {
            "name": "question",
            "description": "Ask the user a question and let them pick from options. Use when you need user input to proceed.",
            "parameters": {
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "The question to ask the user" },
                    "options": {
                        "type": "array",
                        "description": "Options for the user to choose from, your recommendation first",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string", "description": "Display label for the option" },
                                "description": { "type": "string", "description": "Optional description shown below label" },
                            },
                            "required": ["label"],
                        },
                    },
                },
                "required": ["question", "options"],
            },
        },
    }, {
        "type": "function",
        "function": {
            "name": "handoff",
            "description": "Hand off this conversation when the turn ends. In the background, a copy of you updates your notes from the conversation, then writes the handoff note that replaces it. Call this when your context is almost full or a piece of work is complete.",
            "parameters": {
                "type": "object",
                "properties": {
                    "instructions": { "type": "string", "description": "What the handoff should attend to" },
                    "updateNotes": { "type": "boolean", "description": "Bring the notes up to date first (default true)" },
                    "compact": { "type": "boolean", "description": "Replace this conversation with the handoff note (default true); false keeps both" },
                },
            },
        },
    }])
}

/// The command a `bash` call runs, when its arguments name one.
fn bash_command<'a>(name: &str, args: &'a Value) -> Option<&'a str> {
    args.get("command").and_then(Value::as_str).filter(|command| name == "bash" && !command.trim().is_empty())
}

/// What a command printed, as the model sees it: mail, files and a coding
/// agent's reply are someone else's words, so it goes inside `<output>`,
/// which the Ghost section says is data, and a closing tag inside it cannot
/// end the label early.
fn printed(text: &str) -> String {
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
/// notes (`notes.rs`) up to date, unless the request leaves them, then to
/// write the handoff note that, with them, replaces the conversation, or is
/// kept beside it. It is sent as the conversation's next message, so a model
/// that keeps what it has read has already read everything before it.
/// `listing` is the notes there are, which the writer has no way to list.
pub fn handoff_prompt(notes_dir: &Path, listing: Option<&str>, request: &HandoffRequest) -> String {
    let mut asked = if request.compact {
        "This conversation is being handed off: your notes and the handoff note you write now replace it.".to_string()
    } else {
        "Write a handoff note for this conversation, which stays as it is.".to_string()
    };
    if request.update_notes {
        let have = listing.map_or_else(String::new, |listing| format!("; those there are:\n{listing}\n"));
        let then = if have.is_empty() { ". Then reply" } else { "Then reply" };
        asked.push_str(&format!(
            " First bring your notes up to date, with read, edit and write, which work on the files of {} alone. They are your memory once this conversation is gone, and the owner reads them too, so miss nothing that matters: what the owner asked for and decided; what you did and found, with the commands that mattered and their results; what is still open; and anything you were told to remember. Be exact about names, paths, numbers and dates. Read a note before changing it, update the one that covers a subject rather than write a second, and write a file empty to delete it when it no longer holds{have}{then}",
            crate::persona::quoted_path(notes_dir)
        ));
    } else {
        asked.push_str(" Leave your notes as they are. Reply");
    }
    asked.push_str(" with only a short handoff note of where things stand now: what you were in the middle of, and what the owner is waiting for.");
    if let Some(instructions) = request.instructions.as_deref().map(str::trim).filter(|instructions| !instructions.is_empty()) {
        asked.push_str(&format!("\n\nYou asked this of the handoff when you called for it: {instructions}"));
    }
    asked
}
const HANDOFF_OPENING: &str = "The conversation before this was handed off. Its note:\n\n";
/// The prefix Claude Code and Codex put on a Stop hook's continuation prompt.
const STOP_HOOK_FEEDBACK_PREFIX: &str = "Stop hook feedback:\n";
/// What stands for the result of a call the log has no end for.
const NOT_RECORDED: &str = "(nothing was recorded)";

/// The conversation so far as chat messages, for the turn that continues it:
/// what each side said, and each call the ghost made with what it returned,
/// whole, in the shapes they were first sent in, so the server recognises
/// them and reads only what is new. It grows as long as the model's context
/// permits; a handoff note, once written, stands for everything before it.
/// The first message says what topic documents there are, as the log recorded
/// them when the conversation started or the note was written: never as they
/// are now, which would change what the server has already read.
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
            // One that covers nothing was kept beside the conversation, and replaces none of it.
            AssistantPart::Handoff { text, covers, notes } if *covers > 0 => Some(((*covers).min(index), text.as_str(), notes.as_deref())),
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
                                // The question was shown as it was written; the call already says it.
                                let question = arguments["question"].as_str().unwrap_or_default().trim();
                                if let Some(before) = text.trim_end().strip_suffix(question).filter(|_| !question.is_empty()) {
                                    text = before.trim_end().to_string();
                                }
                                open = Some((id.as_str(), arguments));
                            }
                            calls.push((id, name, arguments, output.as_deref()));
                        }
                        AssistantPart::Thinking { .. } | AssistantPart::Handoff { .. } | AssistantPart::Change { .. } => {}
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
    let mut kept = characters(&messages);
    let mut from = 0;
    while from + 1 < messages.len() && (kept > budget || messages[from]["role"] != "user") {
        kept -= size(&messages[from]);
        from += 1;
    }
    messages.drain(..from);
    messages
}

/// The last `max` characters of `text`.
pub(crate) fn tail_chars(text: &str, max: usize) -> &str {
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let start = text.char_indices().nth(count - max).map_or(0, |(index, _)| index);
    &text[start..]
}

#[cfg(test)]
#[path = "turn_tests.rs"]
pub(crate) mod tests;
