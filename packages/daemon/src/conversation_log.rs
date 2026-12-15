//! The conversation's record, `conversation/.conversation.jsonl` in the ghost
//! home: what the owner said, what the ghost answered, the tools it ran, the
//! owner's `!` commands. The bar, `ghost show` and the phone read it, and each
//! turn is handed it: the model keeps no session of its own.
//!
//! The file is one JSON object per line, appended only. Lengths and limits
//! are in characters, and a cut never lands inside one.
use crate::text;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// A stored text is cut here; the transcript marks truncated entries `contentTruncated`.
pub const MAX_LOG_TEXT: usize = 200_000;
/// Marker prefix written by `run_owner_command` when `!command` output spills past `MAX_LOG_TEXT`.
pub const TRUNCATED_COMMAND_PREFIX: &str = "[...truncated; ";
const PREVIEW_MAX: usize = 120;
pub const LOG_FILENAME: &str = ".conversation.jsonl";

/// One part of what the ghost answered.
#[derive(Debug, Clone, PartialEq)]
pub enum AssistantPart {
    Text {
        text: String,
    },
    /// The model's reasoning before what follows it, as far as it showed it.
    Thinking {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        failed: bool,
        /// What the call returned, as the model was given it; None for a call
        /// that never ended.
        output: Option<String>,
    },
    /// The note the ghost wrote when the conversation neared the model's
    /// context: later turns are handed it in place of the log's first
    /// `covers` entries. It is written in the background, so entries may have
    /// been added after those and before the note itself. `notes` is what
    /// those turns are told of the notes the handoff wrote; None when it wrote
    /// none. The entry's other parts are what the ghost did to bring its notes
    /// up to date.
    Handoff {
        text: String,
        covers: usize,
        notes: Option<String>,
    },
    /// A document the ghost changed with a command (`changes.rs`): `text` is how the reply shows it, in
    /// Markdown, and to a client it is text like any other. It is never handed back to the model, which knows
    /// what it wrote.
    Change {
        text: String,
        path: String,
        added: usize,
        removed: usize,
    },
    /// What the ghost looked at for this answer (`sources.rs`): the items a client draws as cards under it, and
    /// the rest it looked at. Never handed back to the model.
    Sources {
        cited: Vec<crate::sources::Source>,
        also: Vec<crate::sources::Source>,
    },
    /// A chronological milestone between assistant outputs (e.g. a background task finishing, context compaction,
    /// or an agent notice). Displayed in the turn timeline; never replayed back to the model.
    Notice {
        text: String,
        detail: Option<String>,
        failed: bool,
    },
}

impl AssistantPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// As the log and the API carry it: `type`, then `text` (a handoff's with `covers`, and `notes` when it wrote any), or `id`, `name`, `arguments`, `failed` only when true, and `output` once the call has ended.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Text { text } => json!({ "type": "text", "text": text }),
            Self::Thinking { text } => json!({ "type": "thinking", "text": text }),
            Self::Change { text, path, added, removed } => {
                json!({ "type": "text", "text": text, "change": { "path": path, "added": added, "removed": removed } })
            }
            Self::Sources { cited, also } => {
                let list = |sources: &[crate::sources::Source]| sources.iter().map(crate::sources::Source::to_json).collect::<Vec<_>>();
                json!({ "type": "sources", "cited": list(cited), "also": list(also) })
            }
            Self::Handoff { text, covers, notes } => {
                let mut part = json!({ "type": "handoff", "text": text, "covers": covers });
                if let Some(notes) = notes {
                    part["notes"] = json!(notes);
                }
                part
            }
            Self::ToolCall { id, name, arguments, failed, output } => {
                let mut part = json!({ "type": "toolCall", "id": id, "name": name, "arguments": arguments });
                if *failed {
                    part["failed"] = Value::Bool(true);
                }
                if let Some(output) = output {
                    part["output"] = json!(output);
                }
                part
            }
            Self::Notice { text, detail, failed } => {
                let mut part = json!({ "type": "notice", "text": text });
                if let Some(detail) = detail.as_deref().filter(|s| !s.is_empty()) {
                    part["detail"] = json!(detail);
                }
                if *failed {
                    part["failed"] = Value::Bool(true);
                }
                part
            }
        }
    }

    /// The part a logged value holds, or None for a shape this version does not write.
    fn from_json(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        match value.get("type").and_then(Value::as_str) {
            Some("text") => match (text("text"), value.get("change")) {
                (Some(shown), Some(change)) => Some(Self::Change {
                    text: shown,
                    path: change["path"].as_str().unwrap_or_default().to_string(),
                    added: change["added"].as_u64().unwrap_or(0) as usize,
                    removed: change["removed"].as_u64().unwrap_or(0) as usize,
                }),
                (shown, _) => shown.map(|text| Self::Text { text }),
            },
            Some("thinking") => text("text").map(|text| Self::Thinking { text }),
            Some("sources") => {
                let list = |key: &str| value[key].as_array().into_iter().flatten().filter_map(crate::sources::Source::from_json).collect();
                Some(Self::Sources { cited: list("cited"), also: list("also") })
            }
            Some("handoff") => match (text("text"), value.get("covers").and_then(Value::as_u64)) {
                (Some(note), Some(covers)) => Some(Self::Handoff { text: note, covers: covers as usize, notes: text("notes") }),
                _ => None,
            },
            Some("toolCall") => match (text("id"), text("name"), value.get("arguments")) {
                (Some(id), Some(name), Some(arguments)) => Some(Self::ToolCall {
                    id,
                    name,
                    arguments: arguments.clone(),
                    failed: value.get("failed") == Some(&Value::Bool(true)),
                    output: text("output"),
                }),
                _ => None,
            },
            Some("notice") => text("text").map(|label| Self::Notice {
                text: label,
                detail: text("detail").filter(|s| !s.is_empty()),
                failed: value.get("failed") == Some(&Value::Bool(true)),
            }),
            _ => None,
        }
    }
}

/// Who a `user` entry is from when it is not the owner typing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    FollowUp,
    Hook,
    /// What arrived for the owner while they were away (`inbox.rs`), handed to the ghost with their next message.
    Inbox,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::Hook => "hook",
            Self::Inbox => "inbox",
        }
    }
}

/// One line of the log. `at` and `created_at` are ISO times as `crate::clock` writes them.
#[derive(Debug, Clone, PartialEq)]
pub enum LogEntry {
    Conversation {
        created_at: String,
    },
    /// `origin` is None for an owner message; `lane` is None for `"main"`.
    User {
        at: String,
        text: String,
        origin: Option<Origin>,
        lane: Option<String>,
    },
    Assistant {
        at: String,
        content: Vec<AssistantPart>,
        error: Option<String>,
        lane: Option<String>,
    },
    /// The owner's `!command`; `exit_code` is None when a signal ended it.
    Command {
        at: String,
        command: String,
        output: String,
        exit_code: Option<i32>,
        excluded: bool,
    },
}

impl LogEntry {
    /// A message added now on the primary lane: the owner's, or with an `origin`, a follow-up's or a hook's.
    #[cfg(test)]
    pub fn user(text: impl Into<String>, origin: Option<Origin>) -> Self {
        Self::user_on_lane(text, origin, crate::lanes::PRIMARY_LANE)
    }

    /// A message added now on `lane` (`"main"` is stored as `None`).
    pub fn user_on_lane(text: impl Into<String>, origin: Option<Origin>, lane: &str) -> Self {
        let lane = (!crate::lanes::is_primary(lane)).then(|| lane.to_string());
        Self::User { at: crate::clock::now_iso(), text: text.into(), origin, lane }
    }

    /// The internal execution lane this entry belongs to (`"main"` when unset or for commands).
    pub fn lane_id(&self) -> &str {
        match self {
            Self::User { lane, .. } | Self::Assistant { lane, .. } => lane.as_deref().unwrap_or(crate::lanes::PRIMARY_LANE),
            Self::Conversation { .. } | Self::Command { .. } => crate::lanes::PRIMARY_LANE,
        }
    }

    /// When the entry was added; None for the `conversation` line, which has `created_at`.
    fn at(&self) -> Option<&str> {
        match self {
            Self::Conversation { .. } => None,
            Self::User { at, .. } | Self::Assistant { at, .. } | Self::Command { at, .. } => Some(at),
        }
    }

    /// The line's JSON, its keys in the order the log's tests pin.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Conversation { created_at } => json!({ "type": "conversation", "createdAt": created_at }),
            Self::User { at, text, origin, lane } => {
                let mut entry = json!({ "type": "user", "at": at, "text": text });
                if let Some(origin) = origin {
                    entry["origin"] = json!(origin.as_str());
                }
                if let Some(lane) = lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
                    entry["lane"] = json!(lane);
                }
                entry
            }
            Self::Assistant { at, content, error, lane } => {
                let mut entry = json!({ "type": "assistant", "at": at, "content": content.iter().map(AssistantPart::to_json).collect::<Vec<_>>() });
                if let Some(error) = error {
                    entry["error"] = json!(error);
                }
                if let Some(lane) = lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
                    entry["lane"] = json!(lane);
                }
                entry
            }
            Self::Command { at, command, output, exit_code, excluded } => {
                json!({ "type": "command", "at": at, "command": command, "output": output, "exitCode": exit_code, "excluded": excluded })
            }
        }
    }

    /// The entry a parsed line holds, or None for a line this version does not
    /// write. A known entry is never refused for a missing field (it reads as
    /// empty): every entry read keeps its place in the count that names them.
    fn from_json(value: &Value) -> Option<Self> {
        let entry: &Map<String, Value> = value.as_object()?;
        let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let at = || text("at");
        Some(match entry.get("type")?.as_str()? {
            "conversation" => Self::Conversation { created_at: text("createdAt") },
            "user" => {
                let origin = match entry.get("origin") {
                    None => None,
                    Some(Value::String(origin)) if origin == "follow_up" => Some(Origin::FollowUp),
                    Some(Value::String(origin)) if origin == "hook" => Some(Origin::Hook),
                    Some(Value::String(origin)) if origin == "inbox" => Some(Origin::Inbox),
                    Some(_) => return None,
                };
                let lane = entry
                    .get("lane")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|l| !crate::lanes::is_primary(l) && crate::lanes::is_valid_lane_id(l))
                    .map(str::to_string);
                Self::User { at: at(), text: text("text"), origin, lane }
            }
            "assistant" => Self::Assistant {
                at: at(),
                content: entry
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| parts.iter().filter_map(AssistantPart::from_json).collect())
                    .unwrap_or_default(),
                error: entry.get("error").and_then(Value::as_str).filter(|error| !error.is_empty()).map(str::to_string),
                lane: entry
                    .get("lane")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|l| !crate::lanes::is_primary(l) && crate::lanes::is_valid_lane_id(l))
                    .map(str::to_string),
            },
            "command" => Self::Command {
                at: at(),
                command: text("command"),
                output: text("output"),
                exit_code: entry.get("exitCode").and_then(Value::as_i64).and_then(|code| i32::try_from(code).ok()),
                excluded: entry.get("excluded").and_then(Value::as_bool).unwrap_or(false),
            },
            _ => return None,
        })
    }
}

pub fn log_path(conversation_dir: &Path) -> PathBuf {
    conversation_dir.join(LOG_FILENAME)
}

/// `text` cut to the stored character limit without splitting a character.
fn bound_in_place(text: &mut String) {
    if text.len() > MAX_LOG_TEXT {
        let keep = text::prefix(text, MAX_LOG_TEXT).len();
        text.truncate(keep);
    }
}

fn needs_bound(entry: &LogEntry) -> bool {
    match entry {
        LogEntry::User { text, .. } => text.len() > MAX_LOG_TEXT,
        LogEntry::Command { output, .. } => output.len() > MAX_LOG_TEXT,
        LogEntry::Assistant { content, error, .. } => {
            error.as_deref() == Some("")
                || content.iter().any(|part| match part {
                    AssistantPart::Text { text } | AssistantPart::Thinking { text } => text.len() > MAX_LOG_TEXT,
                    AssistantPart::Notice { text, detail, .. } => {
                        text.len() > MAX_LOG_TEXT || detail.as_ref().is_some_and(|d| d.len() > MAX_LOG_TEXT)
                    }
                    AssistantPart::ToolCall { output, .. } => output.as_ref().is_some_and(|o| o.len() > MAX_LOG_TEXT),
                    _ => false,
                })
        }
        LogEntry::Conversation { .. } => false,
    }
}

pub(crate) fn bounded_entry(entry: &LogEntry) -> LogEntry {
    let mut entry = entry.clone();
    match &mut entry {
        LogEntry::User { text, .. } => bound_in_place(text),
        LogEntry::Command { output, .. } => bound_in_place(output),
        LogEntry::Assistant { content, error, .. } => {
            for part in content {
                match part {
                    AssistantPart::Text { text } | AssistantPart::Thinking { text } => bound_in_place(text),
                    AssistantPart::Notice { text, detail, .. } => {
                        bound_in_place(text);
                        if let Some(d) = detail {
                            bound_in_place(d);
                        }
                    }
                    AssistantPart::ToolCall { output: Some(out), .. } => bound_in_place(out),
                    _ => {}
                }
            }
            if error.as_deref() == Some("") {
                *error = None;
            }
        }
        LogEntry::Conversation { .. } => {}
    }
    entry
}

/// Add entries to the conversation's log in one write, making its directory (0700) and the file (0600) when new.
pub fn append_log(conversation_dir: &Path, entries: &[LogEntry]) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(conversation_dir)?;
    let mut lines = String::new();
    for entry in entries {
        let json = if needs_bound(entry) { bounded_entry(entry).to_json() } else { entry.to_json() };
        lines.push_str(&json.to_string());
        lines.push('\n');
    }
    std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(log_path(conversation_dir))?.write_all(lines.as_bytes())
}

/// Every well-formed entry from `path`, or None when absent; a torn last line from a crash is skipped.
pub fn read_log_file(path: &Path) -> io::Result<Option<Vec<LogEntry>>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // A partial line is what a crash mid-append leaves; the rest stands.
    Ok(Some(bytes.split(|byte| *byte == b'\n').filter_map(parse_entry).collect()))
}

/// Every well-formed entry, or None when the conversation has no log; a torn last line from a crash is skipped.
pub fn read_log(conversation_dir: &Path) -> io::Result<Option<Vec<LogEntry>>> {
    read_log_file(&log_path(conversation_dir))
}

/// Valid archived session IDs: safe portable filename stems (never `"current"`, never starting with `.`).
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id != "current"
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn archive_session_path(archive_dir: &Path, id: &str) -> PathBuf {
    archive_dir.join(format!("{id}.jsonl"))
}

/// Metadata summary of a live or archived conversation log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub current: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub message_count: usize,
    pub preview: Option<String>,
    pub bytes: u64,
}

impl SessionSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "current": self.current,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "messageCount": self.message_count,
            "preview": self.preview,
            "bytes": self.bytes,
        })
    }
}

/// Derive a `SessionSummary` directly from parsed entries (no sidecar index required).
pub fn summarize_session(id: String, current: bool, entries: &[LogEntry], bytes: u64) -> SessionSummary {
    let state = log_state(entries);
    let created_at = entries.iter().find_map(|entry| match entry {
        LogEntry::Conversation { created_at } => Some(created_at.clone()),
        _ => entry.at().map(str::to_string),
    });
    SessionSummary { id, current, created_at, updated_at: state.active_at, message_count: state.message_count, preview: state.preview, bytes }
}

fn session_stem_from_iso(iso: &str) -> String {
    let core = iso.get(..19).unwrap_or(iso);
    let stem: String = core
        .chars()
        .map(|ch| match ch {
            ':' => '-',
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') => c,
            _ => '-',
        })
        .collect();
    if stem.is_empty() { "session".to_string() } else { format!("{stem}Z") }
}

/// Copy a non-empty conversation log into `archive_dir/<session_id>.jsonl` atomically with mode 0600.
/// Returns `Ok(None)` when the conversation has no renderable messages.
pub fn archive_log_file(src_conversation_dir: &Path, archive_dir: &Path, now_ms: i64) -> io::Result<Option<String>> {
    let src = log_path(src_conversation_dir);
    let raw = match std::fs::read(&src) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let entries: Vec<LogEntry> = raw.split(|b| *b == b'\n').filter_map(parse_entry).collect();
    let summary = summarize_session(String::new(), false, &entries, raw.len() as u64);
    if summary.message_count == 0 {
        return Ok(None);
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(archive_dir)?;
    let base_iso = summary.created_at.unwrap_or_else(|| crate::clock::iso(now_ms));
    let base_id = session_stem_from_iso(&base_iso);
    let mut id = base_id.clone();
    let mut suffix = 2usize;
    while archive_session_path(archive_dir, &id).exists() {
        id = format!("{base_id}-{suffix}");
        suffix += 1;
    }
    let dst = archive_session_path(archive_dir, &id);
    let tmp = archive_dir.join(format!(".{id}.tmp.{}", std::process::id()));
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?.write_all(&raw)?;
    std::fs::rename(&tmp, &dst)?;
    Ok(Some(id))
}

/// List valid archived session IDs in `archive_dir` (newest ID first) without reading file contents.
pub fn list_archived_session_ids(archive_dir: &Path) -> io::Result<Vec<String>> {
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut ids = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".jsonl") else { continue };
        if !is_valid_session_id(id) {
            continue;
        }
        if entry.metadata().is_ok_and(|m| m.is_file()) {
            ids.push(id.to_string());
        }
    }
    ids.sort_by(|a, b| b.cmp(a));
    Ok(ids)
}

/// List archived sessions in `archive_dir`, sorted newest-first.
pub fn list_archived_sessions(archive_dir: &Path) -> io::Result<Vec<SessionSummary>> {
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut sessions = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".jsonl") else { continue };
        if !is_valid_session_id(id) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if let Ok(Some(entries)) = read_log_file(&path) {
            sessions.push(summarize_session(id.to_string(), false, &entries, meta.len()));
        }
    }
    sessions.sort_by(|a, b| {
        b.updated_at
            .as_deref()
            .unwrap_or("")
            .cmp(a.updated_at.as_deref().unwrap_or(""))
            .then_with(|| b.created_at.as_deref().unwrap_or("").cmp(a.created_at.as_deref().unwrap_or("")))
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(sessions)
}

/// Permanently remove one archived session file (privacy wipe). Returns `true` if deleted.
pub fn delete_archived_session(archive_dir: &Path, id: &str) -> io::Result<bool> {
    if !is_valid_session_id(id) {
        return Ok(false);
    }
    match std::fs::remove_file(archive_session_path(archive_dir, id)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Permanently remove all archived session files (privacy wipe). Returns count removed.
pub fn delete_all_archived_sessions(archive_dir: &Path) -> io::Result<usize> {
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0usize;
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(id) = path.file_name().and_then(|s| s.to_str()).and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if is_valid_session_id(id) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// The first line of a new log.
pub fn new_conversation_entry(now_ms: i64) -> LogEntry {
    LogEntry::Conversation { created_at: crate::clock::iso(now_ms) }
}

/// Per-lane attention summary derived from `.conversation.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaneLogState {
    pub updated_at: String,
    pub last_assistant_at: Option<String>,
    pub failed: bool,
    pub title: String,
    pub preview: String,
}

/// What `GET /api/conversation` says of the log.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LogState {
    /// The first line of the first thing the owner wrote.
    pub preview: Option<String>,
    pub message_count: usize,
    /// When the owner or the ghost last added to the conversation.
    pub active_at: Option<String>,
    /// Per-lane latest activity and failure state (for per-lane unread tracking).
    pub lanes: BTreeMap<String, LaneLogState>,
}

/// A line that is one attached image and nothing else: `![…](attachments/<name>)`.
fn is_attachment_line(line: &str) -> bool {
    let name = line
        .strip_prefix("![")
        .and_then(|rest| rest.split_once(']'))
        .and_then(|(_, rest)| rest.strip_prefix("(attachments/"))
        .and_then(|rest| rest.strip_suffix(')'));
    name.is_some_and(|name| {
        !name.is_empty() && !name.contains(|character: char| character == ')' || character == '\u{feff}' || character.is_whitespace())
    })
}

/// The first line of `lines` that says anything, cut to the preview's length.
fn first_line<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let line = lines.map(str::trim).find(|line| !line.is_empty())?;
    Some(if text::len(line) > PREVIEW_MAX { text::prefix(line, PREVIEW_MAX).trim_end().to_string() } else { line.to_string() })
}

fn prompt_title(text: &str) -> Option<String> {
    let words = text.split('\n').filter(|line| !is_attachment_line(line.strip_suffix('\r').unwrap_or(line)));
    let raw = first_line(words).or_else(|| (!text.trim().is_empty()).then(|| "Photo".to_string()))?;
    Some(if text::len(&raw) > 60 { format!("{}…", text::prefix(&raw, 59).trim_end()) } else { raw })
}

impl LogState {
    pub fn observe(&mut self, entry: &LogEntry) {
        self.message_count += message_count(entry);
        if let Some(at) = entry.at() {
            self.active_at = (!at.is_empty()).then(|| at.to_string());
        }
        match entry {
            LogEntry::User { at, text, origin, .. } => {
                if origin.is_none() && self.preview.is_none() {
                    // The owner's words, without the lines that only attach an image; a message of attachments alone still says what it was.
                    let words = text.split('\n').filter(|line| !is_attachment_line(line.strip_suffix('\r').unwrap_or(line)));
                    self.preview = first_line(words).or_else(|| (!text.trim().is_empty()).then(|| "Photo".to_string()));
                }
                let lane = self.lanes.entry(entry.lane_id().to_string()).or_default();
                if !at.is_empty() {
                    lane.updated_at = at.clone();
                }
                if (origin.is_none() || (matches!(origin, Some(Origin::FollowUp)) && lane.title.is_empty()))
                    && let Some(title) = prompt_title(text)
                {
                    lane.title = title;
                }
            }
            LogEntry::Assistant { at, content, error, .. } => {
                let lane = self.lanes.entry(entry.lane_id().to_string()).or_default();
                if !at.is_empty() {
                    lane.updated_at = at.clone();
                    lane.last_assistant_at = Some(at.clone());
                }
                lane.failed = error.as_deref().is_some_and(|e| e != "Turn aborted." && e != "Command aborted.");
                let reply_line = error
                    .as_deref()
                    .and_then(|e| first_line(e.split('\n')))
                    .or_else(|| {
                        content.iter().rev().find_map(|part| match part {
                            AssistantPart::Text { text } => first_line(text.split('\n')),
                            _ => None,
                        })
                    })
                    .unwrap_or_default();
                lane.preview = if text::len(&reply_line) > 100 { format!("{}…", text::prefix(&reply_line, 99).trim_end()) } else { reply_line };
            }
            LogEntry::Command { at, command, output, exit_code, excluded: false, .. } => {
                if self.preview.is_none() {
                    self.preview = first_line(format!("!{command}").split('\n'));
                }
                let lane = self.lanes.entry(crate::lanes::PRIMARY_LANE.to_string()).or_default();
                if !at.is_empty() {
                    lane.updated_at = at.clone();
                }
                if let Some(title) = first_line(format!("!{command}").split('\n')) {
                    lane.title = if text::len(&title) > 60 { format!("{}…", text::prefix(&title, 59).trim_end()) } else { title };
                }
                let out_line = first_line(output.split('\n')).unwrap_or_default();
                lane.preview = if text::len(&out_line) > 100 { format!("{}…", text::prefix(&out_line, 99).trim_end()) } else { out_line };
                lane.failed = exit_code.is_some_and(|c| c != 0);
            }
            _ => {}
        }
    }
}

pub fn log_state(entries: &[LogEntry]) -> LogState {
    let mut state = LogState::default();
    for entry in entries {
        state.observe(entry);
    }
    state
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    Hook,
    Inbox,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Hook => "hook",
            Self::Inbox => "inbox",
        }
    }
}

/// One message of a transcript page, as the API serves it.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptMessage {
    role: Role,
    content: Vec<AssistantPart>,
    entry_id: String,
    content_truncated: bool,
    error_message: Option<String>,
    lane: Option<String>,
}

impl TranscriptMessage {
    /// `role`, `content`, `entryId`, then `contentTruncated: true`, `errorMessage`, and non-main `lane` only when they apply.
    pub fn to_json(&self) -> Value {
        let mut message = json!({ "role": self.role.as_str(), "content": self.content.iter().map(AssistantPart::to_json).collect::<Vec<_>>(), "entryId": self.entry_id });
        if self.content_truncated {
            message["contentTruncated"] = Value::Bool(true);
        }
        if let Some(error) = &self.error_message {
            message["errorMessage"] = json!(error);
        }
        if let Some(lane) = self.lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
            message["lane"] = json!(lane);
        }
        message
    }
}

fn command_text(output: &str, exit_code: Option<i32>) -> String {
    let status = match exit_code {
        Some(0) => String::new(),
        Some(code) => format!("\n\n(exit {code})"),
        None => "\n\n(exit signal)".to_string(),
    };
    // A fence longer than any backtick run inside, so output holding ``` stays code.
    let (mut fence_length, mut run) = (3, 0);
    for character in output.chars() {
        run = if character == '`' { run + 1 } else { 0 };
        fence_length = fence_length.max(run + 1);
    }
    let fence = "`".repeat(fence_length);
    format!("{fence}\n{}\n{fence}{status}", output.trim_end())
}

fn is_log_truncated(s: &str) -> bool {
    s.len() >= MAX_LOG_TEXT && text::len(s) >= MAX_LOG_TEXT
}

/// One entry's renderable messages from its `skip`th, at most `take` of them;
/// `entry_id` names the entry, e<ordinal>.
fn entry_messages(entry: &LogEntry, entry_id: &str, skip: usize, take: usize) -> Vec<TranscriptMessage> {
    let message = |role, content, entry_id: String, lane: Option<String>| TranscriptMessage {
        role,
        content,
        entry_id,
        content_truncated: false,
        error_message: None,
        lane,
    };
    match entry {
        LogEntry::User { text, origin, lane, .. } => vec![TranscriptMessage {
            content_truncated: is_log_truncated(text),
            ..message(
                match origin {
                    Some(Origin::Hook) => Role::Hook,
                    Some(Origin::Inbox) => Role::Inbox,
                    _ => Role::User,
                },
                vec![AssistantPart::text(text.as_str())],
                entry_id.to_string(),
                lane.clone(),
            )
        }],
        LogEntry::Assistant { content, error, lane, .. } => {
            let truncated = content.iter().any(|part| match part {
                AssistantPart::Text { text } | AssistantPart::Thinking { text } => is_log_truncated(text),
                AssistantPart::Notice { text, detail, .. } => is_log_truncated(text) || detail.as_deref().is_some_and(is_log_truncated),
                AssistantPart::ToolCall { output, .. } => output.as_deref().is_some_and(is_log_truncated),
                _ => false,
            });
            vec![TranscriptMessage {
                content_truncated: truncated,
                error_message: error.clone().filter(|error| !error.is_empty()),
                ..message(Role::Assistant, content.clone(), entry_id.to_string(), lane.clone())
            }]
        }
        LogEntry::Command { command, output, exit_code, excluded: false, .. } => {
            // The owner's `!command`, then its output, as the live turn showed them.
            let mut messages = Vec::new();
            if skip == 0 {
                messages.push(message(Role::User, vec![AssistantPart::text(format!("!{command}"))], entry_id.to_string(), None));
            }
            if skip.saturating_add(take) > 1 {
                messages.push(TranscriptMessage {
                    content_truncated: is_log_truncated(output) || output.starts_with(TRUNCATED_COMMAND_PREFIX),
                    ..message(Role::Assistant, vec![AssistantPart::text(command_text(output, *exit_code))], format!("{entry_id}o"), None)
                });
            }
            messages
        }
        _ => Vec::new(),
    }
}

/// How many transcript messages an entry shows: a `!command` is two, the owner's words and its output.
fn message_count(entry: &LogEntry) -> usize {
    match entry {
        LogEntry::Command { excluded, .. } => {
            if *excluded {
                0
            } else {
                2
            }
        }
        LogEntry::User { .. } | LogEntry::Assistant { .. } => 1,
        LogEntry::Conversation { .. } => 0,
    }
}

fn parse_entry(bytes: &[u8]) -> Option<LogEntry> {
    if bytes.is_empty() {
        return None;
    }
    let parsed: Value = match std::str::from_utf8(bytes) {
        Ok(line) => serde_json::from_str(line).ok()?,
        Err(_) => serde_json::from_str(&String::from_utf8_lossy(bytes)).ok()?,
    };
    LogEntry::from_json(&parsed)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TranscriptPage {
    pub messages: Vec<TranscriptMessage>,
    /// Every message in the conversation, not only this page's.
    pub total: usize,
}

/// Messages `offset..offset + limit` of the conversation, each named by its entry's place in the log.
pub fn transcript_page(entries: &[LogEntry], offset: usize, limit: usize) -> TranscriptPage {
    let end = offset.saturating_add(limit);
    let mut page = TranscriptPage::default();
    for (index, entry) in entries.iter().enumerate() {
        let count = message_count(entry);
        let first = page.total;
        page.total += count;
        if count == 0 || first >= end || page.total <= offset {
            continue;
        }
        page.messages.extend(entry_messages(entry, &format!("e{index}"), offset.saturating_sub(first), end - offset.max(first)));
    }
    page
}

/// One matching transcript message from searching live or archived conversation logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptHit {
    /// Session ID when searching across sessions or a non-current archive (`"current"` or archive stem).
    pub session: Option<String>,
    /// 0-based message offset matching `transcript_page()` and `ghost show [--session <id>] --around <offset>`.
    pub offset: usize,
    pub entry_id: String,
    pub at: String,
    pub role: &'static str,
    pub lane: Option<String>,
    pub snippet: String,
    score: usize,
}

impl TranscriptHit {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "offset": self.offset,
            "entryId": self.entry_id,
            "at": self.at,
            "role": self.role,
            "snippet": self.snippet,
        });
        if let Some(session) = &self.session {
            obj["session"] = json!(session);
        }
        if let Some(lane) = self.lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
            obj["lane"] = json!(lane);
        }
        obj
    }
}

/// Ranked results from searching `.conversation.jsonl` by keyword terms.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptSearch {
    pub matches: Vec<TranscriptHit>,
    pub total_matches: usize,
    pub total_messages: usize,
}

/// One `(session, date, lane)` bucket in `ghost show --index`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBucket {
    pub session: Option<String>,
    pub date: String,
    pub lane: Option<String>,
    pub messages: usize,
    pub first_offset: usize,
    pub last_offset: usize,
    pub first_at: String,
    pub last_at: String,
    pub preview: String,
}

impl TranscriptBucket {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "date": self.date,
            "messages": self.messages,
            "firstOffset": self.first_offset,
            "lastOffset": self.last_offset,
            "firstAt": self.first_at,
            "lastAt": self.last_at,
            "preview": self.preview,
        });
        if let Some(session) = &self.session {
            obj["session"] = json!(session);
        }
        if let Some(lane) = self.lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
            obj["lane"] = json!(lane);
        }
        obj
    }
}

/// Timeline/lane summary over one or more conversation logs (`ghost show --index`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptIndex {
    pub buckets: Vec<TranscriptBucket>,
    pub total_buckets: usize,
    pub total_messages: usize,
}

/// Valid `--role` values accepted by transcript search.
pub fn is_valid_search_role(role: &str) -> bool {
    matches!(role, "user" | "assistant" | "command" | "inbox" | "hook")
}

fn push_searchable(out: &mut String, piece: &str) {
    let trimmed = piece.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(trimmed);
}

fn entry_searchable_messages(entry: &LogEntry, entry_id: &str) -> Vec<(String, &'static str, bool, String)> {
    match entry {
        LogEntry::User { text, origin, .. } => {
            let role = match origin {
                Some(Origin::Hook) => Role::Hook.as_str(),
                Some(Origin::Inbox) => Role::Inbox.as_str(),
                _ => Role::User.as_str(),
            };
            vec![(entry_id.to_string(), role, false, text.clone())]
        }
        LogEntry::Assistant { content, error, .. } => {
            let mut text = String::new();
            for part in content {
                match part {
                    AssistantPart::Text { text: t } | AssistantPart::Thinking { text: t } => push_searchable(&mut text, t),
                    AssistantPart::Change { text: t, path, .. } => {
                        push_searchable(&mut text, path);
                        push_searchable(&mut text, t);
                    }
                    AssistantPart::Handoff { text: t, notes, .. } => {
                        push_searchable(&mut text, t);
                        if let Some(n) = notes {
                            push_searchable(&mut text, n);
                        }
                    }
                    AssistantPart::ToolCall { name, arguments, output, .. } => {
                        push_searchable(&mut text, name);
                        push_searchable(&mut text, &arguments.to_string());
                        if let Some(out) = output {
                            push_searchable(&mut text, out);
                        }
                    }
                    AssistantPart::Notice { text: t, detail, .. } => {
                        push_searchable(&mut text, t);
                        if let Some(d) = detail {
                            push_searchable(&mut text, d);
                        }
                    }
                    AssistantPart::Sources { cited, also } => {
                        for src in cited.iter().chain(also.iter()) {
                            push_searchable(&mut text, &src.title);
                            push_searchable(&mut text, &src.id);
                            if let Some(from) = &src.from {
                                push_searchable(&mut text, from);
                            }
                            if let Some(snippet) = &src.text {
                                push_searchable(&mut text, snippet);
                            }
                        }
                    }
                }
            }
            if let Some(err) = error {
                push_searchable(&mut text, err);
            }
            vec![(entry_id.to_string(), Role::Assistant.as_str(), false, text)]
        }
        LogEntry::Command { command, output, excluded: false, .. } => vec![
            (entry_id.to_string(), Role::User.as_str(), true, format!("!{command}")),
            (format!("{entry_id}o"), Role::Assistant.as_str(), true, output.clone()),
        ],
        _ => Vec::new(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lightweight ASCII English stemmer for words >= 4 letters (`moved`/`moving`/`move` -> `mov`,
/// `invoices`/`invoiced`/`invoice` -> `invoic`, `cities`/`city` -> `cit`). Both query and document
/// words must be >= 4 ASCII letters so short words like `not` never collide with `note`/`notes`.
fn ascii_stem(word: &str) -> Option<&str> {
    if word.len() < 4 || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut s = word;
    if s.len() >= 6 && (s.ends_with("ies") || s.ends_with("ied")) {
        s = &s[..s.len() - 3];
    } else if s.len() >= 6 && s.ends_with("ing") {
        s = &s[..s.len() - 3];
        let b = s.as_bytes();
        if b.len() >= 4 && b[b.len() - 1] == b[b.len() - 2] {
            s = &s[..b.len() - 1];
        }
    } else if s.len() >= 5 && (s.ends_with("ed") || s.ends_with("es")) {
        s = &s[..s.len() - 2];
        let b = s.as_bytes();
        if b.len() >= 4 && b[b.len() - 1] == b[b.len() - 2] {
            s = &s[..b.len() - 1];
        }
    } else if s.len() >= 4 && s.ends_with('s') && !s.ends_with("ss") {
        s = &s[..s.len() - 1];
    }
    if s.len() >= 4 && (s.ends_with('e') || s.ends_with('y')) {
        s = &s[..s.len() - 1];
    }
    (s.len() >= 3).then_some(s)
}

#[derive(Debug, Default)]
struct QueryClause {
    phrases: Vec<String>,
    terms: Vec<String>,
    neg_phrases: Vec<String>,
    neg_terms: Vec<String>,
}

impl QueryClause {
    fn is_empty(&self) -> bool {
        self.phrases.is_empty() && self.terms.is_empty() && self.neg_phrases.is_empty() && self.neg_terms.is_empty()
    }
}

/// Parse query into `OR`-separated clauses supporting `"quoted phrases"`, `-term`, and `-"quoted phrase"`.
fn parse_query_clauses(query: &str) -> Vec<QueryClause> {
    let mut clauses: Vec<QueryClause> = Vec::new();
    let mut current = QueryClause::default();
    let chars: Vec<char> = query.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        // Quoted phrase or negated quoted phrase (`-"..."`).
        let negated = chars[i] == '-' && i + 1 < chars.len() && !chars[i + 1].is_whitespace();
        if negated {
            i += 1;
        }
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let phrase: String = chars[start..i].iter().collect();
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            let norm = collapse_whitespace(&phrase).to_lowercase();
            if !norm.is_empty() {
                if negated {
                    current.neg_phrases.push(norm);
                } else {
                    current.phrases.push(norm);
                }
            }
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        let raw: String = chars[start..i].iter().collect();
        if !negated && raw == "OR" {
            if !current.is_empty() {
                clauses.push(std::mem::take(&mut current));
            }
            continue;
        }
        let lower = raw.to_lowercase();
        if lower.is_empty() {
            continue;
        }
        if negated {
            current.neg_terms.push(lower);
        } else {
            current.terms.push(lower);
        }
    }
    if !current.is_empty() {
        clauses.push(current);
    }
    clauses
}

/// Score one parsed clause against lowercased text, returning `(score, matched_needles)` for snippet centering.
fn score_clause(clause: &QueryClause, lower: &str, role: &str) -> Option<(usize, Vec<String>)> {
    if clause.neg_phrases.iter().any(|p| lower.contains(p.as_str())) || clause.neg_terms.iter().any(|t| lower.contains(t.as_str())) {
        return None;
    }
    for phrase in &clause.phrases {
        if !lower.contains(phrase.as_str()) {
            return None;
        }
    }
    let mut matched_needles: Vec<String> = clause.phrases.clone();
    let mut score = clause.phrases.len() * 12;
    if !clause.terms.is_empty() {
        let mut doc_words: Option<Vec<&str>> = None;
        let mut matched = 0usize;
        for term in &clause.terms {
            if lower.contains(term.as_str()) {
                matched += 1;
                let hits = lower.matches(term.as_str()).count().min(4);
                score += hits * 3;
                matched_needles.push(term.clone());
            } else if let Some(q_stem) = ascii_stem(term) {
                let words = doc_words.get_or_insert_with(|| lower.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() >= 4).collect());
                if let Some(&hit_word) = words.iter().find(|&&w| ascii_stem(w) == Some(q_stem)) {
                    matched += 1;
                    score += 2;
                    matched_needles.push(hit_word.to_string());
                }
            }
        }
        let required = if clause.terms.len() <= 2 { clause.terms.len() } else { clause.terms.len().div_ceil(2) };
        if matched < required {
            return None;
        }
        if matched == clause.terms.len() {
            score += 20;
            if clause.terms.len() > 1 {
                let joined = clause.terms.join(" ");
                if lower.contains(&joined) {
                    score += 10;
                }
            }
        }
    }
    let role_bonus = usize::from(role == "user" || role == "assistant");
    Some((score + role_bonus + 1, matched_needles))
}

fn match_snippet(raw: &str, needles: &[String], max_chars: usize) -> String {
    let flat = collapse_whitespace(raw);
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= max_chars {
        return flat;
    }
    let lower = flat.to_lowercase();
    let first_byte = needles.iter().filter_map(|t| lower.find(t.as_str())).min().unwrap_or(0);
    let center_char = lower[..first_byte].chars().count();
    let half = max_chars / 2;
    let start = center_char.saturating_sub(half).min(chars.len().saturating_sub(max_chars));
    let end = (start + max_chars).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn matches_date_window(at: &str, since: Option<&str>, until: Option<&str>) -> bool {
    if let Some(s) = since
        && (at.is_empty() || at < s)
    {
        return false;
    }
    if let Some(u) = until {
        if at.is_empty() {
            return false;
        }
        let within = if u.len() == 10 { at.get(..10).is_some_and(|day| day <= u) } else { at <= u };
        if !within {
            return false;
        }
    }
    true
}

fn matches_role_filter(wanted: Option<&str>, role: &str, is_command: bool) -> bool {
    match wanted {
        None => true,
        Some("command") => is_command,
        Some(target) => !is_command && role == target,
    }
}

/// Search or filter one or more sessions (each tagged with an optional session ID) by flexible query
/// (`"phrases"`, `OR`, `-exclude`, inflection-aware term matching), lane, role, and/or ISO date bounds,
/// ranked by match strength then timestamp then offset.
#[allow(clippy::too_many_arguments)]
pub fn search_sessions(
    sessions: &[(Option<&str>, &[LogEntry])],
    query: &str,
    lane: Option<&str>,
    role_filter: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    offset: usize,
    limit: usize,
) -> TranscriptSearch {
    let clauses = parse_query_clauses(query);
    let has_filter = lane.is_some() || role_filter.is_some() || since.is_some() || until.is_some();
    struct PendingHit<'a> {
        session: Option<&'a str>,
        offset: usize,
        entry_id: String,
        at: &'a str,
        role: &'static str,
        lane: Option<String>,
        text: String,
        needles: Vec<String>,
        score: usize,
    }
    let mut total_messages = 0usize;
    let mut pending: Vec<PendingHit<'_>> = Vec::new();

    for &(session_id, entries) in sessions {
        let mut session_offset = 0usize;
        for (index, entry) in entries.iter().enumerate() {
            let count = message_count(entry);
            let first = session_offset;
            session_offset += count;
            total_messages += count;
            if count == 0 || (clauses.is_empty() && !has_filter) {
                continue;
            }
            if let Some(wanted) = lane
                && entry.lane_id() != wanted
            {
                continue;
            }
            let at = entry.at().unwrap_or_default();
            if !matches_date_window(at, since, until) {
                continue;
            }
            // Skip building expensive searchable text (e.g. 200 KB tool outputs) when a single-role entry cannot match role_filter.
            let single_role_match = match entry {
                LogEntry::User { origin: Some(Origin::Hook), .. } => matches_role_filter(role_filter, "hook", false),
                LogEntry::User { origin: Some(Origin::Inbox), .. } => matches_role_filter(role_filter, "inbox", false),
                LogEntry::User { .. } => matches_role_filter(role_filter, "user", false),
                LogEntry::Assistant { .. } => matches_role_filter(role_filter, "assistant", false),
                LogEntry::Command { .. } | LogEntry::Conversation { .. } => true,
            };
            if !single_role_match {
                continue;
            }
            let entry_lane = (!crate::lanes::is_primary(entry.lane_id())).then(|| entry.lane_id().to_string());
            for (rel, (entry_id, role, is_command, text)) in entry_searchable_messages(entry, &format!("e{index}")).into_iter().enumerate() {
                if !matches_role_filter(role_filter, role, is_command) {
                    continue;
                }
                let (score, needles) = if clauses.is_empty() {
                    (1, Vec::new())
                } else {
                    let lower = text.to_lowercase();
                    let Some(best) = clauses.iter().filter_map(|c| score_clause(c, &lower, role)).max_by_key(|(s, _)| *s) else {
                        continue;
                    };
                    best
                };
                pending.push(PendingHit {
                    session: session_id,
                    offset: first + rel,
                    entry_id,
                    at,
                    role,
                    lane: entry_lane.clone(),
                    text,
                    needles,
                    score,
                });
            }
        }
    }

    let total_matches = pending.len();
    pending.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.at.cmp(a.at)).then_with(|| b.offset.cmp(&a.offset)));
    let hits = pending
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|h| TranscriptHit {
            session: h.session.map(str::to_string),
            offset: h.offset,
            entry_id: h.entry_id,
            at: h.at.to_string(),
            role: h.role,
            lane: h.lane,
            snippet: match_snippet(&h.text, &h.needles, 180),
            score: h.score,
        })
        .collect();
    TranscriptSearch { matches: hits, total_matches, total_messages }
}

/// Group messages across one or more sessions into `(session, YYYY-MM-DD, lane)` timeline buckets
/// with exact offset ranges and first-prompt previews (`ghost show --index`).
pub fn index_sessions(
    sessions: &[(Option<&str>, &[LogEntry])],
    lane: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    offset: usize,
    limit: usize,
) -> TranscriptIndex {
    let mut total_messages = 0usize;
    let mut map: BTreeMap<(Option<String>, String, Option<String>), TranscriptBucket> = BTreeMap::new();

    for &(session_id, entries) in sessions {
        let mut session_offset = 0usize;
        for entry in entries {
            let count = message_count(entry);
            let first = session_offset;
            session_offset += count;
            total_messages += count;
            if count == 0 {
                continue;
            }
            if let Some(wanted) = lane
                && entry.lane_id() != wanted
            {
                continue;
            }
            let at = entry.at().unwrap_or_default();
            if !matches_date_window(at, since, until) {
                continue;
            }
            let day = at.get(..10).filter(|d| d.len() == 10).unwrap_or("undated").to_string();
            let entry_lane = (!crate::lanes::is_primary(entry.lane_id())).then(|| entry.lane_id().to_string());
            let key = (session_id.map(str::to_string), day.clone(), entry_lane.clone());
            let candidate_preview = match entry {
                LogEntry::User { text, origin: None, .. } => prompt_title(text),
                LogEntry::Command { command, excluded: false, .. } => first_line(format!("!{command}").split('\n')),
                _ => None,
            };
            let last_offset = first + count - 1;
            map.entry(key)
                .and_modify(|b| {
                    b.messages += count;
                    b.last_offset = last_offset;
                    if !at.is_empty() {
                        if b.first_at.is_empty() {
                            b.first_at = at.to_string();
                        }
                        b.last_at = at.to_string();
                    }
                    if b.preview.is_empty()
                        && let Some(p) = &candidate_preview
                    {
                        b.preview = p.clone();
                    }
                })
                .or_insert_with(|| TranscriptBucket {
                    session: session_id.map(str::to_string),
                    date: day,
                    lane: entry_lane,
                    messages: count,
                    first_offset: first,
                    last_offset,
                    first_at: at.to_string(),
                    last_at: at.to_string(),
                    preview: candidate_preview.unwrap_or_default(),
                });
        }
    }

    let mut buckets: Vec<TranscriptBucket> = map.into_values().collect();
    let total_buckets = buckets.len();
    buckets.sort_by(|a, b| b.last_at.cmp(&a.last_at).then_with(|| b.date.cmp(&a.date)).then_with(|| b.last_offset.cmp(&a.last_offset)));
    let buckets = buckets.into_iter().skip(offset).take(limit).collect();
    TranscriptIndex { buckets, total_buckets, total_messages }
}

/// Search or filter a single conversation log by flexible query terms, lane, role, and/or ISO date bounds.
#[cfg(test)]
pub fn search_transcript(
    entries: &[LogEntry],
    query: &str,
    lane: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    limit: usize,
) -> TranscriptSearch {
    search_sessions(&[(None, entries)], query, lane, None, since, until, 0, limit)
}

#[cfg(test)]
#[path = "conversation_log_tests.rs"]
mod tests;
