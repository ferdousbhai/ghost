//! What a turn is made of, whatever answers it:
//! a pass's input and events, live `ask_question` elicitations (shared by both
//! the pure-Rust local agent and `agy acp`), OpenAI message replay / sliding
//! window helpers, and human-readable formatting for all 15 tools shared by
//! `ghostd`, `ghost-bar`, and the `ghost` CLI.
use crate::abort::Abort;
use crate::conversation_log::{AssistantPart, LogEntry};
use crate::env::Env;
use crate::text;
use serde_json::{Map, Value, json};
use std::borrow::Borrow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One selectable option in an interactive `ask_question` elicitation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    /// Schema `const` value returned to `agy acp` (e.g. `"1"`).
    pub value: String,
    /// Human-readable label shown to the owner.
    pub label: String,
    /// Optional clarifying subtitle.
    pub description: Option<String>,
}

impl QuestionOption {
    pub fn from_json(value: &Value) -> Option<Self> {
        let clean = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let label = clean(value.get("label")?)?;
        let val = clean(&value["value"]).unwrap_or_else(|| label.clone());
        let description = clean(&value["description"]);
        Some(Self { value: val, label, description })
    }

    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("value".to_string(), json!(self.value));
        obj.insert("label".to_string(), json!(self.label));
        if let Some(description) = &self.description {
            obj.insert("description".to_string(), json!(description));
        }
        Value::Object(obj)
    }

    /// Label without a leading `"(Recommended) "` tag, for forgiving matching when the owner types an answer.
    fn bare_label(&self) -> &str {
        self.label.strip_prefix("(Recommended) ").or_else(|| self.label.strip_prefix("(recommended) ")).unwrap_or(&self.label).trim()
    }
}

impl From<&str> for QuestionOption {
    fn from(label: &str) -> Self {
        Self { value: label.to_string(), label: label.to_string(), description: None }
    }
}

/// One question within an `ask_question` elicitation (single or multi-select, optional free-form Other).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionItem {
    /// Schema property key (e.g. `"q1"`).
    pub id: String,
    pub text: String,
    pub multi_select: bool,
    pub options: Vec<QuestionOption>,
    /// Schema property key for free-form "Other" text (e.g. `Some("q1_other")`).
    pub other_key: Option<String>,
}

impl QuestionItem {
    pub fn allow_other(&self) -> bool {
        self.other_key.is_some() || self.options.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "text": self.text,
            "multiSelect": self.multi_select,
            "allowOther": self.allow_other(),
            "options": self.options.iter().map(QuestionOption::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let id = value.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
        let text = value.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
        let multi_select = value.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
        let options: Vec<QuestionOption> = value
            .get("options")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(QuestionOption::from_json).collect())
            .unwrap_or_default();
        let allow_other = value.get("allowOther").and_then(Value::as_bool).unwrap_or(true);
        let other_key = (allow_other && !options.is_empty()).then(|| format!("{id}_other"));
        Some(Self { id, text, multi_select, options, other_key })
    }

    pub(crate) fn match_option(&self, raw: &str) -> Option<&QuestionOption> {
        let needle = raw.trim();
        if needle.is_empty() {
            return None;
        }
        if let Some(opt) = self.options.iter().find(|opt| opt.value == needle) {
            return Some(opt);
        }
        if let Some(opt) = self.options.iter().find(|opt| opt.label.eq_ignore_ascii_case(needle) || opt.bare_label().eq_ignore_ascii_case(needle)) {
            return Some(opt);
        }
        if let Ok(index) = needle.parse::<usize>()
            && index >= 1
            && index <= self.options.len()
        {
            return Some(&self.options[index - 1]);
        }
        None
    }

    /// Write a free-form "Other" answer into the appropriate schema slot (`other_key`, or `id` when no options exist).
    fn insert_other(&self, text: &str, content: &mut Map<String, Value>) -> Result<(), String> {
        if let Some(other_key) = &self.other_key {
            content.insert(other_key.clone(), json!(text));
            Ok(())
        } else if self.options.is_empty() {
            content.insert(self.id.clone(), if self.multi_select { json!([text]) } else { json!(text) });
            Ok(())
        } else {
            Err(format!("Question \"{}\" does not accept free-form answers.", self.id))
        }
    }
}

/// Live in-flight ACP `elicitation/create` prompt waiting on the owner's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerQuestion {
    pub id: String,
    pub text: String,
    pub questions: Vec<QuestionItem>,
    pub asked_at: String,
}

fn parse_schema_options(list: &[Value]) -> Vec<QuestionOption> {
    let mut out = Vec::new();
    for entry in list {
        let val = match entry.get("const") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => continue,
        };
        if val.is_empty() {
            continue;
        }
        let label = entry.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&val).to_string();
        let description = entry.get("description").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        out.push(QuestionOption { value: val, label, description });
    }
    out
}

fn parse_enum_options(prop: &Value) -> Vec<QuestionOption> {
    let Some(values) = prop.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };
    let names = prop.get("enumNames").and_then(Value::as_array);
    let mut out = Vec::new();
    for (i, v) in values.iter().enumerate() {
        let Some(val) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
        let label = names.and_then(|arr| arr.get(i)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(val);
        out.push(QuestionOption { value: val.to_string(), label: label.to_string(), description: None });
    }
    out
}

fn parse_question_options(raw_options: Option<&Value>) -> Vec<QuestionOption> {
    let mut options = Vec::new();
    let Some(opt_list) = raw_options.and_then(Value::as_array) else { return options };
    for opt in opt_list {
        let (label, description) = match opt {
            Value::String(s) => (s.trim().to_string(), None),
            Value::Object(obj) => {
                let l = obj.get("label").or_else(|| obj.get("title")).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
                let d = obj.get("description").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                (l, d)
            }
            _ => continue,
        };
        if label.is_empty() {
            continue;
        }
        let value = (options.len() + 1).to_string();
        options.push(QuestionOption { value, label, description });
    }
    options
}

impl OwnerQuestion {
    /// Convenience constructor for a single-question single-select prompt (used in tests and helpers).
    pub fn single(id: impl Into<String>, text: impl Into<String>, options: Vec<QuestionOption>, asked_at: impl Into<String>) -> Self {
        let text = text.into();
        let item = QuestionItem { id: "q1".to_string(), text: text.clone(), multi_select: false, options, other_key: Some("q1_other".to_string()) };
        Self { id: id.into(), text, questions: vec![item], asked_at: asked_at.into() }
    }

    /// Build an [`OwnerQuestion`] from local-agent `ask_question` tool arguments:
    /// `{ questions: [{ question, options, is_multi_select? }] }` (also forgivingly
    /// accepts a flat single-question `{ question, options?, is_multi_select? }`).
    pub fn from_tool_args(id: String, args: &Value, asked_at: String) -> Option<Self> {
        let raw_list: Vec<&Value> = match args.get("questions").and_then(Value::as_array) {
            Some(list) if !list.is_empty() => list.iter().collect(),
            _ if args.get("question").or_else(|| args.get("prompt")).and_then(Value::as_str).is_some() => vec![args],
            _ => return None,
        };
        let mut questions = Vec::new();
        for raw in raw_list {
            let text =
                raw.get("question").or_else(|| raw.get("prompt")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
            let multi_select = raw
                .get("multi")
                .or_else(|| raw.get("is_multi_select"))
                .or_else(|| raw.get("multi_select"))
                .or_else(|| raw.get("multiSelect"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let options = parse_question_options(raw.get("options").or_else(|| raw.get("choices")));
            let qid = format!("q{}", questions.len() + 1);
            let other_key = Some(format!("{qid}_other"));
            questions.push(QuestionItem { id: qid, text, multi_select, options, other_key });
        }
        if questions.is_empty() {
            return None;
        }
        let text = questions[0].text.clone();
        Some(Self { id, text, questions, asked_at })
    }

    /// Build an [`OwnerQuestion`] from Claude Code's `AskUserQuestion` `can_use_tool` input:
    /// `{ questions: [{ question, header?, options: [{ label, description? }], multiSelect? }] }`.
    pub fn from_claude_ask(id: String, input: &Value, asked_at: String) -> Option<Self> {
        Self::from_tool_args(id, input, asked_at)
    }

    /// Format an accepted reply as Claude Code's `AskUserQuestion` `updatedInput.answers` map
    /// (`{ "<question text>": "<label(s) or other>" }`).
    pub fn to_claude_answers(&self, content: &Map<String, Value>) -> Map<String, Value> {
        let mut out = Map::new();
        for item in &self.questions {
            let mut parts = Vec::new();
            if let Some(val) = content.get(&item.id) {
                match val {
                    Value::String(s) => {
                        parts.push(item.match_option(s).map_or_else(|| s.clone(), |opt| opt.label.clone()));
                    }
                    Value::Array(arr) => {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                parts.push(item.match_option(s).map_or_else(|| s.to_string(), |opt| opt.label.clone()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(other_key) = &item.other_key
                && let Some(other) = content.get(other_key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            {
                parts.push(other.to_string());
            }
            if !parts.is_empty() {
                out.insert(item.text.clone(), json!(parts.join(", ")));
            }
        }
        out
    }

    /// Build an [`OwnerQuestion`] from Codex `app-server`'s `item/tool/requestUserInput` params:
    /// `{ questions: [{ id, header?, question, isOther?, options: [{ label, description? }] }] }`.
    pub fn from_codex_request(id: String, params: &Value, asked_at: String) -> Option<Self> {
        let raw_list = params.get("questions").and_then(Value::as_array)?;
        let mut questions = Vec::new();
        for (idx, raw) in raw_list.iter().enumerate() {
            let text = raw.get("question").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
            let qid = raw
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("q{}", idx + 1));
            let options = parse_question_options(raw.get("options"));
            let other_key = Some(format!("{qid}_other"));
            questions.push(QuestionItem { id: qid, text, multi_select: false, options, other_key });
        }
        if questions.is_empty() {
            return None;
        }
        let text = questions[0].text.clone();
        Some(Self { id, text, questions, asked_at })
    }

    /// Build an [`OwnerQuestion`] from Codex `app-server`'s `delivery: "async"` `agentMessage.questions`
    /// array: `[{ title: "...", options?: ["..."] }]`.
    pub fn from_codex_async_questions(id: String, raw_list: &[Value], asked_at: String) -> Option<Self> {
        let mut questions = Vec::new();
        for raw in raw_list {
            let text = raw.get("title").or_else(|| raw.get("question")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
            let options = parse_question_options(raw.get("options"));
            let qid = format!("q{}", questions.len() + 1);
            let other_key = Some(format!("{qid}_other"));
            questions.push(QuestionItem { id: qid, text, multi_select: false, options, other_key });
        }
        if questions.is_empty() {
            return None;
        }
        let text = questions[0].text.clone();
        Some(Self { id, text, questions, asked_at })
    }

    /// Build an interactive plan-approval [`OwnerQuestion`] (used by Claude Code's `ExitPlanMode`).
    pub fn plan_approval(id: String, summary: Option<&str>, asked_at: String) -> Self {
        let text = match summary.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => format!("Approve this plan?\n{}", clip(s.to_string(), 320)),
            None => "Approve this plan?".to_string(),
        };
        let options = vec![
            QuestionOption { value: "approve".into(), label: "Approve plan".into(), description: Some("Proceed with execution".into()) },
            QuestionOption { value: "revise".into(), label: "Revise plan".into(), description: Some("Or type specific changes below".into()) },
        ];
        Self::single(id, text, options, asked_at)
    }

    /// Format an accepted reply as Codex `item/tool/requestUserInput` response `answers`:
    /// `{ "<q_id>": { "answers": ["<label or other>"] } }`.
    pub fn to_codex_answers(&self, content: &Map<String, Value>) -> Map<String, Value> {
        let mut out = Map::new();
        for item in &self.questions {
            let mut answers = Vec::new();
            if let Some(val) = content.get(&item.id) {
                match val {
                    Value::String(s) => {
                        answers.push(item.match_option(s).map_or_else(|| s.clone(), |opt| opt.label.clone()));
                    }
                    Value::Array(arr) => {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                answers.push(item.match_option(s).map_or_else(|| s.to_string(), |opt| opt.label.clone()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(other_key) = &item.other_key
                && let Some(other) = content.get(other_key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            {
                answers.push(other.to_string());
            }
            if !answers.is_empty() {
                out.insert(item.id.clone(), json!({ "answers": answers }));
            }
        }
        out
    }

    /// Format an accepted elicitation reply cleanly for a local model's `tool` message.
    pub fn format_reply_for_model(&self, content: &Map<String, Value>) -> String {
        let mut lines = Vec::new();
        for item in &self.questions {
            let mut answers = Vec::new();
            if let Some(val) = content.get(&item.id) {
                match val {
                    Value::String(s) => {
                        let label = item.match_option(s).map_or(s.as_str(), |opt| opt.label.as_str());
                        answers.push(label.to_string());
                    }
                    Value::Array(arr) => {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                let label = item.match_option(s).map_or(s, |opt| opt.label.as_str());
                                answers.push(label.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(other_key) = &item.other_key
                && let Some(other) = content.get(other_key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            {
                answers.push(other.to_string());
            }
            if !answers.is_empty() {
                if self.questions.len() == 1 {
                    lines.push(answers.join(", "));
                } else {
                    lines.push(format!("{}: {}", item.text, answers.join(", ")));
                }
            }
        }
        if lines.is_empty() { "ok".to_string() } else { lines.join("\n") }
    }

    /// Parse an ACP `elicitation/create` params object into an [`OwnerQuestion`].
    pub fn from_elicitation(id: String, params: &Value, asked_at: String) -> Option<Self> {
        let props = params.get("requestedSchema").and_then(|s| s.get("properties")).and_then(Value::as_object)?;
        let message = params.get("message").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let mut questions = Vec::new();
        for (key, prop) in props {
            if let Some(base) = key.strip_suffix("_other")
                && props.contains_key(base)
            {
                continue;
            }
            let other_candidate = format!("{key}_other");
            let other_key = props.contains_key(&other_candidate).then_some(other_candidate);
            let text = prop
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| prop.get("description").and_then(Value::as_str))
                .or(message)
                .unwrap_or(key)
                .trim()
                .to_string();
            if text.is_empty() {
                continue;
            }
            let kind = prop.get("type").and_then(Value::as_str).unwrap_or("string");
            let (multi_select, options) = if kind == "array" {
                let items = &prop["items"];
                let opts = items
                    .get("anyOf")
                    .or_else(|| items.get("oneOf"))
                    .and_then(Value::as_array)
                    .map(|list| parse_schema_options(list))
                    .filter(|list| !list.is_empty())
                    .unwrap_or_else(|| parse_enum_options(items));
                (true, opts)
            } else {
                let opts = prop
                    .get("oneOf")
                    .or_else(|| prop.get("anyOf"))
                    .and_then(Value::as_array)
                    .map(|list| parse_schema_options(list))
                    .filter(|list| !list.is_empty())
                    .unwrap_or_else(|| parse_enum_options(prop));
                (false, opts)
            };
            questions.push(QuestionItem { id: key.clone(), text, multi_select, options, other_key });
        }
        if questions.is_empty() {
            return None;
        }
        let text = questions[0].text.clone();
        Some(Self { id, text, questions, asked_at })
    }

    /// Parse from Ghost's wire JSON (`GET /api/conversation`, `state.json`, or SSE `question` event).
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let id = obj.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
        let asked_at = obj.get("askedAt").and_then(Value::as_str).unwrap_or_default().to_string();
        let mut questions: Vec<QuestionItem> =
            obj.get("questions").and_then(Value::as_array).map(|list| list.iter().filter_map(QuestionItem::from_json).collect()).unwrap_or_default();
        if questions.is_empty() {
            let text = obj.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
            let options: Vec<QuestionOption> = obj
                .get("options")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(QuestionOption::from_json).collect())
                .unwrap_or_default();
            let multi_select = obj.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
            let allow_other = obj.get("allowOther").and_then(Value::as_bool).unwrap_or(true);
            let other_key = (allow_other && !options.is_empty()).then(|| "q1_other".to_string());
            questions.push(QuestionItem { id: "q1".to_string(), text, multi_select, options, other_key });
        }
        let text = obj.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&questions[0].text).to_string();
        Some(Self { id, text, questions, asked_at })
    }

    /// Wire representation for `GET /api/conversation`, `state.json`, and turn SSE `question` events.
    pub fn to_json(&self) -> Value {
        let first = self.questions.first();
        json!({
            "id": self.id,
            "text": self.text,
            "options": first.map(|q| q.options.iter().map(QuestionOption::to_json).collect::<Vec<_>>()).unwrap_or_default(),
            "multiSelect": first.is_some_and(|q| q.multi_select),
            "allowOther": first.is_none_or(QuestionItem::allow_other),
            "questions": self.questions.iter().map(QuestionItem::to_json).collect::<Vec<_>>(),
            "askedAt": self.asked_at,
        })
    }

    /// Translate an HTTP `POST /api/conversation/answer` JSON body into an ACP [`ElicitationReply`].
    pub fn resolve_answer(&self, body: &Map<String, Value>) -> Result<ElicitationReply, String> {
        if body.get("cancel") == Some(&Value::Bool(true)) {
            return Ok(ElicitationReply::Cancel);
        }
        if let Some(answers_val) = body.get("answers") {
            let Some(answers) = answers_val.as_object() else {
                return Err("\"answers\" must be a JSON object.".to_string());
            };
            let mut content = Map::new();
            let mut summary_parts = Vec::new();
            for item in &self.questions {
                let Some(entry) = answers.get(&item.id) else { continue };
                let (selected_raw, other_raw): (Vec<String>, Option<String>) = match entry {
                    Value::String(s) => {
                        let t = s.trim();
                        if t.is_empty() { (Vec::new(), None) } else { (vec![t.to_string()], None) }
                    }
                    Value::Array(arr) => {
                        let list = arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
                        (list, None)
                    }
                    Value::Object(obj) => {
                        let selected = match obj.get("selected") {
                            Some(Value::Array(arr)) => {
                                arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
                            }
                            Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_string()],
                            _ => Vec::new(),
                        };
                        let other = obj.get("other").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                        (selected, other)
                    }
                    _ => return Err(format!("Answer for \"{}\" must be a string, array, or object.", item.id)),
                };
                if selected_raw.is_empty() && other_raw.is_none() {
                    continue;
                }
                let mut item_summary = Vec::new();
                if item.multi_select {
                    let mut values = Vec::new();
                    let mut seen = HashSet::new();
                    let mut fallback_other = other_raw;
                    for raw in &selected_raw {
                        if let Some(opt) = item.match_option(raw) {
                            if seen.insert(opt.value.clone()) {
                                values.push(json!(opt.value));
                                item_summary.push(opt.label.clone());
                            }
                        } else if entry.is_string() && fallback_other.is_none() && item.allow_other() {
                            fallback_other = Some(raw.clone());
                        } else {
                            return Err(format!("Unknown option \"{raw}\" for question \"{}\".", item.id));
                        }
                    }
                    if !values.is_empty() {
                        content.insert(item.id.clone(), Value::Array(values));
                    }
                    if let Some(other) = fallback_other {
                        item.insert_other(&other, &mut content)?;
                        item_summary.push(other);
                    }
                } else if let Some(other) = other_raw {
                    item.insert_other(&other, &mut content)?;
                    item_summary.push(other);
                } else if let Some(first) = selected_raw.first() {
                    if let Some(opt) = item.match_option(first) {
                        content.insert(item.id.clone(), json!(opt.value));
                        item_summary.push(opt.label.clone());
                    } else if entry.is_string() && item.allow_other() {
                        item.insert_other(first, &mut content)?;
                        item_summary.push(first.clone());
                    } else {
                        return Err(format!("Unknown option \"{first}\" for question \"{}\".", item.id));
                    }
                }
                if !item_summary.is_empty() {
                    summary_parts.push(item_summary.join(", "));
                }
            }
            if content.is_empty() {
                return Err("Answer cannot be empty.".to_string());
            }
            return Ok(ElicitationReply::Accept { content, summary: summary_parts.join("; ") });
        }
        if let Some(selected_val) = body.get("selected") {
            if self.questions.len() > 1 {
                return Err("Multiple questions are open; provide \"answers\" keyed by question id.".to_string());
            }
            let item = &self.questions[0];
            let mut single = Map::new();
            single.insert("selected".to_string(), selected_val.clone());
            if let Some(other) = body.get("other") {
                single.insert("other".to_string(), other.clone());
            }
            let mut answers = Map::new();
            answers.insert(item.id.clone(), Value::Object(single));
            let mut wrapped = Map::new();
            wrapped.insert("answers".to_string(), Value::Object(answers));
            return self.resolve_answer(&wrapped);
        }
        if let Some(raw) = body.get("text").and_then(Value::as_str) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("Answer cannot be empty.".to_string());
            }
            if self.questions.len() > 1 {
                return Err("Multiple questions are open; provide \"answers\" keyed by question id.".to_string());
            }
            let item = &self.questions[0];
            let mut content = Map::new();
            let summary = if item.multi_select {
                if let Some(opt) = item.match_option(trimmed) {
                    content.insert(item.id.clone(), json!([opt.value]));
                    opt.label.clone()
                } else {
                    let tokens: Vec<&str> = trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
                    let matched: Option<Vec<&QuestionOption>> =
                        (tokens.len() > 1).then(|| tokens.iter().map(|t| item.match_option(t)).collect()).flatten();
                    if let Some(opts) = matched {
                        let mut seen = HashSet::new();
                        let mut vals = Vec::new();
                        let mut labels = Vec::new();
                        for opt in opts {
                            if seen.insert(opt.value.clone()) {
                                vals.push(json!(opt.value));
                                labels.push(opt.label.clone());
                            }
                        }
                        content.insert(item.id.clone(), Value::Array(vals));
                        labels.join(", ")
                    } else {
                        item.insert_other(trimmed, &mut content)?;
                        trimmed.to_string()
                    }
                }
            } else if let Some(opt) = item.match_option(trimmed) {
                content.insert(item.id.clone(), json!(opt.value));
                opt.label.clone()
            } else {
                item.insert_other(trimmed, &mut content)?;
                trimmed.to_string()
            };
            return Ok(ElicitationReply::Accept { content, summary });
        }
        Err("Provide \"answers\", \"text\", or \"cancel\": true.".to_string())
    }
}

/// Reply returned to ACP `elicitation/create`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElicitationReply {
    Accept {
        /// Schema-keyed response payload sent in `result.content`.
        content: Map<String, Value>,
        /// Concise human-readable summary of what the owner answered.
        summary: String,
    },
    Cancel,
}

/// Puts a live ACP `ask_question` elicitation to the owner and blocks until answered or cancelled.
pub type Elicit = std::sync::Arc<dyn Fn(OwnerQuestion) -> ElicitationReply + Send + Sync>;

/// Where a queued message the owner asks to steer goes while a pass runs: into the harness's running turn, the way
/// that harness's own client sends one. A pass whose harness takes messages mid-turn sets where they go
/// ([`Steer::accept`]) and reports each one the harness takes ([`PassEvent::Taken`]); under one that sets nothing, a
/// message cannot be steered and stays queued for the passes after it.
#[derive(Clone, Default)]
pub struct Steer(std::sync::Arc<std::sync::Mutex<Option<Deliver>>>);

type Deliver = Box<dyn FnMut(&str) -> bool + Send>;

impl Steer {
    /// Hands `text` to the running pass: false when it takes no messages now, or not this one.
    pub fn offer(&self, text: &str) -> bool {
        self.0.lock().unwrap().as_mut().is_some_and(|deliver| deliver(text))
    }

    /// The running pass takes messages through `deliver`, which says whether it handed one over, until the guard drops.
    pub fn accept(&self, deliver: impl FnMut(&str) -> bool + Send + 'static) -> SteerGuard {
        *self.0.lock().unwrap() = Some(Box::new(deliver));
        SteerGuard(self.clone())
    }
}

/// Ends a pass's [`Steer::accept`] when dropped.
pub struct SteerGuard(Steer);

impl Drop for SteerGuard {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap() = None;
    }
}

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
    /// A milestone between assistant outputs (background task completion, compaction, or agent notice).
    Notice {
        text: String,
        detail: Option<String>,
        failed: bool,
    },
    /// One model response step finished (e.g. `agy` ACP `usage_update`), closing any open prose block
    /// so clients see the boundary while background work or another step continues.
    StepEnd,
    /// What a request to the model cost, as its server counted it.
    Usage(Usage),
    /// The harness took this queued message, which the owner steered ([`Steer`]), into its running turn:
    /// what the pass says from here answers it too.
    Taken(String),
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

/// Decision-routed runtime preference for automatic default mode (`ghost model default`):
/// - `Auto`: walk `modelOrder` as-is (default; preserves privacy-first `local` order when unclassified).
/// - `Local`: confidential/personal-data query — prefer `local` if available and never overflow a busy `local` slot to cloud.
/// - `Cloud`: coding, deep reasoning, or general-knowledge query — prefer cloud runtimes in `modelOrder` before falling back to `local`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoutePreference {
    #[default]
    Auto,
    Local,
    Cloud,
}

impl RoutePreference {
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Local => Some("local"),
            Self::Cloud => Some("cloud"),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "local" => Some(Self::Local),
            "cloud" => Some(Self::Cloud),
            _ => None,
        }
    }
}

pub struct PassInput {
    /// What this pass answers: the owner's message (with optional `<for-you>` / `<inbox>` context).
    pub prompt: String,
    /// Internal execution lane (`"main"` or side lane id like `"l2"`).
    pub lane: String,
    /// Decision-routed runtime preference for automatic default mode (ignored when the owner pinned a runtime/model).
    pub route: RoutePreference,
    /// Prior conversation messages in OpenAI chat format for this lane (local turns; CLIs use per-lane sessions).
    pub history: Vec<Value>,
    /// Shared cached conversation log snapshot from `ConversationHost` so fallback history/handoff builders
    /// avoid re-reading `.conversation.jsonl` from disk.
    pub log: Option<Arc<[Arc<LogEntry>]>>,
    /// The ghost's whole system prompt.
    pub persona: String,
    /// The conversation's directory, where commands run and session sidecars live.
    pub cwd: PathBuf,
    pub env: Env,
    pub abort: Abort,
    /// Live mid-turn owner elicitation (`ask_question` across all runtimes).
    pub elicit: Elicit,
    /// Where a queued message the owner steers goes while the pass runs.
    pub steer: Steer,
}

/// What a turn or decision request would be answered by, for clients to display.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answering {
    /// A cloud model: what a turn or decision holds leaves the machine.
    pub cloud: bool,
    /// Active runtime identifier (`"local"`, `"agy"`, `"claude"`, `"codex"`, or `"api:<id>"`), where applicable.
    pub runtime: Option<String>,
    /// Provider family (`"local"`, `"agy"`, `"claude"`, `"codex"`, `"anthropic"`, `"openai"`, `"gemini"`, `"openrouter"`, …).
    pub provider: Option<String>,
    /// Active account slug (`"main"`, `"summonghost"`, `"anthropic"`, …), when applicable.
    pub account: Option<String>,
    /// Auth mode (`"local"`, `"sub"`, `"api"`), when applicable.
    pub auth: Option<String>,
    /// Display name, where known.
    pub name: Option<String>,
    /// Context window in tokens, where known.
    pub context: Option<u64>,
    /// Subscription tier or API account label (e.g. "Google AI Ultra", "Team 5x", "Anthropic API"), where known.
    pub tier: Option<String>,
    /// Explicitly configured model/account target; None for default/auto.
    pub chosen: Option<String>,
}

/// Combined runtime, quota, account, and decision-model discovery snapshot cached off the hot path.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeSnapshot {
    pub model: Option<Answering>,
    pub model_order: Vec<crate::quota::OrderEntry>,
    pub runtimes: Vec<crate::quota::RuntimeSummary>,
    pub accounts: Vec<crate::accounts::AccountSummary>,
    pub deciding: Option<Answering>,
}

impl Default for RuntimeSnapshot {
    fn default() -> Self {
        Self { model: None, model_order: crate::quota::default_order_entries(), runtimes: Vec::new(), accounts: Vec::new(), deciding: None }
    }
}

/// Encode `Answering` as JSON for `GET /api/ghost` and `state.json` (`false` when unavailable).
pub fn model_json(chosen: Option<Answering>) -> Value {
    match chosen {
        Some(answering) => {
            let mut obj = Map::new();
            obj.insert("where".to_string(), json!(if answering.cloud { "cloud" } else { "local" }));
            if let Some(runtime) = answering.runtime {
                obj.insert("runtime".to_string(), json!(runtime));
            }
            if let Some(provider) = answering.provider {
                obj.insert("provider".to_string(), json!(provider));
            }
            if let Some(account) = answering.account {
                obj.insert("account".to_string(), json!(account));
            }
            if let Some(auth) = answering.auth {
                obj.insert("auth".to_string(), json!(auth));
            }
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

/// What a turn ends in when no local model or agent CLI can answer on this machine.
pub const NO_MODEL: &str = "No model answers on this machine: run `ghost setup` to sign in to Gemini, Claude, or ChatGPT or install a local model, or connect to a ghost on another machine (`ghost use`).";

/// How a context-length refusal starts.
pub const NO_FIT: &str = "The conversation no longer fits the model's context";

/// Standard padded RFC 4648 base64 (for ACP image blocks and OpenAI `image_url` data URLs).
pub(crate) fn b64_standard(bytes: &[u8]) -> String {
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

fn escape_closing_tag_ci(text: &str, tag: &str) -> String {
    let needle = format!("</{tag}>");
    let needle_bytes = needle.as_bytes();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    let mut i = 0;
    while i + needle_bytes.len() <= bytes.len() {
        if bytes[i] == b'<' && bytes[i..i + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes) {
            out.push_str(&text[from..i]);
            out.push_str("</\\");
            out.push_str(&text[i + 2..i + needle_bytes.len()]);
            i += needle_bytes.len();
            from = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[from..]);
    out
}

/// Wrap untrusted tool/command output in `<output>…</output>` data tags, neutralizing any closing tag inside it.
pub(crate) fn printed(output: &str) -> String {
    format!("<output>{}</output>", escape_closing_tag_ci(output, "output"))
}

/// Extract attachment filenames referenced via `](attachments/<name>)` ONLY from owner-authored sections,
/// skipping injected `<prior-conversation>`, `<parallel-threads>`, `<recent-asides>`, `<for-you>`, `<inbox>`,
/// `<screen>`, and `<output>` blocks so untrusted external messages or tool output cannot exfiltrate local attachments.
pub(crate) fn extract_attachment_names(text: &str) -> Vec<String> {
    const SKIP_BLOCKS: [(&str, &str); 7] = [
        ("<prior-conversation>", "</prior-conversation>"),
        ("<parallel-threads>", "</parallel-threads>"),
        ("<recent-asides>", "</recent-asides>"),
        ("<for-you>", "</for-you>"),
        ("<inbox>", "</inbox>"),
        ("<screen>", "</screen>"),
        ("<output>", "</output>"),
    ];
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut i = 0;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut skipped = false;
            for (open, close) in SKIP_BLOCKS {
                if bytes[i..].len() >= open.len() && bytes[i..i + open.len()].eq_ignore_ascii_case(open.as_bytes()) {
                    let search_from = i + open.len();
                    let close_bytes = close.as_bytes();
                    let mut j = search_from;
                    let mut end = bytes.len();
                    while j + close_bytes.len() <= bytes.len() {
                        if bytes[j] == b'<' && bytes[j..j + close_bytes.len()].eq_ignore_ascii_case(close_bytes) {
                            end = j + close_bytes.len();
                            break;
                        }
                        j += 1;
                    }
                    i = end;
                    skipped = true;
                    break;
                }
            }
            if skipped {
                continue;
            }
        }
        if bytes[i..].starts_with(b"](attachments/") {
            let start = i + "](attachments/".len();
            if let Some(rel_end) = text[start..].find(')') {
                let name = &text[start..start + rel_end];
                if seen.insert(name.to_string()) {
                    names.push(name.to_string());
                }
                i = start + rel_end + 1;
                continue;
            }
            break;
        }
        i += 1;
    }
    names
}

/// Format a tool result identically for both live local-model rounds and replayed history so KV prompt caches stay warm.
pub(crate) fn tool_model_content(name: &str, display_output: &str, is_error: bool) -> String {
    match name {
        "bash" if !is_error && (display_output.is_empty() || display_output == "(no output)") => "(no output)".to_string(),
        "bash" | "read_file" | "ask_question" => printed(display_output),
        _ => display_output.to_string(),
    }
}

/// Build an OpenAI `user` message: plain string when no valid image attachments are referenced,
/// else multimodal content array with base64 `image_url` data URLs followed by the text.
pub(crate) fn openai_user_message(cwd: &Path, text: &str) -> Value {
    let mut parts = Vec::new();
    for name in extract_attachment_names(text) {
        if let Ok(att) = crate::attachments::read_attachment(cwd, &name) {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{}", att.content_type, b64_standard(&att.bytes)) },
            }));
        }
    }
    if parts.is_empty() {
        json!({ "role": "user", "content": text })
    } else {
        parts.push(json!({ "type": "text", "text": text }));
        json!({ "role": "user", "content": parts })
    }
}

/// Project Ghost's conversation log into raw OpenAI chat messages WITHOUT reading or base64-encoding
/// image attachments from disk. Call [`materialize_user_attachments`] *after* trimming history to the
/// model's context window so dropped turns never pay disk I/O or base64 encoding cost.
pub(crate) fn conversation_messages_raw<E: Borrow<LogEntry>>(entries: &[E]) -> Vec<Value> {
    let mut messages = Vec::new();
    for raw_entry in entries {
        match raw_entry.borrow() {
            LogEntry::User { text, .. } => {
                messages.push(json!({ "role": "user", "content": text }));
            }
            LogEntry::Command { command, output, excluded: false, .. } => {
                let body = format!("I ran this myself:\n$ {command}\n{}", printed(output));
                messages.push(json!({ "role": "user", "content": body }));
            }
            LogEntry::Assistant { content, .. } => {
                let mut text = String::new();
                let mut calls: Vec<(&str, &str, &Value, bool, Option<&str>)> = Vec::new();
                let flush = |messages: &mut Vec<Value>, text: &mut String, calls: &mut Vec<(&str, &str, &Value, bool, Option<&str>)>| {
                    if calls.is_empty() {
                        if !text.is_empty() {
                            messages.push(json!({ "role": "assistant", "content": std::mem::take(text) }));
                        }
                        return;
                    }
                    let made: Vec<Value> = calls
                        .iter()
                        .map(|(id, name, arguments, _, _)| {
                            json!({
                                "id": id,
                                "type": "function",
                                "function": { "name": name, "arguments": arguments.to_string() },
                            })
                        })
                        .collect();
                    let said = std::mem::take(text);
                    let content_val = if said.is_empty() { Value::Null } else { Value::String(said) };
                    messages.push(json!({ "role": "assistant", "content": content_val, "tool_calls": made }));
                    for (id, name, _, failed, output) in calls.drain(..) {
                        let raw = output.unwrap_or("(no output)");
                        let content = tool_model_content(name, raw, failed);
                        messages.push(json!({ "role": "tool", "tool_call_id": id, "content": content }));
                    }
                };
                for part in content {
                    match part {
                        AssistantPart::Text { text: said } => {
                            if !calls.is_empty() {
                                flush(&mut messages, &mut text, &mut calls);
                            }
                            if !text.is_empty() {
                                text.push_str("\n\n");
                            }
                            text.push_str(said);
                        }
                        AssistantPart::ToolCall { id, name, arguments, failed, output } => {
                            calls.push((id.as_str(), name.as_str(), arguments, *failed, output.as_deref()));
                        }
                        AssistantPart::Thinking { .. }
                        | AssistantPart::Change { .. }
                        | AssistantPart::Notice { .. }
                        | AssistantPart::Sources { .. } => {}
                    }
                }
                flush(&mut messages, &mut text, &mut calls);
            }
            LogEntry::Conversation { .. } | LogEntry::Command { excluded: true, .. } => {}
        }
    }
    messages
}

/// Convert plain-string `user` messages referencing `](attachments/...)` into multimodal base64 `image_url`
/// payloads. Skips replayed owner `!command` messages and already-materialized array messages.
pub(crate) fn materialize_user_attachments(messages: &mut [Value], cwd: &Path) {
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(text) = msg.get("content").and_then(Value::as_str) else {
            continue;
        };
        if !text.contains("](attachments/") || text.starts_with("I ran this myself:\n$ ") {
            continue;
        }
        *msg = openai_user_message(cwd, text);
    }
}

/// Project Ghost's conversation log into OpenAI chat messages for local-model replay.
/// Thinking, document-change diffs, notices, and source cards are omitted so KV caches stay hot.
#[cfg(test)]
pub(crate) fn conversation_messages<E: Borrow<LogEntry>>(entries: &[E], cwd: &Path) -> Vec<Value> {
    let mut messages = conversation_messages_raw(entries);
    materialize_user_attachments(&mut messages, cwd);
    messages
}

fn message_chars(message: &Value) -> usize {
    let content = match &message["content"] {
        Value::String(s) => {
            let image_est = if message.get("role").and_then(Value::as_str) == Some("user")
                && s.contains("](attachments/")
                && !s.starts_with("I ran this myself:\n$ ")
            {
                // Approximate image token footprint (~1,000 tokens ≈ 3,000 chars) before disk read/base64.
                extract_attachment_names(s).len().saturating_mul(3_000)
            } else {
                0
            };
            s.len().saturating_add(image_est)
        }
        Value::Array(parts) => parts
            .iter()
            .map(|p| {
                if let Some(t) = p["text"].as_str() {
                    t.len()
                } else if p["type"] == "image_url" {
                    // Approximate image token footprint (~1,000 tokens ≈ 3,000 chars) rather than raw base64 size.
                    3_000
                } else {
                    0
                }
            })
            .sum(),
        _ => 0,
    };
    content + message.get("tool_calls").map_or(0, json_value_chars)
}

/// Approximate serialized byte length of a JSON value without allocating a temporary String.
fn json_value_chars(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 8,
        Value::String(s) => s.len() + 2,
        Value::Array(items) => 2 + items.iter().map(|v| json_value_chars(v) + 1).sum::<usize>(),
        Value::Object(map) => 2 + map.iter().map(|(k, v)| k.len() + 4 + json_value_chars(v)).sum::<usize>(),
    }
}

/// Approximate character size of a message slice.
pub(crate) fn characters(messages: &[Value]) -> usize {
    messages.iter().map(message_chars).sum()
}

/// Keep the newest messages fitting within `budget` characters, always starting on a `user` turn boundary
/// so assistant/tool_call sequences are never orphaned.
pub(crate) fn newest(mut messages: Vec<Value>, budget: usize) -> Vec<Value> {
    if messages.is_empty() {
        return messages;
    }
    let sizes: Vec<usize> = messages.iter().map(message_chars).collect();
    let mut kept: usize = sizes.iter().sum();
    let mut from = 0;
    while from + 1 < messages.len() && (kept > budget || messages[from]["role"] != "user") {
        kept -= sizes[from];
        from += 1;
    }
    messages.drain(..from);
    messages
}

/// Build a compact `<prior-conversation>` handoff slice from parsed log entries for `lane` up to
/// that lane's last assistant reply, used once when switching or failing over to a CLI runtime that has no session yet.
pub(crate) fn handoff_context_from_entries<E: Borrow<LogEntry>>(entries: &[E], lane: &str, max_chars: usize) -> Option<String> {
    let last_assistant = entries.iter().rposition(|e| {
        let e = e.borrow();
        matches!(e, LogEntry::Assistant { .. }) && e.lane_id() == lane
    })?;
    let primary = crate::lanes::is_primary(lane);
    let mut turns: Vec<String> = Vec::new();
    for raw_entry in &entries[..=last_assistant] {
        let entry = raw_entry.borrow();
        if entry.lane_id() != lane {
            continue;
        }
        match entry {
            LogEntry::User { text, origin: None, .. } | LogEntry::User { text, origin: Some(crate::conversation_log::Origin::FollowUp), .. } => {
                let clean = text.trim();
                if !clean.is_empty() {
                    turns.push(format!("Owner: {clean}"));
                }
            }
            LogEntry::Command { command, output, excluded: false, .. } if primary => {
                let snippet = text::prefix(output.trim(), 400);
                turns.push(format!("Owner ran `$ {command}`:\n{snippet}"));
            }
            LogEntry::Assistant { content, error, .. } => {
                let mut texts = Vec::new();
                for part in content {
                    if let AssistantPart::Text { text } = part {
                        let clean = text.trim();
                        if !clean.is_empty() {
                            texts.push(clean);
                        }
                    }
                }
                if !texts.is_empty() {
                    turns.push(format!("Ghost: {}", texts.join("\n")));
                } else if let Some(err) = error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    turns.push(format!("Ghost (failed): {}", text::prefix(err, 240)));
                }
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        return None;
    }
    let mut kept = Vec::new();
    let mut total = 0usize;
    for chunk in turns.into_iter().rev() {
        let len = chunk.len() + 2;
        if !kept.is_empty() && total + len > max_chars {
            break;
        }
        total += len;
        kept.push(chunk);
    }
    kept.reverse();
    let body = escape_closing_tag_ci(&kept.join("\n\n"), "prior-conversation");
    Some(format!("<prior-conversation>\nPrior turns (context only; search older via `ghost show --search`):\n\n{body}\n</prior-conversation>"))
}

/// Build a compact `<prior-conversation>` handoff slice from `.conversation.jsonl` for `lane` up to
/// that lane's last assistant reply, used once when switching or failing over to a CLI runtime that has no session yet.
pub(crate) fn handoff_context(cwd: &Path, lane: &str, max_chars: usize) -> Option<String> {
    let entries = crate::conversation_log::read_log(cwd).ok()??;
    handoff_context_from_entries(&entries, lane, max_chars)
}

// ── Shared CLI subprocess lifecycle helpers (`agy`, `claude`, `codex`) ────

pub(crate) const STDERR_TAIL_BYTES: usize = 8_192;
pub(crate) const MODELS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
pub(crate) const CONTROL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub(crate) const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
pub(crate) const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

pub(crate) const IDLE_FLUSH_QUIET: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 120 } else { 1_500 });
pub(crate) const NOTICE_DETAIL_MAX: usize = 1_600;

/// Routes NDJSON frames from a persistent stdio agent's stdout reader thread (`agy acp`, `claude`,
/// `codex app-server`) to whichever control/prompt call is active, or to idle wakeup handling
/// between turns.
///
/// `dispatch` serializes idle handling across the reader thread and [`ActiveRoute::drop`] so frames
/// already buffered in the active channel right after a response (e.g. an immediate `usage_update`
/// or a post-turn background wakeup) are drained in strict FIFO order without ever being dropped.
pub(crate) struct StdioRouter {
    inner: std::sync::Mutex<StdioRouterInner>,
    dispatch: std::sync::Mutex<()>,
    on_unclaimed: Box<dyn Fn(&Value) + Send + Sync>,
}

#[derive(Default)]
struct StdioRouterInner {
    active: Option<std::sync::mpsc::Sender<Value>>,
    eof: bool,
}

pub(crate) struct ActiveRoute {
    router: std::sync::Arc<StdioRouter>,
    rx: std::sync::mpsc::Receiver<Value>,
}

impl ActiveRoute {
    pub(crate) fn recv(&self) -> Result<Value, std::sync::mpsc::RecvError> {
        self.rx.recv()
    }

    pub(crate) fn recv_timeout(&self, timeout: std::time::Duration) -> Result<Value, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for ActiveRoute {
    fn drop(&mut self) {
        let _serial = self.router.dispatch.lock().unwrap();
        self.router.inner.lock().unwrap().active = None;
        while let Ok(leftover) = self.rx.try_recv() {
            (self.router.on_unclaimed)(&leftover);
        }
    }
}

impl StdioRouter {
    pub(crate) fn new(on_unclaimed: impl Fn(&Value) + Send + Sync + 'static) -> Self {
        Self { inner: std::sync::Mutex::new(StdioRouterInner::default()), dispatch: std::sync::Mutex::new(()), on_unclaimed: Box::new(on_unclaimed) }
    }

    pub(crate) fn acquire(self: &std::sync::Arc<Self>) -> ActiveRoute {
        let _serial = self.dispatch.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut inner = self.inner.lock().unwrap();
        if !inner.eof {
            inner.active = Some(tx);
        }
        drop(inner);
        ActiveRoute { router: self.clone(), rx }
    }

    fn try_forward(&self, msg: Value) -> Option<Value> {
        let mut inner = self.inner.lock().unwrap();
        match inner.active.as_ref() {
            Some(tx) => match tx.send(msg) {
                Ok(()) => None,
                Err(std::sync::mpsc::SendError(unsent)) => {
                    inner.active = None;
                    Some(unsent)
                }
            },
            None => Some(msg),
        }
    }

    pub(crate) fn route_from_reader(&self, msg: Value) {
        let Some(msg) = self.try_forward(msg) else { return };
        let _serial = self.dispatch.lock().unwrap();
        let Some(msg) = self.try_forward(msg) else { return };
        (self.on_unclaimed)(&msg);
    }

    pub(crate) fn handle_unclaimed(&self, msg: &Value) {
        let _serial = self.dispatch.lock().unwrap();
        (self.on_unclaimed)(msg);
    }

    pub(crate) fn mark_eof(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.eof = true;
        inner.active = None;
    }
}

/// Spawn the continuous NDJSON stdout reader thread for a persistent stdio agent subprocess.
pub(crate) fn spawn_json_stdout_reader(
    stdout: std::process::ChildStdout,
    router: std::sync::Arc<StdioRouter>,
    on_eof: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || !trimmed.starts_with('{') {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                    router.route_from_reader(msg);
                }
            }
        }
        router.mark_eof();
        on_eof();
    })
}

struct IdleBuffer<T: Default> {
    translator: T,
    content: Vec<AssistantPart>,
    open_text: Option<(String, usize)>,
    open_thinking: Option<usize>,
    tool_parts: std::collections::HashMap<String, usize>,
    in_flight_tools: HashSet<String>,
    last_activity: Option<std::time::Instant>,
    flusher_running: bool,
    closed: bool,
}

impl<T: Default> Default for IdleBuffer<T> {
    fn default() -> Self {
        Self {
            translator: T::default(),
            content: Vec::new(),
            open_text: None,
            open_thinking: None,
            tool_parts: std::collections::HashMap::new(),
            in_flight_tools: HashSet::new(),
            last_activity: None,
            flusher_running: false,
            closed: false,
        }
    }
}

impl<T: Default> IdleBuffer<T> {
    fn has_publishable(&self) -> bool {
        self.content.iter().any(|p| match p {
            AssistantPart::Text { text } => !text.trim().is_empty(),
            AssistantPart::ToolCall { .. } | AssistantPart::Notice { .. } => true,
            _ => false,
        })
    }

    fn apply_event(&mut self, event: PassEvent) {
        match event {
            PassEvent::Thinking { delta, .. } => {
                if delta.is_empty() {
                    return;
                }
                self.open_text = None;
                match self.open_thinking.and_then(|idx| self.content.get_mut(idx)) {
                    Some(AssistantPart::Thinking { text }) => text.push_str(&delta),
                    _ => {
                        self.open_thinking = Some(self.content.len());
                        self.content.push(AssistantPart::Thinking { text: delta.trim_start_matches('\n').to_string() });
                    }
                }
            }
            PassEvent::Text { block, delta } => {
                if delta.is_empty() {
                    return;
                }
                self.open_thinking = None;
                let same = self.open_text.as_ref().is_some_and(|(key, _)| *key == block);
                if !same {
                    let idx = self.content.len();
                    self.content.push(AssistantPart::text(""));
                    self.open_text = Some((block, idx));
                }
                if let Some((_, idx)) = &self.open_text
                    && let Some(AssistantPart::Text { text }) = self.content.get_mut(*idx)
                {
                    text.push_str(&delta);
                }
            }
            PassEvent::ToolStart { id, name, args } => {
                self.open_text = None;
                self.open_thinking = None;
                let idx = self.content.len();
                self.tool_parts.insert(id.clone(), idx);
                self.in_flight_tools.insert(id.clone());
                self.content.push(AssistantPart::ToolCall { id, name, arguments: args, failed: false, output: None });
            }
            PassEvent::ToolUpdate { .. } => {}
            PassEvent::ToolEnd { id, is_error, output } => {
                self.in_flight_tools.remove(&id);
                if let Some(&idx) = self.tool_parts.get(&id)
                    && let Some(AssistantPart::ToolCall { failed, output: logged, .. }) = self.content.get_mut(idx)
                {
                    *failed = is_error;
                    *logged = Some(output);
                }
            }
            PassEvent::Notice { text, detail, failed } => {
                self.open_text = None;
                self.open_thinking = None;
                self.content.push(AssistantPart::Notice { text, detail, failed });
            }
            PassEvent::StepEnd => {
                self.open_text = None;
                self.open_thinking = None;
            }
            PassEvent::Usage(_) | PassEvent::Taken(_) => {}
        }
    }

    fn take_publishable(&mut self) -> Option<Vec<AssistantPart>> {
        let publishable = self.has_publishable();
        let parts = std::mem::take(&mut self.content);
        self.translator = T::default();
        self.open_text = None;
        self.open_thinking = None;
        self.tool_parts.clear();
        self.in_flight_tools.clear();
        self.last_activity = None;
        publishable.then_some(parts)
    }

    fn clear(&mut self) {
        self.content.clear();
        self.translator = T::default();
        self.open_text = None;
        self.open_thinking = None;
        self.tool_parts.clear();
        self.in_flight_tools.clear();
        self.last_activity = None;
    }
}

/// Accumulates unsolicited post-turn frames from a warm stdio runtime (`agy`, `claude`, `codex`)
/// and flushes them as proactive follow-up replies once quiet (or immediately on a terminal frame).
pub(crate) struct IdleCollector<T: Default + Send + 'static> {
    lane: String,
    sink: std::sync::Arc<std::sync::Mutex<Option<IdleSink>>>,
    buf: std::sync::Mutex<IdleBuffer<T>>,
    cv: std::sync::Condvar,
}

impl<T: Default + Send + 'static> IdleCollector<T> {
    pub(crate) fn new(lane: String, sink: std::sync::Arc<std::sync::Mutex<Option<IdleSink>>>) -> Self {
        Self { lane, sink, buf: std::sync::Mutex::new(IdleBuffer::default()), cv: std::sync::Condvar::new() }
    }

    pub(crate) fn ingest(self: &std::sync::Arc<Self>, translate: impl FnOnce(&mut T, &mut dyn FnMut(PassEvent))) {
        let mut buf = self.buf.lock().unwrap();
        if buf.closed {
            return;
        }
        let mut events = Vec::new();
        translate(&mut buf.translator, &mut |ev| events.push(ev));
        if events.is_empty() {
            return;
        }
        for ev in events {
            buf.apply_event(ev);
        }
        buf.last_activity = Some(std::time::Instant::now());
        self.cv.notify_all();
        if buf.has_publishable() && !buf.flusher_running {
            buf.flusher_running = true;
            let state = self.clone();
            std::thread::spawn(move || state.flush_loop());
        }
    }

    fn flush_loop(&self) {
        let drained = {
            let mut buf = self.buf.lock().unwrap();
            loop {
                if buf.closed || !buf.has_publishable() {
                    buf.flusher_running = false;
                    return;
                }
                if !buf.in_flight_tools.is_empty() {
                    buf = self.cv.wait(buf).unwrap();
                    continue;
                }
                let elapsed = buf.last_activity.map_or(IDLE_FLUSH_QUIET, |at| at.elapsed());
                if elapsed >= IDLE_FLUSH_QUIET {
                    let taken = buf.take_publishable();
                    buf.flusher_running = false;
                    break taken;
                }
                let remaining = IDLE_FLUSH_QUIET - elapsed;
                let (next_buf, _) = self.cv.wait_timeout(buf, remaining).unwrap();
                buf = next_buf;
            }
        };
        if let Some(parts) = drained {
            self.deliver(parts);
        }
    }

    fn deliver(&self, parts: Vec<AssistantPart>) {
        let sink = self.sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(&self.lane, parts);
        }
    }

    pub(crate) fn flush(&self) {
        let drained = {
            let mut buf = self.buf.lock().unwrap();
            let taken = buf.take_publishable();
            self.cv.notify_all();
            taken
        };
        if let Some(parts) = drained {
            self.deliver(parts);
        }
    }

    pub(crate) fn flush_and_close(&self) {
        let drained = {
            let mut buf = self.buf.lock().unwrap();
            buf.closed = true;
            let taken = buf.take_publishable();
            self.cv.notify_all();
            taken
        };
        if let Some(parts) = drained {
            self.deliver(parts);
        }
    }

    pub(crate) fn discard(&self) {
        let mut buf = self.buf.lock().unwrap();
        buf.clear();
        self.cv.notify_all();
    }
}

pub(crate) fn read_session_file(conversation_dir: &Path, file_name: &str) -> Option<String> {
    let text = crate::private_file::read_text(&conversation_dir.join(file_name)).ok()??;
    let id = text.trim();
    (!id.is_empty() && id.len() <= 128 && !id.starts_with('-') && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        .then(|| id.to_string())
}

pub(crate) fn write_session_file(conversation_dir: &Path, file_name: &str, id: &str) {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.starts_with('-') {
        return;
    }
    let path = conversation_dir.join(file_name);
    if let Some(parent) = path.parent() {
        let _ = crate::private_file::ensure_private_dir(parent);
    }
    let _ = crate::private_file::write_text_atomic(&path, &format!("{trimmed}\n"));
}

pub(crate) fn remove_session_file(conversation_dir: &Path, file_name: &str) {
    let _ = std::fs::remove_file(conversation_dir.join(file_name));
}

/// Per-lane persistent CLI subprocess pool with bounded warm process count (`MAX_RUNNING_LANES`).
/// Looking up a lane locks the outer map only briefly; each lane locks its own slot independently
/// so multiple lanes run in true parallel without blocking each other.
pub(crate) struct LanePool<T> {
    slots: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<Option<T>>>>>,
}

impl<T> Default for LanePool<T> {
    fn default() -> Self {
        Self { slots: std::sync::Mutex::new(std::collections::HashMap::new()) }
    }
}

impl<T> LanePool<T> {
    pub fn slot(&self, lane: &str) -> std::sync::Arc<std::sync::Mutex<Option<T>>> {
        let key = crate::lanes::normalize_lane(Some(lane));
        let mut map = self.slots.lock().unwrap();
        if !map.contains_key(&key) && map.len() >= crate::lanes::MAX_RUNNING_LANES {
            // Evict one idle lane slot (without blocking active lanes) to bound warm subprocesses.
            let evict_key = map.iter().find_map(|(k, slot)| (k != &key && slot.try_lock().is_ok()).then(|| k.clone()));
            if let Some(evict) = evict_key
                && let Some(slot) = map.remove(&evict)
                && let Ok(mut guard) = slot.try_lock()
            {
                *guard = None;
            }
        }
        map.entry(key).or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(None))).clone()
    }

    pub fn for_each_clear(&self, mut before_drop: impl FnMut(&mut T)) {
        let drained: Vec<_> = self.slots.lock().unwrap().drain().map(|(_, s)| s).collect();
        for slot in drained {
            let mut guard = slot.lock().unwrap();
            if let Some(client) = guard.as_mut() {
                before_drop(client);
            }
            *guard = None;
        }
    }

    pub fn clear(&self) {
        self.for_each_clear(|_| {});
    }
}

pub(crate) fn spawn_retry(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    let mut attempt = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && attempt < 5 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn wait_exited(child: &mut std::process::Child, grace: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    !matches!(child.try_wait(), Ok(None))
}

pub(crate) fn spawn_cancel_watchdog(pid: u32, finished: std::sync::Arc<std::sync::atomic::AtomicBool>, grace: std::time::Duration) {
    use std::sync::atomic::Ordering;
    if pid == 0 {
        return;
    }
    std::thread::spawn(move || {
        let wait_until = |dur: std::time::Duration| {
            let deadline = std::time::Instant::now() + dur;
            while std::time::Instant::now() < deadline {
                if finished.load(Ordering::SeqCst) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            finished.load(Ordering::SeqCst)
        };
        if wait_until(grace) {
            return;
        }
        let pgid = -(pid as libc::pid_t);
        // SAFETY: signals only the exact un-reaped process group created for this spawned CLI child.
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if wait_until(std::time::Duration::from_secs(2)) {
            return;
        }
        // SAFETY: ensures surviving members of that exact un-reaped process group exit after grace period.
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    });
}

pub(crate) fn shutdown_child_group(child: &mut std::process::Child, pid: u32, stderr_thread: &mut Option<std::thread::JoinHandle<()>>) {
    if !wait_exited(child, SHUTDOWN_GRACE) {
        let pgid = -(pid as libc::pid_t);
        // SAFETY: signals only the exact process group created for this spawned CLI child.
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if !wait_exited(child, std::time::Duration::from_millis(200)) {
            // SAFETY: final cleanup of this exact spawned process group after SIGTERM grace.
            unsafe {
                libc::kill(pgid, libc::SIGKILL);
            }
            let _ = child.wait();
        }
    }
    if let Some(thread) = stderr_thread.take() {
        let _ = thread.join();
    }
}

pub(crate) fn spawn_stderr_drain(mut stderr: std::process::ChildStderr) -> (std::sync::Arc<std::sync::Mutex<String>>, std::thread::JoinHandle<()>) {
    use std::io::Read;
    let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink = stderr_tail.clone();
    let thread = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(read) = stderr.read(&mut buf) {
            if read == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&buf[..read]);
            let mut tail = sink.lock().unwrap();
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
    (stderr_tail, thread)
}

pub(crate) fn write_ndjson_line(
    stdin: &std::sync::Arc<std::sync::Mutex<std::process::ChildStdin>>,
    label: &str,
    message: &Value,
) -> Result<(), String> {
    use std::io::Write;
    let mut guard = stdin.lock().unwrap();
    let encoded = serde_json::to_string(message).map_err(|e| format!("Failed to encode {label} message: {e}"))?;
    guard.write_all(encoded.as_bytes()).map_err(|e| format!("Failed writing to {label}: {e}"))?;
    guard.write_all(b"\n").map_err(|e| format!("Failed writing newline to {label}: {e}"))?;
    guard.flush().map_err(|e| format!("Failed flushing {label} stdin: {e}"))
}

/// Callback invoked when a persistent CLI session emits unsolicited assistant output while idle
/// (e.g. an `agy` daemon task or background cron waking the session after `end_turn`).
pub type IdleSink = std::sync::Arc<dyn Fn(&str, Vec<crate::conversation_log::AssistantPart>) + Send + Sync>;

/// What answers a ghost's turns and decision-model requests.
pub trait Answerer: Send + Sync {
    /// One pass; an error is the message the turn reports.
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String>;
    /// Register a callback invoked when a persistent CLI session emits unsolicited output while idle.
    fn set_idle_sink(&self, _sink: IdleSink) {}
    /// What a turn would be answered by now; None when nothing here can answer one.
    fn answering(&self) -> Option<Answering> {
        Some(Answering::default())
    }
    /// Whether `turn` consumes `PassInput::history` (local stateless backends do; persistent CLI sessions do not).
    fn needs_history(&self) -> bool {
        false
    }
    /// The owner's model choice: `None` for automatic default, or `Some("<model>")`.
    fn choose_model(&self, _named: Option<String>) {}
    /// Effective fallback priority order for automatic default mode.
    fn model_order(&self) -> Vec<crate::quota::OrderEntry> {
        crate::quota::default_order_entries()
    }
    /// Update the fallback priority order (`None` restores default order).
    fn choose_model_order(&self, _order: Option<Vec<crate::quota::OrderEntry>>) {}
    /// Runtime availability and quota summaries.
    fn runtimes(&self) -> Vec<crate::quota::RuntimeSummary> {
        Vec::new()
    }
    /// All switchable subscription and API-key accounts across providers.
    fn accounts(&self) -> Vec<crate::accounts::AccountSummary> {
        Vec::new()
    }
    /// Warm up an existing CLI session on disk so tier/context and prompt cache are ready.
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
    /// Collect conversational model, fallback order, runtime/quota summaries, accounts, and decision model in one pass.
    fn snapshot(&self) -> RuntimeSnapshot {
        RuntimeSnapshot {
            model: self.answering(),
            model_order: self.model_order(),
            runtimes: self.runtimes(),
            accounts: self.accounts(),
            deciding: self.deciding(),
        }
    }
}

// ── Shared multi-runtime tool formatting (`local`, `agy`, `claude`, `codex`) ─

/// Status of one checklist item from `update_steps`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Pending,
    InProgress,
    Done,
    Skipped,
    Failed,
}

impl StepStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "in_progress" => Self::InProgress,
            "done" => Self::Done,
            "skipped" => Self::Skipped,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Done => "✓",
            Self::InProgress => "▸",
            Self::Pending => "○",
            Self::Failed => "✗",
            Self::Skipped => "–",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            Self::Done => "step-done",
            Self::InProgress => "step-active",
            Self::Pending => "step-pending",
            Self::Failed => "step-failed",
            Self::Skipped => "step-skipped",
        }
    }
}

/// One checklist item from `update_steps`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepItem {
    pub title: String,
    pub status: StepStatus,
}

/// Extract the structured checklist from an `update_steps` tool call, if present.
pub fn steps_of(name: &str, args: &Value) -> Option<Vec<StepItem>> {
    if name != "update_steps" {
        return None;
    }
    let items: Vec<StepItem> = args
        .get("steps")?
        .as_array()?
        .iter()
        .filter_map(|step| {
            let title = step.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
            let status = StepStatus::parse(step.get("status").and_then(Value::as_str).unwrap_or("pending"));
            Some(StepItem { title, status })
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

/// Format checklist items as multi-line plain text for terminal / Markdown surfaces.
pub fn format_steps_lines(steps: &[StepItem]) -> String {
    steps.iter().map(|s| format!("{} {}", s.status.glyph(), s.title)).collect::<Vec<_>>().join("\n")
}

fn first_line(args: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(raw) = args.get(*key).and_then(Value::as_str)
            && let Some(line) = raw.trim().lines().next().map(str::trim).filter(|s| !s.is_empty())
        {
            let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
            return Some(collapsed);
        }
    }
    None
}

fn short_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    Path::new(trimmed).file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty()).unwrap_or(trimmed).to_string()
}

fn clip(s: String, max: usize) -> String {
    if text::len(&s) > max { format!("{}…", text::prefix(&s, max.saturating_sub(1))) } else { s }
}

/// Concise human-readable status line for tools across all four runtimes (`local`, `agy`, `claude`, `codex`).
/// Shared across `ghostd` (`state.json` `doing`), `ghost-bar`, `ghost say`, and `ghost show`.
pub fn call_shown(name: &str, args: &Value) -> String {
    match name {
        "bash" | "run_command" => {
            if let Some(desc) = first_line(args, &["description", "toolSummary"]) {
                clip(desc, 200)
            } else if let Some(cmd) = first_line(args, &["command", "CommandLine"]) {
                clip(format!("$ {cmd}"), 200)
            } else {
                "Running…".to_string()
            }
        }
        "ask_question" => "Asking you".to_string(),
        "read_file" => match first_line(args, &["Path", "path", "file_path"]) {
            Some(path) => {
                let base = short_path(&path);
                let start = args.get("StartLine").or_else(|| args.get("start_line")).and_then(Value::as_u64);
                let end = args.get("EndLine").or_else(|| args.get("end_line")).and_then(Value::as_u64);
                match (start, end) {
                    (Some(s), Some(e)) => format!("Reading {base}:{s}-{e}"),
                    (Some(s), None) => format!("Reading {base}:{s}+"),
                    _ => format!("Reading {base}"),
                }
            }
            None => "Reading file".to_string(),
        },
        "write_file" => {
            let verb =
                if args.get("Append").or_else(|| args.get("append")).and_then(Value::as_bool) == Some(true) { "Appending to" } else { "Writing" };
            match first_line(args, &["Path", "path", "file_path"]) {
                Some(path) => format!("{verb} {}", short_path(&path)),
                None => format!("{verb} file"),
            }
        }
        "edit_file" => match first_line(args, &["Path", "path", "file_path"]) {
            Some(path) => {
                let base = short_path(&path);
                match args.get("Edits").and_then(Value::as_array).map(Vec::len) {
                    Some(n) if n > 1 => format!("Editing {base} ({n} edits)"),
                    _ => format!("Editing {base}"),
                }
            }
            None => "Editing file".to_string(),
        },
        "search_web" => match (first_line(args, &["query", "Query"]), first_line(args, &["domain", "Domain"])) {
            (Some(q), Some(d)) => clip(format!("Searching web: {q} ({d})"), 200),
            (Some(q), None) => clip(format!("Searching web: {q}"), 200),
            _ => "Searching web".to_string(),
        },
        "Grep" => match first_line(args, &["pattern"]) {
            Some(p) => clip(format!("Searching: {p}"), 200),
            None => "Searching files".to_string(),
        },
        "Glob" => match first_line(args, &["pattern"]) {
            Some(p) => clip(format!("Finding files: {p}"), 200),
            None => "Finding files".to_string(),
        },
        "WebFetch" => match first_line(args, &["url"]) {
            Some(u) => clip(format!("Fetching {u}"), 200),
            None => "Fetching web page".to_string(),
        },
        "Skill" => match first_line(args, &["skill", "name"]) {
            Some(s) => clip(format!("Using skill: {s}"), 200),
            None => "Using skill".to_string(),
        },
        "LSP" => match (first_line(args, &["operation"]), first_line(args, &["filePath", "file_path", "path"])) {
            (Some(op), Some(p)) => format!("Code lookup ({op}): {}", short_path(&p)),
            (Some(op), None) => format!("Code lookup ({op})"),
            _ => "Code lookup".to_string(),
        },
        "ToolSearch" => match first_line(args, &["query"]) {
            Some(q) => clip(format!("Loading tool: {q}"), 200),
            None => "Loading tools".to_string(),
        },
        "Monitor" => match first_line(args, &["description", "command"]) {
            Some(d) => clip(format!("Monitoring: {d}"), 200),
            None => "Monitoring process".to_string(),
        },
        "EnterPlanMode" => "Entering plan mode".to_string(),
        "ExitPlanMode" => "Reviewing plan".to_string(),
        "EnterWorktree" => match first_line(args, &["name"]) {
            Some(n) => format!("Opening worktree: {n}"),
            None => "Opening worktree".to_string(),
        },
        "ExitWorktree" => "Leaving worktree".to_string(),
        "PushNotification" => match first_line(args, &["title", "message"]) {
            Some(t) => clip(format!("Sending alert: {t}"), 200),
            None => "Sending alert".to_string(),
        },
        "RemoteTrigger" => match first_line(args, &["name", "id", "action"]) {
            Some(t) => clip(format!("Remote trigger: {t}"), 200),
            None => "Running remote trigger".to_string(),
        },
        "McpTaskCheck" => "Checking MCP task".to_string(),
        "ReportFindings" => "Reporting findings".to_string(),
        "DesignSync" => "Syncing design".to_string(),
        "SendToProject" | "SendToProjectContext" => match first_line(args, &["project", "target", "message"]) {
            Some(t) => clip(format!("Sending to project: {t}"), 200),
            None => "Sending to project".to_string(),
        },
        "image_generation" => match first_line(args, &["prompt", "revisedPrompt"]) {
            Some(p) => clip(format!("Generating image: {p}"), 200),
            None => "Generating image".to_string(),
        },
        "sleep" => match args.get("duration_ms").or_else(|| args.get("durationMs")).and_then(Value::as_u64) {
            Some(ms) if ms >= 1_000 => format!("Waiting {}s", ms.div_ceil(1_000)),
            _ => "Waiting…".to_string(),
        },
        "review_mode" => match (args.get("exited").and_then(Value::as_bool), first_line(args, &["review"])) {
            (Some(true), Some(r)) => clip(format!("Finished review: {r}"), 200),
            (Some(true), None) => "Finished review".to_string(),
            (_, Some(r)) => clip(format!("Reviewing: {r}"), 200),
            _ => "Reviewing changes".to_string(),
        },
        "Agent" | "Task" => match first_line(args, &["description", "subagent_type"]) {
            Some(d) => clip(format!("Subagent: {d}"), 200),
            None => "Running subagent".to_string(),
        },
        "update_steps" => match steps_of(name, args) {
            Some(steps) => {
                let total = steps.len();
                let done = steps.iter().filter(|s| matches!(s.status, StepStatus::Done | StepStatus::Skipped)).count();
                if let Some(active) = steps.iter().find(|s| s.status == StepStatus::InProgress) {
                    clip(format!("Steps ({done}/{total}): {}", active.title), 200)
                } else if done == total {
                    format!("Steps ({done}/{total}): Done")
                } else {
                    format!("Steps ({done}/{total})")
                }
            }
            None => "Updating steps".to_string(),
        },
        "manage_task" => {
            let action = first_line(args, &["Action", "action"]).unwrap_or_default();
            let id = first_line(args, &["TaskId", "task_id", "id"]);
            let subject = first_line(args, &["subject", "description"]);
            match (action.as_str(), id, subject) {
                ("list", _, _) => "Listing background tasks".to_string(),
                ("create", _, Some(s)) => clip(format!("Creating task: {s}"), 200),
                ("create", _, None) => "Creating task".to_string(),
                ("update", Some(id), Some(s)) => clip(format!("Updating task {id}: {s}"), 200),
                ("update", Some(id), None) => format!("Updating task {id}"),
                ("status" | "get", Some(id), _) => format!("Checking task {id}"),
                ("status" | "get", None, _) => "Checking background task".to_string(),
                ("send_input", Some(id), _) => format!("Sending input to task {id}"),
                ("send_input", None, _) => "Sending task input".to_string(),
                ("kill", Some(id), _) => format!("Stopping task {id}"),
                ("kill", None, _) => "Stopping background task".to_string(),
                (a, _, _) if !a.is_empty() => format!("Task: {a}"),
                _ => "Managing task".to_string(),
            }
        }
        "define_subagent" => match first_line(args, &["Name", "name"]) {
            Some(n) => format!("Defining subagent: {n}"),
            None => "Defining subagent".to_string(),
        },
        "invoke_subagent" => match first_line(args, &["description", "Role", "role", "TypeName", "type_name"]) {
            Some(role) => clip(format!("Subagent: {role}"), 200),
            None => "Running subagent".to_string(),
        },
        "manage_subagents" => match first_line(args, &["Action", "action"]).as_deref() {
            Some("list") => "Listing subagents".to_string(),
            Some("kill") => "Stopping subagent".to_string(),
            Some("kill_all") => "Stopping all subagents".to_string(),
            Some("wait") => "Waiting on subagent".to_string(),
            Some(a) => format!("Subagents: {a}"),
            None => "Managing subagents".to_string(),
        },
        "send_message" => match first_line(args, &["Recipient", "recipient", "to"]) {
            Some(to) => clip(format!("Messaging {to}"), 200),
            None => "Sending message".to_string(),
        },
        "schedule" => {
            match first_line(args, &["action", "Action"]).as_deref() {
                Some("list") => return "Listing schedules".to_string(),
                Some("delete") => {
                    return match first_line(args, &["id", "job_id"]) {
                        Some(id) => format!("Deleting schedule {id}"),
                        None => "Deleting schedule".to_string(),
                    };
                }
                _ => {}
            }
            let cron = first_line(args, &["CronExpression", "cron_expression", "cron"]);
            let dur = args.get("DurationSeconds").or_else(|| args.get("duration_seconds")).and_then(Value::as_u64);
            let prompt = first_line(args, &["Prompt", "prompt", "reason"]);
            let when = match (cron, dur) {
                (Some(c), _) => Some(c),
                (None, Some(s)) => Some(format!("{s}s")),
                (None, None) => None,
            };
            match (when, prompt) {
                (Some(w), Some(p)) => clip(format!("Scheduling ({w}): {p}"), 200),
                (Some(w), None) => format!("Scheduling ({w})"),
                (None, Some(p)) => clip(format!("Scheduling: {p}"), 200),
                (None, None) => "Scheduling task".to_string(),
            }
        }
        "run_workflow" => match first_line(args, &["Description", "description", "name"]) {
            Some(desc) => clip(format!("Workflow: {desc}"), 200),
            None => match first_line(args, &["ScriptPath", "script_path"]) {
                Some(path) => format!("Workflow: {}", short_path(&path)),
                None => "Running workflow".to_string(),
            },
        },
        "swarm" => {
            let action = first_line(args, &["action", "Action"]).unwrap_or_default();
            let name = first_line(args, &["name", "Name"]);
            let title = first_line(args, &["title", "Title"]);
            match (action.as_str(), name, title) {
                ("status", _, _) => "Swarm: status".to_string(),
                ("models", _, _) => "Swarm: models".to_string(),
                ("title", _, Some(t)) => clip(format!("Swarm: {t}"), 200),
                ("add", Some(n), _) => format!("Swarm: add {n}"),
                ("add", None, _) => "Swarm: add worker".to_string(),
                ("model", Some(n), _) => format!("Swarm: switch model ({n})"),
                ("model", None, _) => "Swarm: switch model".to_string(),
                ("kill", Some(n), _) => format!("Swarm: stop {n}"),
                ("kill", None, _) => "Swarm: stop worker".to_string(),
                (a, _, _) if !a.is_empty() => format!("Swarm: {a}"),
                _ => "Swarm".to_string(),
            }
        }
        other => {
            if let Some(desc) = first_line(args, &["description", "toolSummary"]) {
                clip(desc, 200)
            } else if let Some((server, tool)) = other.split_once(':') {
                clip(format!("{server}: {tool}"), 200)
            } else if !other.is_empty() {
                other.to_string()
            } else {
                "Running…".to_string()
            }
        }
    }
}

#[cfg(test)]
#[path = "turn_tests.rs"]
pub(crate) mod tests;
