//! What a turn is made of, whatever answers it (CONTRACTS.md "What answers"):
//! a pass's input and events, tool summary formatting, and option-answer expansion.
//! Ghost delegates passes to `agy acp` (`agy_turn.rs`) and decision classification
//! to pure Rust (`decision_client.rs`).
use crate::abort::Abort;
use crate::env::Env;
use crate::sidecars::QuestionOption;
use serde_json::{Map, Value, json};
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
    #[allow(dead_code)]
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
    /// What a request to the model cost, as its server counted it.
    Usage(Usage),
}

/// Token and cost totals of one request, or several added up.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub cost: f64,
}

pub struct PassInput {
    /// What this pass answers: the owner's message (with optional `<for-you>` / `<inbox>` context).
    pub prompt: String,
    /// The ghost's whole system prompt (prepended on the first pass of a new conversation).
    pub persona: String,
    /// The conversation's directory, where commands run and `.agy-session` lives.
    pub cwd: PathBuf,
    pub env: Env,
    pub abort: Abort,
    /// Puts a question to the owner in this conversation (`ghost ask`).
    pub ask: Ask,
}

/// The question and the answers offered; an error is reported back to the pass.
pub type Ask = std::sync::Arc<dyn Fn(&str, &[QuestionOption]) -> Result<(), String> + Send + Sync>;

/// What a turn or decision request would be answered by, for clients to display.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answering {
    /// A cloud model: what a turn or decision holds leaves the machine.
    pub cloud: bool,
    /// Display name, where known.
    pub name: Option<String>,
    /// Context window in tokens, where known.
    pub context: Option<u64>,
    /// Subscription tier name (e.g. "Google AI Ultra"), where reported by ACP.
    pub tier: Option<String>,
    /// Explicitly configured model id (`<model>` or `<provider>/<model>`); None for default/auto.
    pub chosen: Option<String>,
}

/// Encode `Answering` as JSON for `GET /api/ghost` and `state.json` (`false` when unavailable).
pub fn model_json(chosen: Option<Answering>) -> Value {
    match chosen {
        Some(answering) => {
            let mut obj = Map::new();
            obj.insert("where".to_string(), json!(if answering.cloud { "cloud" } else { "local" }));
            obj.insert("name".to_string(), json!(answering.name));
            obj.insert("chosen".to_string(), json!(answering.chosen));
            if let Some(context) = answering.context {
                obj.insert("context".to_string(), json!(context));
            }
            if let Some(tier) = answering.tier {
                obj.insert("tier".to_string(), json!(tier));
            }
            Value::Object(obj)
        }
        None => json!(false),
    }
}

/// What a turn ends in when no agent is installed on this machine.
pub const NO_MODEL: &str =
    "No agent answers on this machine: install and sign in to `agy` (`agy login`), or connect to a ghost on another machine (`ghost use`).";

/// What answers a ghost's turns and decision-model requests.
pub trait Answerer: Send + Sync {
    /// One pass; an error is the message the turn reports.
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String>;
    /// What a turn would be answered by now; None when nothing here can answer one.
    fn answering(&self) -> Option<Answering> {
        Some(Answering::default())
    }
    /// The owner's model choice for `agy`: `None` for `agy`'s default, or `Some("<model>")`.
    fn choose_model(&self, _named: Option<String>) {}
    /// Warm up an existing ACP session on disk so subscription tier/context and prompt cache are ready.
    fn warm_session(&self, _cwd: &Path, _persona: &str) {}
    /// Close any open session (called when starting over via `DELETE /api/conversation`).
    fn reset_session(&self) {}
    /// Shut down any persistent agent process cleanly (called on daemon shutdown).
    fn shut_down(&self) {}
    /// What decision model would classify requests now; None when none is available.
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

/// Expand the owner's reply to an open question: clicking a button or typing its number
/// sends `"User selected: <n>. <label>"`; any other reply sends `"User wrote: <answer>"`.
pub(crate) fn answered_option(options: &[QuestionOption], answer: &str) -> String {
    let answer = answer.trim();
    let numbered = answer.parse::<usize>().ok();
    match options.iter().enumerate().find(|(index, option)| option.label == answer || numbered == Some(index + 1)) {
        Some((index, option)) => format!("User selected: {}. {}", index + 1, option.label),
        None => format!("User wrote: {answer}"),
    }
}

#[cfg(test)]
#[path = "turn_tests.rs"]
pub(crate) mod tests;
