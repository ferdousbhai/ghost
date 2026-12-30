//! What the ghost looked at in a turn: the items its commands showed it, which a client
//! draws as cards under the answer. The model is told none of this and asked for none of it. Each of the owner's
//! apps says what its command showed, a line an item, in the file `GHOST_SOURCES` names; a file of the owner's
//! documents that a command names is one too, and so is an item in the JSON that any other command printed.
//! Which of them the answer is about is told from the answer itself.
use crate::text;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

/// The variable a turn's commands are given: the file an app adds its lines to.
pub const VARIABLE: &str = "GHOST_SOURCES";
/// That file's name, in the conversation's directory.
const FILE: &str = ".sources.jsonl";
/// As many lines of it as are read, and as much of each.
const LINES: usize = 400;
const LINE: usize = 8_000;
/// The cards an answer has, and those folded under them.
pub const CITED: usize = 6;
pub const ALSO: usize = 12;
/// The app a file of the owner's documents is said to be from.
pub const FILES: &str = "files";
/// As much of a command's output as is read for items, as deep, and as many items of one command.
const OUTPUT: usize = 256_000;
const DEPTH: usize = 6;
const ITEMS: usize = 50;
/// The names programs give an item's fields, the first that is there.
const ID: [&str; 2] = ["id", "resourceName"];
const TITLE: [&str; 6] = ["title", "subject", "name", "summary", "displayName", "names"];
const FROM: [&str; 7] = ["from", "sender", "creator", "organizer", "calendar", "chat", "list"];
const AT: [&str; 10] = ["at", "date", "internalDate", "start", "starts_at", "active_at", "updated_at", "created_at", "updated", "created"];
const TEXT: [&str; 6] = ["snippet", "text", "preview", "body", "description", "summary"];
/// The names of a field that is an object: a title's, a person's.
const SAID: [&str; 7] = ["title", "name", "displayName", "email", "email_address", "address", "value"];

/// One item a command showed.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The app that holds it, by its command's name.
    pub app: String,
    /// What tells it from the app's other items; a file's path.
    pub id: String,
    /// Read in full, not only listed among a search's results.
    pub read: bool,
    pub title: String,
    /// Who it is from, or where it is: a sender, a chat, a calendar, a folder.
    pub from: Option<String>,
    /// When it is of, in Unix milliseconds.
    pub at: Option<i64>,
    /// Its first words.
    pub text: Option<String>,
}

impl Source {
    pub fn to_json(&self) -> Value {
        let mut value = json!({ "app": self.app, "id": self.id, "read": self.read, "title": self.title });
        for (key, field) in [("from", &self.from), ("text", &self.text)] {
            if let Some(field) = field {
                value[key] = json!(field);
            }
        }
        if let Some(at) = self.at {
            value["at"] = json!(at);
        }
        value
    }

    fn clip(raw: &str, most: usize) -> Option<String> {
        let said = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        (!said.is_empty()).then(|| text::prefix(&said, most).to_string())
    }

    pub(crate) fn from_parts(app: &str, id: &str, read: bool, title: &str, from: Option<&str>, at: Option<i64>, text: Option<&str>) -> Option<Self> {
        // An app is a command's name and nothing else: it is what a client runs to open the item.
        let app = Self::clip(app, 40).filter(|app| app.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))?;
        if id.is_empty() || id.len() > 1_000 || id.trim_start().starts_with('-') || id.chars().any(char::is_control) {
            return None;
        }
        Some(Self {
            app,
            id: id.to_string(),
            read,
            title: Self::clip(title, 160)?,
            from: from.and_then(|from| Self::clip(from, 80)),
            at,
            text: text.and_then(|text| Self::clip(text, 240)),
        })
    }

    /// The item a line or a logged value says, its words clipped; None when it names no app, item or title. A
    /// line says `how` (`read` or `listed`); the log says `read`.
    pub fn from_json(value: &Value) -> Option<Self> {
        Self::from_parts(
            value.get("app")?.as_str()?,
            value.get("id")?.as_str()?,
            value["how"] == "read" || value["read"] == true,
            value.get("title")?.as_str()?,
            value.get("from").and_then(Value::as_str),
            value.get("at").and_then(Value::as_i64),
            value.get("text").and_then(Value::as_str),
        )
    }
}

pub fn file(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// Per-lane sources file inside `conversation/`: `"main"` uses `.sources.jsonl`, side lanes use `.sources-<lane>.jsonl`.
pub fn lane_file(dir: &Path, lane: &str) -> PathBuf {
    if crate::lanes::is_primary(lane) || !crate::lanes::is_valid_lane_id(lane) { file(dir) } else { dir.join(format!(".sources-{lane}.jsonl")) }
}

/// Before a pass: nothing has been shown yet. The file is made empty and owner-only here, so every app appends
/// to a private file whichever writes first: what they write is the owner's mail and messages, and an app that
/// creates the file itself may use the default mode, which another app then rightly refuses to append to.
#[cfg(test)]
pub fn start(dir: &Path) {
    start_file(&file(dir));
}

pub fn start_file(path: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let _ = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
}

/// What the apps said their commands showed, in the order they said it.
#[cfg(test)]
pub fn said(dir: &Path) -> Vec<Source> {
    said_file(&file(dir))
}

pub fn said_file(path: &Path) -> Vec<Source> {
    let Ok(file) = std::fs::File::open(path) else { return Vec::new() };
    // Bound total bytes read so a runaway app cannot blow up memory.
    let mut reader = BufReader::new(file.take((LINES * LINE * 2) as u64));
    let mut raw = Vec::new();
    let mut found = Vec::new();
    let mut kept_lines = 0;
    while kept_lines < LINES {
        raw.clear();
        let Ok(read) = reader.read_until(b'\n', &mut raw) else { break };
        if read == 0 {
            break;
        }
        let line = match std::str::from_utf8(&raw) {
            Ok(line) => line.trim_end_matches(['\r', '\n']),
            Err(_) => continue,
        };
        if line.len() > LINE {
            continue;
        }
        kept_lines += 1;
        // A file or recall entry is the daemon's own to say: no external line stands in for one.
        if let Ok(value) = serde_json::from_str::<Value>(line)
            && let Some(source) = Source::from_json(&value).filter(|source| source.app != FILES && source.app != "recall")
        {
            found.push(source);
        }
    }
    found
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellQuote {
    Double,
    Single,
    AnsiSingle,
}

/// A command's words, as a shell would split them: quotes, ANSI-C `$'...'`, and backslashes kept a path with spaces in one.
fn words(command: &str) -> Vec<String> {
    let (mut out, mut word, mut quote, mut any) = (Vec::new(), String::new(), None::<ShellQuote>, false);
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(ShellQuote::Double), '"') | (Some(ShellQuote::Single | ShellQuote::AnsiSingle), '\'') => quote = None,
            (Some(ShellQuote::Double | ShellQuote::AnsiSingle), '\\') | (None, '\\') => word.extend(chars.next()),
            (Some(_), c) => word.push(c),
            (None, '$') if chars.peek() == Some(&'\'') => {
                chars.next();
                (quote, any) = (Some(ShellQuote::AnsiSingle), true);
            }
            (None, '\'') => (quote, any) = (Some(ShellQuote::Single), true),
            (None, '"') => (quote, any) = (Some(ShellQuote::Double), true),
            (None, c) if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')') => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            (None, c) => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

/// Split a command into its sequential shell steps (`&&`, `;`, or newlines outside quotes/comments).
fn shell_steps(command: &str) -> Vec<&str> {
    let (mut steps, mut start, mut quote, mut skip, mut comment) = (Vec::new(), 0, None::<ShellQuote>, false, false);
    let mut prev_sep = true;
    for (at, c) in command.char_indices() {
        if comment {
            if c == '\n' {
                comment = false;
                start = at + 1;
                prev_sep = true;
            }
            continue;
        }
        if std::mem::take(&mut skip) {
            prev_sep = false;
            continue;
        }
        let cut = match (quote, c) {
            (Some(ShellQuote::Double), '"') | (Some(ShellQuote::Single | ShellQuote::AnsiSingle), '\'') => {
                quote = None;
                0
            }
            (Some(ShellQuote::Double | ShellQuote::AnsiSingle) | None, '\\') => {
                skip = true;
                0
            }
            (Some(_), _) => 0,
            (None, '#') if prev_sep => {
                steps.push(&command[start.min(at)..at]);
                comment = true;
                0
            }
            (None, '$') if command[at + 1..].starts_with('\'') => {
                quote = Some(ShellQuote::AnsiSingle);
                skip = true;
                0
            }
            (None, '\'') => {
                quote = Some(ShellQuote::Single);
                0
            }
            (None, '"') => {
                quote = Some(ShellQuote::Double);
                0
            }
            (None, ';' | '\n' | '\r') => 1,
            (None, '&') if command[at + 1..].starts_with('&') => 2,
            _ => 0,
        };
        if cut > 0 {
            steps.push(&command[start.min(at)..at]);
            start = at + cut;
            prev_sep = true;
        } else {
            prev_sep = quote.is_none() && (c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'));
        }
    }
    if !comment {
        steps.push(&command[start.min(command.len())..]);
    }
    steps
}

/// The last of a command's steps (`cd there && tool list` is `tool list`): what is after its last `&&` or `;`
/// outside quotes.
fn last_step(command: &str) -> &str {
    shell_steps(command).into_iter().rev().find(|step| !step.trim().is_empty()).unwrap_or(command)
}

/// The program a command runs: of its last step, the first word that sets no variable, without its folder.
fn program(command: &str) -> Option<String> {
    let sets =
        |word: &str| word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    let word = words(last_step(command)).into_iter().find(|word| !sets(word))?;
    word.rsplit('/').next().map(str::to_string)
}

/// A field's words: a string, an object's name, or the first of a list.
fn words_of(field: &Value) -> Option<String> {
    match field {
        Value::String(words) => Some(words.trim().to_string()).filter(|words| !words.is_empty()),
        Value::Object(_) => SAID.iter().find_map(|name| field[*name].as_str().map(str::trim).filter(|words| !words.is_empty()).map(str::to_string)),
        Value::Array(list) => words_of(list.first()?),
        _ => None,
    }
}

/// A field's time in Unix milliseconds: a number of seconds or milliseconds, a time in words, or an object's.
fn when(field: &Value) -> Option<i64> {
    let stamp = |number: i64| if number.unsigned_abs() < 100_000_000_000 { number.saturating_mul(1_000) } else { number };
    match field {
        Value::Number(number) => number.as_i64().map(stamp),
        Value::String(text) if text.len() >= 9 && text.bytes().all(|b| b.is_ascii_digit()) => text.parse().ok().map(stamp),
        Value::String(text) => crate::clock::parse_rfc3339(text),
        Value::Object(_) => ["dateTime", "date"].iter().find_map(|name| when(&field[*name])),
        _ => None,
    }
}

/// A mail's headers, wherever they are under an object: a `headers` list of `{ name, value }`.
fn headers(value: &Value, depth: usize) -> Option<&Vec<Value>> {
    match value {
        _ if depth > 4 => None,
        Value::Object(fields) => fields
            .get("headers")
            .and_then(Value::as_array)
            .filter(|list| list.iter().any(|header| header["name"].is_string() && header["value"].is_string()))
            .or_else(|| fields.values().find_map(|field| headers(field, depth + 1))),
        Value::Array(list) => headers(list.first()?, depth + 1),
        _ => None,
    }
}

/// An object as an item, where it has an id and a title by the names programs use.
fn item(object: &Value, app: &str, listed: bool) -> Option<Source> {
    let id = match ID.iter().map(|name| &object[*name]).find(|id| !id.is_null())? {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    let headers = headers(object, 0);
    let header = |name: &str| {
        headers?
            .iter()
            .find(|header| header["name"].as_str().is_some_and(|said| said.eq_ignore_ascii_case(name)))
            .and_then(|header| words_of(&header["value"]))
    };
    let title = TITLE.iter().find_map(|name| words_of(&object[*name])).or_else(|| header("subject"))?;
    let from = FROM.iter().find_map(|name| words_of(&object[*name])).or_else(|| header("from"));
    let at = AT.iter().find_map(|name| when(&object[*name])).or_else(|| crate::clock::parse_rfc3339(&header("date")?));
    let text = TEXT.iter().filter_map(|name| words_of(&object[*name])).find(|text| *text != title);
    Source::from_parts(app, &id, !listed, &title, from.as_deref(), at, text.as_deref())
}

/// The items under a value. An object that says who it is from, when it is of or its first words is one, whole.
/// One with a name alone is one where no list of it holds items: such a list is what the command showed.
fn items(value: &Value, app: &str, listed: bool, depth: usize, found: &mut Vec<Source>) {
    if depth > DEPTH || found.len() >= ITEMS {
        return;
    }
    match value {
        Value::Array(list) => list.iter().for_each(|each| items(each, app, true, depth + 1, found)),
        Value::Object(fields) => {
            let item = item(value, app, listed);
            if item.as_ref().is_some_and(|item| item.from.is_some() || item.at.is_some() || item.text.is_some()) {
                found.extend(item);
                return;
            }
            let before = found.len();
            for field in fields.values().filter(|field| item.is_none() || field.is_array()) {
                items(field, app, listed, depth + 1, found);
            }
            if found.len() == before {
                found.extend(item);
            }
        }
        _ => {}
    }
}

/// An unsent message or email draft created/edited during a pass (shown inline during `ask_question`
/// so the owner can open it in the app's composer or edit it directly inside `ghost-bar`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftCard {
    /// App CLI command name (`wacli`, `tgcli`, `sigcli`, `gmsgcli`, `imsgcli`, `cloudmail`, `icloud`).
    pub app: String,
    /// Single validated argument for `<app> open <id>`.
    pub id: String,
    /// Recipient or subject line.
    pub title: String,
    /// Full draft text (newlines preserved, untruncated).
    pub text: String,
}

impl DraftCard {
    pub fn to_json(&self) -> Value {
        json!({ "app": self.app, "id": self.id, "title": self.title, "text": self.text })
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let app = value.get("app")?.as_str()?.trim();
        let id = value.get("id")?.as_str()?.trim();
        let title = value.get("title")?.as_str()?.trim();
        let text = value.get("text")?.as_str()?;
        Self::new(app, id, title, text)
    }

    /// Parse all staged drafts from a payload carrying `"drafts": [...]` (falling back to single `"draft"`).
    pub fn list_from_json(container: &Value) -> Vec<Self> {
        if let Some(arr) = container.get("drafts").and_then(Value::as_array) {
            return arr.iter().filter_map(Self::from_json).collect();
        }
        container.get("draft").and_then(Self::from_json).into_iter().collect()
    }

    fn new(app: &str, id: &str, title: &str, body: &str) -> Option<Self> {
        if !matches!(app, "wacli" | "tgcli" | "sigcli" | "gmsgcli" | "imsgcli" | "cloudmail" | "icloud") {
            return None;
        }
        if id.is_empty() || id.len() > 1_000 || id.starts_with('-') || id.chars().any(char::is_control) {
            return None;
        }
        let body = body.trim();
        if body.is_empty() {
            return None;
        }
        let title = Source::clip(title, 160).unwrap_or_else(|| app.to_string());
        Some(Self { app: app.to_string(), id: id.to_string(), title, text: body.to_string() })
    }
}

/// Effect of one finished shell command on a running lane's staged draft cards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftUpdate {
    Set(DraftCard),
    Clear { app: String, id: Option<String> },
    None,
}

/// Apply one `DraftUpdate` to a lane's staged drafts (deduped by `(app, id)`).
/// Returns `true` when the list changed.
pub fn apply_draft_update(drafts: &mut Vec<DraftCard>, update: DraftUpdate) -> bool {
    match update {
        DraftUpdate::Set(card) => {
            if let Some(existing) = drafts.iter_mut().find(|d| d.app == card.app && d.id == card.id) {
                if *existing == card {
                    return false;
                }
                *existing = card;
                return true;
            }
            drafts.push(card);
            true
        }
        DraftUpdate::Clear { app, id } => {
            let before = drafts.len();
            drafts.retain(|d| !(d.app == app && (id.is_none() || id.as_deref() == Some(d.id.as_str()))));
            drafts.len() != before
        }
        DraftUpdate::None => false,
    }
}

/// Extract top-level JSON values from mixed command stdout (handles leading log lines and multiple JSON objects).
fn json_values(output: &str) -> Vec<Value> {
    let mut found = Vec::new();
    let mut offset = 0usize;
    while offset < output.len() {
        let rest = &output[offset..];
        let next_line = rest.find('\n').map_or(rest.len(), |i| i + 1);
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if trimmed.starts_with(['{', '[']) {
            let mut de = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
            if let Some(Ok(val)) = de.next() {
                let consumed = (trimmed.as_ptr() as usize - rest.as_ptr() as usize) + de.byte_offset();
                found.push(val);
                offset += consumed.max(1);
                continue;
            }
        }
        offset += next_line;
    }
    found
}

fn draft_card_from_value(app: &str, value: &Value) -> Option<DraftCard> {
    let obj = draft_object(value)?;
    let raw_id = match obj.get("id") {
        Some(Value::String(id)) => id.trim().to_string(),
        Some(Value::Number(id)) => id.to_string(),
        _ => return None,
    };
    if raw_id.is_empty() {
        return None;
    }
    let id = if app == "icloud" && !raw_id.starts_with("mail:") { format!("mail:{raw_id}") } else { raw_id };
    let title = ["name", "subject", "to", "chat"].iter().find_map(|key| obj.get(*key).and_then(words_of)).unwrap_or_else(|| id.clone());
    let body = draft_text_field(obj, &["text", "body", "caption", "message"])?;
    DraftCard::new(app, &id, &title, &body)
}

fn draft_id_from_values(values: &[Value]) -> Option<String> {
    values.iter().find_map(|parsed| {
        draft_object(parsed).and_then(|obj| match obj.get("id") {
            Some(Value::String(id)) if !id.trim().is_empty() => Some(id.trim().to_string()),
            Some(Value::Number(id)) => Some(id.to_string()),
            _ => None,
        })
    })
}

fn draft_object(value: &Value) -> Option<&Value> {
    if let Some(data) = value.get("data") {
        if data.is_object() {
            return Some(data);
        }
        if let Some(first) = data.as_array().and_then(|arr| arr.first())
            && first.is_object()
        {
            return Some(first);
        }
    }
    value.is_object().then_some(value)
}

fn draft_text_field(obj: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| obj.get(*key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
}

/// Positional words in `rest`, skipping flags and the argument of common value-taking options (`--rev 2`, `--account foo`, ...).
fn positional_args<'a>(rest: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut after_ddash = false;
    for &tok in rest {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if !after_ddash && tok == "--" {
            after_ddash = true;
            continue;
        }
        if !after_ddash && tok.starts_with('-') {
            if !tok.contains('=')
                && matches!(
                    tok,
                    "--rev"
                        | "-r"
                        | "--account"
                        | "-a"
                        | "--to"
                        | "--chat"
                        | "--file"
                        | "--caption"
                        | "--message"
                        | "-m"
                        | "--subject"
                        | "-s"
                        | "--reply-to"
                        | "--folder"
                        | "--format"
                        | "--output"
                        | "--profile"
                        | "--timeout"
                )
            {
                skip_next = true;
            }
            continue;
        }
        out.push(tok);
    }
    out
}

/// Inspect one shell step for native CLI draft creation/editing/sending/deletion, parsing stdout JSON lazily
/// only when a draft subcommand actually matched.
fn draft_update_step(step: &str, output: &str, values: &mut Option<Vec<Value>>, cursor: &mut usize) -> DraftUpdate {
    let tokens = words(step);
    let sets =
        |word: &str| word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    let mut iter = tokens.iter().skip_while(|word| sets(word));
    let Some(app) = iter.next().and_then(|word| word.rsplit('/').next()) else { return DraftUpdate::None };
    let rest: Vec<&str> = iter.map(String::as_str).collect();
    let subs = positional_args(&rest);
    let is_draft_set = match app {
        "wacli" | "tgcli" | "sigcli" | "gmsgcli" | "imsgcli" => match (subs.first().copied(), subs.get(1).copied()) {
            (Some("draft"), Some("create" | "edit" | "show")) => true,
            (Some("draft"), Some("send" | "delete")) => {
                let id = subs.get(2).map(|s| (*s).to_string()).or_else(|| draft_id_from_values(values.get_or_insert_with(|| json_values(output))));
                return DraftUpdate::Clear { app: app.to_string(), id };
            }
            _ => false,
        },
        "cloudmail" => match (subs.first().copied(), subs.get(1).copied()) {
            (Some("draft"), Some("create" | "edit" | "show")) => true,
            (Some("draft"), Some("send" | "delete")) => {
                let id = subs.get(2).map(|s| (*s).to_string()).or_else(|| draft_id_from_values(values.get_or_insert_with(|| json_values(output))));
                return DraftUpdate::Clear { app: app.to_string(), id };
            }
            (Some("forward"), _) if rest.contains(&"--draft") => true,
            _ => false,
        },
        "icloud" => match (subs.first().copied(), subs.get(1).copied(), subs.get(2).copied()) {
            (Some("mail"), Some("draft"), Some("add" | "create" | "edit" | "show")) => true,
            (Some("mail"), Some("draft"), Some("send" | "delete")) => {
                let id = subs
                    .get(3)
                    .map(|s| (*s).to_string())
                    .or_else(|| draft_id_from_values(values.get_or_insert_with(|| json_values(output))))
                    .map(|s| if s.starts_with("mail:") { s } else { format!("mail:{s}") });
                return DraftUpdate::Clear { app: "icloud".to_string(), id };
            }
            _ => false,
        },
        _ => false,
    };
    if !is_draft_set {
        return DraftUpdate::None;
    }
    let parsed = values.get_or_insert_with(|| json_values(output));
    for (idx, val) in parsed.iter().enumerate().skip(*cursor) {
        if let Some(card) = draft_card_from_value(app, val) {
            *cursor = idx + 1;
            return DraftUpdate::Set(card);
        }
    }
    DraftUpdate::None
}

/// Inspect all sequential shell steps of a finished command for native CLI draft updates.
pub fn draft_updates(command: &str, output: &str) -> Vec<DraftUpdate> {
    let mut values = None;
    let mut cursor = 0usize;
    shell_steps(command)
        .into_iter()
        .filter(|step| !step.trim().is_empty())
        .map(|step| draft_update_step(step, output, &mut values, &mut cursor))
        .filter(|update| !matches!(update, DraftUpdate::None))
        .collect()
}

/// Inspect a finished command and its stdout for native CLI draft creation/editing/sending/deletion.
#[cfg(test)]
pub fn draft_update(command: &str, output: &str) -> DraftUpdate {
    draft_updates(command, output).into_iter().last().unwrap_or(DraftUpdate::None)
}

/// The items in what a command printed, where that is JSON, one value or a value a line: of any program, by
/// the names programs give an item's fields and by nothing of the program. One item that is the whole of the
/// output was read; items of a list, or more than one, were listed. Output that is not JSON, or holds no item,
/// is nothing.
pub fn printed(command: &str, output: &str) -> Vec<Source> {
    let Some(app) = program(command).filter(|app| app != FILES && app != "recall") else { return Vec::new() };
    // What a program says before its JSON (a notice on standard error) is passed over.
    let starts = std::iter::once(0).chain(output.match_indices('\n').map(|(at, _)| at + 1));
    let Some(output) = starts.map(|at| &output[at..]).find(|rest| rest.starts_with(['{', '['])).filter(|rest| rest.len() <= OUTPUT) else {
        return Vec::new();
    };
    let values: Vec<Value> = serde_json::Deserializer::from_str(output).into_iter().map_while(Result::ok).take(LINES).collect();
    let mut found = Vec::new();
    for value in &values {
        items(value, &app, values.len() > 1, 0, &mut found);
    }
    found.truncate(ITEMS);
    if found.len() > 1 {
        found.iter_mut().for_each(|source| source.read = false);
    }
    found
}

/// Safe regular files inside the owner's home (or XDG documents) named by explicit paths or shell words, each read.
/// Skips files already shown in `changed`, any dot-prefixed/hidden path (such as `~/.ssh`, `~/.config`, `.env`, `.git`),
/// `.desktop` launchers, and symlinks resolving outside the allowed root.
pub fn files<'a>(paths: impl IntoIterator<Item = &'a str>, documents: &Path, home: &Path, changed: &[&str]) -> Vec<Source> {
    let canon_documents = std::fs::canonicalize(documents).ok();
    let canon_home = std::fs::canonicalize(home).ok();
    let has_hidden = |rel: &Path| rel.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.'));
    let mut found: Vec<Source> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for word in paths {
        let path = match word.strip_prefix("~/").or_else(|| word.strip_prefix("$HOME/")) {
            Some(under) => home.join(under),
            None => PathBuf::from(word),
        };
        let (under, root_is_docs) = if let Ok(rel) = path.strip_prefix(documents) {
            (rel, true)
        } else if let Ok(rel) = path.strip_prefix(home) {
            (rel, false)
        } else {
            continue;
        };
        let id = path.to_string_lossy().into_owned();
        if has_hidden(under)
            || path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
            || changed.contains(&id.as_str())
            || seen.contains(&id)
        {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&path) else { continue };
        let allowed_root = if root_is_docs { canon_documents.as_ref().or(canon_home.as_ref()) } else { canon_home.as_ref() };
        let Some(root) = allowed_root else { continue };
        let Ok(canon_rel) = canon.strip_prefix(root) else { continue };
        if has_hidden(canon_rel) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon) else { continue };
        if !meta.is_file() {
            continue;
        }
        seen.insert(id.clone());
        let at = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|since| since.as_millis() as i64);
        let prose = matches!(path.extension().and_then(|extension| extension.to_str()), Some("md" | "txt"));
        let title = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let line = prose.then(|| first_line(&path, &title)).flatten();
        found.push(Source {
            app: FILES.to_string(),
            id,
            read: true,
            title,
            from: under.parent().map(|folder| folder.to_string_lossy().into_owned()).filter(|folder| !folder.is_empty()),
            at,
            text: line,
        });
    }
    found
}

/// Safe non-hidden owner files that the commands name, each read: the ghost named it itself. Not one it
/// changed (`changed`), which the answer shows as a change already, and no hidden/dotfile path.
pub fn named(commands: &[&str], documents: &Path, home: &Path, changed: &[&str]) -> Vec<Source> {
    let split: Vec<String> = commands.iter().flat_map(|command| words(command)).collect();
    files(split.iter().map(String::as_str), documents, home, changed)
}

/// A note's first line of prose: not its front matter, a heading's marks, a blank, or its title over again.
fn first_line(path: &Path, title: &str) -> Option<String> {
    use std::io::Read;
    let mut start = vec![0u8; 4_096];
    let read = std::fs::File::open(path).ok()?.read(&mut start).ok()?;
    let start = String::from_utf8_lossy(&start[..read]).into_owned();
    let body = match start.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---")) {
        Some((_, after)) => after,
        None => &start,
    };
    let line =
        body.lines().map(|line| line.trim().trim_start_matches('#').trim()).find(|line| !line.is_empty() && !line.eq_ignore_ascii_case(title))?;
    Some(text::prefix(line, 240).to_string())
}

/// The items an answer has cards for, and the rest it looked at. Each item once, read if it ever was. The cards
/// are what the ghost read in full, then what it only saw listed but the answer names (its title, or who it is
/// from); the rest is folded under them.
pub fn chosen(all: Vec<Source>, answer: &str) -> (Vec<Source>, Vec<Source>) {
    let mut each: Vec<Source> = Vec::new();
    let mut index: HashMap<(String, String), usize> = HashMap::with_capacity(all.len());
    for source in all {
        let key = (source.app.clone(), source.id.clone());
        match index.get(&key).copied() {
            Some(at) if source.read && !each[at].read => each[at] = source,
            Some(_) => {}
            None => {
                index.insert(key, each.len());
                each.push(source);
            }
        }
    }
    let answer = answer.to_lowercase();
    let named = |source: &Source| {
        let said = |words: &str| text::len(words) >= 4 && answer.contains(&words.to_lowercase());
        said(&source.title) || source.from.as_deref().is_some_and(said)
    };
    let (read, listed): (Vec<Source>, Vec<Source>) = each.into_iter().partition(|source| source.read);
    let (named, unnamed): (Vec<Source>, Vec<Source>) = listed.into_iter().partition(named);
    let mut cited: Vec<Source> = read.into_iter().chain(named).collect();
    let mut also: Vec<Source> = cited.split_off(cited.len().min(CITED));
    also.extend(unnamed);
    also.truncate(ALSO);
    (cited, also)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pass_starts_with_an_empty_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ghost-sources-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(super::file(&dir), "{\"app\":\"old\"}\n").unwrap();
        std::fs::set_permissions(super::file(&dir), std::fs::Permissions::from_mode(0o644)).unwrap();
        super::start(&dir);
        let meta = std::fs::metadata(super::file(&dir)).unwrap();
        assert_eq!(meta.len(), 0);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use super::*;

    fn listed(app: &str, id: &str, title: &str, from: &str) -> Source {
        Source { app: app.into(), id: id.into(), read: false, title: title.into(), from: Some(from.into()), at: None, text: None }
    }

    #[test]
    fn an_app_says_what_its_command_showed_a_line_an_item_and_a_bad_line_is_left_out() {
        let dir = std::env::temp_dir().join(format!("ghost-sources-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(said(&dir), []);
        let lines = [
            r#"{"app":"cloudmail","id":"m1","how":"listed","title":"Ferry  tickets","from":"Sara","at":1760000000000,"text":"Two for the\n9:10."}"#,
            r#"{"app":"cloudmail","id":"m1","how":"read","title":"Ferry tickets"}"#,
            "not json",
            r#"{"app":"rm -rf","id":"x","title":"A command is not an app"}"#,
            r#"{"app":"cloudmail","id":"","title":"No item"}"#,
            r#"{"app":"files","id":"/etc/passwd","how":"read","title":"A file is the daemon's to say"}"#,
        ];
        std::fs::write(file(&dir), lines.join("\n")).unwrap();
        let sources = said(&dir);
        assert_eq!(sources.len(), 2);
        assert_eq!(
            sources[0],
            Source {
                app: "cloudmail".into(),
                id: "m1".into(),
                read: false,
                title: "Ferry tickets".into(),
                from: Some("Sara".into()),
                at: Some(1_760_000_000_000),
                text: Some("Two for the 9:10.".into())
            }
        );
        assert!(sources[1].read);
        // The log's own shape reads back as it was written.
        assert_eq!(Source::from_json(&sources[0].to_json()), Some(sources[0].clone()));
        start(&dir);
        assert_eq!(said(&dir), []);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_of_the_documents_that_a_command_names_is_one_it_read() {
        let home = std::env::temp_dir().join(format!("ghost-sources-{}", crate::random::uuid()));
        let documents = home.join("Documents");
        std::fs::create_dir_all(documents.join("Notes/Travel plans")).unwrap();
        std::fs::create_dir_all(documents.join("Notes/.state")).unwrap();
        let note = documents.join("Notes/Travel plans/Ferry trip.md");
        std::fs::write(&note, "---\nid: 7\n---\n\n# Ferry trip\n\n## The ferry\n\nIt leaves at nine.").unwrap();
        std::fs::write(documents.join("Notes/Changed.md"), "x").unwrap();
        std::fs::write(documents.join("Notes/.state/hidden.md"), "x").unwrap();
        let changed = documents.join("Notes/Changed.md").to_string_lossy().into_owned();
        let commands = [
            format!("cat '{}' | head -5; ls {}", note.display(), documents.display()),
            "cat ~/Documents/Notes/Travel\\ plans/Ferry\\ trip.md \"$HOME/Documents/Notes/Changed.md\" ~/Documents/Notes/.state/hidden.md /etc/hostname".to_string(),
        ];
        let commands: Vec<&str> = commands.iter().map(String::as_str).collect();
        let found = named(&commands, &documents, &home, &[&changed]);
        assert_eq!(found.len(), 1, "{found:?}");
        let source = &found[0];
        assert_eq!((source.app.as_str(), source.id.as_str(), source.read), (FILES, note.to_str().unwrap(), true));
        assert_eq!(
            (source.title.as_str(), source.from.as_deref(), source.text.as_deref()),
            ("Ferry trip", Some("Notes/Travel plans"), Some("The ferry"))
        );
        assert!(source.at.is_some());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn safe_home_files_outside_documents_are_cited_while_dotfiles_and_escapes_are_blocked() {
        let home = std::env::temp_dir().join(format!("ghost-sources-home-{}", crate::random::uuid()));
        let documents = home.join("Documents");
        std::fs::create_dir_all(&documents).unwrap();
        std::fs::create_dir_all(home.join("Work")).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(home.join(".config/ghost")).unwrap();
        let brief = home.join("Work/Roadmap.md");
        std::fs::write(&brief, "# Roadmap\n\nShip multi-context Ghost.\n").unwrap();
        std::fs::write(home.join(".ssh/id_ed25519"), "SECRET").unwrap();
        std::fs::write(home.join(".config/ghost/config.json"), "{}").unwrap();
        std::fs::write(home.join("Work/app.desktop"), "[Desktop Entry]\n").unwrap();
        let escape = home.join("Work/escape.txt");
        let _ = std::os::unix::fs::symlink("/etc/hostname", &escape);

        let cmd =
            format!("cat ~/Work/Roadmap.md ~/.ssh/id_ed25519 ~/.config/ghost/config.json ~/Work/app.desktop '{}' /etc/hostname", escape.display());
        let found = named(&[cmd.as_str()], &documents, &home, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].id, brief.to_string_lossy());
        assert_eq!(found[0].title, "Roadmap");
        assert_eq!(found[0].from.as_deref(), Some("Work"));
        assert_eq!(found[0].text.as_deref(), Some("Ship multi-context Ghost."));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_cards_are_what_was_read_and_what_the_answer_names_and_the_rest_is_folded_under() {
        let read = Source { read: true, ..listed("cloudmail", "m2", "Invoice", "Acme") };
        let all = vec![
            listed("cloudmail", "m1", "Ferry tickets", "Sara"),
            listed("cloudmail", "m2", "Invoice", "Acme"),
            listed("wacli", "w1", "Lunch?", "Imran Khan"),
            listed("cloudmail", "m3", "Newsletter", "Shop"),
            read.clone(),
        ];
        let (cited, also) = chosen(all, "Your ferry tickets are booked, and Imran Khan asked about lunch.");
        let ids = |sources: &[Source]| sources.iter().map(|source| source.id.clone()).collect::<Vec<_>>();
        // What was read comes first; a listed item counts once, as read, when it was opened after.
        assert_eq!(ids(&cited), ["m2", "m1", "w1"]);
        assert_eq!(ids(&also), ["m3"]);
        // More than the cards there is room for: the rest is folded, and that is capped too.
        let many: Vec<Source> = (0..30).map(|n| Source { read: n < 8, ..listed("cloudmail", &n.to_string(), "Subject", "Someone") }).collect();
        let (cited, also) = chosen(many, "nothing named");
        assert_eq!((cited.len(), also.len()), (CITED, ALSO));
        assert_eq!(chosen(Vec::new(), "x"), (Vec::new(), Vec::new()));
    }

    #[test]
    fn the_items_in_the_json_a_command_printed_are_found_by_their_fields_names_and_not_by_the_program() {
        let titles = |sources: &[Source]| sources.iter().map(|source| (source.id.clone(), source.title.clone(), source.read)).collect::<Vec<_>>();
        // A flat list of mail inside an envelope, whose holder has a name but is no item: its list is.
        let list = json!({ "ok": true, "summary": "2 threads", "data": { "id": 1, "name": "Inbox", "postings": [
            { "id": 71, "name": "Ferry tickets", "creator": { "id": 5, "name": "Sara Lund", "email_address": "sara@example.com" }, "summary": "Two for the 9:10.",
              "active_at": "2026-12-04T09:10:00+01:00", "contacts": [{ "id": 5, "name": "Sara Lund" }] },
            { "id": 72, "subject": "Invoice 12", "from": "Acme <billing@acme.example>", "snippet": "Due on Friday", "date": 1_764_800_000 },
        ] } });
        assert_eq!(program("cd ~/x && A=1 /usr/bin/postman box; "), Some("postman".into()));
        assert_eq!(program("cd ~/x; postman box | jq '.a; .b && .c'"), Some("postman".into()));
        let found = printed("BOX=in /usr/bin/postman box view inbox --json", &list.to_string());
        assert_eq!(titles(&found), [("71".to_string(), "Ferry tickets".to_string(), false), ("72".to_string(), "Invoice 12".to_string(), false)]);
        assert_eq!(
            found[0],
            Source {
                app: "postman".into(),
                id: "71".into(),
                read: false,
                title: "Ferry tickets".into(),
                from: Some("Sara Lund".into()),
                at: crate::clock::parse_iso("2026-12-04T08:10:00Z"),
                text: Some("Two for the 9:10.".into()),
            }
        );
        assert_eq!((found[1].from.as_deref(), found[1].at), (Some("Acme <billing@acme.example>"), Some(1_764_800_000_000)));
        // One message, its subject and sender in its headers, after a notice the program wrote first: read.
        let message = json!({ "id": "m9", "threadId": "t9", "snippet": "See you at the pier", "internalDate": "1764800000000",
            "payload": { "mimeType": "text/plain", "headers": [{ "name": "From", "value": "Imran Khan <imran@example.com>" }, { "name": "subject", "value": "Saturday" }] } });
        let found = printed("mailtool messages get m9", &format!("Using the keyring\n{message:#}\n"));
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].app.as_str(), found[0].title.as_str(), found[0].read), ("mailtool", "Saturday", true));
        assert_eq!(
            (found[0].from.as_deref(), found[0].at, found[0].text.as_deref()),
            (Some("Imran Khan <imran@example.com>"), Some(1_764_800_000_000), Some("See you at the pier"))
        );
        // A calendar's events: the list has a title and no id, and an event's time and organizer are objects.
        let events = json!({ "summary": "Work", "items": [{ "id": "e1", "summary": "Standup", "description": "Daily", "start": { "dateTime": "2026-12-07T09:00:00Z" },
            "organizer": { "email": "lead@example.com", "displayName": "The lead" }, "attendees": [{ "id": "a1", "displayName": "Sara Lund" }] },
            { "id": "e2", "summary": "Holiday", "start": { "date": "2026-12-25" } }] });
        let found = printed("cal events list", &events.to_string());
        assert_eq!(titles(&found), [("e1".to_string(), "Standup".to_string(), false), ("e2".to_string(), "Holiday".to_string(), false)]);
        assert_eq!(
            (found[0].from.as_deref(), found[0].at, found[0].text.as_deref()),
            (Some("The lead"), crate::clock::parse_iso("2026-12-07T09:00:00Z"), Some("Daily"))
        );
        assert_eq!(found[1].at, crate::clock::parse_iso("2026-12-25T00:00:00Z"));
        // A contact, by a name alone or in a list of names: one shown whole was read.
        let found = printed("people show 7", r#"{"ok":true,"data":{"id":7,"name":"Dana Putri","phones":[{"value":"+1 555 0100"}]}}"#);
        assert_eq!(titles(&found), [("7".to_string(), "Dana Putri".to_string(), true)]);
        let found = printed(
            "people list",
            r#"{"connections":[{"resourceName":"people/c1","names":[{"displayName":"Dana Putri"}]},{"resourceName":"people/c2","names":[{"displayName":"Sara Lund"}]}]}"#,
        );
        assert_eq!(
            titles(&found),
            [("people/c1".to_string(), "Dana Putri".to_string(), false), ("people/c2".to_string(), "Sara Lund".to_string(), false)]
        );
        // A value a line: each is listed, even where one line is all there is to an item.
        let found =
            printed("chat search ferry | head", "{\"id\":\"a\",\"title\":\"Ferry\",\"text\":\"At nine\"}\n{\"id\":\"b\",\"title\":\"Pier\"}\n");
        assert_eq!(titles(&found), [("a".to_string(), "Ferry".to_string(), false), ("b".to_string(), "Pier".to_string(), false)]);
        // Nothing: an object that is no item, text, JSON cut short, a program whose name is no app's, too many bytes.
        let long = json!([{ "id": 1, "title": "x", "text": "w".repeat(OUTPUT) }]).to_string();
        for (command, output) in [
            ("tool status --json", r#"{"ok":true,"data":{"authenticated":true,"count":3},"messages":[{"id":"m1","threadId":"t1"}]}"#),
            ("tool list", "71  Ferry tickets  Sara\n[draft] Invoice\n"),
            ("tool list", r#"[{"id":1,"title":"Ferry"#),
            ("./tool.sh list", r#"{"id":1,"title":"Ferry"}"#),
            ("tool list", long.as_str()),
            ("", r#"{"id":1,"title":"Ferry"}"#),
        ] {
            assert_eq!(printed(command, output), [], "{command}: {output:.60}");
        }
        // No more items of one command than there is room for.
        let many: Vec<Value> = (0..200).map(|n| json!({ "id": n, "title": "Item" })).collect();
        assert_eq!(printed("tool list", &json!(many).to_string()).len(), ITEMS);
    }

    #[test]
    fn draft_update_extracts_and_clears_native_message_and_mail_drafts() {
        let wa = draft_update(
            r#"wacli draft create --to "Pak Kadek" -m "Pagi Pak Kadek""#,
            r#"{"ok":true,"data":{"id":"+1437/62819@s.whatsapp.net","name":"Pak Kadek","text":"Pagi Pak Kadek\nTerima kasih"}}"#,
        );
        assert_eq!(
            wa,
            DraftUpdate::Set(DraftCard {
                app: "wacli".into(),
                id: "+1437/62819@s.whatsapp.net".into(),
                title: "Pak Kadek".into(),
                text: "Pagi Pak Kadek\nTerima kasih".into(),
            })
        );
        let cm = draft_update(
            "cloudmail draft edit d_123 -m 'Updated'",
            r#"{"ok":true,"data":{"id":"d_123","subject":"Re: Renewal","body":"Sounds good."}}"#,
        );
        assert_eq!(
            cm,
            DraftUpdate::Set(DraftCard { app: "cloudmail".into(), id: "d_123".into(), title: "Re: Renewal".into(), text: "Sounds good.".into() })
        );
        let ic = draft_update(
            "icloud mail draft add --quiet --reply-to t1 -m 'Friday works.'",
            r#"{"id":"draft:77","subject":"Dinner","body":"Friday works."}"#,
        );
        assert_eq!(
            ic,
            DraftUpdate::Set(DraftCard { app: "icloud".into(), id: "mail:draft:77".into(), title: "Dinner".into(), text: "Friday works.".into() })
        );
        assert_eq!(
            draft_update("wacli draft send +1437/62819@s.whatsapp.net", r#"{"ok":true}"#),
            DraftUpdate::Clear { app: "wacli".into(), id: Some("+1437/62819@s.whatsapp.net".into()) }
        );
        assert_eq!(
            draft_update("cloudmail draft delete d_123 --yes", r#"{"ok":true}"#),
            DraftUpdate::Clear { app: "cloudmail".into(), id: Some("d_123".into()) }
        );
        assert_eq!(
            draft_update("icloud mail draft send draft:77 --yes", r#"{"ok":true}"#),
            DraftUpdate::Clear { app: "icloud".into(), id: Some("mail:draft:77".into()) }
        );
        assert_eq!(
            draft_update("wacli draft send --rev 2 +1437/62819@s.whatsapp.net", r#"{"ok":true}"#),
            DraftUpdate::Clear { app: "wacli".into(), id: Some("+1437/62819@s.whatsapp.net".into()) }
        );
        assert_eq!(
            draft_updates("wacli draft send +1437/62819@s.whatsapp.net --rev 1 && for-you dismiss inbox:wa:1", r#"{"ok":true}"#,),
            vec![DraftUpdate::Clear { app: "wacli".into(), id: Some("+1437/62819@s.whatsapp.net".into()) }]
        );
        // Multi-line shell script with comment apostrophe, ANSI-C `$'...'` quote, unrelated JSON, and CRLF output still extracts the draft.
        let multiline_cmd = concat!(
            "# Stage Eric's reply after repo check\n",
            "echo \"=== DONE CODE SCAN ===\"\n",
            "wacli draft create --account \"+62821\" --to \"6282144@s.whatsapp.net\" --message $'Morning! Yeah that\\'s the order\\n\\nSorting it out' --json\n",
            "wacli draft create --to \"Abri\" --message \"What Banjar name?\" --json",
        );
        let multiline_out = concat!(
            "=== DONE CODE SCAN ===\r\n",
            "{\"ok\":true,\"items\":[]}\r\n",
            "{\"ok\":true,\"data\":{\"id\":\"+62821/6282144@s.whatsapp.net\",\"name\":\"Eric\",\"text\":\"Morning! Yeah that's the order\\n\\nSorting it out\"}}\r\n",
            "{\"ok\":true,\"data\":{\"id\":\"+62821/abri@s.whatsapp.net\",\"name\":\"Abri\",\"text\":\"What Banjar name?\"}}\r\n",
        );
        assert_eq!(
            draft_updates(multiline_cmd, multiline_out),
            vec![
                DraftUpdate::Set(DraftCard {
                    app: "wacli".into(),
                    id: "+62821/6282144@s.whatsapp.net".into(),
                    title: "Eric".into(),
                    text: "Morning! Yeah that's the order\n\nSorting it out".into(),
                }),
                DraftUpdate::Set(DraftCard {
                    app: "wacli".into(),
                    id: "+62821/abri@s.whatsapp.net".into(),
                    title: "Abri".into(),
                    text: "What Banjar name?".into(),
                }),
            ]
        );
        assert_eq!(draft_update("wacli draft list --json", r#"{"ok":true,"data":[]}"#), DraftUpdate::None);

        // Multi-draft staging keeps distinct recipients, updates in place, and clears only the sent/deleted draft.
        let mut drafts = Vec::new();
        let d1 = DraftCard::new("wacli", "c1", "Alice", "Hello Alice").unwrap();
        let d2 = DraftCard::new("wacli", "c2", "Bob", "Hello Bob").unwrap();
        assert!(apply_draft_update(&mut drafts, DraftUpdate::Set(d1.clone())));
        assert!(apply_draft_update(&mut drafts, DraftUpdate::Set(d2.clone())));
        assert_eq!(drafts.len(), 2);
        let d1_edit = DraftCard::new("wacli", "c1", "Alice", "Updated Alice").unwrap();
        assert!(apply_draft_update(&mut drafts, DraftUpdate::Set(d1_edit.clone())));
        assert_eq!(drafts, vec![d1_edit.clone(), d2.clone()]);
        assert!(apply_draft_update(&mut drafts, DraftUpdate::Clear { app: "wacli".into(), id: Some("c1".into()) }));
        assert_eq!(drafts, vec![d2.clone()]);
        assert_eq!(DraftCard::list_from_json(&json!({ "drafts": [d1_edit.to_json(), d2.to_json()] })), vec![d1_edit, d2.clone()]);
        assert_eq!(DraftCard::list_from_json(&json!({ "draft": d2.to_json() })), vec![d2]);
    }

    #[test]
    fn draft_cards_preserve_long_bodies_keep_more_than_eight_and_parse_large_stdout() {
        let long_body = format!("Opening paragraph.\n\n{}\n\nFinal signature.", "word ".repeat(1_000));
        assert!(long_body.len() > 5_000);
        let card = DraftCard::new("cloudmail", "d_long", "Long proposal", &long_body).unwrap();
        assert_eq!(card.text, long_body);

        let mut drafts = Vec::new();
        for i in 0..12 {
            let d = DraftCard::new("wacli", &format!("c{i}"), &format!("Person {i}"), &format!("Msg {i}")).unwrap();
            assert!(apply_draft_update(&mut drafts, DraftUpdate::Set(d)));
        }
        assert_eq!(drafts.len(), 12);
        assert_eq!(drafts[0].id, "c0");
        let wire = json!({ "drafts": drafts.iter().map(DraftCard::to_json).collect::<Vec<_>>() });
        assert_eq!(DraftCard::list_from_json(&wire).len(), 12);

        // A draft JSON line surrounded by > 300 KiB of preceding/trailing stdout is still extracted.
        let noise = format!("{}\n", "x".repeat(160_000));
        let large_out = format!("{noise}{{\"ok\":true,\"data\":{{\"id\":\"d_big\",\"subject\":\"Follow up\",\"text\":\"Full reply\"}}}}\n{noise}");
        assert!(large_out.len() > 300_000);
        assert_eq!(
            draft_updates("cloudmail draft create --to bob@example.com --json", &large_out),
            vec![DraftUpdate::Set(DraftCard { app: "cloudmail".into(), id: "d_big".into(), title: "Follow up".into(), text: "Full reply".into() })]
        );
    }
}
