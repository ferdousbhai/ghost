//! The bar: a prompt near the bottom of the screen and, above it, what the owner asked with the whole of what the
//! ghost answers, over whatever else is on screen. The prompt stays ready for a follow-up or parallel aside while
//! Ghost works and once it answers; Escape or clicking off shrinks a live turn to a capsule or hides a finished one.
//!
//! It is a layer-shell surface where the compositor has them, and a plain undecorated window where it has not
//! (scripted QA's broadway display). Text is typed into it by whatever types into the focused field, so Omarchy's
//! dictation fills it as it fills any other; where the machine has dictation, the prompt footer shows a microphone
//! whose tooltip names the key that starts it.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Component, Path},
    rc::Rc,
    sync::{Mutex, mpsc::TryRecvError},
    time::{Duration, Instant},
};

use ghostd::{
    abort::Abort,
    attachments::MAX_ATTACHMENT_BYTES,
    env,
    ghosts::{Ghost, GhostAddress, Tailnet},
    quota::{RuntimeKind, signed_out_runtime},
    sources::DraftCard,
    turn::{OwnerQuestion, StepItem, format_steps_lines, steps_of},
    xdg,
};

static LAUNCH: Mutex<(Option<String>, Option<String>, bool)> = Mutex::new((None, None, false));

/// Record `--prefill` / `--lane` / `--new` passed on cold startup before `Bar::build` runs.
pub fn set_launch(prefill: Option<String>, lane: Option<String>, new_chat: bool) {
    if let Ok(mut guard) = LAUNCH.lock() {
        *guard = (prefill, lane, new_chat);
    }
}

fn take_launch() -> (Option<String>, Option<String>, bool) {
    LAUNCH.lock().map(|mut g| (g.0.take(), g.1.take(), std::mem::replace(&mut g.2, false))).unwrap_or((None, None, false))
}
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use omui::gtk::{self, accessible::Property, gdk, gio, glib, prelude::*};
use serde_json::{Value, json};

use crate::{api, dictation, md, screen};

struct PendingAttachment {
    id: u64,
    label: String,
    content_type: String,
    bytes: Vec<u8>,
    texture: Option<gdk::Texture>,
}

/// Sniff supported image formats matching `ghostd`'s `/api/conversation/attachments` magic-byte check.
fn image_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn is_attachment_markdown_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed
        .strip_prefix("![")
        .and_then(|rest| rest.split_once("](attachments/"))
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .is_some_and(|name| !name.is_empty() && !name.chars().any(char::is_whitespace))
}

/// Format an owner prompt for display in the `asked` header, collapsing raw `![image](attachments/...)` lines
/// into compact `[Image]` / `[N images]` markers.
fn format_asked_display(raw: &str) -> String {
    let mut text_lines = Vec::new();
    let mut images = 0usize;
    for line in raw.lines() {
        if is_attachment_markdown_line(line) {
            images += 1;
        } else {
            text_lines.push(line);
        }
    }
    if images == 0 {
        return raw.to_string();
    }
    let body = text_lines.join("\n").trim().to_string();
    let badge = if images == 1 { "[Image]".to_string() } else { format!("[{images} images]") };
    if body.is_empty() { badge } else { format!("{body}  {badge}") }
}

fn compose_prompt_with_attachments(prompt: &str, paths: &[String]) -> String {
    let mut parts = Vec::new();
    let trimmed = prompt.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    for path in paths {
        parts.push(format!("![image]({path})"));
    }
    parts.join("\n\n")
}

/// Extract withdrawn follow-up texts returned by `POST /api/conversation/stop`
/// (`{ "stopped": true, "withdrawn": [{ "lane": "...", "texts": ["..."] }] }`) and place them
/// ahead of any existing composer draft, separated by `\n\n` when both are non-empty.
fn merge_withdrawn_follow_ups(response: &Value, existing_draft: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(entries) = response["withdrawn"].as_array() {
        for entry in entries {
            if let Some(texts) = entry["texts"].as_array() {
                for text in texts {
                    if let Some(trimmed) = text.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        parts.push(trimmed);
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let draft = existing_draft.trim();
    if !draft.is_empty() {
        parts.push(draft);
    }
    Some(parts.join("\n\n"))
}

fn clipboard_has_image(formats: &gdk::ContentFormats) -> bool {
    formats.contains_type(gdk::Texture::static_type())
        || ["image/png", "image/jpeg", "image/webp", "image/gif", "image/bmp", "image/tiff"].iter().any(|mime| formats.contain_mime_type(mime))
}

fn clipboard_has_text(formats: &gdk::ContentFormats) -> bool {
    ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING"].iter().any(|mime| formats.contain_mime_type(mime))
}

fn read_local_image_file(path: &Path) -> Result<(String, String, Vec<u8>), String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("Could not read {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err("Only image files can be attached.".to_string());
    }
    if meta.len() as usize > MAX_ATTACHMENT_BYTES {
        return Err("Image is larger than 20 MiB.".to_string());
    }
    let bytes = std::fs::read(path).map_err(|err| format!("Could not read {}: {err}", path.display()))?;
    let mime = image_mime_from_bytes(&bytes).ok_or_else(|| "Only PNG, JPEG, GIF, and WebP images are supported.".to_string())?;
    let label = path.file_name().and_then(OsStr::to_str).filter(|s| !s.is_empty()).unwrap_or("Image").to_string();
    Ok((label, mime.to_string(), bytes))
}

const WIDTH: i32 = 760;
/// What the empty prompt says: to chat, and, under the ghost's open question, that an answer can be typed instead of
/// chosen (the last row of Claude Code's own question).
const ASK: &str = "Chat with your ghost";
const ANSWER: &str = "Type something";
/// What a prompt sent while another client's turn runs on its lane says as it waits there.
const QUEUED: &str = "Queued behind what the ghost is doing";
/// What a machine with no model of its own is told, over the ways in.
const NO_MODEL: &str = "No model on this machine.";
/// What a machine whose models are all signed out or missing is told, over the ways in.
const NONE_ANSWERS: &str = "No model can answer yet.";
/// Hardware-aware local model setup (uses `omarchy-local-ai` when available, else verified `llama-server`).
const LOCAL_SETUP: &str = "ghost setup --local";
/// Full interactive setup for cloud subscriptions, local models, and the decision model.
const GUIDED_SETUP: &str = "ghost setup";
/// Omarchy's terminal for a command that asks for a browser, a code or a password.
const TERMINAL: &str = "omarchy-launch-floating-terminal-with-presentation";
const CLOUDS: [RuntimeKind; 3] = [RuntimeKind::Agy, RuntimeKind::Claude, RuntimeKind::Codex];

/// What a row that is not one of a question's answers does when it is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowAction {
    /// Use the ghost at this address, as `ghost use` does.
    Ghost(GhostAddress),
    /// Run this command alone in Omarchy's terminal: a sign-in (`omarchy agent account add`), or a local model's
    /// setup. Ghost keeps no sign-in of its own.
    Terminal(String),
}

/// The ways in for a machine where nothing answers, in order: the owner's ghosts on other machines, a sign-in to
/// each cloud model that `signs_in` says is missing or lapsed, and, when `local`, a hardware-matched local model
/// plus guided setup.
fn ways_in(ghosts: Vec<Ghost>, signs_in: impl Fn(RuntimeKind) -> bool, local: bool, local_hint: Option<String>) -> Vec<(Offered, RowAction)> {
    let mut ways: Vec<(Offered, RowAction)> = ghosts
        .into_iter()
        .filter_map(|ghost| Some(((format!("Use the ghost on {}", ghost.machine), None), RowAction::Ghost(ghost.address?))))
        .collect();
    for runtime in CLOUDS.into_iter().filter(|runtime| signs_in(*runtime)) {
        if let (Some(account), Some(command)) = (runtime.account_name(), runtime.sign_in_command()) {
            ways.push(((format!("Sign in with {account}"), None), RowAction::Terminal(command)));
        }
    }
    if local {
        ways.push((("Set up a local model".to_string(), local_hint), RowAction::Terminal(LOCAL_SETUP.to_string())));
        ways.push((
            ("Guided setup".to_string(), Some("Cloud, local, and decision model".to_string())),
            RowAction::Terminal(GUIDED_SETUP.to_string()),
        ));
    }
    ways
}

/// Whether a runtime in `GET /api/ghost`'s `runtimes` can take a turn first: installed, signed in, quota left.
fn ready(runtime: &Value) -> bool {
    runtime["available"] == true && runtime["exhausted"] != true && runtime["signedOut"] != true
}

/// The ways in a ghost whose models are all signed out or missing offers (`GET /api/ghost`), or none while one can
/// answer.
fn ways_in_for(ghost: &Value) -> Vec<(Offered, RowAction)> {
    let Some(runtimes) = ghost["runtimes"].as_array().filter(|runtimes| !runtimes.is_empty()) else { return Vec::new() };
    if runtimes.iter().any(ready) || ghost["accounts"].as_array().is_some_and(|accts| accts.iter().any(ready)) {
        return Vec::new();
    }
    let of = |runtime: RuntimeKind| runtimes.iter().find(|entry| entry["id"] == runtime.as_str());
    // Only runtimes in the ghost's model order: one left out of it would not answer once signed in.
    let signs_in = |runtime| of(runtime).is_some_and(|entry| entry["available"] != true || entry["signedOut"] == true);
    let local_hint =
        ghost["localSetup"]["summary"].as_str().map(str::to_string).or_else(|| ghostd::setup::fast_local_hint().map(|hint| hint.summary));
    ways_in(Vec::new(), signs_in, of(RuntimeKind::Local).is_some_and(|entry| entry["available"] != true), local_hint)
}

/// `ASK`, naming the machine when the ghost is on another: its commands run there, not here.
fn asking(machine: Option<&str>) -> String {
    machine.map_or_else(|| ASK.to_string(), |machine| format!("{ASK} on {machine}"))
}
/// The model that answers (`GET /api/ghost`), as the prompt footer names it: its name without its provider, plus the
/// non-default account label or `API` suffix when active, and a cloud glyph before any model that leaves the machine.
fn model_named(ghost: &Value) -> String {
    let name = ghost["model"]["name"].as_str().unwrap_or_default();
    let short = name.rsplit('/').next().unwrap_or_default();
    if short.is_empty() {
        return String::new();
    }
    let auth = ghost["model"]["auth"].as_str().unwrap_or_default();
    let raw_account = ghost["model"]["account"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let account = raw_account.map(|id| {
        ghost["accounts"]
            .as_array()
            .and_then(|arr| arr.iter().find(|a| a["id"].as_str() == Some(id) && (auth.is_empty() || a["auth"].as_str() == Some(auth))))
            .and_then(|a| a["label"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
    });
    let shown = match auth {
        "api" => match account {
            Some(acct) if !short.eq_ignore_ascii_case(acct) => format!("{short} · {acct} · API"),
            _ => format!("{short} · API"),
        },
        "sub" => match account {
            Some(acct) if !raw_account.is_some_and(|id| id.eq_ignore_ascii_case("main")) => format!("{short} · {acct}"),
            _ => short.to_string(),
        },
        _ => short.to_string(),
    };
    // Two spaces: the glyph is drawn wider than the one cell it advances, and would touch the name.
    if ghost["model"]["where"] == "cloud" { format!("{CLOUD}  {shown}") } else { shown }
}

const API_PROVIDER_IDS: [&str; 7] = ["anthropic", "openai", "gemini", "openrouter", "deepseek", "fireworks", "custom"];
const API_PROVIDER_LABELS: [&str; 7] = ["Anthropic", "OpenAI", "Gemini", "OpenRouter", "DeepSeek", "Fireworks", "Custom"];

fn provider_display_name(provider: &str) -> String {
    match provider {
        "agy" => "Gemini".to_string(),
        "claude" => "Claude".to_string(),
        "codex" => "Codex".to_string(),
        "anthropic" => "Anthropic".to_string(),
        "openai" => "OpenAI".to_string(),
        "gemini" => "Gemini".to_string(),
        "openrouter" => "OpenRouter".to_string(),
        "deepseek" => "DeepSeek".to_string(),
        "fireworks" => "Fireworks".to_string(),
        other => other.to_string(),
    }
}
/// Omarchy's glyph for a cloud, and for a ghost.
const CLOUD: &str = "\u{f0163}";
const GHOST: &str = "\u{f02a0}";
/// A failure as its sentence. A provider's reply kept whole (`400 {"error":{"message":"…"}}`), as earlier turns
/// kept it, is its message.
fn plain(error: &str) -> String {
    let reply = error.find('{').and_then(|at| serde_json::from_str::<Value>(&error[at..]).ok()).unwrap_or(Value::Null);
    reply["error"]["message"].as_str().or(reply["message"].as_str()).map_or_else(|| error.to_string(), str::to_string)
}
/// The panel's horizontal border and padding on both sides (`.bar-panel` in style.css: `padding: 18px 24px`).
const PANEL_INSET_X: i32 = 2 * (1 + 24);
/// Horizontal padding of `.bar-root` (`padding: 28px` in style.css).
const ROOT_PAD_X: i32 = 2 * 28;
/// Vertical chrome taken by `.bar-root` padding, spacing between panel and prompt, top breathing room,
/// `.bar-panel` border+padding, and spacing between its children.
const ROOT_PAD_Y: i32 = 2 * 28;
const ROOT_GAP: i32 = 10;
const TOP_GAP: i32 = 16;
const PANEL_CHROME_Y: i32 = 2 * (1 + 18);
const PANEL_GAP: i32 = 8;
/// Maximum height for the echoed prompt before it scrolls (~3–4 lines).
const ASKED_MAX: i32 = 84;
/// Minimum height reserved for the answer scroll area alongside options/cards.
const MIN_SCROLL: i32 = 96;
/// Where the prompt's lower edge is, as a share of the screen's height from its bottom. Omarchy's dictation shows
/// what it hears at 85% of the way down, so the prompt sits just above that and neither covers the other.
const RAISED: f64 = 0.16;
/// As much of the screen's height as an answer takes before it scrolls.
const TALLEST: f64 = 0.55;
/// As many of a question's answers as have a number key.
const NUMBERED: usize = 9;
/// The most messages the daemon hands over in one page of the transcript.
const PAGE: u64 = 2000;

/// Maximum heights `(sources_cap, options_cap, scroll_cap)` for the scrollable sections so `panel` + `prompt`
/// never overflow the monitor height and push the `"Type something"` prompt off the bottom of the screen.
fn panel_heights(
    screen_h: i32,
    layer: bool,
    prompt_h: i32,
    fixed_h: i32,
    sources_natural_h: i32,
    options_natural_h: i32,
    scroll_visible: bool,
) -> (i32, i32, i32) {
    let margin_bottom = if layer { (f64::from(screen_h) * RAISED) as i32 } else { 0 };
    let prompt_space = if prompt_h > 0 { prompt_h + ROOT_GAP } else { 0 };
    let panel_budget = (screen_h - margin_bottom - ROOT_PAD_Y - TOP_GAP - prompt_space).max(200);
    let tallest = ((f64::from(screen_h) * TALLEST) as i32).max(MIN_SCROLL);
    let remaining = (panel_budget - fixed_h).max(MIN_SCROLL);
    let scroll_min = if scroll_visible { MIN_SCROLL } else { 0 };
    let options_min = if options_natural_h > 0 { MIN_SCROLL.min(options_natural_h) } else { 0 };
    let sources_max = (remaining - scroll_min - options_min).max(64);
    let sources_cap = if options_natural_h > 0 { ((panel_budget * 26) / 100).max(64) } else { ((panel_budget * 40) / 100).max(140) }.min(sources_max);
    let sources_h = sources_natural_h.min(sources_cap);
    let after_sources = (remaining - sources_h).max(MIN_SCROLL);
    let options_cap = if scroll_visible {
        let half = ((panel_budget * 52) / 100).max(120);
        (after_sources - MIN_SCROLL).clamp(96, half)
    } else {
        after_sources
    };
    let options_h = options_natural_h.min(options_cap);
    let scroll_cap = (after_sources - options_h).clamp(MIN_SCROLL, tallest);
    (sources_cap, options_cap, scroll_cap)
}

/// Category of one non-prose step shown inside a collapsible inline work disclosure in `ghost-bar`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkKind {
    Thinking,
    Bash,
    Read,
    Edit,
    Search,
    Steps,
    Ask,
    Subagent,
    Task,
    Notice,
    Tool,
}

/// One step inside a collapsible inline work disclosure (thinking, tool call, `ask_question`, or milestone notice).
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkStep {
    id: String,
    kind: WorkKind,
    label: String,
    detail: String,
    failed: bool,
    running: bool,
}

/// Chronological segments of a ghost reply: collapsible work groups interleaved with Markdown prose.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AnswerSegment {
    Work(Vec<WorkStep>),
    Text(String),
}

/// Rendered widget handle for one [`AnswerSegment`] in `Bar::said`, allowing incremental updates without collapsing
/// work rows that the owner has already expanded, and keeping collapsed work bodies lazy until expanded.
enum RenderedSegment {
    Text { container: gtk::Box, blocks: Vec<md::Block>, raw: String },
    Work { expander: gtk::Expander, summary_box: gtk::Box, body: gtk::Box, steps: Rc<RefCell<Vec<WorkStep>>>, body_dirty: Rc<Cell<bool>> },
}

const WORK_DETAIL_MAX_LINES: usize = 12;
const WORK_DETAIL_MAX_CHARS: usize = 600;

fn work_kind_of(tool_name: &str) -> WorkKind {
    match tool_name {
        "bash" | "run_command" => WorkKind::Bash,
        "read_file" => WorkKind::Read,
        "write_file" | "edit_file" => WorkKind::Edit,
        "search_web" | "WebFetch" | "Grep" | "Glob" => WorkKind::Search,
        "update_steps" => WorkKind::Steps,
        "ask_question" => WorkKind::Ask,
        "invoke_subagent" | "Agent" | "Task" | "manage_subagents" | "define_subagent" => WorkKind::Subagent,
        "manage_task" | "schedule" | "run_workflow" | "swarm" | "Monitor" => WorkKind::Task,
        _ => WorkKind::Tool,
    }
}

fn clip_work_detail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut lines: Vec<&str> = trimmed.lines().collect();
    let truncated_lines = lines.len() > WORK_DETAIL_MAX_LINES;
    if truncated_lines {
        lines.truncate(WORK_DETAIL_MAX_LINES);
    }
    let mut joined = lines.join("\n");
    let truncated_chars = joined.chars().count() > WORK_DETAIL_MAX_CHARS;
    if truncated_chars {
        joined = joined.chars().take(WORK_DETAIL_MAX_CHARS).collect();
        joined = joined.trim_end().to_string();
    }
    if truncated_lines || truncated_chars {
        joined.push('…');
    }
    joined
}

fn push_work_step(segments: &mut Vec<AnswerSegment>, step: WorkStep) {
    if let Some(AnswerSegment::Work(steps)) = segments.last_mut() {
        if step.kind == WorkKind::Thinking
            && let Some(prev) = steps.last_mut().filter(|s| s.kind == WorkKind::Thinking)
        {
            if !prev.detail.is_empty() && !step.detail.is_empty() && !prev.detail.ends_with('\n') {
                prev.detail.push('\n');
            }
            prev.detail.push_str(&step.detail);
            return;
        }
        steps.push(step);
    } else {
        segments.push(AnswerSegment::Work(vec![step]));
    }
}

fn push_text_segment(segments: &mut Vec<AnswerSegment>, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some(AnswerSegment::Text(existing)) = segments.last_mut() {
        if !existing.trim().is_empty() {
            existing.push_str("\n\n");
        }
        existing.push_str(trimmed);
    } else {
        segments.push(AnswerSegment::Text(trimmed.to_string()));
    }
}

fn work_step_from_part(part: &Value) -> Option<WorkStep> {
    match part["type"].as_str()? {
        "thinking" => {
            let text = part["text"].as_str()?.trim();
            (!text.is_empty()).then(|| WorkStep {
                id: String::new(),
                kind: WorkKind::Thinking,
                label: "Thought".to_string(),
                detail: text.to_string(),
                failed: false,
                running: false,
            })
        }
        "toolCall" => {
            let name = part["name"].as_str().unwrap_or("tool");
            let args = part.get("arguments").unwrap_or(&Value::Null);
            let kind = work_kind_of(name);
            let label = ghostd::turn::call_shown(name, args);
            let raw_out = part["output"].as_str().unwrap_or_default().trim();
            let detail = match kind {
                WorkKind::Steps => steps_of(name, args).map(|s| format_steps_lines(&s)).unwrap_or_else(|| raw_out.to_string()),
                WorkKind::Bash => {
                    let cmd = args["command"].as_str().or_else(|| args["CommandLine"].as_str()).map(str::trim).filter(|c| !c.is_empty());
                    let show_cmd = cmd.is_some() && !label.starts_with("$ ");
                    match (show_cmd, cmd, raw_out.is_empty()) {
                        (true, Some(c), true) => format!("$ {c}"),
                        (true, Some(c), false) => format!("$ {c}\n{raw_out}"),
                        _ => raw_out.to_string(),
                    }
                }
                _ => raw_out.to_string(),
            };
            Some(WorkStep {
                id: part["id"].as_str().unwrap_or_default().to_string(),
                kind,
                label,
                detail,
                failed: part["failed"] == true,
                running: part["running"] == true,
            })
        }
        "notice" => {
            let text = part["text"].as_str()?.trim();
            (!text.is_empty()).then(|| WorkStep {
                id: String::new(),
                kind: WorkKind::Notice,
                label: text.to_string(),
                detail: part["detail"].as_str().unwrap_or_default().trim().to_string(),
                failed: part["failed"] == true,
                running: false,
            })
        }
        _ => None,
    }
}

/// Convert transcript `content` or live `activeLanes[].parts` into chronological [`AnswerSegment`]s.
fn segments_of_parts(parts: &[Value]) -> Vec<AnswerSegment> {
    let mut segments = Vec::new();
    for part in parts {
        if let Some(step) = work_step_from_part(part) {
            push_work_step(&mut segments, step);
        } else if part["type"] == "text"
            && let Some(text) = part["text"].as_str()
        {
            push_text_segment(&mut segments, text);
        }
    }
    segments
}

/// Filter segments for rendering: hide an unanswered in-flight `ask_question` while the
/// interactive question card itself is visible on screen, while keeping answered or settled asks.
fn visible_segments(segments: &[AnswerSegment]) -> Vec<AnswerSegment> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        match seg {
            AnswerSegment::Text(text) => push_text_segment(&mut out, text),
            AnswerSegment::Work(steps) => {
                for step in steps {
                    if step.kind == WorkKind::Ask && step.running && step.detail.trim().is_empty() {
                        continue;
                    }
                    push_work_step(&mut out, step.clone());
                }
            }
        }
    }
    out
}

/// Index of the last `Work` segment containing an answered `ask_question` step.
fn last_answered_ask_segment(segments: &[AnswerSegment]) -> Option<usize> {
    segments.iter().rposition(|seg| matches!(seg, AnswerSegment::Work(steps) if steps.iter().any(|s| s.kind == WorkKind::Ask && !s.running)))
}

/// Segments and prose to show for a still-running lane:
/// - While an `ask_question` is open and `questionSaid` is provided by the daemon, show only that
///   question's context (even when empty, so past decisions and file diffs never leak above it).
/// - Between sequential `ask_question`s in the same running pass, start from the last answered ask
///   so earlier decided items stay out of view while the next step runs.
/// - Normal non-question running lanes keep their full chronological work + output segments.
fn segments_for_running(running: &Running) -> (Vec<AnswerSegment>, String) {
    if running.question.is_some()
        && let Some(q_said) = running.question_said.as_deref()
    {
        let trimmed = q_said.trim();
        return if trimmed.is_empty() { (Vec::new(), String::new()) } else { (vec![AnswerSegment::Text(trimmed.to_string())], trimmed.to_string()) };
    }
    let mut live_segments = if !running.parts.is_empty() {
        segments_of_parts(&running.parts)
    } else if !running.said.trim().is_empty() {
        vec![AnswerSegment::Text(running.said.trim().to_string())]
    } else {
        Vec::new()
    };
    let trimmed_past_ask = if let Some(from) = last_answered_ask_segment(&live_segments) {
        live_segments = live_segments.split_off(from);
        true
    } else {
        false
    };
    let live_said = if trimmed_past_ask {
        prose_of(&live_segments)
    } else {
        let prose = prose_of(&live_segments);
        if prose.is_empty() { running.said.clone() } else { prose }
    };
    if live_segments.is_empty() && !live_said.trim().is_empty() {
        live_segments.push(AnswerSegment::Text(live_said.trim().to_string()));
    }
    (live_segments, live_said)
}

/// Prose-only Markdown joined across all `Text` segments (used for Copy and `Exchange.said`).
fn prose_of(segments: &[AnswerSegment]) -> String {
    segments
        .iter()
        .filter_map(|seg| match seg {
            AnswerSegment::Text(text) => {
                let t = text.trim();
                (!t.is_empty()).then_some(t)
            }
            AnswerSegment::Work(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Concise summary line for a collapsible inline work disclosure, plus optional highlighted answer summary
/// when the work group includes an answered `ask_question`.
fn work_summary_parts(steps: &[WorkStep]) -> (String, Option<String>) {
    let answered =
        steps.iter().rev().find(|s| s.kind == WorkKind::Ask && !s.running && !s.detail.trim().is_empty()).map(|s| s.detail.trim().to_string());
    if steps.iter().all(|s| s.kind == WorkKind::Notice) {
        let joined = steps.iter().map(|s| s.label.as_str()).collect::<Vec<_>>().join(" · ");
        return (joined, None);
    }
    let count = |kind: WorkKind| steps.iter().filter(|s| s.kind == kind).count();
    let failed = steps.iter().filter(|s| s.failed).count();
    let running = steps.iter().rev().find(|s| s.running);
    let mut did: Vec<String> = Vec::new();
    if count(WorkKind::Thinking) > 0 {
        did.push("thought".to_string());
    }
    if count(WorkKind::Steps) > 0 {
        did.push("planned steps".to_string());
    }
    let read = count(WorkKind::Read);
    if read > 0 {
        did.push(if read == 1 { "read 1 file".to_string() } else { format!("read {read} files") });
    }
    let edit = count(WorkKind::Edit);
    if edit > 0 {
        did.push(if edit == 1 { "edited 1 file".to_string() } else { format!("edited {edit} files") });
    }
    let search = count(WorkKind::Search);
    if search > 0 {
        did.push(if search == 1 { "searched".to_string() } else { format!("searched {search} times") });
    }
    let bash = count(WorkKind::Bash);
    if bash > 0 {
        did.push(if bash == 1 { "ran 1 command".to_string() } else { format!("ran {bash} commands") });
    }
    let subagents = count(WorkKind::Subagent);
    if subagents > 0 {
        did.push(if subagents == 1 { "ran 1 subagent".to_string() } else { format!("ran {subagents} subagents") });
    }
    let tasks = count(WorkKind::Task);
    if tasks > 0 {
        did.push(if tasks == 1 { "1 background task".to_string() } else { format!("{tasks} background tasks") });
    }
    let other = count(WorkKind::Tool);
    if other > 0 {
        did.push(if other == 1 { "used 1 tool".to_string() } else { format!("used {other} tools") });
    }
    for notice in steps.iter().filter(|s| s.kind == WorkKind::Notice) {
        did.push(notice.label.clone());
    }
    if failed > 0 {
        did.push(format!("{failed} failed"));
    }
    if count(WorkKind::Ask) > 0 {
        if answered.is_some() {
            did.push("asked you →".to_string());
        } else {
            did.push("asked you".to_string());
        }
    }
    if did.is_empty()
        && let Some(active) = running
    {
        return (active.label.clone(), None);
    }
    let joined = did.join(", ");
    let mut chars = joined.chars();
    let titled = match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Worked".to_string(),
    };
    (titled, answered)
}

/// One exchange of the conversation: what the owner asked, and all the ghost said to it (or what it is doing while running).
#[derive(Clone, Debug, PartialEq)]
struct Exchange {
    /// Transcript `entryId` of this exchange's opening message (stable across sliding-window `settle()` refreshes).
    id: String,
    lane: String,
    asked: String,
    /// Prose-only Markdown across all `Text` segments (what Copy copies).
    said: String,
    /// Chronological interleaved work disclosures and prose segments.
    segments: Vec<AnswerSegment>,
    /// This exchange's lane is still running in the background; `doing` says what it is up to, `queued` is what
    /// the owner sent that waits behind it, and `steering` those of them steered into it and not yet taken.
    running: bool,
    doing: Option<String>,
    queued: Vec<String>,
    steering: Vec<String>,
    /// The turn ended in a failure, which is the last of what it said.
    failed: bool,
    /// What the ghost looked at for it: the cards under the answer, and how many more it looked at.
    sources: Vec<Card>,
    /// What else it looked at, folded under the cards.
    also: Vec<Card>,
    /// Unsent drafts attached to a running/asking turn, if any.
    drafts: Vec<DraftCard>,
}

/// One item the ghost looked at (`sources` in the transcript and the turn's stream), as its card shows it.
#[derive(Clone, Debug, PartialEq)]
struct Card {
    app: String,
    id: String,
    title: String,
    /// Who it is from or where it is, and when it is of, as one line.
    about: String,
    text: String,
}

/// The cards a `sources` part or event holds, and how many more items it says the ghost looked at.
fn cards_of(sources: &Value) -> (Vec<Card>, Vec<Card>) {
    let words = |source: &Value, key: &str| source[key].as_str().unwrap_or_default().to_string();
    let cards = |key: &str| -> Vec<Card> {
        sources[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|source| source["title"].is_string() && source["app"].is_string())
            .map(|source| {
                let day =
                    source["at"].as_i64().and_then(|at| glib::DateTime::from_unix_local(at / 1000).ok()).and_then(|at| at.format("%-e %b %Y").ok());
                let about: Vec<String> =
                    [source["from"].as_str().map(str::to_string), day.map(|day| day.to_string())].into_iter().flatten().collect();
                Card {
                    app: words(source, "app"),
                    id: words(source, "id"),
                    title: words(source, "title"),
                    about: about.join(" · "),
                    text: words(source, "text"),
                }
            })
            .collect()
    };
    (cards("cited"), cards("also"))
}

/// What a click on a card opens.
#[derive(Debug, PartialEq)]
enum Open {
    /// A non-hidden regular file inside the owner's home, in the owner's program for it.
    File(String),
    /// An app's item, by `<app> open <id>`.
    Item(String, String),
}

/// The apps whose `open` command takes one of their items and shows it in their window. `icloud`'s item is
/// `<app>:<id>`, which `icloud open` takes whole.
const OPENS: [&str; 8] = ["cloudmail", "gmsgcli", "icloud", "imsgcli", "lastbook", "sigcli", "tgcli", "wacli"];

fn draft_app_label(app: &str) -> &'static str {
    match app {
        "wacli" => "WhatsApp",
        "tgcli" => "Telegram",
        "sigcli" => "Signal",
        "gmsgcli" => "Google Messages",
        "imsgcli" => "iMessage",
        "cloudmail" => "Cloudmail",
        "icloud" => "iCloud Mail",
        _ => "App",
    }
}

/// What a card opens: a file of the owner's (Recall's item is a file too), or its app's item where the app has a
/// command for that. Nothing for a ghost on another machine, whose files and windows are not here.
fn here(card: &Card) -> Option<Open> {
    if card.id.is_empty() || card.id.chars().any(char::is_control) {
        return None;
    }
    match card.app.as_str() {
        "files" | "recall" if card.id.starts_with('/') && !Path::new(&card.id).components().any(|c| matches!(c, Component::ParentDir)) => {
            Some(Open::File(gtk::gio::File::for_path(&card.id).uri().to_string()))
        }
        // An id is the command's one argument, never empty, whitespace-prefixed, or a flag of it.
        app if OPENS.contains(&app) && !card.id.starts_with(char::is_whitespace) && !card.id.trim_start().starts_with('-') => {
            Some(Open::Item(card.app.clone(), card.id.clone()))
        }
        _ => None,
    }
}

/// Runtime check before handing a local `file:///` URI to `AppInfo::launch_default_for_uri`:
/// must resolve to an existing regular file inside the owner's home (or `Documents/` when `require_documents`),
/// never a `.desktop` launcher, and `.md` when `require_md` is set.
fn safe_local_file_uri(uri: &str, require_documents: bool, require_md: bool) -> Option<String> {
    let path = gtk::gio::File::for_uri(uri).path()?;
    let canonical = std::fs::canonicalize(&path).ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    if canonical.extension().and_then(OsStr::to_str).is_some_and(|ext| ext.eq_ignore_ascii_case("desktop")) {
        return None;
    }
    if require_md && !canonical.extension().and_then(OsStr::to_str).is_some_and(|ext| ext.eq_ignore_ascii_case("md")) {
        return None;
    }
    let env = env::current();
    let home = env::home(&env);
    let root = if require_documents { xdg::documents_dir(&env, &home) } else { home };
    let root_canonical = std::fs::canonicalize(&root).ok()?;
    let rel = canonical.strip_prefix(&root_canonical).ok()?;
    if rel.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.')) {
        return None;
    }
    Some(gtk::gio::File::for_path(&canonical).uri().to_string())
}

/// Omarchy's glyph for the kind of thing a card's item is: its app's, or for `icloud` that of the app before the
/// colon of its id, else iCloud's own.
fn glyph(card: &Card) -> &'static str {
    if card.app == "icloud" {
        return match card.id.split(':').next().unwrap_or_default() {
            "mail" => "\u{f01f0}",
            "calendar" => "\u{f0b66}",
            "contacts" => "\u{f0013}",
            "notes" => "\u{f039b}",
            "reminders" => "\u{f009c}",
            "photos" => "\u{f0976}",
            "drive" => "\u{f09ee}",
            "findmy" => "\u{f034e}",
            _ => CLOUD,
        };
    }
    match card.app.as_str() {
        "files" => "\u{f09ee}",
        "cloudmail" => "\u{f01f0}",
        "wacli" | "tgcli" | "sigcli" | "gmsgcli" | "imsgcli" => "\u{f0365}",
        "lastbook" => "\u{f14f7}",
        _ => "\u{f0349}",
    }
}

#[derive(PartialEq, Eq)]
struct TranscriptStamp {
    machine: Option<String>,
    total: u64,
    read_through: Option<String>,
    last_entry_id: Option<String>,
    active: Vec<Running>,
    unread: Vec<UnreadLane>,
    open: Vec<OpenLane>,
}

/// A lane running now, as the conversation lists it: what it is doing, its live question (if any), and queued prompts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Running {
    lane: String,
    asked: String,
    doing: Option<String>,
    said: String,
    question_said: Option<String>,
    parts: Vec<Value>,
    drafts: Vec<DraftCard>,
    question: Option<OwnerQuestion>,
    queued: Vec<String>,
    steering: Vec<String>,
}

impl Running {
    fn question_id(&self) -> Option<&str> {
        self.question.as_ref().map(|q| q.id.as_str())
    }
}

/// One lane with unread activity (`GET /api/conversation`'s `unreadLanes`, newest completion first).
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnreadLane {
    lane: String,
    title: String,
    updated_at: String,
    failed: bool,
}

/// One open conversation thread (`GET /api/conversation`'s `openLanes`, urgent/unread first then newest).
#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenLane {
    lane: String,
    title: String,
    preview: String,
    updated_at: String,
    unread: bool,
    failed: bool,
    age_secs: u64,
}

/// One candidate choice returned in an ambiguous-routing `choose_lane` SSE frame.
#[derive(Clone, Debug, PartialEq)]
struct DisambigOption {
    lane: String,
    title: String,
    preview: String,
    running: bool,
    unread: bool,
    failed: bool,
    age_secs: u64,
}

/// State held while the inline `"Which conversation?"` disambiguation picker is open.
#[derive(Clone, Debug)]
struct PendingDisambiguation {
    prompt: String,
    audit_id: String,
    options: Vec<DisambigOption>,
    restore_lane: Option<String>,
}

fn format_age_secs(secs: u64) -> String {
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else if secs < 7 * 86_400 {
        format!("{}d", secs / 86_400)
    } else {
        format!("{}w", secs / (7 * 86_400))
    }
}

fn open_lanes_of(conversation: Option<&Value>) -> Vec<OpenLane> {
    conversation
        .and_then(|c| c["openLanes"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let lane = entry["lane"].as_str().filter(|s| !s.is_empty())?.to_string();
            Some(OpenLane {
                lane,
                title: entry["title"].as_str().unwrap_or_default().to_string(),
                preview: entry["preview"].as_str().unwrap_or_default().to_string(),
                updated_at: entry["updatedAt"].as_str().unwrap_or_default().to_string(),
                unread: entry["unread"] == true,
                failed: entry["failed"] == true,
                age_secs: entry["ageSecs"].as_u64().unwrap_or(0),
            })
        })
        .collect()
}

fn disambig_options_of(event: &Value) -> Vec<DisambigOption> {
    event["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let lane = entry["lane"].as_str().filter(|s| !s.is_empty())?.to_string();
            let title = entry["title"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(if lane == "new" { "New conversation" } else { lane.as_str() })
                .to_string();
            Some(DisambigOption {
                lane,
                title,
                preview: entry["preview"].as_str().unwrap_or_default().trim().to_string(),
                running: entry["running"] == true,
                unread: entry["unread"] == true,
                failed: entry["failed"] == true,
                age_secs: entry["ageSecs"].as_u64().unwrap_or(0),
            })
        })
        .collect()
}

fn disambig_subtitle(opt: &DisambigOption) -> Option<String> {
    if opt.lane == "new" {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if opt.running {
        parts.push("Working".to_string());
    } else if opt.failed {
        parts.push("Failed".to_string());
    } else if opt.unread {
        parts.push("Unread".to_string());
    }
    if !opt.running && opt.age_secs > 0 {
        parts.push(format_age_secs(opt.age_secs));
    }
    if !opt.preview.is_empty() {
        parts.push(opt.preview.clone());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn string_array(value: &Value, key: &str) -> Vec<String> {
    value[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// Compact lane switcher pill shown when 2+ parallel lanes have unread replies, questions, or live work.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LaneTab {
    lane: String,
    label: String,
    urgent: bool,
    working: bool,
    active: bool,
}

fn truncate_tab_label(raw: &str) -> String {
    let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = trimmed.chars();
    let short: String = chars.by_ref().take(24).collect();
    if chars.next().is_some() { format!("{}…", short.trim_end()) } else { short }
}

fn unread_lanes_of(conversation: Option<&Value>) -> Vec<UnreadLane> {
    conversation
        .and_then(|c| c["unreadLanes"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let lane = entry["lane"].as_str().filter(|s| !s.is_empty())?.to_string();
            Some(UnreadLane {
                lane,
                title: entry["title"].as_str().unwrap_or_default().to_string(),
                updated_at: entry["updatedAt"].as_str().unwrap_or_default().to_string(),
                failed: entry["failed"] == true,
            })
        })
        .collect()
}

/// Ordered list of all active, unread, open, or session-tracked thread lane ids (for tab pills and Ctrl+Tab rotation).
fn rotatable_lanes(
    session_lanes: &[String],
    active_lanes: &[Running],
    unread_lanes: &[UnreadLane],
    open_lanes: &[OpenLane],
    current_lane: Option<&str>,
    live_lane: Option<&str>,
) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        if !id.is_empty() && !order.iter().any(|existing| existing == id) {
            order.push(id.to_string());
        }
    };
    for running in active_lanes.iter().filter(|r| r.question.is_some()) {
        push(&running.lane);
    }
    for unread in unread_lanes {
        push(&unread.lane);
    }
    if let Some(live) = live_lane {
        push(live);
    }
    for running in active_lanes {
        push(&running.lane);
    }
    for open in open_lanes {
        push(&open.lane);
    }
    for id in session_lanes {
        push(id);
    }
    if let Some(current) = current_lane {
        push(current);
    }
    order
}

/// Build the parallel-lane tab pills when 2+ threads are active, unread, open, asking, or kept open in this session.
fn attention_tabs(
    session_lanes: &[String],
    active_lanes: &[Running],
    unread_lanes: &[UnreadLane],
    open_lanes: &[OpenLane],
    exchanges: &[Exchange],
    current_lane: Option<&str>,
    live_lane: Option<&str>,
) -> Vec<LaneTab> {
    let order = rotatable_lanes(session_lanes, active_lanes, unread_lanes, open_lanes, current_lane, live_lane);
    if order.len() < 2 {
        return Vec::new();
    }
    order
        .into_iter()
        .map(|lane| {
            let running = active_lanes.iter().find(|r| r.lane == lane);
            let unread = unread_lanes.iter().find(|u| u.lane == lane);
            let open = open_lanes.iter().find(|o| o.lane == lane);
            let is_live = live_lane == Some(lane.as_str());
            let is_running = is_live || running.is_some();
            let asking = running.is_some_and(|r| r.question.is_some());
            let settled_unread = !is_running && (unread.is_some() || open.is_some_and(|o| o.unread));
            let failed = !is_running && (unread.is_some_and(|u| u.failed) || open.is_some_and(|o| o.failed));
            let title = running
                .and_then(|r| (!r.asked.is_empty()).then_some(r.asked.as_str()))
                .or_else(|| open.and_then(|o| (!o.title.is_empty()).then_some(o.title.as_str())))
                .or_else(|| unread.and_then(|u| (!u.title.is_empty()).then_some(u.title.as_str())))
                .or_else(|| exchanges.iter().rev().find(|ex| ex.lane == lane && !ex.asked.is_empty()).map(|ex| ex.asked.as_str()))
                .unwrap_or(lane.as_str());
            LaneTab {
                label: truncate_tab_label(title),
                urgent: asking || settled_unread || failed,
                working: is_running && !asking,
                active: current_lane == Some(lane.as_str()),
                lane,
            }
        })
        .collect()
}

/// Active mid-turn `ask_question` elicitation state (supports single-select, multi-select, and multi-question).
struct LiveQuestion {
    question: OwnerQuestion,
    step: usize,
    answers: serde_json::Map<String, Value>,
    checked: HashSet<usize>,
}

pub struct Bar {
    window: gtk::ApplicationWindow,
    layout: fixed_width::FixedWidthLayout,
    panel: gtk::Box,
    /// Compact pill switcher at the top of the panel when 2+ parallel lanes have unread replies, questions, or live work.
    lane_tabs: gtk::FlowBox,
    lane_tabs_shown: RefCell<Vec<LaneTab>>,
    asked_scroll: gtk::ScrolledWindow,
    asked: gtk::Label,
    scroll: gtk::ScrolledWindow,
    said: gtk::Box,
    /// Rendered timeline segments (collapsible work rows and Markdown prose blocks) currently in `said`.
    rendered_segments: RefCell<Vec<RenderedSegment>>,
    /// Compact live checklist rendered from `update_steps` while a turn runs.
    steps_box: gtk::Box,
    steps_shown: RefCell<Vec<StepItem>>,
    status: gtk::Label,
    /// What the owner sent that waits behind the running exchange on screen: a row each, with Steer.
    queue: gtk::Box,
    queue_shown: RefCell<(String, Vec<String>, Vec<String>)>,
    /// The cards under the answer: what the ghost looked at for it.
    sources_scroll: gtk::ScrolledWindow,
    shown_cards: RefCell<(Vec<Card>, Vec<Card>, bool)>,
    sources: gtk::Box,
    /// Active question header (`1 / N` badge + question text) above the option chips.
    question_header: gtk::Box,
    question_step: gtk::Label,
    question_label: gtk::Label,
    /// Embedded draft card shown during `ask_question` with switcher tabs (when 2+ drafts), Open-in-app, and inline Edit controls.
    draft_box: gtk::Box,
    draft_tabs: gtk::FlowBox,
    draft_title: gtk::Label,
    draft_edit_btn: gtk::Button,
    draft_open_btn: gtk::Button,
    draft_view_scroll: gtk::ScrolledWindow,
    draft_view_label: gtk::Label,
    draft_edit_box: gtk::Box,
    draft_editor: gtk::TextView,
    active_drafts: RefCell<Vec<DraftCard>>,
    selected_draft: Cell<usize>,
    draft_editing: Cell<bool>,
    options_scroll: gtk::ScrolledWindow,
    options: gtk::Box,
    /// Quiet bottom row of the answer panel: turn counter on the left, copy button on the right.
    panel_footer: gtk::CenterBox,
    turn_counter: gtk::Label,
    copy_button: gtk::Button,
    copied_gen: Cell<u64>,
    copy_copied: Cell<bool>,
    scroll_pending: Cell<bool>,
    /// Key of the transcript last parsed into `exchanges`: `(total, readThrough, lastEntryId)`.
    last_transcript: RefCell<Option<TranscriptStamp>>,
    prompt: gtk::Box,
    attachments_bar: gtk::FlowBox,
    attachments: RefCell<Vec<PendingAttachment>>,
    next_attachment_id: Cell<u64>,
    prompt_meta: gtk::CenterBox,
    entry: gtk::Entry,
    /// Active-window capture button (`Alt+S`) in the prompt footer when `grim` + Hyprland are present.
    capture_button: Option<gtk::Button>,
    /// Ambient Hyprland window metadata captured on summon (window titles + geometry only; zero pixels).
    screen_snapshot: RefCell<Option<screen::ScreenSnapshot>>,
    /// The dictation button in the prompt footer, when dictation is installed (its tooltip holds the Hyprland key).
    microphone: Option<gtk::Button>,
    /// The one contextual key cue in the prompt footer, when something non-obvious applies.
    hints: gtk::Label,
    /// The rows under what is on screen, and the one the arrow keys are on, which Enter gives: the answers the
    /// ghost's open question offers, or the machines whose ghost this one can use.
    offered: RefCell<Vec<String>>,
    choice: Cell<usize>,
    /// Active live `ask_question` elicitation waiting on the owner's reply.
    active_question: RefCell<Option<LiveQuestion>>,
    /// Inline `"Which conversation?"` disambiguation state when routing was ambiguous.
    pending_disambig: RefCell<Option<PendingDisambiguation>>,
    /// What each row does while the rows are ways in (`RowAction`); empty while they are a question's answers.
    actions: RefCell<Vec<RowAction>>,
    /// The machine the configured ghost lives on (`None` for this machine), cached off the GTK main thread.
    machine: RefCell<Option<String>>,
    /// The conversation so far, as the log has it.
    exchanges: RefCell<Vec<Exchange>>,
    /// Fallback per-lane exchanges fetched via `GET /api/conversation/transcript?lane=<id>` for older open threads.
    lane_exchanges: RefCell<HashMap<String, Vec<Exchange>>>,
    /// Per-lane unread state, running lanes, and all open threads from the latest `GET /api/conversation`.
    unread_lanes: RefCell<Vec<UnreadLane>>,
    active_lanes: RefCell<Vec<Running>>,
    open_lanes: RefCell<Vec<OpenLane>>,
    /// Lanes seen with attention while this bar session stays open, so tabs remain clickable after marking one read.
    session_lanes: RefCell<Vec<String>>,
    /// Lane currently displayed on screen (when auto-shown or selected via tab / `--lane`).
    shown_lane: RefCell<Option<String>>,
    /// Thread explicitly selected by the owner (via hover menu `--lane`, lane tab, Ctrl+Tab / Alt+Up/Down,
    /// Up/Down history stepping, or disambiguation pick). Persists across turns until explicitly cleared.
    selected_lane: RefCell<Option<String>>,
    /// Lane whose live stream just ended in this bar so `settle()` marks only that lane read.
    last_live_lane: RefCell<Option<String>>,
    /// Lane explicitly requested via `--lane` / `open-lane` action.
    pending_lane: RefCell<Option<String>>,
    /// Skip auto-expanding unread output once after `--prefill` or `--new` (`Ctrl+N`).
    suppress_auto_show: Cell<bool>,
    /// Index of the exchange on screen within the current lane's exchanges; none at the conversation's end.
    at: Cell<Option<usize>>,
    /// Live chronological work steps and prose segments for the turn streaming on screen.
    live_segments: RefCell<Vec<AnswerSegment>>,
    /// First `live_segments` index shown while streaming (advances after an answered `ask_question` so earlier decisions stay out of view).
    live_question_from: Cell<usize>,
    /// Authoritative context prose from the active SSE `question` event (`questionSaid`), when present.
    live_question_said: RefCell<Option<String>>,
    /// Said since the answer was last drawn.
    dirty: Cell<bool>,
    /// The turn this bar is reading, and what ends the reading.
    live: RefCell<Option<Abort>>,
    /// The lane id of the foreground stream (`self.live`).
    live_lane: RefCell<Option<String>>,
    /// Generation counter for foreground streams so a superseded reader never tears down a newer lane.
    live_gen: Cell<u64>,
    /// Number of active lanes reported by the daemon (`start` or `settle`).
    running_count: Cell<usize>,
    /// Persistent `GET /api/events` SSE subscriber active while the bar is visible (zero polling timers).
    events: RefCell<Option<api::EventsSubscription>>,
    /// Cached newest transcript window so SSE events and re-summons fetch only deltas from `loaded_end`.
    transcript_cache: RefCell<Option<api::TranscriptCache>>,
    /// Coalesces bursts of SSE invalidations while a `settle()` is already in flight.
    settle_in_flight: Cell<usize>,
    settle_again: Cell<bool>,
    /// Whether the window is currently hidden (drives the arrival fade even when omui's activate handler runs first).
    hidden: Cell<bool>,
    /// The answer on screen ended while the owner could see it: putting the bar away puts it away for good.
    seen: Cell<bool>,
    /// Counts each time the bar is shown or sent away, so a fade that was overtaken leaves the bar alone.
    shown: Cell<u64>,
    /// Counts each `settle()` request so an older response cannot overwrite a newer state.
    settle_gen: Cell<u64>,
    /// In-flight guards against rapid double-click / double-Enter on async actions.
    busy_use: Cell<bool>,
    busy_follow_up: Cell<bool>,
    busy_answer: Cell<bool>,
    busy_upload: Cell<bool>,
    /// The ghost at the prompt's head, which takes the colour of what it is doing.
    ghost: gtk::Label,
    /// The model that answers, in the prompt footer, wrapped in a flat button that opens the inline switcher.
    model: gtk::Label,
    model_button: gtk::Button,
    /// Latest `GET /api/ghost` payload powering the inline provider/account/API switcher.
    ghost_info: RefCell<Value>,
    /// Inline collapsible switcher card above the prompt for providers, accounts, API keys, and models.
    switcher: gtk::Box,
    switcher_auto_btn: gtk::Button,
    switcher_models_btn: gtk::Button,
    switcher_add_api_btn: gtk::Button,
    switcher_note: gtk::Label,
    switcher_list: gtk::Box,
    switcher_models_box: gtk::Box,
    switcher_models_filter: gtk::Entry,
    switcher_models_list: gtk::Box,
    switcher_models_cache: RefCell<Vec<Value>>,
    switcher_api_box: gtk::Box,
    switcher_api_provider: gtk::DropDown,
    switcher_api_custom_row: gtk::Box,
    switcher_api_url: gtk::Entry,
    switcher_api_proto: gtk::DropDown,
    switcher_api_label: gtk::Entry,
    switcher_api_model: gtk::Entry,
    switcher_api_key: gtk::Entry,
    switcher_busy: Cell<bool>,
    /// What the bar shrinks to when put away mid-turn: the ghost, in the colour of what it is doing, the
    /// words for that, and a button that sends it off the screen.
    capsule: gtk::Box,
    capsule_ghost: gtk::Label,
    doing: gtk::Label,
    /// The bar is its capsule: it has no keyboard, and only the capsule takes the pointer.
    away: Cell<bool>,
    /// The exchange on screen ended in a failure.
    failed: Cell<bool>,
    /// What the answer on screen is, as Markdown: what Copy and Ctrl+Shift+C copy.
    copyable: RefCell<String>,
    /// Last time the owner typed or edited in the prompt, for the click-off palm-tap grace window.
    last_typed: Cell<Option<Instant>>,
}

/// How long a capsule that says the ghost stopped stays on the screen.
const DONE_FOR: Duration = Duration::from_secs(4);
/// How long the Copy button shows a check mark after copying an answer.
const COPIED_FOR: Duration = Duration::from_millis(1500);
/// How long after typing in the prompt a click off the bar is ignored so a stray palm tap does not dismiss a draft.
const CLICK_OFF_GRACE: Duration = Duration::from_millis(500);

fn is_typing_key(key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
    if modifiers
        .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK)
    {
        return false;
    }
    matches!(key, gdk::Key::BackSpace | gdk::Key::Delete | gdk::Key::Left | gdk::Key::Right | gdk::Key::Home | gdk::Key::End)
        || key.to_unicode().is_some_and(|ch| !ch.is_control())
}

fn within_typing_grace(last_typed: Option<Instant>, now: Instant) -> bool {
    last_typed.is_some_and(|at| now.saturating_duration_since(at) < CLICK_OFF_GRACE)
}

/// The one contextual key cue in the prompt footer: only what is non-obvious and applies right now.
#[allow(clippy::too_many_arguments)]
fn prompt_hint(
    live: bool,
    viewing_running: bool,
    options_visible: bool,
    multi_select: bool,
    disambig: bool,
    turns: usize,
    at: Option<usize>,
    running_count: usize,
    open_count: usize,
) -> String {
    if disambig {
        "Enter pick · N new · Esc cancel".to_string()
    } else if multi_select {
        "Space toggle · Enter confirm".to_string()
    } else if options_visible {
        String::new()
    } else if live || viewing_running {
        if running_count > 1 {
            let others = running_count - 1;
            let word = if others == 1 { "other" } else { "others" };
            format!("{others} {word} running · Ctrl+C stop")
        } else {
            "Ctrl+C stop".to_string()
        }
    } else if running_count > 0 {
        format!("{running_count} running in background")
    } else if at.is_none() && turns > 0 {
        if open_count >= 2 { "↑ earlier · Ctrl+Tab threads".to_string() } else { "↑ earlier".to_string() }
    } else if at.is_some() && open_count >= 2 {
        "Ctrl+Tab threads".to_string()
    } else {
        String::new()
    }
}

/// The turn counter shown in the answer panel footer while stepping through earlier turns (`1 / 3`).
fn turn_counter(at: Option<usize>, turns: usize) -> String {
    match at {
        Some(at) if turns > 0 => format!("{} / {turns}", at + 1),
        _ => String::new(),
    }
}

/// Tooltip for the dictation button: names the Hyprland shortcut when known, plain `"Dictate"` otherwise.
fn dictate_tooltip(keys: Option<&[String]>) -> String {
    match keys.filter(|keys| !keys.is_empty()) {
        Some(keys) => format!("Dictate ({})", keys.join("+")),
        None => "Dictate".to_string(),
    }
}

/// How long the bar takes to come onto the screen.
const ARRIVE: Duration = Duration::from_millis(140);

/// Active lanes from `GET /api/conversation`'s `activeLanes`: what each is doing, and the prompts queued on it.
fn active_lanes_of(conversation: Option<&Value>) -> Vec<Running> {
    conversation
        .and_then(|c| c["activeLanes"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let lane = entry["lane"].as_str().filter(|s| !s.is_empty())?.to_string();
            let asked = entry["asked"].as_str().unwrap_or_default().to_string();
            let doing = entry["doing"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let question_said = entry.get("questionSaid").and_then(Value::as_str).map(str::to_string);
            let said = question_said.as_deref().filter(|s| !s.is_empty()).or_else(|| entry["said"].as_str()).unwrap_or_default().to_string();
            let parts = entry["parts"].as_array().cloned().unwrap_or_default();
            let drafts = DraftCard::list_from_json(entry);
            let question = OwnerQuestion::from_json(&entry["question"]);
            Some(Running {
                lane,
                asked,
                doing,
                said,
                question_said,
                parts,
                drafts,
                question,
                queued: string_array(entry, "followUp"),
                steering: string_array(entry, "steering"),
            })
        })
        .collect()
}

/// The transcript (`GET /api/conversation/transcript`) as exchanges in the order queries were sent:
/// finished replies paired to their lane's prompt, plus still-running lanes showing what the ghost is doing.
fn exchanges_of(transcript: &Value, active_lanes: &[Running]) -> Vec<Exchange> {
    let mut exchanges: Vec<Exchange> = Vec::new();
    for message in transcript["messages"].as_array().into_iter().flatten() {
        let lane = message["lane"].as_str().filter(|s| !s.is_empty()).unwrap_or("main").to_string();
        let entry_id = message["entryId"].as_str().unwrap_or_default().to_string();
        let parts = message["content"].as_array().into_iter().flatten();
        match message["role"].as_str() {
            Some("user") => {
                let asked = parts.filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join(" ").trim().to_string();
                exchanges.push(Exchange {
                    id: entry_id,
                    lane,
                    asked,
                    said: String::new(),
                    segments: Vec::new(),
                    running: false,
                    doing: None,
                    queued: Vec::new(),
                    steering: Vec::new(),
                    failed: false,
                    sources: Vec::new(),
                    also: Vec::new(),
                    drafts: Vec::new(),
                });
            }
            Some("assistant") => {
                let raw_parts = message["content"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                let mut msg_segments = segments_of_parts(raw_parts);
                let failure = message["errorMessage"].as_str().map(plain);
                if let Some(err) = failure.as_deref() {
                    push_text_segment(&mut msg_segments, err);
                }
                let joined = prose_of(&msg_segments);
                // Match the latest exchange on the same lane (preferring an unanswered one when parallel lanes interleave).
                let target_idx = exchanges
                    .iter()
                    .rposition(|ex| ex.lane == lane && ex.said.is_empty())
                    .or_else(|| exchanges.iter().rposition(|ex| ex.lane == lane));
                if !joined.is_empty() {
                    match target_idx {
                        Some(idx) => {
                            let ex = &mut exchanges[idx];
                            // If a follow-up assistant entry (e.g. proactive post-`end_turn` wakeup) lands after an
                            // already-answered exchange with no work between them, add a quiet divider.
                            if matches!(ex.segments.last(), Some(AnswerSegment::Text(_)))
                                && matches!(msg_segments.first(), Some(AnswerSegment::Text(_)))
                            {
                                push_work_step(
                                    &mut ex.segments,
                                    WorkStep {
                                        id: String::new(),
                                        kind: WorkKind::Notice,
                                        label: "Follow-up update".to_string(),
                                        detail: String::new(),
                                        failed: false,
                                        running: false,
                                    },
                                );
                            }
                            for seg in msg_segments {
                                match seg {
                                    AnswerSegment::Work(steps) => {
                                        for step in steps {
                                            push_work_step(&mut ex.segments, step);
                                        }
                                    }
                                    AnswerSegment::Text(text) => push_text_segment(&mut ex.segments, &text),
                                }
                            }
                            ex.said = prose_of(&ex.segments);
                        }
                        None => exchanges.push(Exchange {
                            id: entry_id,
                            lane: lane.clone(),
                            asked: String::new(),
                            said: joined,
                            segments: msg_segments,
                            running: false,
                            doing: None,
                            queued: Vec::new(),
                            steering: Vec::new(),
                            failed: false,
                            sources: Vec::new(),
                            also: Vec::new(),
                            drafts: Vec::new(),
                        }),
                    }
                }
                let final_idx = target_idx.or_else(|| exchanges.iter().rposition(|ex| ex.lane == lane));
                if let Some(idx) = final_idx {
                    let exchange = &mut exchanges[idx];
                    exchange.failed = failure.is_some();
                    // The last pass's own: what the answer on screen came from.
                    if let Some(sources) = message["content"].as_array().and_then(|parts| parts.iter().rfind(|part| part["type"] == "sources")) {
                        (exchange.sources, exchange.also) = cards_of(sources);
                    }
                }
            }
            _ => {}
        }
    }
    for running in active_lanes {
        let (live_segments, live_said) = segments_for_running(running);
        if let Some(ex) = exchanges.iter_mut().rev().find(|ex| ex.lane == running.lane && ex.said.is_empty()) {
            ex.running = true;
            ex.doing = running.doing.clone();
            ex.queued = running.queued.clone();
            ex.steering = running.steering.clone();
            if !live_segments.is_empty() {
                ex.segments = live_segments;
            }
            if !live_said.is_empty() {
                ex.said = live_said;
            }
            if !running.drafts.is_empty() {
                ex.drafts = running.drafts.clone();
            }
        } else {
            exchanges.push(Exchange {
                id: String::new(),
                lane: running.lane.clone(),
                asked: running.asked.clone(),
                said: live_said,
                segments: live_segments,
                running: true,
                doing: running.doing.clone(),
                queued: running.queued.clone(),
                steering: running.steering.clone(),
                failed: false,
                sources: Vec::new(),
                also: Vec::new(),
                drafts: running.drafts.clone(),
            });
        }
    }
    exchanges.retain(|exchange| !exchange.said.is_empty() || !exchange.segments.is_empty() || exchange.running);
    exchanges
}

/// Re-find a previously viewed exchange after `settle()` refreshes `exchanges` (stable across `PAGE` window shifts).
fn relocate_exchange(exchanges: &[Exchange], id: &str, lane: &str, asked: &str) -> Option<usize> {
    if !id.is_empty()
        && let Some(idx) = exchanges.iter().position(|ex| ex.id == id)
    {
        return Some(idx);
    }
    exchanges.iter().rposition(|ex| ex.lane == lane && ex.asked == asked)
}

/// One row offered under the panel (machine picker rows).
type Offered = (String, Option<String>);

/// What a running exchange says it is doing.
fn running_note(exchange: &Exchange) -> String {
    exchange.doing.as_deref().filter(|s| !s.is_empty()).unwrap_or("Thinking…").to_string()
}

/// A queued message as its row says it: by its first line, and whether it waits or was steered into the turn.
fn queued_label(text: &str, steering: bool) -> String {
    let first = text.lines().next().unwrap_or_default().trim();
    format!("{}: {first}", if steering { "Steering" } else { "Queued" })
}

/// A running call as the bar shows it: shared across all 15 default `agy` tools in `ghostd::turn::call_shown`.
fn call_shown(event: &Value) -> String {
    let name = event["toolName"].as_str().unwrap_or_default();
    let args = event.get("arguments").unwrap_or(&Value::Null);
    ghostd::turn::call_shown(name, args)
}

fn line(class: &str) -> gtk::Label {
    let label = gtk::Label::builder().css_classes([class]).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).xalign(0.0).build();
    label.set_visible(false);
    label
}

fn scrolled(child: &impl IsA<gtk::Widget>, bind_visible: bool) -> gtk::ScrolledWindow {
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .focusable(false)
        .child(child)
        .visible(false)
        .build();
    if bind_visible {
        child.bind_property("visible", &scroller, "visible").sync_create().build();
    }
    scroller
}

/// The size of the screen the bar is on: its surface's monitor once it has one, and the first monitor before.
fn screen(window: &gtk::ApplicationWindow) -> (i32, i32) {
    let display = gdk::Display::default();
    let own = window.surface().and_then(|surface| display.as_ref().and_then(|display| display.monitor_at_surface(&surface)));
    let monitor = own.or_else(|| display.and_then(|display| display.monitors().item(0)).and_downcast::<gdk::Monitor>());
    monitor.map(|monitor| (monitor.geometry().width(), monitor.geometry().height())).unwrap_or((1920, 1080))
}

/// The bar's width: `WIDTH`, or what a narrower screen has room for.
fn width(window: &gtk::ApplicationWindow) -> i32 {
    WIDTH.min((screen(window).0 - 2 * 16).max(200))
}

/// Horizontal lock width and vertical wrap width for `FixedWidthLayout`: holds the bar strictly to `cap`
/// (even inside a full-screen 1920px+ layer-shell window) while never allocating less than `child_min`.
fn clamped_widths(cap: i32, child_min: i32, for_size: i32) -> (i32, i32) {
    let w = cap.max(child_min);
    let avail = if for_size > 0 { for_size.min(w).max(child_min) } else { w };
    (w, avail)
}

/// Layout manager that holds a single child at an exact horizontal width (`WIDTH`, or monitor-clamped) so a
/// centered box inside a full-screen layer-shell overlay never jumps wider as wrapped text, code blocks, or
/// prompt hints grow and shrink.
mod fixed_width {
    use super::clamped_widths;
    use omui::gtk::{self, glib, prelude::*, subclass::prelude::*};
    use std::cell::Cell;

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct FixedWidthLayout {
            pub width: Cell<i32>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for FixedWidthLayout {
            const NAME: &'static str = "GhostBarFixedWidthLayout";
            type Type = super::FixedWidthLayout;
            type ParentType = gtk::LayoutManager;
        }

        impl ObjectImpl for FixedWidthLayout {}

        impl LayoutManagerImpl for FixedWidthLayout {
            fn request_mode(&self, _widget: &gtk::Widget) -> gtk::SizeRequestMode {
                gtk::SizeRequestMode::HeightForWidth
            }

            fn measure(&self, widget: &gtk::Widget, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
                let Some(inner) = widget.first_child() else { return (0, 0, -1, -1) };
                let (min_w, _, _, _) = inner.measure(gtk::Orientation::Horizontal, -1);
                let (w, avail) = clamped_widths(self.width.get(), min_w, for_size);
                match orientation {
                    gtk::Orientation::Horizontal => (w, w, -1, -1),
                    gtk::Orientation::Vertical => inner.measure(gtk::Orientation::Vertical, avail),
                    _ => (0, 0, -1, -1),
                }
            }

            fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, baseline: i32) {
                if let Some(inner) = widget.first_child() {
                    inner.allocate(width, height, baseline, None);
                }
            }
        }
    }

    glib::wrapper! {
        pub struct FixedWidthLayout(ObjectSubclass<imp::FixedWidthLayout>)
            @extends gtk::LayoutManager;
    }

    impl FixedWidthLayout {
        pub fn new(width: i32) -> Self {
            let layout: Self = glib::Object::new();
            layout.set_width(width);
            layout
        }

        pub fn set_width(&self, width: i32) {
            if self.imp().width.replace(width) != width {
                self.layout_changed();
            }
        }
    }
}

fn fixed_width_frame(child: &impl IsA<gtk::Widget>, layout: &fixed_width::FixedWidthLayout) -> gtk::Box {
    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.set_halign(gtk::Align::Center);
    frame.set_valign(gtk::Align::End);
    frame.set_focusable(true);
    frame.set_layout_manager(Some(layout.clone()));
    frame.append(child);
    frame
}

/// Ghost's warm honey-amber accent (`#e0af68`), installed just above `omui`'s theme tokens so every accent border,
/// glow, cursor, selection, link, chip, and ghost glyph renders calm warm gold across both dark and light themes.
const GHOST_ACCENT_CSS: &str = "@define-color om_accent #e0af68;\n@define-color om_accent_fg #16161e;\n";

/// The surface: nothing of a window, above everything else. On a layer shell it is the whole screen, clear but for
/// the bar near its bottom edge, so a click anywhere off the bar reaches it and puts the bar away; and it has the
/// keyboard for as long as it is on screen, whatever else appears there (dictation's indicator does).
fn surface(app: &gtk::Application) -> gtk::ApplicationWindow {
    if let Some(display) = gdk::Display::default() {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(GHOST_ACCENT_CSS);
        gtk::style_context_add_provider_for_display(&display, &provider, omui::APP_PRIORITY + 2);
    }
    let window = gtk::ApplicationWindow::builder().application(app).title("Ghost").decorated(false).default_width(WIDTH).build();
    window.add_css_class("bar-window");
    // Asked of a Wayland display alone: the library logs a critical on any other.
    let wayland = gdk::Display::default().is_some_and(|display| display.type_().name() == "GdkWaylandDisplay");
    if wayland && gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some("ghost"));
        window.set_layer(Layer::Overlay);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }
        window.set_keyboard_mode(KeyboardMode::Exclusive);
    }
    window
}

impl Bar {
    pub fn build(app: &gtk::Application) {
        let window = surface(app);
        let layout = fixed_width::FixedWidthLayout::new(WIDTH);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.add_css_class("bar-root");
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        panel.add_css_class("bar-panel");
        panel.set_visible(false);
        let lane_tabs = gtk::FlowBox::builder()
            .css_classes(["bar-lanes"])
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(false)
            .column_spacing(6)
            .row_spacing(4)
            .max_children_per_line(8)
            .visible(false)
            .build();
        let (asked, status) = (line("bar-asked"), line("bar-status"));
        let asked_scroll = scrolled(&asked, true);
        asked_scroll.set_max_content_height(ASKED_MAX);
        let said = gtk::Box::new(gtk::Orientation::Vertical, 6);
        said.add_css_class("bar-said");
        let scroll = scrolled(&said, false);
        let steps_box = gtk::Box::new(gtk::Orientation::Vertical, 3);
        steps_box.add_css_class("bar-steps");
        steps_box.set_visible(false);
        let question_header = gtk::Box::new(gtk::Orientation::Vertical, 2);
        question_header.add_css_class("bar-question-head");
        question_header.set_visible(false);
        let question_step = line("bar-question-step");
        let question_label = line("bar-question-text");
        question_header.append(&question_step);
        question_header.append(&question_label);

        let draft_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        draft_box.add_css_class("bar-draft");
        draft_box.set_visible(false);
        let draft_tabs = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(false)
            .column_spacing(6)
            .row_spacing(4)
            .max_children_per_line(8)
            .visible(false)
            .build();
        let draft_head = gtk::CenterBox::new();
        let draft_title = gtk::Label::builder()
            .css_classes(["bar-draft-title"])
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .valign(gtk::Align::Center)
            .build();
        let draft_head_btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let draft_edit_btn = gtk::Button::builder().label("Edit").css_classes(["bar-draft-btn"]).focus_on_click(false).build();
        let draft_open_btn = gtk::Button::builder().label("Open").css_classes(["bar-draft-btn"]).focus_on_click(false).build();
        draft_head_btns.append(&draft_edit_btn);
        draft_head_btns.append(&draft_open_btn);
        draft_head.set_start_widget(Some(&draft_title));
        draft_head.set_end_widget(Some(&draft_head_btns));
        let draft_view_label = gtk::Label::builder()
            .css_classes(["bar-draft-body"])
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        let draft_view_scroll = scrolled(&draft_view_label, true);
        draft_view_scroll.set_max_content_height(140);
        let draft_edit_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        draft_edit_box.set_visible(false);
        let draft_editor = gtk::TextView::builder().css_classes(["bar-draft-editor"]).wrap_mode(gtk::WrapMode::WordChar).accepts_tab(false).build();
        let draft_editor_scroll = scrolled(&draft_editor, true);
        draft_editor_scroll.set_min_content_height(78);
        draft_editor_scroll.set_max_content_height(160);
        let draft_edit_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        draft_edit_actions.set_halign(gtk::Align::End);
        let draft_cancel_btn = gtk::Button::builder().label("Cancel").css_classes(["bar-draft-btn"]).focus_on_click(false).build();
        let draft_save_btn = gtk::Button::builder().label("Save draft").css_classes(["bar-draft-btn"]).focus_on_click(false).build();
        let draft_send_btn = gtk::Button::builder()
            .label("Send edited")
            .css_classes(["bar-draft-btn", "primary"])
            .tooltip_text("Ctrl+Enter")
            .focus_on_click(false)
            .build();
        draft_edit_actions.append(&draft_cancel_btn);
        draft_edit_actions.append(&draft_save_btn);
        draft_edit_actions.append(&draft_send_btn);
        draft_edit_box.append(&draft_editor_scroll);
        draft_edit_box.append(&draft_edit_actions);
        draft_box.append(&draft_tabs);
        draft_box.append(&draft_head);
        draft_box.append(&draft_view_scroll);
        draft_box.append(&draft_edit_box);

        let options = gtk::Box::new(gtk::Orientation::Vertical, 4);
        options.add_css_class("bar-options");
        options.set_visible(false);
        let options_scroll = scrolled(&options, true);
        panel.append(&lane_tabs);
        panel.append(&asked_scroll);
        panel.append(&scroll);
        let sources = gtk::Box::new(gtk::Orientation::Vertical, 4);
        sources.add_css_class("bar-sources");
        sources.set_visible(false);
        let sources_scroll = scrolled(&sources, true);
        panel.append(&sources_scroll);
        panel.append(&steps_box);
        panel.append(&status);
        let queue = gtk::Box::new(gtk::Orientation::Vertical, 4);
        queue.add_css_class("bar-queue");
        queue.set_visible(false);
        panel.append(&queue);
        panel.append(&question_header);
        panel.append(&draft_box);
        panel.append(&options_scroll);
        // Quiet panel footer: turn counter on the left while stepping through history, copy button on the right.
        let panel_footer = gtk::CenterBox::builder().css_classes(["bar-panel-footer"]).visible(false).build();
        let turn_counter = gtk::Label::builder()
            .css_classes(["bar-panel-meta"])
            .single_line_mode(true)
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .tooltip_text("↑↓ Previous or next turn")
            .visible(false)
            .build();
        let copy_button = gtk::Button::from_icon_name(omui::icons::name::COPY);
        copy_button.add_css_class("bar-panel-action");
        copy_button.set_focus_on_click(false);
        copy_button.set_valign(gtk::Align::Center);
        copy_button.set_tooltip_text(Some("Copy (Ctrl+Shift+C)"));
        copy_button.update_property(&[Property::Label("Copy")]);
        copy_button.set_visible(false);
        panel_footer.set_start_widget(Some(&turn_counter));
        panel_footer.set_end_widget(Some(&copy_button));
        panel.append(&panel_footer);
        // The prompt: two-row composer card so the text entry always has the full width, over a quiet metadata row.
        let initial_machine = api::machine();
        if let Some(settings) = gtk::Settings::default() {
            // Never auto-select the entire prompt when focus returns (re-summon, turn completion, or prompt click).
            settings.set_gtk_entry_select_on_focus(false);
        }
        let entry = gtk::Entry::builder().placeholder_text(asking(initial_machine.as_deref())).width_chars(12).hexpand(true).build();
        let prompt = gtk::Box::new(gtk::Orientation::Vertical, 8);
        prompt.add_css_class("bar-entry");
        let attachments_bar = gtk::FlowBox::builder()
            .css_classes(["bar-attachments"])
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(false)
            .row_spacing(6)
            .column_spacing(6)
            .max_children_per_line(6)
            .visible(false)
            .build();
        prompt.append(&attachments_bar);
        let input = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        input.add_css_class("bar-input");
        // The ghost at the prompt's head: Omarchy's own glyph for it, as the desktop's widget draws it.
        let ghost = gtk::Label::builder().label(GHOST).css_classes(["bar-ghost"]).build();
        ghost.set_accessible_role(gtk::AccessibleRole::Presentation);
        input.append(&ghost);
        input.append(&entry);
        prompt.append(&input);
        let prompt_meta = gtk::CenterBox::builder().css_classes(["bar-meta"]).visible(false).build();
        let model = gtk::Label::builder()
            .css_classes(["bar-model"])
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .single_line_mode(true)
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let model_button = gtk::Button::builder()
            .child(&model)
            .css_classes(["bar-model-btn"])
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Switch provider, account, or API key (Alt+M)")
            .visible(false)
            .build();
        let meta_end = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        meta_end.set_valign(gtk::Align::Center);
        let hints = gtk::Label::builder()
            .css_classes(["bar-hints"])
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        meta_end.append(&hints);
        let capture_button = if screen::grim_installed() && std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            let btn = gtk::Button::from_icon_name(omui::icons::name::CAMERA);
            btn.add_css_class("bar-capture");
            btn.set_focus_on_click(false);
            btn.set_valign(gtk::Align::Center);
            btn.set_tooltip_text(Some("Attach active window (Alt+S)"));
            btn.update_property(&[Property::Label("Attach active window")]);
            meta_end.append(&btn);
            Some(btn)
        } else {
            None
        };
        let microphone = if dictation::installed() {
            let microphone = gtk::Button::from_icon_name(omui::icons::name::MICROPHONE);
            microphone.add_css_class("bar-microphone");
            microphone.set_focus_on_click(false);
            microphone.set_valign(gtk::Align::Center);
            microphone.set_tooltip_text(Some("Dictate"));
            microphone.update_property(&[Property::Label("Dictate")]);
            microphone.connect_clicked(|_| dictation::toggle());
            meta_end.append(&microphone);
            Some(microphone)
        } else {
            None
        };
        prompt_meta.set_start_widget(Some(&model_button));
        prompt_meta.set_end_widget(Some(&meta_end));
        prompt.append(&prompt_meta);
        entry.bind_property("visible", &prompt, "visible").sync_create().build();

        // Inline collapsible provider / account / API-key switcher card (avoids layer-shell popover edge clipping).
        let switcher = gtk::Box::new(gtk::Orientation::Vertical, 8);
        switcher.add_css_class("bar-switcher");
        switcher.set_visible(false);
        let switcher_head = gtk::CenterBox::new();
        let switcher_head_left = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let switcher_auto_btn = gtk::Button::builder()
            .label("Auto")
            .css_classes(["bar-switcher-pill"])
            .tooltip_text("Follow automatic failover across local and subscription accounts")
            .focus_on_click(false)
            .build();
        let switcher_models_btn = gtk::Button::builder().label("Models").css_classes(["bar-switcher-pill"]).focus_on_click(false).build();
        switcher_head_left.append(&switcher_auto_btn);
        switcher_head_left.append(&switcher_models_btn);
        let switcher_head_right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let switcher_add_api_btn = gtk::Button::builder().label("+ API key").css_classes(["bar-switcher-pill"]).focus_on_click(false).build();
        let switcher_close_btn = gtk::Button::builder().label("\u{d7}").css_classes(["bar-dismiss"]).focus_on_click(false).build();
        switcher_close_btn.update_property(&[Property::Label("Close model switcher")]);
        switcher_head_right.append(&switcher_add_api_btn);
        switcher_head_right.append(&switcher_close_btn);
        switcher_head.set_start_widget(Some(&switcher_head_left));
        switcher_head.set_end_widget(Some(&switcher_head_right));
        let switcher_note = line("bar-switcher-note");
        let switcher_list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let switcher_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(240)
            .focusable(false)
            .child(&switcher_list)
            .build();

        let switcher_models_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        switcher_models_box.add_css_class("bar-switcher-sub");
        switcher_models_box.set_visible(false);
        let switcher_models_filter = gtk::Entry::builder().placeholder_text("Filter models").css_classes(["bar-switcher-input"]).build();
        let switcher_models_list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let switcher_models_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(180)
            .focusable(false)
            .child(&switcher_models_list)
            .build();
        switcher_models_box.append(&switcher_models_filter);
        switcher_models_box.append(&switcher_models_scroll);

        let switcher_api_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        switcher_api_box.add_css_class("bar-switcher-sub");
        switcher_api_box.set_visible(false);
        let switcher_api_provider = gtk::DropDown::from_strings(&API_PROVIDER_LABELS);
        switcher_api_provider.add_css_class("bar-switcher-select");
        let switcher_api_custom_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        switcher_api_custom_row.set_visible(false);
        let switcher_api_url =
            gtk::Entry::builder().placeholder_text("Base URL (https://...)").css_classes(["bar-switcher-input"]).hexpand(true).build();
        let switcher_api_proto = gtk::DropDown::from_strings(&["OpenAI", "Anthropic"]);
        switcher_api_proto.add_css_class("bar-switcher-select");
        switcher_api_custom_row.append(&switcher_api_url);
        switcher_api_custom_row.append(&switcher_api_proto);
        let switcher_api_meta_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let switcher_api_label = gtk::Entry::builder().placeholder_text("Label (optional)").css_classes(["bar-switcher-input"]).hexpand(true).build();
        let switcher_api_model =
            gtk::Entry::builder().placeholder_text("Default model (optional)").css_classes(["bar-switcher-input"]).hexpand(true).build();
        switcher_api_meta_row.append(&switcher_api_label);
        switcher_api_meta_row.append(&switcher_api_model);
        let switcher_api_key = gtk::Entry::builder()
            .placeholder_text("API key")
            .visibility(false)
            .input_purpose(gtk::InputPurpose::Password)
            .css_classes(["bar-switcher-input"])
            .build();
        let switcher_api_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        switcher_api_actions.set_halign(gtk::Align::End);
        let switcher_api_cancel = gtk::Button::builder().label("Cancel").css_classes(["bar-draft-btn"]).focus_on_click(false).build();
        let switcher_api_save = gtk::Button::builder().label("Save key").css_classes(["bar-draft-btn", "primary"]).focus_on_click(false).build();
        switcher_api_actions.append(&switcher_api_cancel);
        switcher_api_actions.append(&switcher_api_save);
        switcher_api_box.append(&switcher_api_provider);
        switcher_api_box.append(&switcher_api_custom_row);
        switcher_api_box.append(&switcher_api_meta_row);
        switcher_api_box.append(&switcher_api_key);
        switcher_api_box.append(&switcher_api_actions);

        switcher.append(&switcher_head);
        switcher.append(&switcher_note);
        switcher.append(&switcher_scroll);
        switcher.append(&switcher_models_box);
        switcher.append(&switcher_api_box);

        root.append(&panel);
        root.append(&switcher);
        root.append(&prompt);
        let capsule = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        capsule.add_css_class("bar-capsule");
        capsule.set_halign(gtk::Align::Center);
        capsule.set_visible(false);
        let capsule_ghost = gtk::Label::builder().label(GHOST).css_classes(["bar-ghost"]).build();
        capsule_ghost.set_accessible_role(gtk::AccessibleRole::Presentation);
        let doing = gtk::Label::builder().css_classes(["bar-doing"]).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(48).build();
        let dismiss = gtk::Button::builder().label("\u{d7}").css_classes(["bar-dismiss"]).focus_on_click(false).build();
        dismiss.update_property(&[Property::Label("Dismiss")]);
        capsule.append(&capsule_ghost);
        capsule.append(&doing);
        capsule.append(&dismiss);
        root.append(&capsule);
        let frame = fixed_width_frame(&root, &layout);
        window.set_child(Some(&frame));

        let bar = Rc::new(Self {
            window,
            layout,
            panel,
            lane_tabs,
            lane_tabs_shown: RefCell::new(Vec::new()),
            asked_scroll,
            asked,
            scroll,
            said,
            rendered_segments: RefCell::new(Vec::new()),
            steps_box,
            steps_shown: RefCell::new(Vec::new()),
            status,
            queue,
            queue_shown: RefCell::default(),
            sources_scroll,
            shown_cards: RefCell::new((Vec::new(), Vec::new(), true)),
            sources,
            question_header,
            question_step,
            question_label,
            draft_box,
            draft_tabs,
            draft_title,
            draft_edit_btn,
            draft_open_btn,
            draft_view_scroll,
            draft_view_label,
            draft_edit_box,
            draft_editor,
            active_drafts: RefCell::new(Vec::new()),
            selected_draft: Cell::new(0),
            draft_editing: Cell::new(false),
            options_scroll,
            options,
            panel_footer,
            turn_counter,
            copy_button,
            copied_gen: Cell::new(0),
            copy_copied: Cell::new(false),
            scroll_pending: Cell::new(false),
            last_transcript: RefCell::new(None),
            prompt,
            attachments_bar,
            attachments: RefCell::new(Vec::new()),
            next_attachment_id: Cell::new(0),
            prompt_meta,
            entry,
            capture_button,
            screen_snapshot: RefCell::new(None),
            microphone,
            hints,
            offered: RefCell::new(Vec::new()),
            choice: Cell::new(0),
            active_question: RefCell::new(None),
            pending_disambig: RefCell::new(None),
            actions: RefCell::new(Vec::new()),
            machine: RefCell::new(initial_machine),
            exchanges: RefCell::new(Vec::new()),
            lane_exchanges: RefCell::new(HashMap::new()),
            unread_lanes: RefCell::new(Vec::new()),
            active_lanes: RefCell::new(Vec::new()),
            open_lanes: RefCell::new(Vec::new()),
            session_lanes: RefCell::new(Vec::new()),
            shown_lane: RefCell::new(None),
            selected_lane: RefCell::new(None),
            last_live_lane: RefCell::new(None),
            pending_lane: RefCell::new(None),
            suppress_auto_show: Cell::new(false),
            at: Cell::new(None),
            live_segments: RefCell::new(Vec::new()),
            live_question_from: Cell::new(0),
            live_question_said: RefCell::new(None),
            dirty: Cell::new(false),
            live: RefCell::new(None),
            live_lane: RefCell::new(None),
            live_gen: Cell::new(0),
            running_count: Cell::new(0),
            events: RefCell::new(None),
            transcript_cache: RefCell::new(None),
            settle_in_flight: Cell::new(0),
            settle_again: Cell::new(false),
            hidden: Cell::new(true),
            seen: Cell::new(false),
            shown: Cell::new(0),
            settle_gen: Cell::new(0),
            busy_use: Cell::new(false),
            busy_follow_up: Cell::new(false),
            busy_answer: Cell::new(false),
            busy_upload: Cell::new(false),
            ghost,
            model,
            model_button,
            ghost_info: RefCell::new(Value::Null),
            switcher,
            switcher_auto_btn,
            switcher_models_btn,
            switcher_add_api_btn,
            switcher_note,
            switcher_list,
            switcher_models_box,
            switcher_models_filter,
            switcher_models_list,
            switcher_models_cache: RefCell::new(Vec::new()),
            switcher_api_box,
            switcher_api_provider,
            switcher_api_custom_row,
            switcher_api_url,
            switcher_api_proto,
            switcher_api_label,
            switcher_api_model,
            switcher_api_key,
            switcher_busy: Cell::new(false),
            capsule,
            capsule_ghost,
            doing,
            away: Cell::new(false),
            failed: Cell::new(false),
            copyable: RefCell::new(String::new()),
            last_typed: Cell::new(None),
        });

        let this = bar.clone();
        bar.copy_button.connect_clicked(move |_| this.copy());
        let this = bar.clone();
        bar.model_button.connect_clicked(move |_| this.toggle_switcher());
        let this = bar.clone();
        bar.switcher_auto_btn.connect_clicked(move |_| this.choose_model_target("default"));
        let this = bar.clone();
        bar.switcher_models_btn.connect_clicked(move |_| this.toggle_switcher_models());
        let this = bar.clone();
        bar.switcher_add_api_btn.connect_clicked(move |_| this.toggle_switcher_api_form());
        let this = bar.clone();
        switcher_close_btn.connect_clicked(move |_| this.close_switcher());
        let this = bar.clone();
        bar.switcher_models_filter.connect_changed(move |_| this.render_switcher_models());
        let this = bar.clone();
        bar.switcher_api_provider.connect_selected_notify(move |dd| {
            let idx = dd.selected() as usize;
            let custom = API_PROVIDER_IDS.get(idx).copied() == Some("custom");
            this.switcher_api_custom_row.set_visible(custom);
        });
        let this = bar.clone();
        switcher_api_cancel.connect_clicked(move |_| this.hide_switcher_api_form());
        let this = bar.clone();
        switcher_api_save.connect_clicked(move |_| this.save_switcher_api_key());
        let this = bar.clone();
        bar.switcher_api_key.connect_activate(move |_| this.save_switcher_api_key());
        let this = bar.clone();
        bar.draft_open_btn.connect_clicked(move |_| this.open_active_draft());
        let this = bar.clone();
        bar.draft_edit_btn.connect_clicked(move |_| this.set_draft_editing(true));
        let this = bar.clone();
        draft_cancel_btn.connect_clicked(move |_| this.set_draft_editing(false));
        let this = bar.clone();
        draft_save_btn.connect_clicked(move |_| this.submit_edited_draft(false));
        let this = bar.clone();
        draft_send_btn.connect_clicked(move |_| this.submit_edited_draft(true));
        if let Some(btn) = &bar.capture_button {
            let this = bar.clone();
            btn.connect_clicked(move |_| this.capture_screen_attachment());
        }
        // Drag-and-drop image files onto the prompt card (matching agy's media drop UX).
        let drop_target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let this = bar.clone();
        drop_target.connect_drop(move |_, value, _, _| {
            if let Ok(list) = value.get::<gdk::FileList>() {
                return this.attach_gio_files(&list.files());
            }
            false
        });
        bar.prompt.add_controller(drop_target);

        // Clicking the prompt card moves off any highlighted option chip so typing (including digits) enters the prompt.
        let focus_prompt = gtk::GestureClick::new();
        let this = bar.clone();
        focus_prompt.connect_pressed(move |_, _, _, _| {
            if this.choosing() {
                this.choose(isize::MAX);
            }
            this.entry.grab_focus_without_selecting();
        });
        bar.prompt.add_controller(focus_prompt);

        let this = bar.clone();
        bar.entry.connect_activate(move |_| this.ask());
        // What is typed is the answer: the arrows leave the ghost's own, for the prompt under them.
        let this = bar.clone();
        bar.entry.connect_changed(move |entry| {
            if !entry.text().is_empty() && this.options.get_visible() && this.choice.get() < this.offered.borrow().len() {
                this.choose(isize::MAX);
            }
        });
        // Escape puts the bar away and stops nothing. Ctrl+C copies when text is selected; otherwise it is a
        // terminal's: it stops the turn that is running; with none it empties the prompt; with nothing to empty it
        // puts the bar away. Up and Down go through the conversation an exchange at a time. Ctrl+Q ends the bar
        // itself, which the next `ghost-bar` starts anew.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = bar.clone();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
            let alt = modifiers.contains(gdk::ModifierType::ALT_MASK);
            let super_mod = modifiers.contains(gdk::ModifierType::SUPER_MASK);
            let other = modifiers.intersects(gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK);
            if this.draft_editing.get() {
                if key == gdk::Key::Escape {
                    this.set_draft_editing(false);
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) && control && !other {
                    this.submit_edited_draft(true);
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            if this.switcher.get_visible() {
                if key == gdk::Key::Escape {
                    if this.switcher_api_box.get_visible() {
                        this.hide_switcher_api_form();
                    } else {
                        this.close_switcher();
                    }
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::m | gdk::Key::M) && alt && !control && !shift && !super_mod {
                    this.close_switcher();
                    return glib::Propagation::Stop;
                }
                if this.switcher_api_box.get_visible() || this.switcher_models_filter.has_focus() {
                    return glib::Propagation::Proceed;
                }
            }
            // Inline `"Which conversation?"` disambiguation picker: 1–9 / Enter pick, N picks New conversation,
            // Esc / Ctrl+C cancels and restores the owner's prompt text without dismissing the bar.
            if this.has_disambig() {
                let numbered = key.to_unicode().and_then(|k| k.to_digit(10)).and_then(|d| (d as usize).checked_sub(1));
                let count = this.offered.borrow().len();
                if let Some(index) = numbered.filter(|i| !control && !other && this.entry.text().is_empty() && *i < count.min(NUMBERED)) {
                    this.pick_disambig(index);
                    return glib::Propagation::Stop;
                }
                match key {
                    gdk::Key::Escape => this.cancel_disambig(),
                    gdk::Key::c | gdk::Key::C if control && !shift && !other => this.cancel_disambig(),
                    gdk::Key::n | gdk::Key::N if !control && !other && this.entry.text().is_empty() => this.pick_disambig_new(),
                    gdk::Key::Up | gdk::Key::Left if !control && !other => this.choose_disambig(-1),
                    gdk::Key::Down | gdk::Key::Right if !control && !other => this.choose_disambig(1),
                    gdk::Key::Return | gdk::Key::KP_Enter if !control && !other => this.pick_disambig(this.choice.get()),
                    gdk::Key::Page_Up | gdk::Key::Page_Down if !control && !other => {}
                    gdk::Key::q | gdk::Key::Q if control && !other => this.window.application().iter().for_each(|app| app.quit()),
                    _ => return glib::Propagation::Proceed,
                }
                return glib::Propagation::Stop;
            }
            // A question's answers are numbered: while an option row is active and nothing is typed, its number picks (or toggles) it.
            // Once moved onto the prompt row (Down past the last option, or clicking the prompt), digits type normally.
            let numbered = key.to_unicode().and_then(|key| key.to_digit(10)).and_then(|digit| (digit as usize).checked_sub(1));
            let on_option = this.choosing() && this.actions.borrow().is_empty() && this.choice.get() < this.offered.borrow().len();
            if let Some(index) = numbered.filter(|index| !control && !other && on_option && *index < this.offered.borrow().len().min(NUMBERED)) {
                this.pick(index);
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::space && !control && !other && on_option && this.is_multi_select() {
                this.toggle_checked(this.choice.get());
                return glib::Propagation::Stop;
            }
            match key {
                gdk::Key::Escape => this.put_away(),
                // Ctrl+Shift+C, as a terminal has it: the answer on screen, as the ghost wrote it.
                gdk::Key::c | gdk::Key::C if control && shift && !other => this.copy(),
                // Let Ctrl+C / Omarchy Super+C copy when the user has selected text in the prompt or answer.
                gdk::Key::c | gdk::Key::C if control && !shift && !other && this.has_text_selection() => return glib::Propagation::Proceed,
                gdk::Key::c | gdk::Key::C
                    if control && !shift && !other && (this.live.borrow().is_some() || this.viewed_running_lane().is_some()) =>
                {
                    this.stop()
                }
                gdk::Key::c | gdk::Key::C if control && !shift && !other && !this.entry.text().is_empty() && this.entry.get_visible() => {
                    this.entry.set_text("")
                }
                gdk::Key::c | gdk::Key::C if control && !shift && !other && !this.attachments.borrow().is_empty() && this.entry.get_visible() => {
                    this.clear_attachments()
                }
                gdk::Key::c | gdk::Key::C if control && !shift && !other => this.put_away(),
                // Ctrl+V / Ctrl+Shift+V / Super+V / Shift+Insert: attach clipboard screenshots or image files
                // (matching agy); plain text falls through to gtk::Entry's normal paste handler.
                gdk::Key::v | gdk::Key::V
                    if this.entry.get_visible()
                        && ((control && !other) || (super_mod && !control && !alt))
                        && this.clipboard_prefers_attachment() =>
                {
                    this.paste_from_clipboard()
                }
                gdk::Key::Insert if shift && !control && !other && this.entry.get_visible() && this.clipboard_prefers_attachment() => {
                    this.paste_from_clipboard()
                }
                // Alt+M: toggle inline provider / account / API-key switcher.
                gdk::Key::m | gdk::Key::M if alt && !control && !shift && !super_mod && this.entry.get_visible() => this.toggle_switcher(),
                // Alt+S: capture the focused window behind Ghost directly into an attachment chip.
                gdk::Key::s | gdk::Key::S if alt && !control && !shift && !super_mod && this.entry.get_visible() && this.capture_button.is_some() => {
                    this.capture_screen_attachment()
                }
                // Alt+1..9 jump directly to thread 1..9 (matching Herdr).
                _ if alt && !control && !shift && !super_mod && numbered.is_some() => this.select_lane_index(numbered.unwrap()),
                // Ctrl+Tab / Ctrl+Shift+Tab, Ctrl+PageUp/PageDown, Alt+Arrows, and Alt+[/] rotate across threads.
                gdk::Key::Tab if control && !other => this.rotate_lane(if shift { -1 } else { 1 }),
                gdk::Key::ISO_Left_Tab if control && !other => this.rotate_lane(-1),
                gdk::Key::Page_Up if control && !shift && !other => this.rotate_lane(-1),
                gdk::Key::Page_Down if control && !shift && !other => this.rotate_lane(1),
                gdk::Key::Up | gdk::Key::Left | gdk::Key::bracketleft if alt && !control && !shift && !super_mod => this.rotate_lane(-1),
                gdk::Key::Down | gdk::Key::Right | gdk::Key::bracketright if alt && !control && !shift && !super_mod => this.rotate_lane(1),
                // Ctrl+W / Ctrl+Shift+W closes the currently viewed conversation thread.
                gdk::Key::w | gdk::Key::W if control && !other => this.close_viewed_lane(),
                // Ctrl+N / Ctrl+T starts a fresh unpinned conversation composer.
                gdk::Key::n | gdk::Key::N | gdk::Key::t | gdk::Key::T if control && !shift && !other => this.new_chat(),
                // Backspace on an empty prompt pops the last attached image chip (matching agy).
                gdk::Key::BackSpace
                    if !control
                        && !shift
                        && !other
                        && this.entry.get_visible()
                        && this.entry.text().is_empty()
                        && !this.attachments.borrow().is_empty() =>
                {
                    this.pop_attachment()
                }
                gdk::Key::q | gdk::Key::Q if control && !other => this.window.application().iter().for_each(|app| app.quit()),
                // The ghost's question is open and nothing is typed: the arrows are on its answers, and Enter gives
                // the one they are on. Never let Up/Down fall through to `step()` and wipe an open question while typing.
                gdk::Key::Up | gdk::Key::Left if !control && !other && this.choosing() => this.choose(-1),
                gdk::Key::Down | gdk::Key::Right if !control && !other && this.choosing() => this.choose(1),
                gdk::Key::Up | gdk::Key::Down | gdk::Key::Page_Up | gdk::Key::Page_Down if !control && !other && this.has_question() => {}
                gdk::Key::Return | gdk::Key::KP_Enter if shift && !control && !other && !this.has_question() && !this.choosing() => this.ask_aside(),
                gdk::Key::Return | gdk::Key::KP_Enter if !control && !other && this.choosing() => this.ask(),
                gdk::Key::Up | gdk::Key::Page_Up if !control && !other => this.step(-1),
                gdk::Key::Down | gdk::Key::Page_Down if !control && !other => this.step(1),
                _ => {
                    if this.entry.get_visible() && is_typing_key(key, modifiers) {
                        this.last_typed.set(Some(Instant::now()));
                    }
                    return glib::Propagation::Proceed;
                }
            }
            glib::Propagation::Stop
        });
        bar.window.add_controller(keys);
        let tab_scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::HORIZONTAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        let this = bar.clone();
        tab_scroll.connect_scroll(move |_, dx, dy| {
            let delta = if dx.abs() > dy.abs() { dx } else { dy };
            if delta > 0.0 {
                this.rotate_lane(1);
                glib::Propagation::Stop
            } else if delta < 0.0 {
                this.rotate_lane(-1);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        bar.lane_tabs.add_controller(tab_scroll);
        // A click off the bar puts it away, as Escape does: the clear screen around it is the bar's own surface.
        // Ignore clicks immediately after typing so a stray trackpad palm tap does not dismiss the bar mid-sentence.
        let off = gtk::GestureClick::new();
        let this = bar.clone();
        off.connect_pressed(move |_, _, x, y| {
            let on_bar = this.window.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|picked| picked != *this.window.upcast_ref::<gtk::Widget>());
            if !on_bar && !within_typing_grace(this.last_typed.get(), Instant::now()) {
                this.put_away();
            }
        });
        bar.window.add_controller(off);
        // A click on the capsule is a summons; its button sends it off the screen, and the turn runs on.
        let open = gtk::GestureClick::new();
        let this = bar.clone();
        open.connect_released(move |_, _, _, _| {
            if this.away.get() {
                this.summon();
            }
        });
        bar.capsule.add_controller(open);
        let this = bar.clone();
        dismiss.connect_clicked(move |_| this.dismiss());
        // Summoned again (a second `ghost-bar`): the prompt, with the keyboard. omui's own handler shows the window.
        let this = bar.clone();
        app.connect_activate(move |_| this.summon());
        // Summoning by name too: what the scripted run does, where a second launch is not to be had.
        let summon = gtk::gio::SimpleAction::new("summon", None);
        let this = bar.clone();
        summon.connect_activate(move |_, _| this.summon());
        app.add_action(&summon);
        // Remote `--prefill <text>` and `--lane <id>` activations from the bar plugin or another `ghost-bar` invocation.
        let prefill_action = gtk::gio::SimpleAction::new("prefill", Some(glib::VariantTy::STRING));
        let this = bar.clone();
        prefill_action.connect_activate(move |_, param| {
            if let Some(text) = param.and_then(|v| v.str()) {
                this.prefill(text);
            }
        });
        app.add_action(&prefill_action);
        let open_lane_action = gtk::gio::SimpleAction::new("open-lane", Some(glib::VariantTy::STRING));
        let this = bar.clone();
        open_lane_action.connect_activate(move |_, param| {
            if let Some(lane) = param.and_then(|v| v.str()) {
                this.open_lane(lane);
            }
        });
        app.add_action(&open_lane_action);
        let new_chat_action = gtk::gio::SimpleAction::new("new-chat", None);
        let this = bar.clone();
        new_chat_action.connect_activate(move |_, _| this.new_chat());
        app.add_action(&new_chat_action);

        // Its screen is known once it is on one.
        let this = bar.clone();
        bar.window.connect_map(move |window| this.fit(window));
        bar.fit(&bar.window);
        let (initial_prefill, initial_lane, initial_new_chat) = take_launch();
        if initial_new_chat {
            bar.new_chat();
        } else if let Some(lane) = initial_lane {
            bar.open_lane(&lane);
        } else if let Some(text) = initial_prefill {
            bar.prefill(&text);
        } else {
            bar.summon();
        }
    }

    /// The bar's width, how far it is raised from the screen's bottom edge and the height an answer scrolls at,
    /// for its screen.
    fn fit(&self, window: &gtk::ApplicationWindow) {
        let (_, high) = screen(window);
        self.layout.set_width(width(window));
        if let Some(frame) = window.child() {
            // A plain window (no layer shell) is the bar alone, with nothing under it to be raised from.
            frame.set_margin_bottom(if window.is_layer_window() { (f64::from(high) * RAISED) as i32 } else { 0 });
        }
        self.fit_panel();
    }

    /// Size the panel's scrollable areas (`asked`, `said`, `sources`, `options`) together within the monitor's usable
    /// height so neither the top of the panel nor the prompt card beneath it can be pushed off screen.
    fn fit_panel(&self) {
        let (_, high) = screen(&self.window);
        let outer_w = (width(&self.window) - ROOT_PAD_X).max(200);
        let inner_w = (outer_w - PANEL_INSET_X).max(160);
        let prompt_h = if self.entry.get_visible() { self.prompt.measure(gtk::Orientation::Vertical, outer_w).1.max(56) } else { 0 }
            + if self.switcher.get_visible() { self.switcher.measure(gtk::Orientation::Vertical, outer_w).1 + ROOT_GAP } else { 0 };
        let lanes_h = if self.lane_tabs.get_visible() { self.lane_tabs.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let asked_natural = if self.asked.get_visible() { self.asked.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let asked_h = asked_natural.min(ASKED_MAX);
        if self.asked_scroll.min_content_height() != asked_h {
            self.asked_scroll.set_min_content_height(asked_h);
        }
        let sources_natural = if self.sources.get_visible() { self.sources.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let steps_h = if self.steps_box.get_visible() { self.steps_box.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let status_h = if self.status.get_visible() { self.status.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let queue_h = if self.queue.get_visible() { self.queue.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let qhead_h = if self.question_header.get_visible() { self.question_header.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let draft_h = if self.draft_box.get_visible() { self.draft_box.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let options_natural = if self.options.get_visible() { self.options.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let footer_h = if self.panel_footer.get_visible() { self.panel_footer.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let scroll_visible = self.scroll.get_visible();
        let visible_sections = [
            self.lane_tabs.get_visible(),
            self.asked.get_visible(),
            scroll_visible,
            self.sources.get_visible(),
            self.steps_box.get_visible(),
            self.status.get_visible(),
            self.queue.get_visible(),
            self.question_header.get_visible(),
            self.draft_box.get_visible(),
            self.options.get_visible(),
            self.panel_footer.get_visible(),
        ]
        .into_iter()
        .filter(|visible| *visible)
        .count() as i32;
        let fixed_h = PANEL_CHROME_Y
            + PANEL_GAP * (visible_sections - 1).max(0)
            + lanes_h
            + asked_h
            + steps_h
            + status_h
            + queue_h
            + qhead_h
            + draft_h
            + footer_h;
        let (sources_cap, options_cap, scroll_cap) =
            panel_heights(high, self.window.is_layer_window(), prompt_h, fixed_h, sources_natural, options_natural, scroll_visible);
        let set_scroll_bounds = |scroller: &gtk::ScrolledWindow, min_h: i32, max_h: i32| {
            if scroller.max_content_height() != max_h {
                scroller.set_max_content_height(max_h);
            }
            if scroller.min_content_height() != min_h {
                scroller.set_min_content_height(min_h);
            }
        };
        set_scroll_bounds(&self.sources_scroll, sources_natural.min(sources_cap), sources_cap);
        set_scroll_bounds(&self.options_scroll, options_natural.min(options_cap), options_cap);
        let said_natural = if scroll_visible { self.said.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        set_scroll_bounds(&self.scroll, said_natural.min(scroll_cap), scroll_cap);
    }

    /// The prompt back with the keyboard, and the conversation as it now is (the `ghost` command and the phone's
    /// page write to the same one).
    fn summon(self: &Rc<Self>) {
        self.whole();
        if self.dirty.replace(false) {
            self.say_live();
        }
        // It comes as it goes: a short fade, unless it is on screen already.
        let arriving = self.shown.get() + 1;
        self.shown.set(arriving);
        let was_hidden = self.hidden.replace(false);
        if let Some(root) = self.window.child() {
            if !was_hidden {
                root.set_opacity(1.0);
            } else {
                root.set_opacity(0.0);
                let (this, started) = (self.clone(), Instant::now());
                glib::timeout_add_local(Duration::from_millis(16), move || {
                    let shown = (started.elapsed().as_secs_f64() / ARRIVE.as_secs_f64()).min(1.0);
                    // Put away or sent off meanwhile: that stands, and the next arrival starts clear.
                    if this.shown.get() != arriving {
                        return glib::ControlFlow::Break;
                    }
                    // An ease out: most of the way at once, the rest settling.
                    root.set_opacity(1.0 - (1.0 - shown).powi(3));
                    if shown >= 1.0 { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
                });
            }
        }
        self.entry.set_visible(true);
        self.shape();
        // Presented, not only shown: a bar that was sent off the screen is given the keyboard again.
        self.window.present();
        self.entry.grab_focus_without_selecting();
        if self.microphone.is_some() {
            let this = self.clone();
            glib::spawn_future_local(async move { this.hint().await });
        }
        let this = self.clone();
        glib::spawn_future_local(async move { this.refresh_screen().await });
        let this = self.clone();
        glib::spawn_future_local(async move { this.settle().await });
    }

    /// Capture desktop window metadata (no pixels) behind the bar so Ghost knows what app/window is open.
    async fn refresh_screen(&self) {
        if self.machine.borrow().is_some() {
            *self.screen_snapshot.borrow_mut() = None;
            return;
        }
        let snap = screen::snapshot().await;
        if let Some(btn) = &self.capture_button {
            let tip = snap
                .as_ref()
                .map(|s| format!("Attach {} window (Alt+S)", s.active_label))
                .unwrap_or_else(|| "Attach active window (Alt+S)".to_string());
            btn.set_tooltip_text(Some(&tip));
        }
        *self.screen_snapshot.borrow_mut() = snap;
    }

    fn clipboard_prefers_attachment(&self) -> bool {
        let formats = self.window.clipboard().formats();
        clipboard_has_image(&formats)
            || formats.contains_type(gdk::FileList::static_type())
            || formats.contain_mime_type("text/uri-list")
            || !clipboard_has_text(&formats)
    }

    fn render_attachments(self: &Rc<Self>) {
        while let Some(child) = self.attachments_bar.first_child() {
            self.attachments_bar.remove(&child);
        }
        let items = self.attachments.borrow();
        let has_any = !items.is_empty();
        for item in items.iter() {
            let chip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            chip.add_css_class("bar-attach-chip");
            chip.set_valign(gtk::Align::Center);
            if let Some(tex) = &item.texture {
                let pic = gtk::Picture::for_paintable(tex);
                pic.add_css_class("bar-attach-thumb");
                pic.set_size_request(20, 20);
                pic.set_content_fit(gtk::ContentFit::Cover);
                pic.set_can_shrink(true);
                chip.append(&pic);
            }
            let lbl = gtk::Label::builder()
                .label(&item.label)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .max_width_chars(20)
                .single_line_mode(true)
                .build();
            chip.append(&lbl);
            let remove = gtk::Button::builder().label("\u{d7}").css_classes(["bar-attach-remove"]).focus_on_click(false).build();
            remove.update_property(&[Property::Label(&format!("Remove {}", item.label))]);
            let this = self.clone();
            let id = item.id;
            remove.connect_clicked(move |_| this.remove_attachment(id));
            chip.append(&remove);
            self.attachments_bar.append(&chip);
        }
        drop(items);
        self.attachments_bar.set_visible(has_any);
        self.shape();
    }

    fn add_attachment(self: &Rc<Self>, label: Option<String>, content_type: String, bytes: Vec<u8>, texture: Option<gdk::Texture>) {
        if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
            self.set_note("Image is empty or larger than 20 MiB.", true);
            return;
        }
        let Some(sniffed) = image_mime_from_bytes(&bytes) else {
            self.set_note("Only PNG, JPEG, GIF, and WebP images can be attached.", true);
            return;
        };
        let id = self.next_attachment_id.get() + 1;
        self.next_attachment_id.set(id);
        let label = label.unwrap_or_else(|| format!("Image {}", self.attachments.borrow().len() + 1));
        let texture = texture.or_else(|| gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes.clone())).ok());
        self.attachments.borrow_mut().push(PendingAttachment {
            id,
            label,
            content_type: if content_type.starts_with("image/") { content_type } else { sniffed.to_string() },
            bytes,
            texture,
        });
        self.render_attachments();
        self.entry.grab_focus_without_selecting();
    }

    fn remove_attachment(self: &Rc<Self>, id: u64) {
        self.attachments.borrow_mut().retain(|a| a.id != id);
        self.render_attachments();
        self.entry.grab_focus_without_selecting();
    }

    fn pop_attachment(self: &Rc<Self>) {
        self.attachments.borrow_mut().pop();
        self.render_attachments();
    }

    fn clear_attachments(self: &Rc<Self>) {
        self.attachments.borrow_mut().clear();
        self.render_attachments();
    }

    fn attach_gio_files(self: &Rc<Self>, files: &[gio::File]) -> bool {
        let mut attached = false;
        for file in files {
            let Some(path) = file.path() else { continue };
            match read_local_image_file(&path) {
                Ok((label, mime, bytes)) => {
                    self.add_attachment(Some(label), mime, bytes, None);
                    attached = true;
                }
                Err(err) => {
                    self.set_note(&err, true);
                }
            }
        }
        attached
    }

    fn paste_from_clipboard(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let clipboard = this.window.clipboard();
            let formats = clipboard.formats();
            if (formats.contains_type(gdk::FileList::static_type()) || formats.contain_mime_type("text/uri-list"))
                && let Ok(val) = clipboard.read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT).await
                && let Ok(list) = val.get::<gdk::FileList>()
                && this.attach_gio_files(&list.files())
            {
                return;
            }
            if clipboard_has_image(&formats)
                && let Ok(Some(tex)) = clipboard.read_texture_future().await
            {
                let png = tex.save_to_png_bytes().as_ref().to_vec();
                this.add_attachment(None, "image/png".to_string(), png, Some(tex));
                return;
            }
            if let Some((mime, bytes)) = screen::clipboard_image_via_wl_paste().await {
                this.add_attachment(None, mime, bytes, None);
                return;
            }
            // Fallback: if clipboard held text after all, insert it cleanly at the cursor.
            if let Ok(Some(text)) = clipboard.read_text_future().await {
                let text = text.as_str();
                if !text.is_empty() {
                    let mut pos = this.entry.position();
                    this.entry.insert_text(text, &mut pos);
                    this.entry.set_position(pos);
                }
            }
        });
    }

    fn capture_screen_attachment(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let cached = this.screen_snapshot.borrow().clone();
            let snap = match cached {
                Some(s) => Some(s),
                None => screen::snapshot().await,
            };
            let (geom, monitor, label) = match &snap {
                Some(s) => (s.capture_geom.clone(), s.capture_monitor.clone(), s.active_label.clone()),
                None => (None, None, "Screen".to_string()),
            };
            match screen::capture_window(geom, monitor).await {
                Ok(png) => this.add_attachment(Some(label), "image/png".to_string(), png, None),
                Err(err) => {
                    this.set_note(&err, true);
                }
            }
        });
    }

    /// Put Hyprland's dictation shortcut in the microphone button's tooltip (`Dictate (Alt+Space)`), or plain
    /// `"Dictate"` where it cannot be read.
    async fn hint(&self) {
        let Some(microphone) = &self.microphone else { return };
        let keys = dictation::keys().await;
        microphone.set_tooltip_text(Some(&dictate_tooltip(keys.as_deref())));
    }

    /// Summon the bar directly into composing with `text` prefilled (e.g. "Ask Ghost" on a For you item).
    fn prefill(self: &Rc<Self>, text: &str) {
        if self.live.borrow().is_none() {
            self.clear();
        }
        self.suppress_auto_show.set(true);
        self.summon();
        self.entry.set_text(text);
        self.entry.grab_focus_without_selecting();
        self.entry.set_position(-1);
    }

    /// Start a fresh unpinned conversation composer (`--new`, `Ctrl+N`, or `+` button).
    fn new_chat(self: &Rc<Self>) {
        if self.live.borrow().is_some() {
            self.detach_live();
        }
        self.clear();
        self.suppress_auto_show.set(true);
        if self.hidden.get() || self.away.get() {
            self.summon();
        } else {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
            self.shape();
        }
    }

    /// Summon the bar directly onto a specific parallel lane (e.g. clicking a thread in the bar popover).
    fn open_lane(self: &Rc<Self>, lane: &str) {
        let trimmed = lane.trim();
        if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return self.summon();
        }
        // Detach any foreground stream on another lane without stopping it on the daemon.
        if self.live.borrow().is_some() && self.live_lane.borrow().as_deref() != Some(trimmed) {
            self.detach_live();
        }
        self.clear_disambig();
        *self.pending_lane.borrow_mut() = Some(trimmed.to_string());
        *self.selected_lane.borrow_mut() = Some(trimmed.to_string());
        self.at.set(None);
        self.summon();
    }

    /// Stop reading the foreground SSE stream without aborting the turn on `ghostd` (so the user can inspect another lane).
    fn detach_live(&self) {
        self.live_gen.set(self.live_gen.get().wrapping_add(1));
        if let Some(abort) = self.live.borrow_mut().take() {
            abort.abort();
        }
        *self.live_lane.borrow_mut() = None;
        self.busy_follow_up.set(false);
    }

    /// Off the screen. While a turn is running, shrinks to the capsule so the screen is the owner's while the ghost
    /// works; an answer that had ended is hidden, though Up brings it back.
    fn put_away(self: &Rc<Self>) {
        self.close_switcher();
        self.last_typed.set(None);
        // A turn this bar is reading keeps its capsule.
        if self.live.borrow().is_some() {
            return self.shrink();
        }
        self.settle_gen.set(self.settle_gen.get().wrapping_add(1));
        self.stop_events();
        self.shown.set(self.shown.get() + 1);
        self.hidden.set(true);
        self.window.set_visible(false);
        self.session_lanes.borrow_mut().clear();
        if self.seen.get() {
            self.clear();
        }
    }

    /// Put away while the ghost works: the bar shrinks to its capsule and leaves the screen to the owner.
    /// The capsule takes no keyboard, and the pointer only on itself. It says what the ghost is doing, and when the
    /// ghost has answered or asks; summoned (a click on it, or the key), the bar is whole again and shows the turn.
    fn shrink(&self) {
        self.close_switcher();
        self.shown.set(self.shown.get() + 1);
        self.away.set(true);
        self.entry.set_visible(false);
        self.capsule.set_visible(true);
        if self.window.is_layer_window() {
            self.window.set_keyboard_mode(KeyboardMode::None);
        }
        if let Some(root) = self.window.child() {
            root.set_opacity(1.0);
        }
        self.tell();
        self.shape();
    }

    /// The capsule off the screen too: the turn runs on, and the desktop's widget says the rest.
    fn dismiss(self: &Rc<Self>) {
        self.last_typed.set(None);
        self.stop_events();
        self.whole();
        self.shown.set(self.shown.get() + 1);
        self.hidden.set(true);
        self.window.set_visible(false);
        if self.live.borrow().is_none() {
            self.clear();
        }
    }

    /// The bar is no capsule: the surface has the keyboard and the pointer everywhere again.
    fn whole(&self) {
        self.away.set(false);
        self.capsule.set_visible(false);
        if self.window.is_layer_window() {
            self.window.set_keyboard_mode(KeyboardMode::Exclusive);
        }
        self.reach();
    }

    /// Where the pointer reaches the surface: the capsule alone while the bar is one, so that everything else on
    /// screen is the owner's to click; all of it otherwise. Asked again once the capsule has been laid out.
    fn reach(&self) {
        let (window, capsule, away) = (self.window.clone(), self.capsule.clone(), self.away.get());
        let set = move || {
            let Some(surface) = window.surface() else { return };
            // No region is the whole surface.
            let place = capsule.compute_bounds(&window).filter(|_| away && capsule.is_visible()).map(|at| {
                let x = at.x().floor() as i32;
                let y = at.y().floor() as i32;
                let w = (at.x() + at.width()).ceil() as i32 - x;
                let h = (at.y() + at.height()).ceil() as i32 - y;
                let place = gtk::cairo::RectangleInt::new(x, y, w.max(0), h.max(0));
                gtk::cairo::Region::create_rectangle(&place)
            });
            surface.set_input_region(place.as_ref());
        };
        set();
        if away {
            glib::timeout_add_local_once(Duration::from_millis(80), set);
        }
    }

    fn is_failed(&self) -> bool {
        self.failed.get() || self.status.has_css_class("error")
    }

    /// Whether text is selected in the prompt or in a focused answer label, so Ctrl+C / Super+C copies instead of
    /// clearing or dismissing the bar.
    fn has_text_selection(&self) -> bool {
        if self.entry.get_visible() && self.entry.selection_bounds().is_some_and(|(start, end)| start != end) {
            return true;
        }
        RootExt::focus(&self.window)
            .and_then(|widget| widget.downcast::<gtk::Label>().ok())
            .and_then(|label| label.selection_bounds())
            .is_some_and(|(start, end)| start != end)
    }

    fn has_question(&self) -> bool {
        self.active_question.borrow().is_some()
    }

    fn has_disambig(&self) -> bool {
        self.pending_disambig.borrow().is_some()
    }

    fn set_switcher_note(&self, text: &str, is_error: bool) {
        omui::set_class(&self.switcher_note, "error", is_error);
        self.set_label(&self.switcher_note, text);
    }

    fn toggle_switcher(self: &Rc<Self>) {
        if self.switcher.get_visible() {
            self.close_switcher();
            return;
        }
        self.set_switcher_note("", false);
        self.switcher_api_box.set_visible(false);
        self.switcher_models_box.set_visible(false);
        omui::set_class(&self.switcher_add_api_btn, "active", false);
        omui::set_class(&self.switcher_models_btn, "active", false);
        self.render_switcher();
        self.switcher.set_visible(true);
        self.fit_panel();
    }

    fn close_switcher(&self) {
        if !self.switcher.get_visible() {
            return;
        }
        self.switcher.set_visible(false);
        self.hide_switcher_api_form();
        self.switcher_models_box.set_visible(false);
        omui::set_class(&self.switcher_models_btn, "active", false);
        self.set_switcher_note("", false);
        if self.entry.get_visible() && !self.away.get() {
            self.entry.grab_focus_without_selecting();
        }
        self.fit_panel();
    }

    fn hide_switcher_api_form(&self) {
        self.switcher_api_key.set_text("");
        self.switcher_api_box.set_visible(false);
        omui::set_class(&self.switcher_add_api_btn, "active", false);
        if self.entry.get_visible() && !self.away.get() && !self.switcher.get_visible() {
            self.entry.grab_focus_without_selecting();
        }
        self.fit_panel();
    }

    fn toggle_switcher_api_form(self: &Rc<Self>) {
        if self.switcher_api_box.get_visible() {
            self.hide_switcher_api_form();
            return;
        }
        self.switcher_models_box.set_visible(false);
        omui::set_class(&self.switcher_models_btn, "active", false);
        self.set_switcher_note("", false);
        self.switcher_api_box.set_visible(true);
        omui::set_class(&self.switcher_add_api_btn, "active", true);
        self.switcher_api_key.grab_focus();
        self.fit_panel();
    }

    fn toggle_switcher_models(self: &Rc<Self>) {
        if self.switcher_models_box.get_visible() {
            self.switcher_models_box.set_visible(false);
            omui::set_class(&self.switcher_models_btn, "active", false);
            self.fit_panel();
            return;
        }
        self.hide_switcher_api_form();
        self.switcher_models_box.set_visible(true);
        omui::set_class(&self.switcher_models_btn, "active", true);
        self.switcher_models_filter.set_text("");
        self.switcher_models_filter.grab_focus();
        if self.switcher_models_cache.borrow().is_empty() {
            self.set_switcher_note("Loading models…", false);
            let this = self.clone();
            glib::spawn_future_local(async move {
                match api::call("GET", "/api/ghost/models".to_string(), None).await {
                    Ok(body) => {
                        let list = body["models"].as_array().cloned().unwrap_or_default();
                        *this.switcher_models_cache.borrow_mut() = list;
                        this.set_switcher_note("", false);
                        this.render_switcher_models();
                    }
                    Err(err) => this.set_switcher_note(&err, true),
                }
            });
        } else {
            self.render_switcher_models();
        }
        self.fit_panel();
    }

    fn render_switcher_models(self: &Rc<Self>) {
        omui::clear(&self.switcher_models_list);
        let q = self.switcher_models_filter.text().trim().to_ascii_lowercase();
        let chosen = self.ghost_info.borrow()["model"]["chosen"].as_str().map(str::to_string);
        let models = self.switcher_models_cache.borrow().clone();
        let mut shown = 0usize;
        for item in &models {
            let id = item["id"].as_str().unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let name = item["name"].as_str().unwrap_or(id);
            let auth = item["auth"].as_str().unwrap_or("");
            if !q.is_empty() && !id.to_ascii_lowercase().contains(&q) && !name.to_ascii_lowercase().contains(&q) {
                continue;
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let title = gtk::Label::builder()
                .label(name)
                .xalign(0.0)
                .hexpand(true)
                .single_line_mode(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["bar-switcher-title"])
                .build();
            row.append(&title);
            if auth == "api" {
                let badge = gtk::Label::builder().label("API").css_classes(["bar-switcher-badge"]).build();
                row.append(&badge);
            }
            let id_lbl = gtk::Label::builder()
                .label(id)
                .single_line_mode(true)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .max_width_chars(28)
                .css_classes(["bar-switcher-meta"])
                .build();
            row.append(&id_lbl);
            let btn = gtk::Button::builder().child(&row).css_classes(["bar-switcher-row"]).focus_on_click(false).build();
            if chosen.as_deref() == Some(id) {
                btn.add_css_class("active");
            }
            let (this, target) = (Rc::downgrade(self), id.to_string());
            btn.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.choose_model_target(&target);
                }
            });
            self.switcher_models_list.append(&btn);
            shown += 1;
            if shown >= 40 {
                break;
            }
        }
        if shown == 0 {
            let empty = gtk::Label::builder().label("No matching models.").xalign(0.0).css_classes(["bar-switcher-meta"]).build();
            self.switcher_models_list.append(&empty);
        }
        self.fit_panel();
    }

    fn render_switcher(self: &Rc<Self>) {
        omui::clear(&self.switcher_list);
        let ghost = self.ghost_info.borrow().clone();
        let chosen = ghost["model"]["chosen"].as_str().map(str::to_string);
        omui::set_class(&self.switcher_auto_btn, "active", chosen.is_none());

        let append_row = |target: String,
                          title_text: String,
                          badge_text: Option<&str>,
                          meta_text: String,
                          active: bool,
                          removable_api_id: Option<String>| {
            let wrap = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            wrap.add_css_class("bar-switcher-row-wrap");
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let title = gtk::Label::builder()
                .label(&title_text)
                .xalign(0.0)
                .hexpand(true)
                .single_line_mode(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["bar-switcher-title"])
                .build();
            inner.append(&title);
            if let Some(b) = badge_text {
                let badge = gtk::Label::builder().label(b).css_classes(["bar-switcher-badge"]).build();
                inner.append(&badge);
            }
            if !meta_text.is_empty() {
                let meta = gtk::Label::builder()
                    .label(&meta_text)
                    .single_line_mode(true)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .max_width_chars(28)
                    .css_classes(["bar-switcher-meta"])
                    .build();
                inner.append(&meta);
            }
            let btn = gtk::Button::builder().child(&inner).css_classes(["bar-switcher-row"]).hexpand(true).focus_on_click(false).build();
            if active {
                btn.add_css_class("active");
            }
            btn.update_property(&[Property::Label(&title_text)]);
            let (this, tgt) = (Rc::downgrade(self), target);
            btn.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.choose_model_target(&tgt);
                }
            });
            wrap.append(&btn);
            if let Some(api_id) = removable_api_id {
                let rm =
                    gtk::Button::builder().label("\u{d7}").css_classes(["bar-dismiss"]).tooltip_text("Remove API key").focus_on_click(false).build();
                rm.update_property(&[Property::Label(&format!("Remove {title_text}"))]);
                let this = Rc::downgrade(self);
                rm.connect_clicked(move |_| {
                    if let Some(this) = this.upgrade() {
                        this.remove_switcher_api_key(api_id.clone());
                    }
                });
                wrap.append(&rm);
            }
            self.switcher_list.append(&wrap);
        };

        // 1. Local model row when available.
        if let Some(runtimes) = ghost["runtimes"].as_array()
            && let Some(local) = runtimes.iter().find(|r| r["id"] == "local" && r["available"] == true)
        {
            let active = chosen.as_deref() == Some("local") || (chosen.is_none() && local["active"] == true);
            append_row("local".to_string(), "Local".to_string(), None, "On this machine".to_string(), active, None);
        }

        // 2. Subscription and API-key accounts.
        let mut any_account = false;
        if let Some(accounts) = ghost["accounts"].as_array() {
            for acct in accounts {
                let target = acct["target"].as_str().unwrap_or_default();
                if target.is_empty() {
                    continue;
                }
                any_account = true;
                let auth = acct["auth"].as_str().unwrap_or("");
                let provider = provider_display_name(acct["provider"].as_str().unwrap_or(""));
                let label = acct["label"].as_str().filter(|s| !s.is_empty()).unwrap_or(target);
                let title = if auth == "api" || label.eq_ignore_ascii_case(&provider) { label.to_string() } else { format!("{provider} · {label}") };
                let mut meta_parts = Vec::new();
                if let Some(plan) = acct["plan"].as_str().filter(|s| !s.is_empty()) {
                    meta_parts.push(plan.to_string());
                }
                if acct["available"] != true {
                    meta_parts.push(if auth == "api" { "key missing" } else { "not installed" }.to_string());
                } else if acct["signedOut"] == true {
                    meta_parts.push("signed out".to_string());
                } else if acct["exhausted"] == true {
                    meta_parts.push("0% left".to_string());
                } else if let Some(pct) = acct["remainingPercent"].as_u64() {
                    meta_parts.push(format!("{pct}% left"));
                } else if auth == "api"
                    && let Some(def_model) = acct["defaultModel"].as_str().filter(|s| !s.is_empty())
                {
                    meta_parts.push(def_model.to_string());
                }
                let active = chosen.as_deref() == Some(target) || (chosen.is_none() && acct["active"] == true);
                let api_id = (auth == "api").then(|| acct["id"].as_str().unwrap_or_default().to_string()).filter(|s| !s.is_empty());
                append_row(target.to_string(), title, (auth == "api").then_some("API"), meta_parts.join(" · "), active, api_id);
            }
        }

        // 3. Fallback provider rows when talking to an older daemon that does not emit `accounts[]`.
        if !any_account && let Some(runtimes) = ghost["runtimes"].as_array() {
            for rt in runtimes {
                let id = rt["id"].as_str().unwrap_or_default();
                if id.is_empty() || id == "local" || rt["available"] != true {
                    continue;
                }
                let active = chosen.as_deref() == Some(id) || (chosen.is_none() && rt["active"] == true);
                let meta = if rt["signedOut"] == true {
                    "signed out".to_string()
                } else if rt["exhausted"] == true {
                    "0% left".to_string()
                } else if let Some(pct) = rt["remainingPercent"].as_u64() {
                    format!("{pct}% left")
                } else {
                    String::new()
                };
                append_row(id.to_string(), provider_display_name(id), None, meta, active, None);
            }
        }

        // 4. On local Omarchy desktops, offer 1-click `+ Claude`, `+ Codex`, `+ Gemini` subscription account login.
        if self.machine.borrow().is_none() && env::which("omarchy", &env::current()).is_some() {
            let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            footer.add_css_class("bar-switcher-footer");
            for (rt_id, label) in [("claude", "+ Claude"), ("codex", "+ Codex"), ("agy", "+ Gemini")] {
                let add = gtk::Button::builder().label(label).css_classes(["bar-switcher-pill"]).focus_on_click(false).build();
                let this = Rc::downgrade(self);
                let cmd = format!("omarchy agent account add {rt_id}");
                add.connect_clicked(move |_| {
                    if let Some(this) = this.upgrade() {
                        this.close_switcher();
                        this.run_in_terminal(&cmd);
                    }
                });
                footer.append(&add);
            }
            self.switcher_list.append(&footer);
        }
        self.fit_panel();
    }

    fn choose_model_target(self: &Rc<Self>, target: &str) {
        if self.switcher_busy.replace(true) {
            return;
        }
        let target = target.to_string();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::call("PUT", "/api/ghost/model".to_string(), Some(json!({ "model": target }))).await;
            this.switcher_busy.set(false);
            match result {
                Ok(resp) => {
                    {
                        let mut ghost = this.ghost_info.borrow_mut();
                        if !ghost.is_object() {
                            *ghost = json!({});
                        }
                        if let Some(obj) = ghost.as_object_mut() {
                            if !resp["model"].is_null() {
                                obj.insert("model".to_string(), resp["model"].clone());
                            }
                            if resp["accounts"].is_array() {
                                obj.insert("accounts".to_string(), resp["accounts"].clone());
                            }
                        }
                    }
                    let shown = model_named(&this.ghost_info.borrow());
                    if this.model.text().as_str() != shown {
                        this.model.set_text(&shown);
                    }
                    this.close_switcher();
                    this.shape();
                    this.settle().await;
                }
                Err(err) => this.set_switcher_note(&err, true),
            }
        });
    }

    fn save_switcher_api_key(self: &Rc<Self>) {
        if self.switcher_busy.get() {
            return;
        }
        let idx = self.switcher_api_provider.selected() as usize;
        let provider = API_PROVIDER_IDS.get(idx).copied().unwrap_or("custom").to_string();
        let key = self.switcher_api_key.text().trim().to_string();
        if key.is_empty() {
            self.set_switcher_note("Paste an API key first.", true);
            self.switcher_api_key.grab_focus();
            return;
        }
        let mut payload = serde_json::Map::new();
        payload.insert("provider".to_string(), json!(provider));
        payload.insert("apiKey".to_string(), json!(key));
        payload.insert("verify".to_string(), json!(true));
        let label = self.switcher_api_label.text().trim().to_string();
        if !label.is_empty() {
            payload.insert("label".to_string(), json!(label));
        }
        let default_model = self.switcher_api_model.text().trim().to_string();
        if !default_model.is_empty() {
            payload.insert("defaultModel".to_string(), json!(default_model));
        }
        if provider == "custom" {
            let base_url = self.switcher_api_url.text().trim().to_string();
            if base_url.is_empty() {
                self.set_switcher_note("Custom providers require a base URL.", true);
                self.switcher_api_url.grab_focus();
                return;
            }
            payload.insert("baseUrl".to_string(), json!(base_url));
            let proto = if self.switcher_api_proto.selected() == 1 { "anthropic" } else { "openai" };
            payload.insert("protocol".to_string(), json!(proto));
        }

        self.switcher_busy.set(true);
        self.set_switcher_note("Verifying key…", false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::call("POST", "/api/accounts/api".to_string(), Some(Value::Object(payload))).await;
            this.switcher_busy.set(false);
            match result {
                Ok(resp) => {
                    this.switcher_api_key.set_text("");
                    this.switcher_api_label.set_text("");
                    this.switcher_api_model.set_text("");
                    this.switcher_api_url.set_text("");
                    this.switcher_models_cache.borrow_mut().clear();
                    this.hide_switcher_api_form();
                    this.set_switcher_note("", false);
                    if let Some(target) = resp["account"]["target"].as_str() {
                        this.choose_model_target(target);
                    } else {
                        this.settle().await;
                    }
                }
                Err(err) => this.set_switcher_note(&err, true),
            }
        });
    }

    fn remove_switcher_api_key(self: &Rc<Self>, id: String) {
        if self.switcher_busy.replace(true) {
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::call("DELETE", format!("/api/accounts/api/{id}"), None).await;
            this.switcher_busy.set(false);
            match result {
                Ok(_) => {
                    this.switcher_models_cache.borrow_mut().clear();
                    this.set_switcher_note("", false);
                    this.settle().await;
                }
                Err(err) => this.set_switcher_note(&err, true),
            }
        });
    }

    fn clear_disambig(&self) {
        if self.pending_disambig.borrow_mut().take().is_none() {
            return;
        }
        if !self.has_question() {
            self.question_header.set_visible(false);
            self.set_label(&self.question_step, "");
            self.set_label(&self.question_label, "");
            if self.actions.borrow().is_empty() {
                omui::clear(&self.options);
                self.options.set_visible(false);
                self.offered.borrow_mut().clear();
            }
            self.entry.set_placeholder_text(Some(&asking(self.machine.borrow().as_deref())));
        }
    }

    fn is_multi_select(&self) -> bool {
        self.active_question.borrow().as_ref().and_then(|lq| lq.question.questions.get(lq.step)).is_some_and(|item| item.multi_select)
    }

    /// Render the live `update_steps` checklist inside the panel while a turn runs.
    fn set_steps(&self, steps: &[StepItem]) {
        if self.steps_shown.borrow().as_slice() == steps {
            return;
        }
        *self.steps_shown.borrow_mut() = steps.to_vec();
        omui::clear(&self.steps_box);
        if steps.is_empty() {
            self.steps_box.set_visible(false);
            return;
        }
        for step in steps {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("bar-step-row");
            let glyph = gtk::Label::builder()
                .label(step.status.glyph())
                .valign(gtk::Align::Start)
                .css_classes(["bar-step-glyph", step.status.css_class()])
                .build();
            glyph.set_accessible_role(gtk::AccessibleRole::Presentation);
            let title = gtk::Label::builder()
                .label(&step.title)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .css_classes(["bar-step-title", step.status.css_class()])
                .build();
            row.append(&glyph);
            row.append(&title);
            self.steps_box.append(&row);
        }
        self.steps_box.set_visible(true);
    }

    fn clear_question(&self) {
        *self.active_question.borrow_mut() = None;
        *self.live_question_said.borrow_mut() = None;
        self.busy_answer.set(false);
        self.question_header.set_visible(false);
        self.set_label(&self.question_step, "");
        self.set_label(&self.question_label, "");
        self.clear_drafts();
        if self.actions.borrow().is_empty() {
            omui::clear(&self.options);
            self.options.set_visible(false);
            self.offered.borrow_mut().clear();
        }
        self.entry.set_placeholder_text(Some(&asking(self.machine.borrow().as_deref())));
    }

    fn clear_drafts(&self) {
        self.draft_editing.set(false);
        self.draft_edit_box.set_visible(false);
        self.active_drafts.borrow_mut().clear();
        self.selected_draft.set(0);
        while let Some(child) = self.draft_tabs.first_child() {
            self.draft_tabs.remove(&child);
        }
        self.draft_tabs.set_visible(false);
        self.draft_box.set_visible(false);
        self.draft_view_label.set_text("");
    }

    fn current_draft(&self) -> Option<DraftCard> {
        let drafts = self.active_drafts.borrow();
        drafts.get(self.selected_draft.get()).or_else(|| drafts.first()).cloned()
    }

    /// Show or hide embedded staged draft cards (compact pill switcher when 2+ drafts, Open-in-app, and inline Edit).
    fn set_drafts(self: &Rc<Self>, drafts: Vec<DraftCard>) {
        if *self.active_drafts.borrow() == drafts {
            if !drafts.is_empty() {
                self.draft_edit_btn.set_visible(self.has_question() && !self.draft_editing.get());
            }
            return;
        }
        let prev_key = self.current_draft().map(|d| (d.app, d.id));
        self.draft_editing.set(false);
        self.draft_edit_box.set_visible(false);
        let next_idx =
            prev_key.and_then(|(app, id)| drafts.iter().position(|d| d.app == app && d.id == id)).unwrap_or_else(|| drafts.len().saturating_sub(1));
        self.selected_draft.set(next_idx);
        *self.active_drafts.borrow_mut() = drafts;
        self.render_draft_panel();
    }

    fn select_draft(self: &Rc<Self>, index: usize) {
        if index >= self.active_drafts.borrow().len() || self.selected_draft.get() == index {
            return;
        }
        self.draft_editing.set(false);
        self.draft_edit_box.set_visible(false);
        self.selected_draft.set(index);
        self.render_draft_panel();
        self.shape();
    }

    fn render_draft_panel(self: &Rc<Self>) {
        let drafts = self.active_drafts.borrow().clone();
        while let Some(child) = self.draft_tabs.first_child() {
            self.draft_tabs.remove(&child);
        }
        if drafts.is_empty() {
            self.draft_tabs.set_visible(false);
            self.draft_box.set_visible(false);
            self.draft_view_label.set_text("");
            return;
        }
        let selected = self.selected_draft.get().min(drafts.len() - 1);
        self.selected_draft.set(selected);
        if drafts.len() > 1 {
            for (idx, d) in drafts.iter().enumerate() {
                let text = format!("{}/{} · {}", idx + 1, drafts.len(), d.title);
                let label =
                    gtk::Label::builder().label(&text).single_line_mode(true).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(24).build();
                let btn = gtk::Button::builder().child(&label).css_classes(["bar-lane-tab"]).focus_on_click(false).build();
                if idx == selected {
                    btn.add_css_class("active");
                }
                let this = Rc::downgrade(self);
                btn.connect_clicked(move |_| {
                    if let Some(this) = this.upgrade() {
                        this.select_draft(idx);
                    }
                });
                self.draft_tabs.append(&btn);
            }
            self.draft_tabs.set_visible(true);
        } else {
            self.draft_tabs.set_visible(false);
        }
        let draft = &drafts[selected];
        let card_stub = Card { app: draft.app.clone(), id: draft.id.clone(), title: draft.title.clone(), about: String::new(), text: String::new() };
        let title = if drafts.len() > 1 {
            format!("{} Draft {}/{} · {}", glyph(&card_stub), selected + 1, drafts.len(), draft.title)
        } else {
            format!("{} Draft · {}", glyph(&card_stub), draft.title)
        };
        self.draft_title.set_text(&title);
        self.draft_view_label.set_text(&draft.text);
        self.draft_view_scroll.set_visible(true);
        let can_open = self.machine.borrow().is_none() && matches!(here(&card_stub), Some(Open::Item(_, _)));
        self.draft_open_btn.set_label(&format!("Open in {}", draft_app_label(&draft.app)));
        self.draft_open_btn.set_visible(can_open);
        self.draft_edit_btn.set_visible(self.has_question());
        self.draft_box.set_visible(true);
    }

    fn set_draft_editing(self: &Rc<Self>, editing: bool) {
        if editing {
            let Some(draft) = self.current_draft() else { return };
            self.draft_editing.set(true);
            self.draft_editor.buffer().set_text(&draft.text);
            self.draft_view_scroll.set_visible(false);
            self.draft_edit_btn.set_visible(false);
            self.draft_edit_box.set_visible(true);
            self.shape();
            self.draft_editor.grab_focus();
        } else {
            let has_draft = self.current_draft().is_some();
            self.draft_editing.set(false);
            self.draft_edit_box.set_visible(false);
            self.draft_view_scroll.set_visible(has_draft);
            self.draft_edit_btn.set_visible(has_draft && self.has_question());
            self.shape();
            if self.entry.get_visible() {
                self.entry.grab_focus_without_selecting();
            }
        }
    }

    fn open_active_draft(self: &Rc<Self>) {
        if self.machine.borrow().is_some() {
            return;
        }
        let Some(draft) = self.current_draft() else { return };
        let card_stub = Card { app: draft.app, id: draft.id, title: draft.title, about: String::new(), text: String::new() };
        if let Some(Open::Item(app, id)) = here(&card_stub) {
            let _ = gio::Subprocess::newv(
                &[OsStr::new(&app), OsStr::new("open"), OsStr::new(&id)],
                gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
            );
            self.put_away();
        }
    }

    fn submit_edited_draft(self: &Rc<Self>, send_now: bool) {
        let buffer = self.draft_editor.buffer();
        let edited = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false).trim().to_string();
        if edited.is_empty() || !self.has_question() {
            return;
        }
        let target = if self.active_drafts.borrow().len() > 1 {
            self.current_draft().map(|d| format!(" to {} ({} {})", d.title, d.app, d.id)).unwrap_or_default()
        } else {
            String::new()
        };
        self.draft_editing.set(false);
        self.draft_edit_box.set_visible(false);
        let reply = if send_now {
            format!("Update the draft{target} to this exact text and send it:\n\n{edited}")
        } else {
            format!("Update the draft{target} to this exact text and keep it as a draft (do not send):\n\n{edited}")
        };
        self.record_step_answer(Vec::new(), Some(reply));
    }

    /// What the capsule says: urgent red when asking or stuck, yellow while working.
    fn tell(&self) {
        if !self.away.get() {
            return;
        }
        let asking = self.has_question();
        let working = self.live.borrow().is_some() && !asking;
        let said = self.status.text();
        let words = if asking {
            "Asking you".to_string()
        } else if working {
            if said.is_empty() { "Writing…".to_string() } else { said.to_string() }
        } else if self.is_failed() {
            "Stuck".to_string()
        } else {
            "Stopped".to_string()
        };
        self.doing.set_text(&words);
        omui::set_class(&self.capsule_ghost, "working", working);
        omui::set_class(&self.capsule_ghost, "asking", !working);
        self.reach();
    }

    fn clear(self: &Rc<Self>) {
        self.at.set(None);
        *self.shown_lane.borrow_mut() = None;
        *self.selected_lane.borrow_mut() = None;
        self.failed.set(false);
        self.set_queue("", &[], &[]);
        self.set_cards(&[], &[]);
        self.set_steps(&[]);
        self.live_segments.borrow_mut().clear();
        self.set_label(&self.asked, "");
        self.set_segments(&[], false);
        self.set_note("", false);
        self.actions.borrow_mut().clear();
        self.clear_disambig();
        self.clear_question();
        self.render_lane_tabs();
        self.shape();
    }

    fn lane_exchanges_for(&self, lane: &str) -> Vec<Exchange> {
        let from_main: Vec<Exchange> = self.exchanges.borrow().iter().filter(|ex| ex.lane == lane).cloned().collect();
        if !from_main.is_empty() {
            return from_main;
        }
        self.lane_exchanges.borrow().get(lane).cloned().unwrap_or_default()
    }

    fn current_step_lane(&self) -> Option<String> {
        self.live_lane
            .borrow()
            .clone()
            .or_else(|| self.selected_lane.borrow().clone())
            .or_else(|| self.shown_lane.borrow().clone())
            .or_else(|| self.exchanges.borrow().last().map(|ex| ex.lane.clone()))
    }

    fn current_exchange(&self) -> Option<Exchange> {
        let at = self.at.get()?;
        let lane = self.current_step_lane()?;
        self.lane_exchanges_for(&lane).get(at).cloned()
    }

    /// Render the compact thread tab pills + `+` button at the top of the panel when 2+ threads are open
    /// and a thread (or multi-lane attention) is on screen.
    fn render_lane_tabs(self: &Rc<Self>) {
        let current = self.viewing_lane();
        let live_lane = self.live_lane.borrow().clone();
        let active_lanes = self.active_lanes.borrow();
        let unread_lanes = self.unread_lanes.borrow();
        let open_lanes = self.open_lanes.borrow();
        let panel_active = !self.has_disambig()
            && (self.at.get().is_some()
                || live_lane.is_some()
                || self.shown_lane.borrow().is_some()
                || self.selected_lane.borrow().is_some()
                || self.has_question()
                || active_lanes.len() + unread_lanes.len() >= 2);
        let tabs = if panel_active {
            attention_tabs(
                &self.session_lanes.borrow(),
                &active_lanes,
                &unread_lanes,
                &open_lanes,
                &self.exchanges.borrow(),
                current.as_deref(),
                live_lane.as_deref(),
            )
        } else {
            Vec::new()
        };
        drop((active_lanes, unread_lanes, open_lanes));
        if *self.lane_tabs_shown.borrow() == tabs {
            return;
        }
        while let Some(child) = self.lane_tabs.first_child() {
            self.lane_tabs.remove(&child);
        }
        for tab in &tabs {
            let pill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            pill.add_css_class("bar-lane-pill");
            if tab.active {
                pill.add_css_class("active");
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let dot = gtk::Label::builder().label("●").css_classes(["bar-lane-dot"]).valign(gtk::Align::Center).build();
            if tab.urgent {
                dot.add_css_class("urgent");
            } else if tab.working {
                dot.add_css_class("working");
            }
            dot.set_accessible_role(gtk::AccessibleRole::Presentation);
            let title =
                gtk::Label::builder().label(&tab.label).single_line_mode(true).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(24).build();
            row.append(&dot);
            row.append(&title);
            let button = gtk::Button::builder().child(&row).css_classes(["bar-lane-tab"]).focus_on_click(false).build();
            if tab.active {
                button.add_css_class("active");
            }
            button.update_property(&[Property::Label(&tab.label)]);
            let (this, lane_id) = (Rc::downgrade(self), tab.lane.clone());
            button.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.select_lane(&lane_id);
                }
            });
            let close_btn = gtk::Button::builder()
                .label("\u{d7}")
                .css_classes(["bar-lane-close"])
                .tooltip_text("Close thread (Ctrl+W)")
                .focus_on_click(false)
                .build();
            close_btn.update_property(&[Property::Label(&format!("Close {}", tab.label))]);
            let (this, lane_id) = (Rc::downgrade(self), tab.lane.clone());
            close_btn.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.close_lane_ui(&lane_id);
                }
            });
            let mid_click = gtk::GestureClick::builder().button(2).build();
            let (this, lane_id) = (Rc::downgrade(self), tab.lane.clone());
            mid_click.connect_released(move |_, _, _, _| {
                if let Some(this) = this.upgrade() {
                    this.close_lane_ui(&lane_id);
                }
            });
            pill.add_controller(mid_click);
            pill.append(&button);
            pill.append(&close_btn);
            self.lane_tabs.append(&pill);
        }
        if !tabs.is_empty() {
            let new_btn = gtk::Button::builder()
                .label("+")
                .css_classes(["bar-lane-new"])
                .tooltip_text("New conversation (Ctrl+N)")
                .focus_on_click(false)
                .build();
            new_btn.update_property(&[Property::Label("New conversation")]);
            let this = Rc::downgrade(self);
            new_btn.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.new_chat();
                }
            });
            self.lane_tabs.append(&new_btn);
        }
        self.lane_tabs.set_visible(!tabs.is_empty());
        *self.lane_tabs_shown.borrow_mut() = tabs;
    }

    /// Select thread by 0-based pill index (`Alt+1`..`Alt+9`).
    fn select_lane_index(self: &Rc<Self>, index: usize) {
        let current = self.viewing_lane();
        let live_lane = self.live_lane.borrow().clone();
        let order = rotatable_lanes(
            &self.session_lanes.borrow(),
            &self.active_lanes.borrow(),
            &self.unread_lanes.borrow(),
            &self.open_lanes.borrow(),
            current.as_deref(),
            live_lane.as_deref(),
        );
        if let Some(target) = order.get(index) {
            self.select_lane(target);
        }
    }

    /// Close the currently viewed conversation thread (`Ctrl+W` / `Ctrl+Shift+W`).
    fn close_viewed_lane(self: &Rc<Self>) {
        if let Some(lane) = self.viewing_lane() {
            self.close_lane_ui(&lane);
        }
    }

    /// Close `lane` (stopping it first on `ghostd` if still running) and move focus to the adjacent open thread,
    /// or reset to a clean composer when no other thread remains open.
    fn close_lane_ui(self: &Rc<Self>, lane: &str) {
        let current = self.viewing_lane();
        let live_lane = self.live_lane.borrow().clone();
        let order = rotatable_lanes(
            &self.session_lanes.borrow(),
            &self.active_lanes.borrow(),
            &self.unread_lanes.borrow(),
            &self.open_lanes.borrow(),
            current.as_deref(),
            live_lane.as_deref(),
        );
        let closing_viewed = current.as_deref() == Some(lane);
        let next_lane = if closing_viewed {
            order
                .iter()
                .position(|id| id == lane)
                .and_then(|idx| order.get(idx + 1).or_else(|| idx.checked_sub(1).and_then(|prev| order.get(prev))))
                .cloned()
        } else {
            None
        };

        if live_lane.as_deref() == Some(lane) {
            if let Some(ab) = self.live.borrow_mut().take() {
                ab.abort();
            }
            *self.live_lane.borrow_mut() = None;
        }
        let was_running = {
            let mut active = self.active_lanes.borrow_mut();
            let before = active.len();
            active.retain(|r| r.lane != lane);
            active.len() < before
        };
        if was_running || live_lane.as_deref() == Some(lane) {
            self.running_count.set(self.running_count.get().saturating_sub(1));
        }
        self.session_lanes.borrow_mut().retain(|id| id != lane);
        self.unread_lanes.borrow_mut().retain(|u| u.lane != lane);
        self.open_lanes.borrow_mut().retain(|o| o.lane != lane);

        if closing_viewed {
            if let Some(next) = next_lane {
                self.select_lane(&next);
            } else {
                self.clear();
                self.suppress_auto_show.set(true);
                if !self.away.get() {
                    self.entry.set_visible(true);
                    self.entry.grab_focus_without_selecting();
                }
            }
        } else {
            self.render_lane_tabs();
            self.shape();
        }

        let lane_owned = lane.to_string();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let res = api::call("POST", "/api/conversation/lanes/close".to_string(), Some(json!({ "lane": lane_owned, "stop": true }))).await;
            if let Err(err) = res {
                this.note(&err, true);
            }
            if this.live.borrow().is_none() {
                this.settle().await;
            }
        });
    }

    /// Rotate through open/active conversation threads via `Ctrl+Tab`/`Ctrl+Shift+Tab` or `Alt+Up`/`Alt+Down`.
    fn rotate_lane(self: &Rc<Self>, delta: isize) {
        let current = self.viewing_lane();
        let live_lane = self.live_lane.borrow().clone();
        let order = rotatable_lanes(
            &self.session_lanes.borrow(),
            &self.active_lanes.borrow(),
            &self.unread_lanes.borrow(),
            &self.open_lanes.borrow(),
            current.as_deref(),
            live_lane.as_deref(),
        );
        if order.is_empty() {
            return;
        }
        let target = match current.as_deref().and_then(|cur| order.iter().position(|id| id == cur)) {
            Some(idx) if order.len() >= 2 => {
                let len = order.len() as isize;
                let next = (idx as isize + delta).rem_euclid(len) as usize;
                order[next].clone()
            }
            Some(_) => return,
            None => {
                if delta < 0 {
                    order.last().cloned().unwrap()
                } else {
                    order[0].clone()
                }
            }
        };
        self.select_lane(&target);
    }

    /// Fetch an older open lane's history on demand when it is absent from the global recent transcript cache.
    fn fetch_and_show_older_lane(self: &Rc<Self>, lane: String) {
        let this = self.clone();
        let machine = self.machine.borrow().clone();
        glib::spawn_future_local(async move {
            match api::fetch_lane_transcript(lane.clone(), PAGE).await {
                Ok(page) => {
                    if *this.machine.borrow() != machine {
                        return;
                    }
                    let active_for_lane: Vec<Running> = this.active_lanes.borrow().iter().filter(|r| r.lane == lane).cloned().collect();
                    let exs = exchanges_of(&page, &active_for_lane);
                    if exs.is_empty() {
                        if this.selected_lane.borrow().as_deref() == Some(lane.as_str()) {
                            this.set_note("No messages in this thread yet.", false);
                            this.shape();
                        }
                        return;
                    }
                    let last_idx = exs.len() - 1;
                    let last_ex = exs[last_idx].clone();
                    this.lane_exchanges.borrow_mut().insert(lane.clone(), exs);
                    if this.selected_lane.borrow().as_deref() == Some(lane.as_str()) && this.live.borrow().is_none() {
                        this.at.set(Some(last_idx));
                        *this.shown_lane.borrow_mut() = Some(lane.clone());
                        this.seen.set(true);
                        this.present(&last_ex);
                        this.render_lane_tabs();
                        this.shape();
                    }
                }
                Err(err) => {
                    if this.selected_lane.borrow().as_deref() == Some(lane.as_str()) {
                        this.note(&err, true);
                    }
                }
            }
        });
    }

    /// Switch the panel to a conversation thread, keeping it selected across subsequent turns and marking only
    /// that thread read if it has a settled unread reply/error.
    fn select_lane(self: &Rc<Self>, lane: &str) {
        if self.live.borrow().is_some() {
            if self.live_lane.borrow().as_deref() == Some(lane) {
                return;
            }
            self.detach_live();
        }
        self.clear_disambig();
        let lane_exs = self.lane_exchanges_for(lane);
        let Some((idx, exchange)) = lane_exs.last().cloned().map(|ex| (lane_exs.len() - 1, ex)) else {
            *self.selected_lane.borrow_mut() = Some(lane.to_string());
            *self.shown_lane.borrow_mut() = Some(lane.to_string());
            self.at.set(None);
            self.seen.set(true);
            let title = self.open_lanes.borrow().iter().find(|o| o.lane == lane).map(|o| o.title.clone()).unwrap_or_else(|| lane.to_string());
            self.set_label(&self.asked, &format_asked_display(&title));
            self.set_segments(&[], false);
            self.set_note("Loading thread…", false);
            self.render_lane_tabs();
            self.shape();
            self.fetch_and_show_older_lane(lane.to_string());
            return;
        };
        self.at.set(Some(idx));
        *self.shown_lane.borrow_mut() = Some(lane.to_string());
        *self.selected_lane.borrow_mut() = Some(lane.to_string());
        self.seen.set(true);
        self.set_note("", false);
        self.present(&exchange);
        let lane_q = self.active_lanes.borrow().iter().find(|r| r.lane == lane).and_then(|r| r.question.clone().map(|q| (q, r.drafts.clone())));
        if let Some((question, drafts)) = lane_q {
            self.show_question(question);
            self.set_drafts(drafts);
        } else {
            self.clear_question();
        }
        let mark_body = if !exchange.running {
            self.unread_lanes.borrow().iter().find(|u| u.lane == lane).map(|u| json!({ "lane": lane, "readThrough": u.updated_at }))
        } else {
            None
        };
        if mark_body.is_some() {
            self.unread_lanes.borrow_mut().retain(|u| u.lane != lane);
        }
        self.render_lane_tabs();
        self.shape();
        self.ensure_events();
        if let Some(body) = mark_body {
            glib::spawn_future_local(async move {
                let _ = api::call("PUT", "/api/conversation/read".to_string(), Some(body)).await;
            });
        }
    }

    /// The lane id of the currently viewed exchange if it is still running in the background.
    fn viewed_running_lane(&self) -> Option<String> {
        self.current_exchange().filter(|ex| ex.running).map(|ex| ex.lane)
    }

    /// An exchange of the conversation on screen: what was asked and either its live status (while running)
    /// or what the ghost said (a failure marked as one).
    fn present(self: &Rc<Self>, exchange: &Exchange) {
        if exchange.running {
            self.failed.set(false);
            self.set_label(&self.asked, &format_asked_display(&exchange.asked));
            self.set_segments(&exchange.segments, true);
            self.set_drafts(exchange.drafts.clone());
            self.set_cards(&[], &[]);
            self.set_note(&running_note(exchange), false);
            self.set_queue(&exchange.lane, &exchange.queued, &exchange.steering);
            self.shape();
            return;
        }
        self.set_drafts(Vec::new());
        self.set_queue("", &[], &[]);
        self.failed.set(exchange.failed);
        self.set_label(&self.asked, &format_asked_display(&exchange.asked));
        self.set_segments(&exchange.segments, false);
        self.set_cards(&exchange.sources, &exchange.also);
        self.set_note("", false);
        self.offer_sign_in_for(exchange.failed.then_some(exchange.said.as_str()));
        self.shape();
    }

    /// Citation pills under the answer: compact wrapping chips under a quiet top divider so they never resemble
    /// `ask_question` option rows. Hover shows sender/date/snippet; clicking opens the local file or app item.
    fn set_cards(self: &Rc<Self>, cards: &[Card], also: &[Card]) {
        let local = self.machine.borrow().is_none();
        {
            let mut shown = self.shown_cards.borrow_mut();
            if shown.2 == local && shown.0.as_slice() == cards && shown.1.as_slice() == also {
                return;
            }
            shown.0.clear();
            shown.0.extend_from_slice(cards);
            shown.1.clear();
            shown.1.extend_from_slice(also);
            shown.2 = local;
        }
        omui::clear(&self.sources);
        if cards.is_empty() {
            self.sources.set_visible(false);
            return;
        }
        let tooltip_of = |card: &Card| -> String {
            let mut tip = card.title.clone();
            if !card.about.is_empty() {
                tip.push_str(" · ");
                tip.push_str(&card.about);
            }
            if !card.text.is_empty() {
                tip.push('\n');
                tip.push_str(&card.text);
            }
            tip
        };
        let chip_of = |card: &Card| -> gtk::Widget {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let kind = gtk::Label::builder().label(glyph(card)).valign(gtk::Align::Center).css_classes(["bar-source-kind"]).build();
            kind.set_accessible_role(gtk::AccessibleRole::Presentation);
            let title = gtk::Label::builder()
                .label(&card.title)
                .single_line_mode(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(28)
                .css_classes(["bar-source-title"])
                .build();
            row.append(&kind);
            row.append(&title);
            let tip = tooltip_of(card);
            match local.then(|| here(card)).flatten() {
                Some(open) => {
                    let arrow = gtk::Label::builder().label("↗").valign(gtk::Align::Center).css_classes(["bar-source-arrow"]).build();
                    arrow.set_accessible_role(gtk::AccessibleRole::Presentation);
                    row.append(&arrow);
                    let button = gtk::Button::builder().child(&row).css_classes(["bar-source-pill"]).tooltip_text(&tip).focus_on_click(false).build();
                    button.update_property(&[Property::Label(&card.title)]);
                    button.connect_clicked(move |_| match &open {
                        Open::File(uri) => {
                            if let Some(safe) = safe_local_file_uri(uri, false, false) {
                                let _ = gtk::gio::AppInfo::launch_default_for_uri(&safe, gtk::gio::AppLaunchContext::NONE);
                            }
                        }
                        // The app's own command, given the item and nothing else: no shell reads either.
                        Open::Item(app, id) => {
                            let _ = gio::Subprocess::newv(
                                &[OsStr::new(app), OsStr::new("open"), OsStr::new(id)],
                                gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
                            );
                        }
                    });
                    button.upcast()
                }
                None => {
                    row.add_css_class("bar-source-pill");
                    row.set_tooltip_text(Some(&tip));
                    row.upcast()
                }
            }
        };
        let make_flow = |items: &[Card]| -> gtk::FlowBox {
            let flow = gtk::FlowBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .homogeneous(false)
                .row_spacing(6)
                .column_spacing(6)
                .max_children_per_line(8)
                .css_classes(["bar-source-flow"])
                // As wide as its pills, so a line's spare width is not shared out between them as gaps.
                .halign(gtk::Align::Start)
                .build();
            for card in items {
                let child = gtk::FlowBoxChild::builder().child(&chip_of(card)).focusable(false).build();
                child.set_halign(gtk::Align::Start);
                flow.append(&child);
            }
            flow
        };
        self.sources.append(&make_flow(cards));
        // The rest is folded under a quiet disclosure row.
        if !also.is_empty() {
            let rest = make_flow(also);
            rest.add_css_class("bar-source-rest");
            let label = format!("and {} more looked at", also.len());
            let fold = gtk::Expander::builder().label(&label).child(&rest).css_classes(["bar-source-also"]).build();
            let this = Rc::downgrade(self);
            fold.connect_expanded_notify(move |_| {
                if let Some(this) = this.upgrade() {
                    this.fit_panel();
                }
            });
            self.sources.append(&fold);
        }
        self.sources.set_visible(true);
    }

    fn cards(self: &Rc<Self>, cards: &[Card], also: &[Card]) {
        self.set_cards(cards, also);
        self.shape();
    }

    fn reset_copy_button(&self) {
        if !self.copy_copied.replace(false) {
            return;
        }
        self.copied_gen.set(self.copied_gen.get().wrapping_add(1));
        self.copy_button.set_icon_name(omui::icons::name::COPY);
        self.copy_button.remove_css_class("copied");
        self.copy_button.update_property(&[Property::Label("Copy")]);
    }

    fn copy(self: &Rc<Self>) {
        let answer = self.copyable.borrow().trim().to_string();
        if answer.is_empty() {
            return;
        }
        self.window.clipboard().set_text(&answer);
        let ticket = self.copied_gen.get().wrapping_add(1);
        self.copied_gen.set(ticket);
        self.copy_copied.set(true);
        self.copy_button.set_icon_name(omui::icons::name::CHECK);
        self.copy_button.add_css_class("copied");
        self.copy_button.update_property(&[Property::Label("Copied")]);
        let this = Rc::downgrade(self);
        glib::timeout_add_local_once(COPIED_FOR, move || {
            let Some(this) = this.upgrade() else { return };
            if this.copied_gen.get() == ticket {
                this.reset_copy_button();
            }
        });
    }

    fn set_label(&self, label: &gtk::Label, text: &str) {
        if label.text().as_str() != text {
            label.set_text(text);
        }
        let visible = !text.is_empty();
        if label.get_visible() != visible {
            label.set_visible(visible);
        }
    }

    /// The panel is there while anything is in it; both footers reflect the current state.
    fn shape(&self) {
        let live = self.live.borrow().is_some();
        let asking = self.has_question();
        let disambig = self.has_disambig();
        let options_visible = self.options.get_visible();
        let multi_select = self.is_multi_select();
        let lane_turns = self.current_step_lane().map_or(0, |lane| self.lane_exchanges_for(&lane).len());
        let at = self.at.get();
        let open_count = rotatable_lanes(
            &self.session_lanes.borrow(),
            &self.active_lanes.borrow(),
            &self.unread_lanes.borrow(),
            &self.open_lanes.borrow(),
            self.viewing_lane().as_deref(),
            self.live_lane.borrow().as_deref(),
        )
        .len();

        // Prompt footer: active model on the left, one non-obvious cue + dictation mic on the right.
        let viewing_running = self.viewed_running_lane().is_some();
        let hint = prompt_hint(live, viewing_running, options_visible, multi_select, disambig, lane_turns, at, self.running_count.get(), open_count);
        self.set_label(&self.hints, &hint);
        let has_model = !self.model.text().is_empty();
        self.model.set_visible(has_model);
        self.model_button.set_visible(has_model);
        self.prompt_meta.set_visible(has_model || self.hints.get_visible() || self.microphone.is_some() || self.capture_button.is_some());

        // Answer panel footer: per-thread turn counter on the left while stepping, Copy button on the right on settled answers.
        let counter = turn_counter(at, lane_turns);
        self.set_label(&self.turn_counter, &counter);
        let can_copy = !live && !viewing_running && !asking && !disambig && !options_visible && !self.copyable.borrow().trim().is_empty();
        self.copy_button.set_visible(can_copy);
        self.panel_footer.set_visible(self.turn_counter.get_visible() || can_copy);

        // The ghost and prompt frame share the widget's colours: urgent red while asking, yellow while working.
        let is_asking = asking || disambig;
        let is_working = (live || self.running_count.get() > 0) && !is_asking;
        omui::set_class(&self.ghost, "asking", is_asking);
        omui::set_class(&self.ghost, "working", is_working);
        omui::set_class(&self.prompt, "asking", is_asking);
        omui::set_class(&self.prompt, "working", is_working);
        // A failure looks like one: what went wrong, on screen now or as the turn left it.
        omui::set_class(&self.panel, "failed", self.is_failed());
        let any = [
            self.lane_tabs.upcast_ref::<gtk::Widget>(),
            self.asked.upcast_ref(),
            self.scroll.upcast_ref(),
            self.steps_box.upcast_ref(),
            self.status.upcast_ref(),
            self.queue.upcast_ref(),
            self.sources.upcast_ref(),
            self.question_header.upcast_ref(),
            self.draft_box.upcast_ref(),
            self.options.upcast_ref(),
        ]
        .iter()
        .any(|widget| widget.get_visible());
        // The capsule stands for all of it.
        self.panel.set_visible(any && !self.away.get());
        if any && !self.away.get() {
            self.fit_panel();
        }
    }

    fn fill_work_summary(expander: &gtk::Expander, summary_box: &gtk::Box, steps: &[WorkStep]) {
        omui::clear(summary_box);
        let (summary_text, answer_text) = work_summary_parts(steps);
        let summary_label = gtk::Label::builder()
            .label(&summary_text)
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .css_classes(["bar-work-summary"])
            .build();
        summary_box.append(&summary_label);
        if let Some(answer) = answer_text {
            let answer_label = gtk::Label::builder()
                .label(&answer)
                .single_line_mode(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .xalign(0.0)
                .css_classes(["bar-work-answer"])
                .build();
            summary_box.append(&answer_label);
        }
        omui::set_class(expander, "failed", steps.iter().any(|s| s.failed));
    }

    fn fill_work_body(body: &gtk::Box, steps: &[WorkStep]) {
        omui::clear(body);
        for step in steps {
            let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
            row.add_css_class("bar-work-step");
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let (glyph_text, glyph_cls) = if step.failed {
                ("✗", "step-failed")
            } else if step.running {
                ("▸", "step-active")
            } else {
                match step.kind {
                    WorkKind::Thinking => ("·", "step-pending"),
                    WorkKind::Ask => ("?", "step-active"),
                    WorkKind::Notice => ("▸", "step-active"),
                    _ => ("✓", "step-done"),
                }
            };
            let glyph = gtk::Label::builder().label(glyph_text).valign(gtk::Align::Start).css_classes(["bar-work-glyph", glyph_cls]).build();
            glyph.set_accessible_role(gtk::AccessibleRole::Presentation);
            let label = gtk::Label::builder()
                .label(&step.label)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .selectable(true)
                .css_classes(["bar-work-step-label"])
                .build();
            if step.failed {
                label.add_css_class("step-failed");
            }
            head.append(&glyph);
            head.append(&label);
            row.append(&head);
            let clipped = clip_work_detail(&step.detail);
            if !clipped.is_empty() {
                let detail = gtk::Label::builder()
                    .label(&clipped)
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .selectable(true)
                    .css_classes([if step.kind == WorkKind::Thinking || step.kind == WorkKind::Ask {
                        "bar-work-detail-prose"
                    } else {
                        "bar-work-detail"
                    }])
                    .build();
                row.append(&detail);
            }
            body.append(&row);
        }
    }

    fn set_segments(self: &Rc<Self>, segments: &[AnswerSegment], stick_bottom: bool) {
        let local = self.machine.borrow().is_none();
        let shown = visible_segments(segments);
        let segments = &shown;
        let mut rendered = self.rendered_segments.borrow_mut();
        let mut changed = false;

        let mut i = 0usize;
        while i < segments.len() && i < rendered.len() {
            match (&segments[i], &mut rendered[i]) {
                (AnswerSegment::Text(next_md), RenderedSegment::Text { container, blocks, raw }) => {
                    if raw != next_md {
                        changed |= md::render(container, blocks, next_md, local);
                        *raw = next_md.clone();
                    }
                    i += 1;
                }
                (AnswerSegment::Work(next_steps), RenderedSegment::Work { expander, summary_box, body, steps, body_dirty }) => {
                    if *steps.borrow() != *next_steps {
                        Self::fill_work_summary(expander, summary_box, next_steps);
                        *steps.borrow_mut() = next_steps.clone();
                        if expander.is_expanded() {
                            Self::fill_work_body(body, next_steps);
                            body_dirty.set(false);
                        } else {
                            body_dirty.set(true);
                        }
                        changed = true;
                    }
                    i += 1;
                }
                _ => break,
            }
        }

        if i < rendered.len() {
            changed = true;
            for old in rendered.drain(i..) {
                match old {
                    RenderedSegment::Text { container, .. } => self.said.remove(&container),
                    RenderedSegment::Work { expander, .. } => self.said.remove(&expander),
                }
            }
        }

        for seg in &segments[i..] {
            changed = true;
            match seg {
                AnswerSegment::Text(next_md) => {
                    let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
                    let mut blocks = Vec::new();
                    md::render(&container, &mut blocks, next_md, local);
                    self.said.append(&container);
                    rendered.push(RenderedSegment::Text { container, blocks, raw: next_md.clone() });
                }
                AnswerSegment::Work(next_steps) => {
                    let summary_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
                    body.add_css_class("bar-work-body");
                    let expander =
                        gtk::Expander::builder().label_widget(&summary_box).child(&body).css_classes(["bar-work"]).focus_on_click(false).build();
                    Self::fill_work_summary(&expander, &summary_box, next_steps);
                    let steps_ref = Rc::new(RefCell::new(next_steps.clone()));
                    let body_dirty = Rc::new(Cell::new(true));
                    let this = Rc::downgrade(self);
                    let body_cb = body.clone();
                    let steps_cb = steps_ref.clone();
                    let dirty_cb = body_dirty.clone();
                    expander.connect_expanded_notify(move |exp| {
                        if exp.is_expanded() && dirty_cb.replace(false) {
                            Self::fill_work_body(&body_cb, &steps_cb.borrow());
                        }
                        if let Some(this) = this.upgrade() {
                            this.fit_panel();
                        }
                    });
                    self.said.append(&expander);
                    rendered.push(RenderedSegment::Work { expander, summary_box, body, steps: steps_ref, body_dirty });
                }
            }
        }
        drop(rendered);

        if changed {
            let prose = prose_of(segments);
            if self.copyable.borrow().as_str() != prose.as_str() {
                *self.copyable.borrow_mut() = prose;
            }
        }
        self.reset_copy_button();
        let visible = !segments.is_empty();
        if self.scroll.get_visible() != visible {
            self.scroll.set_visible(visible);
        }
        if changed && visible && !self.scroll_pending.replace(true) {
            let this = Rc::downgrade(self);
            glib::idle_add_local_once(move || {
                let Some(this) = this.upgrade() else { return };
                this.scroll_pending.set(false);
                let adjustment = this.scroll.vadjustment();
                adjustment.set_value(if stick_bottom { adjustment.upper() } else { 0.0 });
            });
        }
    }

    /// What the ghost has said and worked through in the active turn, scoped to the current question while one is open.
    fn say_live(self: &Rc<Self>) {
        if self.has_question()
            && let Some(q_said) = self.live_question_said.borrow().as_deref()
        {
            let trimmed = q_said.trim();
            let segments = if trimmed.is_empty() { Vec::new() } else { vec![AnswerSegment::Text(trimmed.to_string())] };
            self.set_segments(&segments, true);
            self.shape();
            return;
        }
        let segs = self.live_segments.borrow();
        let start = self.live_question_from.get().min(segs.len());
        let segments = segs[start..].to_vec();
        drop(segs);
        self.set_segments(&segments, true);
        self.shape();
    }

    fn set_note(&self, text: &str, failed: bool) -> bool {
        if self.status.text() == text && self.status.has_css_class("error") == failed {
            return false;
        }
        omui::set_class(&self.status, "error", failed);
        self.set_label(&self.status, text);
        true
    }

    /// The rows of what waits behind the running exchange on screen: each with Steer, until it is steered.
    fn set_queue(self: &Rc<Self>, lane: &str, queued: &[String], steering: &[String]) {
        let shown = (lane.to_string(), queued.to_vec(), steering.to_vec());
        if *self.queue_shown.borrow() == shown {
            return;
        }
        omui::clear(&self.queue);
        for text in queued {
            let steered = steering.contains(text);
            let label = queued_label(text, steered);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let words = gtk::Label::builder().label(&label).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
            row.append(&words);
            if !steered {
                let button = gtk::Button::builder().label("Steer").css_classes(["chip"]).focus_on_click(false).build();
                button.set_tooltip_text(Some("Send this into the running turn now"));
                button.update_property(&[Property::Label(&format!("Steer: {text}"))]);
                let (this, lane, text) = (Rc::downgrade(self), lane.to_string(), text.clone());
                button.connect_clicked(move |_| {
                    if let Some(this) = this.upgrade() {
                        this.steer(&lane, &text);
                    }
                });
                row.append(&button);
            }
            self.queue.append(&row);
        }
        self.queue.set_visible(!queued.is_empty());
        *self.queue_shown.borrow_mut() = shown;
    }

    /// Steer a queued message into the running turn it waits behind. What answers may take none mid-turn: it says
    /// so, and the message stays queued.
    fn steer(self: &Rc<Self>, lane: &str, text: &str) {
        let body = json!({ "text": text, "lane": lane });
        let this = self.clone();
        glib::spawn_future_local(async move {
            match api::call("POST", "/api/conversation/steer".to_string(), Some(body)).await {
                Ok(_) => this.settle().await,
                Err(error) => this.note(&error, false),
            }
        });
    }

    fn note(&self, text: &str, failed: bool) {
        if !self.set_note(text, failed) {
            return;
        }
        self.shape();
        self.tell();
    }

    /// Display turn `to` within `lane`, keep `lane` selected for subsequent turns, and keep `/api/events` SSE subscribed.
    fn show_step(self: &Rc<Self>, lane: &str, to: usize, trigger_settle: bool) {
        let lane_exs = self.lane_exchanges_for(lane);
        let Some(exchange) = lane_exs.get(to).cloned() else { return };
        let is_running = exchange.running;
        self.at.set(Some(to));
        *self.shown_lane.borrow_mut() = Some(lane.to_string());
        *self.selected_lane.borrow_mut() = Some(lane.to_string());
        self.seen.set(true);
        self.set_steps(&[]);
        self.clear_disambig();
        self.set_note("", false);
        self.present(&exchange);
        let lane_q = is_running
            .then(|| self.active_lanes.borrow().iter().find(|r| r.lane == lane).and_then(|r| r.question.clone().map(|q| (q, r.drafts.clone()))))
            .flatten();
        if let Some((question, drafts)) = lane_q {
            self.show_question(question);
            self.set_drafts(drafts);
        } else {
            self.clear_question();
        }
        self.render_lane_tabs();
        self.shape();
        if trigger_settle || is_running {
            self.ensure_events();
            let this = self.clone();
            glib::spawn_future_local(async move { this.settle().await });
        }
    }

    /// Back (`-1`) or on (`1`) one turn strictly within the current conversation (never jumping across threads).
    /// Past the last turn clears back to a fresh unpinned composer. Stepping back while a turn streams live
    /// detaches the foreground stream (leaving the turn running on `ghostd`) so the owner can browse earlier
    /// turns of this thread and step Down back to the running turn anytime.
    fn step(self: &Rc<Self>, by: isize) {
        let (detached_live, detached_lane) = if self.live.borrow().is_some() {
            if by >= 0 {
                return;
            }
            let lane = self.live_lane.borrow().clone().or_else(|| self.shown_lane.borrow().clone()).unwrap_or_else(|| "main".to_string());
            if self.lane_exchanges_for(&lane).is_empty() {
                if self.last_transcript.borrow().is_some() {
                    return;
                }
                self.detach_live();
                self.set_steps(&[]);
                self.clear_question();
                *self.shown_lane.borrow_mut() = Some(lane.clone());
                *self.selected_lane.borrow_mut() = Some(lane.clone());
                if self.running_count.get() == 0 {
                    self.running_count.set(1);
                }
                let this = self.clone();
                glib::spawn_future_local(async move {
                    this.settle().await;
                    if this.live.borrow().is_none() && this.at.get().is_none() {
                        let lane_exs = this.lane_exchanges_for(&lane);
                        let count = lane_exs.len();
                        let target = match lane_exs.last() {
                            Some(last) if last.running && count >= 2 => Some(count - 2),
                            Some(_) => count.checked_sub(1),
                            None => None,
                        };
                        if let Some(idx) = target {
                            this.show_step(&lane, idx, false);
                        }
                    }
                });
                return;
            }
            self.detach_live();
            self.set_steps(&[]);
            self.clear_question();
            if self.running_count.get() == 0 {
                self.running_count.set(1);
            }
            (true, Some(lane))
        } else {
            (false, None)
        };
        let Some(lane) = detached_lane.or_else(|| self.current_step_lane()) else { return };
        let lane_exs = self.lane_exchanges_for(&lane);
        let count = lane_exs.len();
        // From the end of a thread, Up opens its latest turn — unless that latest turn is ALREADY visible on screen
        // and an earlier turn exists in this same thread, in which case one Up steps straight to the prior turn.
        let to = match self.at.get() {
            Some(at) => at.checked_add_signed(by),
            None if by < 0 => {
                let showing_last = !detached_live
                    && count >= 2
                    && lane_exs.last().is_some_and(|last| {
                        self.shown_lane.borrow().as_deref() == Some(last.lane.as_str())
                            && !self.asked.text().is_empty()
                            && self.asked.text().as_str() == format_asked_display(&last.asked)
                    });
                if showing_last { Some(count - 2) } else { count.checked_sub(1) }
            }
            None => None,
        };
        match to.filter(|to| *to < count) {
            Some(to) => self.show_step(&lane, to, detached_live),
            None if by > 0 && self.at.get().is_some() => self.clear(),
            None => {}
        }
    }

    /// The conversation as the log has it, and the ghost's open question: the last thing it said, with the
    /// answers it offers under it, the one it recommends first and marked. Any other answer is typed into the
    /// prompt, once the bar is summoned.
    async fn settle(self: &Rc<Self>) {
        if self.live.borrow().is_some() {
            return;
        }
        struct SettleGuard(Rc<Bar>);
        impl Drop for SettleGuard {
            fn drop(&mut self) {
                let remaining = self.0.settle_in_flight.get().saturating_sub(1);
                self.0.settle_in_flight.set(remaining);
                if remaining == 0
                    && self.0.settle_again.replace(false)
                    && self.0.window.is_visible()
                    && !self.0.away.get()
                    && self.0.live.borrow().is_none()
                {
                    let next = self.0.clone();
                    glib::spawn_future_local(async move { next.settle().await });
                }
            }
        }
        self.settle_in_flight.set(self.settle_in_flight.get().saturating_add(1));
        let _guard = SettleGuard(self.clone());
        let ticket = self.settle_gen.get().wrapping_add(1);
        self.settle_gen.set(ticket);
        let cached_end = self.transcript_cache.borrow().as_ref().map(|c| (c.machine.clone(), c.loaded_end()));
        // Nothing on this machine could answer: the owner's other machines are asked for a ghost instead.
        let settled = match api::settle(PAGE, cached_end).await {
            api::SettleResult::Wanting => {
                self.stop_events();
                *self.transcript_cache.borrow_mut() = None;
                self.lane_exchanges.borrow_mut().clear();
                if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
                    return;
                }
                // The sign-ins at once; the owner's ghosts on other machines join them, first, once they answer.
                self.offer(Ok(Vec::new()));
                let found = api::others().await;
                if self.settle_gen.get() == ticket && self.live.borrow().is_none() {
                    self.offer(found);
                }
                return;
            }
            api::SettleResult::Ready(settled) => *settled,
        };
        if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
            return;
        }
        if *self.machine.borrow() != settled.machine {
            self.lane_exchanges.borrow_mut().clear();
        }
        *self.machine.borrow_mut() = settled.machine.clone();
        // A ghost here whose models are all signed out or missing: the ways in, while nothing else is on screen.
        let ways = if settled.machine.is_none() { ways_in_for(&settled.ghost) } else { Vec::new() };
        *self.ghost_info.borrow_mut() = settled.ghost.clone();
        let model = model_named(&settled.ghost);
        if self.model.text().as_str() != model {
            self.model.set_text(&model);
        }
        if self.switcher.get_visible() {
            self.render_switcher();
        }
        let transcript = match settled.transcript {
            Ok(api::TranscriptUpdate::Full(page)) => {
                let mut cache = api::TranscriptCache::default();
                cache.replace_from_full(settled.machine.clone(), &page);
                *self.transcript_cache.borrow_mut() = Some(cache);
                page
            }
            Ok(api::TranscriptUpdate::Delta(delta)) => {
                let mut slot = self.transcript_cache.borrow_mut();
                if let Some(cache) = slot.as_mut()
                    && cache.apply_delta(&delta, PAGE)
                {
                    cache.to_transcript_json()
                } else {
                    *slot = None;
                    self.settle_again.set(true);
                    return;
                }
            }
            Ok(api::TranscriptUpdate::Unchanged) => match self.transcript_cache.borrow().as_ref() {
                Some(cache) => cache.to_transcript_json(),
                None => {
                    self.settle_again.set(true);
                    return;
                }
            },
            Err(error) => {
                // Why the daemon cannot be asked, until the bar is put away: summoned again, it asks again.
                *self.transcript_cache.borrow_mut() = None;
                self.seen.set(true);
                return self.note(&error, true);
            }
        };
        let active_lanes = active_lanes_of(settled.conversation.as_ref());
        let unread_lanes = unread_lanes_of(settled.conversation.as_ref());
        let open_lanes = open_lanes_of(settled.conversation.as_ref());
        *self.active_lanes.borrow_mut() = active_lanes.clone();
        *self.unread_lanes.borrow_mut() = unread_lanes.clone();
        *self.open_lanes.borrow_mut() = open_lanes.clone();
        {
            let live_now = self.live_lane.borrow().clone();
            self.session_lanes.borrow_mut().retain(|id| {
                live_now.as_deref() == Some(id.as_str())
                    || active_lanes.iter().any(|r| r.lane == *id)
                    || unread_lanes.iter().any(|u| u.lane == *id)
                    || open_lanes.iter().any(|o| o.lane == *id)
            });
        }
        if self.window.is_visible() && !self.away.get() {
            let mut session = self.session_lanes.borrow_mut();
            for running in &active_lanes {
                if !session.iter().any(|l| l == &running.lane) {
                    session.push(running.lane.clone());
                }
            }
            for unread in &unread_lanes {
                if !session.iter().any(|l| l == &unread.lane) {
                    session.push(unread.lane.clone());
                }
            }
        }
        let read_through = transcript["readThrough"].as_str().map(str::to_string);
        let last_entry_id =
            transcript["messages"].as_array().and_then(|msgs| msgs.last()).and_then(|msg| msg["entryId"].as_str()).map(str::to_string);
        let transcript_key = TranscriptStamp {
            machine: settled.machine,
            total: transcript["total"].as_u64().unwrap_or(0),
            read_through: read_through.clone(),
            last_entry_id,
            active: active_lanes.clone(),
            unread: unread_lanes.clone(),
            open: open_lanes.clone(),
        };
        let mut updated_exchanges = false;
        if self.last_transcript.borrow().as_ref() != Some(&transcript_key) {
            let prev_anchor = self.current_exchange().map(|ex| (ex.id, ex.lane, ex.asked));
            let next = exchanges_of(&transcript, &active_lanes);
            *self.exchanges.borrow_mut() = next;
            // Drop cached older-lane entries if the global recent page now holds fresh messages for them.
            {
                let present_lanes: HashSet<String> = self.exchanges.borrow().iter().map(|ex| ex.lane.clone()).collect();
                self.lane_exchanges.borrow_mut().retain(|lane, _| !present_lanes.contains(lane));
            }
            if let Some((prev_id, prev_lane, prev_asked)) = prev_anchor {
                let lane_exs = self.lane_exchanges_for(&prev_lane);
                self.at.set(relocate_exchange(&lane_exs, &prev_id, &prev_lane, &prev_asked));
            }
            *self.last_transcript.borrow_mut() = Some(transcript_key);
            updated_exchanges = true;
        }
        let live_question = settled.conversation.as_ref().and_then(|c| OwnerQuestion::from_json(&c["question"]));
        let bg_running = settled.conversation.as_ref().and_then(|c| c["runningCount"].as_u64()).unwrap_or(0) as usize;
        self.running_count.set(bg_running);
        if self.has_disambig() {
            self.shape();
            self.ensure_events();
            return;
        }
        // Keep a viewed exchange live (e.g. a still-running background turn updating its doing line or finishing).
        if updated_exchanges && self.at.get().is_some() {
            if let Some(exchange) = self.current_exchange() {
                self.present(&exchange);
            } else {
                self.clear();
            }
        }
        let visible_now = self.window.is_visible() && !self.away.get();
        let unread = visible_now && settled.conversation.as_ref().is_some_and(|c| c["unread"] == true);
        let suppress = self.suppress_auto_show.replace(false);
        let pending_lane = self.pending_lane.borrow_mut().take();
        let finished_live_lane = self.last_live_lane.borrow_mut().take();
        let shown_latest = !self.live_segments.borrow().is_empty() || self.status.has_css_class("error");
        let mut mark_read_body: Option<(Option<String>, Option<String>)> = None;

        // 1. Resolve explicit `--lane` / hover-menu click BEFORE deciding which lane's question to show,
        //    so another lane's open question never flashes over the thread the owner clicked.
        if let Some(target_lane) = pending_lane {
            *self.selected_lane.borrow_mut() = Some(target_lane.clone());
            *self.shown_lane.borrow_mut() = Some(target_lane.clone());
            let lane_exs = self.lane_exchanges_for(&target_lane);
            if let Some(exchange) = lane_exs.last().cloned() {
                self.at.set(Some(lane_exs.len() - 1));
                self.seen.set(true);
                self.present(&exchange);
                if visible_now
                    && !exchange.running
                    && let Some(u) = unread_lanes.iter().find(|u| u.lane == target_lane)
                {
                    mark_read_body = Some((Some(target_lane), Some(u.updated_at.clone())));
                }
            } else {
                self.at.set(None);
                self.seen.set(true);
                let title = open_lanes.iter().find(|o| o.lane == target_lane).map(|o| o.title.as_str()).unwrap_or(&target_lane);
                self.set_label(&self.asked, &format_asked_display(title));
                self.set_segments(&[], false);
                self.set_note("Loading thread…", false);
                self.fetch_and_show_older_lane(target_lane);
            }
        } else if let Some(live_lane) = finished_live_lane {
            *self.shown_lane.borrow_mut() = Some(live_lane.clone());
            // Sync finalized segments & sources from the settled transcript without collapsing expanded work rows.
            if let Some(ex) = self.lane_exchanges_for(&live_lane).into_iter().rev().find(|ex| !ex.running)
                && !ex.segments.is_empty()
            {
                self.set_segments(&ex.segments, true);
                self.set_cards(&ex.sources, &ex.also);
            }
            if visible_now && shown_latest {
                if let Some(u) = unread_lanes.iter().find(|u| u.lane == live_lane) {
                    mark_read_body = Some((Some(live_lane), Some(u.updated_at.clone())));
                } else if unread {
                    mark_read_body = Some((Some(live_lane), read_through.clone()));
                }
            }
        } else if !suppress && self.at.get().is_none() && self.selected_lane.borrow().is_none() && live_question.is_some() {
            // Fresh summon while a background turn is asking: show the asking lane's context and pin `at`
            // onto its running exchange so Ctrl+C stops it and answering keeps tracking it.
            let q_lane = live_question
                .as_ref()
                .and_then(|question| active_lanes.iter().find(|r| r.question_id() == Some(question.id.as_str())).map(|r| r.lane.as_str()));
            let target_lane = q_lane.map(str::to_string).or_else(|| self.exchanges.borrow().last().map(|ex| ex.lane.clone()));
            if let Some(lane) = target_lane {
                let lane_exs = self.lane_exchanges_for(&lane);
                if let Some(ex) = lane_exs.last().cloned() {
                    let needs_context = self.asked.text().is_empty() || self.shown_lane.borrow().as_deref() != Some(lane.as_str());
                    if needs_context {
                        *self.shown_lane.borrow_mut() = Some(lane);
                        self.set_label(&self.asked, &format_asked_display(&ex.asked));
                        self.seen.set(true);
                    }
                    if ex.running {
                        self.at.set(Some(lane_exs.len() - 1));
                    }
                    self.set_segments(&ex.segments, true);
                }
            }
        } else if !suppress && unread && self.at.get().is_none() && self.selected_lane.borrow().is_none() && !shown_latest {
            // Summoned to an unread reply or failure (ordered by completion time, preferring settled lanes over running-only).
            let pick_unread = unread_lanes.iter().find(|u| !active_lanes.iter().any(|r| r.lane == u.lane)).or_else(|| unread_lanes.first());
            let chosen = pick_unread
                .and_then(|u| self.lane_exchanges_for(&u.lane).into_iter().last().map(|ex| (ex, Some(u.clone()))))
                .or_else(|| self.exchanges.borrow().last().cloned().map(|ex| (ex, None)));
            if let Some((exchange, unread_info)) = chosen {
                self.present(&exchange);
                *self.shown_lane.borrow_mut() = Some(exchange.lane.clone());
                self.seen.set(true);
                if !exchange.running {
                    let rt = unread_info.map(|u| u.updated_at).or_else(|| read_through.clone());
                    mark_read_body = Some((Some(exchange.lane), rt));
                }
            }
        } else if visible_now && self.at.get().is_some() {
            if let Some(ex) = self.current_exchange()
                && !ex.running
                && let Some(u) = unread_lanes.iter().find(|u| u.lane == ex.lane)
            {
                mark_read_body = Some((Some(ex.lane), Some(u.updated_at.clone())));
            }
        } else if unread
            && shown_latest
            && let Some(lane) = self.shown_lane.borrow().clone()
            && let Some(u) = unread_lanes.iter().find(|u| u.lane == lane)
        {
            mark_read_body = Some((Some(lane), Some(u.updated_at.clone())));
        }

        // 2. Per-lane question lookup: when viewing a specific lane, ONLY show that lane's own question
        //    (so a 2nd asking lane works when selected, and another lane's question never flashes over an idle thread).
        let explicit_view = self.at.get().is_some() || self.selected_lane.borrow().is_some();
        let view_lane = self.viewing_lane();
        let lane_question = if explicit_view {
            view_lane
                .as_deref()
                .and_then(|lane| active_lanes.iter().find(|r| r.lane == lane).and_then(|r| r.question.clone().map(|q| (q, r.drafts.clone()))))
        } else if !suppress {
            live_question.map(|q| {
                let drafts = active_lanes
                    .iter()
                    .find(|r| r.question_id() == Some(q.id.as_str()))
                    .or_else(|| active_lanes.first())
                    .map(|r| r.drafts.clone())
                    .unwrap_or_default();
                (q, drafts)
            })
        } else {
            None
        };

        if let Some((question, drafts)) = lane_question {
            self.show_question(question);
            self.set_drafts(drafts);
        } else {
            self.clear_question();
            let quiet = self.live.borrow().is_none() && self.at.get().is_none() && self.selected_lane.borrow().is_none() && !self.is_failed();
            if !ways.is_empty() && quiet {
                self.offer_ways(NONE_ANSWERS, ways);
            } else if ways.is_empty() && self.status.text() == NONE_ANSWERS {
                // Signed in since: the ways in go.
                self.set_note("", false);
                self.drop_ways();
            }
        }
        // Optimistically clear the marked-read lane from our tab badges before sending PUT /api/conversation/read.
        if let Some((Some(ref lane), _)) = mark_read_body {
            self.unread_lanes.borrow_mut().retain(|u| u.lane != *lane);
        }
        self.render_lane_tabs();
        self.shape();
        self.tell();
        // Acknowledge ONLY the lane on screen through its readThrough so sibling unread parallel lanes stay unread.
        if let Some((lane, rt)) = mark_read_body {
            let mut body = serde_json::Map::new();
            if let Some(at) = rt.filter(|s| !s.is_empty()) {
                body.insert("readThrough".to_string(), json!(at));
            }
            if let Some(lane) = lane {
                body.insert("lane".to_string(), json!(lane));
            }
            let _ = api::call("PUT", "/api/conversation/read".to_string(), Some(Value::Object(body))).await;
            if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
                return;
            }
        }
        // The answer area's name tells a screen reader, and the scripted QA, that what it shows is all there is.
        self.scroll.update_property(&[Property::Label("Answer")]);
        self.fade_when_done();
        self.ensure_events();
    }

    /// Subscribe to `ghostd`'s `GET /api/events` SSE stream while the bar is visible, eliminating
    /// 1 s background polling loops and refreshing via incremental deltas on push notifications.
    fn ensure_events(self: &Rc<Self>) {
        if !self.window.is_visible() || self.away.get() || self.events.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let sub = api::subscribe_events(move |_signal| {
            if let Some(this) = weak.upgrade() {
                this.on_daemon_event();
            }
        });
        *self.events.borrow_mut() = Some(sub);
    }

    fn stop_events(&self) {
        *self.events.borrow_mut() = None;
    }

    fn on_daemon_event(self: &Rc<Self>) {
        if !self.window.is_visible() || self.away.get() || self.live.borrow().is_some() {
            return;
        }
        if self.settle_in_flight.get() > 0 {
            self.settle_again.set(true);
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move { this.settle().await });
    }

    /// A capsule that says the ghost stopped goes off the screen by itself after a moment: the widget keeps the
    /// news lit until it is read. One that asks or failed stays, since it waits on the owner. A turn sent since, or
    /// the bar summoned or sent away since, overtakes it.
    fn fade_when_done(self: &Rc<Self>) {
        if !self.away.get() || self.live.borrow().is_some() || self.is_failed() || self.has_question() || self.options.get_visible() {
            return;
        }
        let (this, shown) = (Rc::downgrade(self), self.shown.get());
        glib::timeout_add_local_once(DONE_FOR, move || {
            let Some(this) = this.upgrade() else { return };
            if this.shown.get() == shown && this.away.get() && this.live.borrow().is_none() {
                this.dismiss();
            }
        });
    }

    /// Show an active mid-turn `ask_question` elicitation (single-select, multi-select, or multi-question).
    fn show_question(self: &Rc<Self>, question: OwnerQuestion) {
        if self.active_question.borrow().as_ref().is_some_and(|lq| lq.question.id == question.id) {
            return;
        }
        *self.active_question.borrow_mut() = Some(LiveQuestion { question, step: 0, answers: serde_json::Map::new(), checked: HashSet::new() });
        self.render_question_step();
    }

    fn render_question_step(self: &Rc<Self>) {
        let Some((step_label, q_text, multi_select, options, checked, is_last)) = self.active_question.borrow().as_ref().and_then(|lq| {
            let item = lq.question.questions.get(lq.step)?;
            let total = lq.question.questions.len();
            let badge = if total > 1 { format!("{} / {total}", lq.step + 1) } else { String::new() };
            Some((badge, item.text.clone(), item.multi_select, item.options.clone(), lq.checked.clone(), lq.step + 1 >= total))
        }) else {
            self.clear_question();
            return;
        };
        self.actions.borrow_mut().clear();
        self.set_note("", false);
        self.set_label(&self.question_step, &step_label);
        self.set_label(&self.question_label, &q_text);
        self.question_header.set_visible(true);
        if !self.active_drafts.borrow().is_empty() {
            self.draft_edit_btn.set_visible(!self.draft_editing.get());
        }

        omui::clear(&self.options);
        let mut labels = Vec::with_capacity(options.len());
        for (index, opt) in options.iter().enumerate() {
            labels.push(opt.label.clone());
            let make_line = |text: &str| gtk::Label::builder().label(text).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
            let words = gtk::Box::new(gtk::Orientation::Vertical, 2);
            words.append(&make_line(&opt.label));
            if let Some(description) = &opt.description {
                let meaning = make_line(description);
                meaning.add_css_class("bar-option-meaning");
                words.append(&meaning);
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_valign(gtk::Align::Center);
            if multi_select {
                let is_checked = checked.contains(&index);
                let box_mark = gtk::Label::builder()
                    .label(if is_checked { "✓" } else { "" })
                    .valign(gtk::Align::Center)
                    .halign(gtk::Align::Center)
                    .css_classes(["bar-option-check"])
                    .build();
                if is_checked {
                    box_mark.add_css_class("checked");
                }
                box_mark.set_accessible_role(gtk::AccessibleRole::Presentation);
                row.append(&box_mark);
            }
            if index < NUMBERED {
                let number = gtk::Label::builder().label((index + 1).to_string()).valign(gtk::Align::Start).css_classes(["bar-option-key"]).build();
                number.set_accessible_role(gtk::AccessibleRole::Presentation);
                row.append(&number);
            }
            row.append(&words);
            let button = gtk::Button::builder().child(&row).css_classes(["chip"]).focus_on_click(false).build();
            if checked.contains(&index) {
                button.add_css_class("selected");
            }
            button.update_property(&[Property::Label(&opt.label)]);
            let this = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.pick(index);
                }
            });
            self.options.append(&button);
        }
        if multi_select {
            let label = if is_last { "Confirm" } else { "Next" };
            let submit = gtk::Button::builder().label(label).css_classes(["chip", "bar-question-submit"]).focus_on_click(false).build();
            submit.update_property(&[Property::Label(label)]);
            let this = Rc::downgrade(self);
            submit.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.confirm_multi_step();
                }
            });
            self.options.append(&submit);
        }
        self.options.set_visible(!labels.is_empty() || multi_select);
        *self.offered.borrow_mut() = labels;
        self.choice.set(0);
        // Never wipe text the owner is already typing when a background `settle()` reveals an open question.
        if self.entry.text().is_empty() {
            self.choose(0);
        } else {
            self.choose(isize::MAX);
        }
        self.entry.set_placeholder_text(Some(ANSWER));
        if !self.away.get() {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
        }
        self.shape();
        self.tell();
    }

    /// Toggle an option checkbox on a multi-select question without submitting yet.
    fn toggle_checked(self: &Rc<Self>, index: usize) {
        let is_selected = {
            let mut active = self.active_question.borrow_mut();
            let Some(lq) = active.as_mut() else { return };
            let Some(item) = lq.question.questions.get(lq.step) else { return };
            if !item.multi_select || index >= item.options.len() {
                return;
            }
            if lq.checked.contains(&index) {
                lq.checked.remove(&index);
                false
            } else {
                lq.checked.insert(index);
                true
            }
        };
        // Update chip visual class and checkbox glyph in-place.
        let mut child = self.options.first_child();
        let mut i = 0;
        while let Some(widget) = child {
            if i == index {
                omui::set_class(&widget, "selected", is_selected);
                if let Some(button) = widget.downcast_ref::<gtk::Button>()
                    && let Some(row) = button.child().and_then(|c| c.downcast::<gtk::Box>().ok())
                    && let Some(mark) = row.first_child().and_then(|c| c.downcast::<gtk::Label>().ok())
                {
                    mark.set_text(if is_selected { "✓" } else { "" });
                    omui::set_class(&mark, "checked", is_selected);
                }
                break;
            }
            child = widget.next_sibling();
            i += 1;
        }
    }

    fn confirm_multi_step(self: &Rc<Self>) {
        let typed = self.entry.text().trim().to_string();
        let (values, other) = {
            let active = self.active_question.borrow();
            let Some(lq) = active.as_ref() else { return };
            let Some(item) = lq.question.questions.get(lq.step) else { return };
            let mut vals: Vec<String> =
                item.options.iter().enumerate().filter(|(idx, _)| lq.checked.contains(idx)).map(|(_, opt)| opt.value.clone()).collect();
            if vals.is_empty()
                && typed.is_empty()
                && let Some(opt) = item.options.get(self.choice.get())
            {
                vals.push(opt.value.clone());
            }
            (vals, (!typed.is_empty()).then_some(typed))
        };
        if values.is_empty() && other.is_none() {
            return;
        }
        self.record_step_answer(values, other);
    }

    /// Resolve which lane owns the currently active `ask_question` elicitation.
    fn active_question_lane(&self) -> Option<String> {
        let qid = self.active_question.borrow().as_ref().map(|lq| lq.question.id.clone())?;
        self.active_lanes
            .borrow()
            .iter()
            .find(|r| r.question_id() == Some(qid.as_str()))
            .map(|r| r.lane.clone())
            .or_else(|| self.live_lane.borrow().clone())
            .or_else(|| self.shown_lane.borrow().clone())
    }

    /// Record the answer for the current question step and either advance to the next question or submit all answers.
    fn record_step_answer(self: &Rc<Self>, selected: Vec<String>, other: Option<String>) {
        let answering_lane = self.active_question_lane();
        // Capture and immediately clear the prompt text so a typed response never lingers while Ghost works.
        let typed_draft = (!self.entry.text().is_empty()).then(|| self.entry.text().to_string());
        if typed_draft.is_some() {
            self.entry.set_text("");
        }
        let submission = {
            let mut active = self.active_question.borrow_mut();
            let Some(lq) = active.as_mut() else { return };
            let Some(item) = lq.question.questions.get(lq.step) else { return };
            let mut entry = serde_json::Map::new();
            if !selected.is_empty() {
                entry.insert("selected".to_string(), json!(selected));
            }
            if let Some(text) = other.filter(|s| !s.is_empty()) {
                entry.insert("other".to_string(), json!(text));
            }
            lq.answers.insert(item.id.clone(), Value::Object(entry));
            lq.checked.clear();
            if lq.step + 1 < lq.question.questions.len() {
                lq.step += 1;
                None
            } else {
                Some(json!({ "id": lq.question.id, "answers": lq.answers }))
            }
        };
        match submission {
            Some(payload) => self.submit_answer(payload, typed_draft, answering_lane),
            None => self.render_question_step(),
        }
    }

    fn submit_answer(self: &Rc<Self>, payload: Value, typed_draft: Option<String>, answering_lane: Option<String>) {
        if self.busy_answer.replace(true) {
            return;
        }
        let answered_id = payload["id"].as_str().unwrap_or_default().to_string();
        let owned_turn = self.live.borrow().is_some();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::call("POST", "/api/conversation/answer".to_string(), Some(payload)).await;
            this.busy_answer.set(false);
            match result {
                Ok(body) => {
                    // If the live turn's SSE stream already delivered `question_answered` (or ended),
                    // do not wipe the streamed reply or re-settle over the echoed answer.
                    let still_waiting = this.active_question.borrow().as_ref().is_some_and(|lq| lq.question.id == answered_id);
                    if still_waiting {
                        let summary = body["summary"].as_str().unwrap_or_default().to_string();
                        this.finish_answered(&summary, answering_lane.as_deref());
                        if !owned_turn && this.live.borrow().is_none() {
                            this.settle().await;
                        }
                    }
                }
                Err(error) => {
                    if let Some(draft) = typed_draft
                        && this.entry.text().is_empty()
                    {
                        this.entry.set_text(&draft);
                        this.entry.set_position(-1);
                    }
                    this.note(&error, true);
                }
            }
        });
    }

    fn finish_answered(self: &Rc<Self>, summary: &str, answering_lane: Option<&str>) {
        self.clear_question();
        let streaming = self.live.borrow().is_some();
        if !summary.is_empty() {
            if streaming {
                // Record the owner's answer inline and advance the live view past earlier decided items.
                let snapshot = {
                    let mut segs = self.live_segments.borrow_mut();
                    let mut updated = false;
                    for seg in segs.iter_mut().rev() {
                        if let AnswerSegment::Work(steps) = seg
                            && let Some(step) = steps.iter_mut().rev().find(|s| s.kind == WorkKind::Ask && (s.running || s.detail.is_empty()))
                        {
                            step.running = false;
                            step.detail = summary.to_string();
                            updated = true;
                            break;
                        }
                    }
                    if !updated {
                        push_work_step(
                            &mut segs,
                            WorkStep {
                                id: String::new(),
                                kind: WorkKind::Ask,
                                label: "Asking you".to_string(),
                                detail: summary.to_string(),
                                failed: false,
                                running: false,
                            },
                        );
                    }
                    let from = last_answered_ask_segment(&segs).unwrap_or(segs.len());
                    self.live_question_from.set(from);
                    segs[from..].to_vec()
                };
                self.set_segments(&snapshot, true);
            } else {
                // Background turn answered from this bar: show the answered step without polluting `live_segments`,
                // keep the answering lane selected and `at` pinned onto its running exchange so Ctrl+C stops it
                // and `lane-progress` / `conversation-updated` SSE events stream live until it finishes.
                if let Some(lane) = answering_lane.map(str::to_string).or_else(|| self.shown_lane.borrow().clone()) {
                    *self.shown_lane.borrow_mut() = Some(lane.clone());
                    *self.selected_lane.borrow_mut() = Some(lane.clone());
                    let lane_exs = self.lane_exchanges_for(&lane);
                    if let Some(idx) = lane_exs.iter().rposition(|ex| ex.running).or_else(|| lane_exs.len().checked_sub(1)) {
                        self.at.set(Some(idx));
                    }
                }
                let step = WorkStep {
                    id: String::new(),
                    kind: WorkKind::Ask,
                    label: "Asking you".to_string(),
                    detail: summary.to_string(),
                    failed: false,
                    running: false,
                };
                self.set_segments(&[AnswerSegment::Work(vec![step])], true);
            }
        }
        self.set_note("Thinking…", false);
        if !self.away.get() {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
        }
        if !streaming {
            self.ensure_events();
        }
        self.render_lane_tabs();
        self.shape();
        self.tell();
    }

    /// Show the inline `"Which conversation?"` disambiguation chips when `ghostd` could not route with high confidence.
    fn show_disambiguation(
        self: &Rc<Self>,
        prompt: String,
        display_prompt: String,
        audit_id: String,
        options: Vec<DisambigOption>,
        restore_lane: Option<String>,
    ) {
        self.actions.borrow_mut().clear();
        self.clear_question();
        if self.live.borrow().is_none() {
            self.set_cards(&[], &[]);
            self.set_steps(&[]);
            self.set_queue("", &[], &[]);
            self.set_segments(&[], false);
            self.set_label(&self.asked, &format_asked_display(&display_prompt));
        }
        self.set_note("", false);
        self.set_label(&self.question_step, "");
        self.set_label(&self.question_label, "Which conversation?");
        self.question_header.set_visible(true);

        omui::clear(&self.options);
        let mut labels = Vec::with_capacity(options.len());
        for (index, opt) in options.iter().enumerate() {
            labels.push(opt.title.clone());
            let make_line = |text: &str| gtk::Label::builder().label(text).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
            let words = gtk::Box::new(gtk::Orientation::Vertical, 2);
            words.append(&make_line(&opt.title));
            if let Some(sub) = disambig_subtitle(opt) {
                let meaning = make_line(&sub);
                meaning.add_css_class("bar-option-meaning");
                words.append(&meaning);
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_valign(gtk::Align::Center);
            let badge = if opt.lane == "new" && index >= NUMBERED {
                Some("N".to_string())
            } else if index < NUMBERED {
                Some((index + 1).to_string())
            } else {
                None
            };
            if let Some(key_text) = badge {
                let number = gtk::Label::builder().label(&key_text).valign(gtk::Align::Start).css_classes(["bar-option-key"]).build();
                number.set_accessible_role(gtk::AccessibleRole::Presentation);
                row.append(&number);
            }
            row.append(&words);
            let button = gtk::Button::builder().child(&row).css_classes(["chip"]).focus_on_click(false).build();
            button.update_property(&[Property::Label(&opt.title)]);
            let this = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.pick_disambig(index);
                }
            });
            self.options.append(&button);
        }
        self.options.set_visible(!labels.is_empty());
        *self.offered.borrow_mut() = labels;
        *self.pending_disambig.borrow_mut() = Some(PendingDisambiguation { prompt, audit_id, options, restore_lane });
        self.choice.set(0);
        self.choose_disambig(0);
        self.entry.set_text("");
        self.entry.set_placeholder_text(Some("Pick a conversation (1–9, N for new, Esc to edit)"));
        if !self.away.get() {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
        }
        self.render_lane_tabs();
        self.shape();
        self.tell();
    }

    fn choose_disambig(&self, by: isize) {
        let count = self.offered.borrow().len();
        if count == 0 {
            return;
        }
        let on = self.choice.get().saturating_add_signed(by).min(count - 1);
        self.highlight_option(on);
    }

    fn pick_disambig_new(self: &Rc<Self>) {
        let idx = self.pending_disambig.borrow().as_ref().and_then(|p| p.options.iter().position(|o| o.lane == "new"));
        if let Some(index) = idx {
            self.pick_disambig(index);
        }
    }

    fn pick_disambig(self: &Rc<Self>, index: usize) {
        let Some(pending) = self.pending_disambig.borrow_mut().take() else { return };
        let Some(chosen) = pending.options.get(index).cloned() else {
            *self.pending_disambig.borrow_mut() = Some(pending);
            return;
        };
        self.question_header.set_visible(false);
        self.set_label(&self.question_step, "");
        self.set_label(&self.question_label, "");
        omui::clear(&self.options);
        self.options.set_visible(false);
        self.offered.borrow_mut().clear();
        self.entry.set_placeholder_text(Some(&asking(self.machine.borrow().as_deref())));
        let audit = (!pending.audit_id.is_empty()).then_some(pending.audit_id);
        if chosen.lane == "new" {
            *self.selected_lane.borrow_mut() = None;
            self.send(pending.prompt, true, None, audit);
        } else {
            *self.selected_lane.borrow_mut() = Some(chosen.lane.clone());
            self.send(pending.prompt, false, Some(chosen.lane), audit);
        }
    }

    fn cancel_disambig(self: &Rc<Self>) {
        let Some(pending) = self.pending_disambig.borrow_mut().take() else { return };
        self.question_header.set_visible(false);
        self.set_label(&self.question_step, "");
        self.set_label(&self.question_label, "");
        omui::clear(&self.options);
        self.options.set_visible(false);
        self.offered.borrow_mut().clear();
        self.entry.set_placeholder_text(Some(&asking(self.machine.borrow().as_deref())));
        if self.live.borrow().is_none() {
            self.set_label(&self.asked, "");
            self.set_note("", false);
            if let Some(lane) = pending.restore_lane {
                self.select_lane(&lane);
            }
        }
        self.entry.set_text(&pending.prompt);
        if !self.away.get() {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
        }
        self.entry.set_position(-1);
        self.render_lane_tabs();
        self.shape();
    }

    /// The rows under what is on screen, each a button: the ways in, each doing its `RowAction`.
    fn rows(self: &Rc<Self>, offered: &[Offered], actions: Vec<RowAction>) {
        omui::clear(&self.options);
        let labels: Vec<String> = offered.iter().map(|(label, _)| label.clone()).collect();
        for (index, (text, description)) in offered.iter().enumerate() {
            let line = |text: &str| gtk::Label::builder().label(text).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
            let words = gtk::Box::new(gtk::Orientation::Vertical, 2);
            words.append(&line(text));
            // What choosing it means, under its label and quieter.
            if let Some(description) = description {
                let meaning = line(description);
                meaning.add_css_class("bar-option-meaning");
                words.append(&meaning);
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            // A row is laid out taller than one wrapped line needs: what it says sits in its middle.
            row.set_valign(gtk::Align::Center);
            row.append(&words);
            let button = gtk::Button::builder().child(&row).css_classes(["chip"]).focus_on_click(false).build();
            button.update_property(&[Property::Label(text)]);
            let this = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.pick(index);
                }
            });
            self.options.append(&button);
        }
        self.options.set_visible(!labels.is_empty());
        *self.offered.borrow_mut() = labels;
        *self.actions.borrow_mut() = actions;
        self.choice.set(0);
        self.choose(0);
    }

    /// The row at `index` is chosen: its way in is taken, or that question answer is picked/toggled.
    fn pick(self: &Rc<Self>, index: usize) {
        let action = self.actions.borrow().get(index).cloned();
        match action {
            Some(RowAction::Ghost(address)) => return self.use_ghost(address),
            Some(RowAction::Terminal(command)) => return self.run_in_terminal(&command),
            None => {}
        }
        if self.is_multi_select() {
            self.toggle_checked(index);
            return;
        }
        let value = self
            .active_question
            .borrow()
            .as_ref()
            .and_then(|lq| lq.question.questions.get(lq.step))
            .and_then(|item| item.options.get(index))
            .map(|opt| opt.value.clone());
        if let Some(val) = value {
            self.record_step_answer(vec![val], None);
        }
    }

    /// What a machine with no model is shown in place of its conversation: one line, and under it the ways in: the
    /// owner's ghosts on other machines that answer, a sign-in to each cloud model, and a local model. It stays until
    /// the bar is put away, and is looked for again when it is summoned. A tailnet that cannot be asked offers no
    /// ghost; the sign-ins still stand.
    fn offer(self: &Rc<Self>, found: Result<Vec<Ghost>, Tailnet>) {
        let local_hint = ghostd::setup::fast_local_hint().map(|hint| hint.summary);
        self.offer_ways(NO_MODEL, ways_in(found.unwrap_or_default(), |_| true, true, local_hint));
    }

    /// `line` over the rows of `ways`, unless they are on screen already, so the arrows keep their place.
    fn offer_ways(self: &Rc<Self>, line: &str, ways: Vec<(Offered, RowAction)>) {
        let (labels, actions): (Vec<Offered>, Vec<RowAction>) = ways.into_iter().unzip();
        if *self.actions.borrow() == actions && self.options.get_visible() && self.status.text() == line {
            return;
        }
        self.seen.set(true);
        self.set_note(line, false);
        self.rows(&labels, actions);
        self.shape();
    }

    /// Under a failure that says a model is signed out, on this machine, a row that signs in to it; under anything
    /// else, no such row.
    fn offer_sign_in_for(self: &Rc<Self>, failure: Option<&str>) {
        let runtime = failure.and_then(signed_out_runtime).filter(|_| self.machine.borrow().is_none());
        if let Some(runtime) = runtime {
            let (labels, actions): (Vec<Offered>, Vec<RowAction>) = ways_in(Vec::new(), |other| other == runtime, false, None).into_iter().unzip();
            if *self.actions.borrow() != actions {
                self.rows(&labels, actions);
            }
        } else if self.actions.borrow().iter().any(|action| matches!(action, RowAction::Terminal(_))) {
            self.drop_ways();
        }
    }

    /// The ways in off the screen.
    fn drop_ways(&self) {
        self.actions.borrow_mut().clear();
        self.offered.borrow_mut().clear();
        omui::clear(&self.options);
        self.options.set_visible(false);
    }

    /// A way in that asks for a browser, a code or a password runs alone in Omarchy's terminal, which needs the
    /// keyboard, so the bar is put away. Summoned again, it asks again what can answer.
    fn run_in_terminal(self: &Rc<Self>, command: &str) {
        let launched = std::process::Command::new(TERMINAL)
            .arg(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match launched {
            Ok(mut child) => {
                // Reaped once the terminal is done, so no zombie stays.
                std::thread::spawn(move || child.wait());
                self.put_away();
            }
            Err(_) => self.note(&format!("Run `{command}` in a terminal."), true),
        }
    }

    /// The owner chose a machine: its ghost is asked and saved, as `ghost use` does it, and the prompt is that
    /// ghost's at once, with its conversation. What stopped it is the error line, over the rows as they were.
    fn use_ghost(self: &Rc<Self>, address: GhostAddress) {
        if self.busy_use.replace(true) {
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::use_ghost(address).await;
            this.busy_use.set(false);
            match result {
                Ok(()) => {
                    this.stop_events();
                    *this.transcript_cache.borrow_mut() = None;
                    this.clear();
                    this.seen.set(false);
                    this.settle().await;
                }
                Err(error) => this.note(&error, true),
            }
        });
    }

    /// Whether the arrows and Enter are for the open question's answers (or machine picker): visible and nothing typed.
    fn choosing(&self) -> bool {
        self.options.get_visible() && self.entry.text().is_empty() && (self.has_question() || self.live.borrow().is_none())
    }

    /// Move `by` from the answer the arrows are on, and mark where they land. Under the last answer is the prompt,
    /// the row for an answer of the owner's own: no answer is marked there, and Enter gives only what is typed.
    fn choose(&self, by: isize) {
        let prompt = self.offered.borrow().len();
        let on = self.choice.get().saturating_add_signed(by).min(prompt);
        self.highlight_option(on);
    }

    fn highlight_option(&self, on: usize) {
        self.choice.set(on);
        let mut button = self.options.first_child();
        let mut index = 0;
        let mut active = None;
        while let Some(widget) = button {
            omui::set_class(&widget, "active", index == on);
            if index == on {
                active = Some(widget.clone());
            }
            button = widget.next_sibling();
            index += 1;
        }
        if let Some(widget) = active
            && let Some(bounds) = widget.compute_bounds(&self.options)
        {
            let adj = self.options_scroll.vadjustment();
            let top = f64::from(bounds.y());
            let bottom = top + f64::from(bounds.height());
            if top < adj.value() {
                adj.set_value(top);
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        }
    }

    fn viewing_lane(&self) -> Option<String> {
        if let Some(lane) = self.live_lane.borrow().clone() {
            return Some(lane);
        }
        if let Some(lane) = self.selected_lane.borrow().clone() {
            return Some(lane);
        }
        if let Some(lane) = self.shown_lane.borrow().clone() {
            return Some(lane);
        }
        if let Some(ex) = self.current_exchange() {
            return Some(ex.lane);
        }
        if self.seen.get() {
            return self.exchanges.borrow().last().map(|ex| ex.lane.clone());
        }
        None
    }

    fn ask_aside(self: &Rc<Self>) {
        let prompt = self.entry.text().trim().to_string();
        if prompt.is_empty() && self.attachments.borrow().is_empty() {
            return;
        }
        self.submit_prompt(prompt, true);
    }

    fn ask(self: &Rc<Self>) {
        if self.has_disambig() {
            self.pick_disambig(self.choice.get());
            return;
        }
        let prompt = self.entry.text().trim().to_string();
        let has_attachments = !self.attachments.borrow().is_empty();
        if self.has_question() {
            if self.is_multi_select() {
                self.confirm_multi_step();
            } else if !prompt.is_empty() {
                self.record_step_answer(Vec::new(), Some(prompt));
            } else if self.choice.get() < self.offered.borrow().len() {
                self.pick(self.choice.get());
            }
            return;
        }
        // Enter on the ways in with nothing typed takes the highlighted one.
        if prompt.is_empty() && !has_attachments && self.choosing() && !self.actions.borrow().is_empty() {
            return self.pick(self.choice.get());
        }
        if prompt.is_empty() && !has_attachments {
            // Nothing to send: Enter opens the document the answer on screen changed, in the owner's program for it,
            // as a click on its name does. A ghost on another machine changed a file that is not here, and while a
            // question is open an empty prompt waits for the owner's answer.
            if !self.options.get_visible()
                && self.machine.borrow().is_none()
                && let Some(document) = md::last_document(&self.copyable.borrow())
                && let Some(safe) = safe_local_file_uri(&document, true, true)
            {
                let _ = gtk::gio::AppInfo::launch_default_for_uri(&safe, gtk::gio::AppLaunchContext::NONE);
            }
            return;
        }
        self.submit_prompt(prompt, false);
    }

    fn submit_prompt(self: &Rc<Self>, prompt: String, aside: bool) {
        if self.attachments.borrow().is_empty() {
            self.send(prompt, aside, None, None);
            return;
        }
        if self.busy_upload.replace(true) {
            return;
        }
        let pending = std::mem::take(&mut *self.attachments.borrow_mut());
        self.render_attachments();
        self.set_note("Uploading image…", false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let mut uploaded = Vec::with_capacity(pending.len());
            for item in &pending {
                match api::upload_attachment(item.content_type.clone(), item.bytes.clone()).await {
                    Ok(path) => uploaded.push(path),
                    Err(err) => {
                        this.busy_upload.set(false);
                        *this.attachments.borrow_mut() = pending;
                        this.render_attachments();
                        this.set_note(&err, true);
                        return;
                    }
                }
            }
            this.busy_upload.set(false);
            this.send(compose_prompt_with_attachments(&prompt, &uploaded), aside, None, None);
        });
    }

    fn reset_live_panel(self: &Rc<Self>, display_prompt: &str) {
        self.at.set(None);
        self.failed.set(false);
        self.set_queue("", &[], &[]);
        self.set_cards(&[], &[]);
        self.set_steps(&[]);
        self.live_segments.borrow_mut().clear();
        self.live_question_from.set(0);
        self.set_segments(&[], true);
        self.actions.borrow_mut().clear();
        self.clear_disambig();
        self.clear_question();
        self.seen.set(false);
        self.set_label(&self.asked, &format_asked_display(display_prompt));
        self.set_note("Thinking…", false);
        self.sent();
        self.scroll.update_property(&[Property::Label("Answering")]);
    }

    fn send(self: &Rc<Self>, prompt: String, aside: bool, explicit_lane: Option<String>, audit_id: Option<String>) {
        let explicit_aside = aside || prompt.trim().starts_with("? ");
        let display_prompt = prompt.trim().strip_prefix("? ").map(str::trim_start).filter(|s| !s.is_empty()).unwrap_or(&prompt).to_string();
        if explicit_aside {
            *self.selected_lane.borrow_mut() = None;
        }
        // Keep `selected_lane` persistent across turns when continuing a conversation directly (never `.take()` it).
        let pinned = if explicit_aside { None } else { explicit_lane.or_else(|| self.selected_lane.borrow().clone()) };
        let saved_restore_lane = self.shown_lane.borrow().clone().filter(|_| self.at.get().is_some());
        let mut body = json!({ "prompt": prompt });
        if aside {
            body["aside"] = json!(true);
        }
        if let Some(ref lane) = pinned {
            body["lane"] = json!(lane);
        }
        if let Some(ref aid) = audit_id {
            body["auditId"] = json!(aid);
        }
        if !explicit_aside && pinned.is_none() && audit_id.is_none() {
            body["confirmAmbiguous"] = json!(true);
        }
        if let Some(viewing) = self.viewing_lane() {
            body["viewingLane"] = json!(viewing);
        }
        if self.machine.borrow().is_none()
            && let Some(snap) = self.screen_snapshot.borrow().as_ref()
        {
            body["screen"] = json!(snap.context);
        }

        // A prompt that is not an aside waits behind a turn already running on the lane it is routed to, whoever
        // started that turn: the daemon answers `queued`. `start` is a turn of its own; sent while a turn streams on
        // screen, it swaps the foreground view while the prior turn runs on.
        if !explicit_aside {
            body["queueIfBusy"] = json!(true);
        }
        let mid_turn = self.live.borrow().is_some();
        let mut active_gen: Option<u64> = None;
        let abort = Abort::new();
        if mid_turn {
            if self.busy_follow_up.replace(true) {
                return;
            }
        } else {
            let gen_id = self.live_gen.get().wrapping_add(1);
            self.live_gen.set(gen_id);
            active_gen = Some(gen_id);
            *self.live_lane.borrow_mut() = None;
            self.reset_live_panel(&display_prompt);
            *self.live.borrow_mut() = Some(abort.clone());
            self.shape();
        }

        let events = api::stream("/api/messages", body, abort.clone());
        // Tokens arrive faster than a redraw is worth: what has come is read, and the answer drawn, every 60 ms.
        let this = self.clone();
        // Whether the daemon took the turn, and whether it said how the turn ended.
        let (mut taken, mut closed) = (false, false);
        glib::timeout_add_local(Duration::from_millis(60), move || {
            if active_gen.is_some_and(|g| this.live_gen.get() != g) {
                return glib::ControlFlow::Break;
            }
            loop {
                match events.try_recv() {
                    Ok(Ok(event)) => {
                        if event["type"] == "choose_lane" {
                            let options = disambig_options_of(&event);
                            if !options.is_empty() {
                                let aid = event["auditId"].as_str().unwrap_or_default().to_string();
                                if active_gen.is_some() {
                                    *this.live.borrow_mut() = None;
                                } else {
                                    this.busy_follow_up.set(false);
                                }
                                this.show_disambiguation(prompt.clone(), display_prompt.clone(), aid, options, saved_restore_lane.clone());
                                return glib::ControlFlow::Break;
                            }
                        }
                        if event["type"] == "queued" {
                            match active_gen {
                                None => {
                                    this.busy_follow_up.set(false);
                                    if let Some(lane) = event["lane"].as_str().filter(|s| !s.is_empty())
                                        && this.live_lane.borrow().as_deref() == Some(lane)
                                    {
                                        this.set_queue(lane, &string_array(&event, "followUp"), &string_array(&event, "steering"));
                                        this.shape();
                                    }
                                }
                                // Drawn as a turn of its own, it waits behind one another client started.
                                Some(_) => this.waits(),
                            }
                            this.sent();
                            return glib::ControlFlow::Break;
                        }
                        if active_gen.is_none() {
                            this.busy_follow_up.set(false);
                            if let Some(prev) = this.live.borrow_mut().take() {
                                prev.abort();
                            }
                            let gen_id = this.live_gen.get().wrapping_add(1);
                            this.live_gen.set(gen_id);
                            active_gen = Some(gen_id);
                            *this.live.borrow_mut() = Some(abort.clone());
                            *this.live_lane.borrow_mut() = None;
                            this.reset_live_panel(&display_prompt);
                            this.shape();
                        }
                        if active_gen != Some(this.live_gen.get()) {
                            return glib::ControlFlow::Break;
                        }
                        taken = true;
                        closed |= matches!(event["type"].as_str(), Some("done" | "error"));
                        this.on_event(&event);
                    }
                    Ok(Err(error)) => {
                        closed = true;
                        if active_gen.is_none() {
                            this.busy_follow_up.set(false);
                            this.note(&error, true);
                            return glib::ControlFlow::Break;
                        }
                        if active_gen == Some(this.live_gen.get()) {
                            this.note(&error, true);
                            // What was not sent is the owner's to send again: another turn was running, or no daemon.
                            if !taken {
                                this.entry.set_text(&prompt);
                                if !this.away.get() {
                                    this.entry.set_visible(true);
                                    this.entry.grab_focus_without_selecting();
                                }
                                this.entry.set_position(-1);
                            }
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if active_gen.is_none() {
                            this.busy_follow_up.set(false);
                            return glib::ControlFlow::Break;
                        }
                        if active_gen == Some(this.live_gen.get()) {
                            if !closed && !this.status.has_css_class("error") {
                                this.note("The answer was cut off; ghostd stopped sending it.", true);
                            }
                            this.ended();
                        }
                        return glib::ControlFlow::Break;
                    }
                }
            }
            if active_gen == Some(this.live_gen.get()) && !this.away.get() && this.dirty.replace(false) {
                this.say_live();
            }
            glib::ControlFlow::Continue
        });
    }

    /// The prompt on screen waits behind a turn that this bar does not carry: it says so until the conversation, read
    /// again, shows that turn with what waits behind it, and then its answer.
    fn waits(self: &Rc<Self>) {
        *self.live.borrow_mut() = None;
        self.note(QUEUED, false);
        let this = self.clone();
        glib::spawn_future_local(async move { this.settle().await });
    }

    /// The prompt has done its work: clear what was sent, and keep the composer visible and focused for a follow-up or aside.
    fn sent(&self) {
        self.entry.set_text("");
        if !self.away.get() {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
        }
    }

    /// The turn's stream has ended: all it said is drawn, the composer stays ready, and the conversation is read again.
    fn ended(self: &Rc<Self>) {
        *self.live.borrow_mut() = None;
        *self.last_live_lane.borrow_mut() = self.live_lane.borrow_mut().take();
        self.running_count.set(self.running_count.get().saturating_sub(1));
        self.clear_question();
        self.set_steps(&[]);
        self.dirty.set(false);
        self.say_live();
        if !self.status.has_css_class("error") {
            self.note("", false);
        }
        // An answer that ended off screen is still to be seen.
        let visible = self.window.is_visible() && !self.away.get();
        self.seen.set(visible);
        if visible {
            self.entry.set_visible(true);
            self.entry.grab_focus_without_selecting();
        }
        let this = self.clone();
        glib::spawn_future_local(async move { this.settle().await });
    }

    fn on_event(self: &Rc<Self>, event: &Value) {
        match event["type"].as_str().unwrap_or_default() {
            "start" => {
                if let Some(lane) = event["lane"].as_str().filter(|s| !s.is_empty()) {
                    *self.live_lane.borrow_mut() = Some(lane.to_string());
                    *self.shown_lane.borrow_mut() = Some(lane.to_string());
                }
                if let Some(n) = event["runningCount"].as_u64() {
                    self.running_count.set(n as usize);
                }
                self.render_lane_tabs();
                self.shape();
            }
            "queue" => {
                let lane = event["lane"].as_str().filter(|s| !s.is_empty()).map(str::to_string).or_else(|| self.live_lane.borrow().clone());
                if let Some(lane_id) = lane {
                    self.set_queue(&lane_id, &string_array(event, "followUp"), &string_array(event, "steering"));
                    self.shape();
                }
            }
            "pass" => self.note("Thinking…", false),
            // A follow-up is an exchange of its own, as it is in the transcript.
            "owner_message" => {
                self.set_cards(&[], &[]);
                self.set_steps(&[]);
                self.set_label(&self.asked, &format_asked_display(event["text"].as_str().unwrap_or_default()));
                self.live_segments.borrow_mut().clear();
                self.live_question_from.set(0);
                *self.live_question_said.borrow_mut() = None;
                self.dirty.set(true);
                self.shape();
            }
            // Status notices ("Loading the local model…", "Retrying", "Handing off", quota failover) stay in the
            // transient status line; real reasoning folds into the collapsible inline work row.
            "thinking" => {
                let notice = |text: &&str| {
                    let t = text.trim_start();
                    ["Loading the local model", "Retrying", "Handing off"].iter().any(|start| t.starts_with(start))
                        || t.contains("quota reached; switching to ")
                };
                if let Some(delta) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                    if notice(&delta) {
                        self.note(delta.trim(), false);
                    } else {
                        let mut segs = self.live_segments.borrow_mut();
                        if let Some(AnswerSegment::Work(steps)) = segs.last_mut()
                            && let Some(step) = steps.last_mut().filter(|s| s.kind == WorkKind::Thinking)
                        {
                            step.detail.push_str(delta);
                        } else {
                            let trimmed = delta.trim_start();
                            if !trimmed.is_empty() {
                                push_work_step(
                                    &mut segs,
                                    WorkStep {
                                        id: String::new(),
                                        kind: WorkKind::Thinking,
                                        label: "Thought".to_string(),
                                        detail: trimmed.to_string(),
                                        failed: false,
                                        running: false,
                                    },
                                );
                            }
                        }
                        self.dirty.set(true);
                    }
                }
            }
            "tool_execution_start" => {
                let id = event["id"].as_str().unwrap_or_default().to_string();
                let name = event["toolName"].as_str().unwrap_or_default();
                let args = event.get("arguments").unwrap_or(&Value::Null);
                let kind = work_kind_of(name);
                let label = call_shown(event);
                let mut detail = String::new();
                if let Some(steps) = steps_of(name, args) {
                    detail = format_steps_lines(&steps);
                    self.set_steps(&steps);
                } else if kind == WorkKind::Bash
                    && let Some(cmd) = args["command"].as_str().or_else(|| args["CommandLine"].as_str()).map(str::trim).filter(|c| !c.is_empty())
                    && !label.starts_with("$ ")
                {
                    detail = format!("$ {cmd}");
                }
                push_work_step(
                    &mut self.live_segments.borrow_mut(),
                    WorkStep { id, kind, label: label.clone(), detail, failed: false, running: true },
                );
                self.dirty.set(true);
                if !self.has_question() {
                    self.note(&label, false);
                }
            }
            "tool_execution_update" => {
                let id = event["id"].as_str().unwrap_or_default();
                if let Some(summary) = event["summary"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let mut segs = self.live_segments.borrow_mut();
                    for seg in segs.iter_mut().rev() {
                        if let AnswerSegment::Work(steps) = seg
                            && let Some(step) = steps.iter_mut().rev().find(|s| !id.is_empty() && s.id == id)
                        {
                            step.detail = summary.to_string();
                            self.dirty.set(true);
                            break;
                        }
                    }
                }
            }
            "tool_execution_end" => {
                let id = event["id"].as_str().unwrap_or_default();
                let failed = event["isError"] == true;
                let out = event["output"].as_str().or_else(|| event["summary"].as_str()).unwrap_or_default().trim();
                let mut segs = self.live_segments.borrow_mut();
                for seg in segs.iter_mut().rev() {
                    if let AnswerSegment::Work(steps) = seg
                        && let Some(step) = steps.iter_mut().rev().find(|s| !id.is_empty() && s.id == id)
                    {
                        step.running = false;
                        step.failed = failed;
                        if step.kind != WorkKind::Steps && !out.is_empty() {
                            if step.kind == WorkKind::Bash && step.detail.starts_with("$ ") && !step.detail.contains('\n') {
                                step.detail = format!("{}\n{out}", step.detail);
                            } else {
                                step.detail = out.to_string();
                            }
                        }
                        self.dirty.set(true);
                        break;
                    }
                }
            }
            "notice" => {
                if let Some(text) = event["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let detail = event["detail"].as_str().unwrap_or_default().trim().to_string();
                    let failed = event["failed"] == true;
                    push_work_step(
                        &mut self.live_segments.borrow_mut(),
                        WorkStep { id: String::new(), kind: WorkKind::Notice, label: text.to_string(), detail, failed, running: false },
                    );
                    self.dirty.set(true);
                }
            }
            "draft" => {
                self.set_drafts(DraftCard::list_from_json(event));
                self.shape();
            }
            "question" => {
                if let Some(question) = OwnerQuestion::from_json(&event["question"]) {
                    *self.live_question_said.borrow_mut() = event.get("questionSaid").and_then(Value::as_str).map(str::to_string);
                    self.show_question(question);
                    self.set_drafts(DraftCard::list_from_json(event));
                    self.say_live();
                }
            }
            "question_answered" => {
                if self.has_question() {
                    let summary = event["summary"].as_str().unwrap_or_default();
                    let lane = self.live_lane.borrow().clone();
                    self.finish_answered(summary, lane.as_deref());
                }
            }
            // Each prose block starts after any intervening work; back-to-back text blocks separate by a blank line.
            "text_start" => {
                let mut segs = self.live_segments.borrow_mut();
                match segs.last_mut() {
                    Some(AnswerSegment::Text(text)) => {
                        if !text.trim().is_empty() && !text.ends_with("\n\n") {
                            text.push_str("\n\n");
                        }
                    }
                    _ => segs.push(AnswerSegment::Text(String::new())),
                }
            }
            "text_delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if !delta.is_empty() {
                    let mut segs = self.live_segments.borrow_mut();
                    match segs.last_mut() {
                        Some(AnswerSegment::Text(text)) => text.push_str(delta),
                        _ => segs.push(AnswerSegment::Text(delta.to_string())),
                    }
                    self.dirty.set(true);
                    if !self.has_question() {
                        self.note("", false);
                    }
                }
            }
            "text_end" => {
                if !self.has_question() && !self.live_segments.borrow().is_empty() {
                    self.note("Working…", false);
                }
            }
            // What the ghost looked at, once the pass has ended: the cards under what it said.
            "sources" => {
                let (cards, also) = cards_of(event);
                self.cards(&cards, &also);
            }
            "error" => {
                let message = event["errorMessage"].as_str().map_or_else(|| "The turn failed.".to_string(), plain);
                self.note(&message, true);
                self.offer_sign_in_for(Some(&message));
            }
            _ => {}
        }
    }

    fn restore_withdrawn(&self, response: &Value) {
        let existing = self.entry.text();
        if let Some(restored) = merge_withdrawn_follow_ups(response, existing.as_str()) {
            self.entry.set_text(&restored);
            if !self.away.get() {
                self.entry.set_visible(true);
                self.entry.grab_focus_without_selecting();
            }
            self.entry.set_position(-1);
        }
    }

    fn stop(self: &Rc<Self>) {
        if let Some(target) = self.live.borrow().clone() {
            let body = match self.live_lane.borrow().clone() {
                Some(lane) => json!({ "lane": lane }),
                None => json!({}),
            };
            let this = self.clone();
            glib::spawn_future_local(async move {
                match api::call("POST", "/api/conversation/stop".to_string(), Some(body)).await {
                    Ok(response) => this.restore_withdrawn(&response),
                    Err(error) => {
                        // Only abort the turn we tried to stop, never a newer one.
                        target.abort();
                        this.note(&error, true);
                    }
                }
            });
            return;
        }
        let Some(lane) = self.viewed_running_lane() else { return };
        let this = self.clone();
        glib::spawn_future_local(async move {
            match api::call("POST", "/api/conversation/stop".to_string(), Some(json!({ "lane": lane }))).await {
                Ok(response) => {
                    this.restore_withdrawn(&response);
                    this.settle().await;
                }
                Err(error) => this.note(&error, true),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_named_without_its_provider_and_a_cloud_one_is_marked() {
        assert_eq!(model_named(&json!({ "model": { "where": "cloud", "name": "anthropic/claude-opus-5-5" } })), format!("{CLOUD}  claude-opus-5-5"));
        assert_eq!(model_named(&json!({ "model": { "where": "local", "name": "qwen3" } })), "qwen3");
        assert_eq!(model_named(&json!({ "model": false })), "");
    }

    #[test]
    fn a_failure_kept_as_a_providers_reply_is_shown_as_its_message() {
        assert_eq!(
            plain(r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low."}}"#),
            "Your credit balance is too low."
        );
        assert_eq!(plain("The model stopped."), "The model stopped.");
        assert_eq!(plain("Use {braces} freely."), "Use {braces} freely.");
    }

    #[test]
    fn a_machine_where_nothing_answers_is_offered_its_ghosts_then_a_sign_in_to_each_cloud_model_then_a_local_one() {
        let alarm = Ghost { machine: "alarm".into(), address: GhostAddress::parse("alarm.tailnet.ts.net"), in_use: false };
        let labels = |ways: &[(Offered, RowAction)]| ways.iter().map(|((label, _), _)| label.clone()).collect::<Vec<_>>();
        let first_run = ways_in(vec![alarm.clone()], |_| true, true, Some("Ghost Agent E2B · 4.1 GB (text + images)".into()));
        assert_eq!(
            labels(&first_run),
            ["Use the ghost on alarm", "Sign in with Gemini", "Sign in with Claude", "Sign in with ChatGPT", "Set up a local model", "Guided setup",]
        );
        assert_eq!(first_run[4].0.1.as_deref(), Some("Ghost Agent E2B · 4.1 GB (text + images)"));
        assert_eq!(first_run[0].1, RowAction::Ghost(alarm.address.clone().unwrap()));
        // Signing in is Omarchy's, alone in its terminal: Ghost keeps none of its own.
        assert_eq!(
            first_run.iter().skip(1).map(|(_, action)| action.clone()).collect::<Vec<_>>(),
            [
                RowAction::Terminal("omarchy agent account add agy".into()),
                RowAction::Terminal("omarchy agent account add claude".into()),
                RowAction::Terminal("omarchy agent account add codex".into()),
                RowAction::Terminal("ghost setup --local".into()),
                RowAction::Terminal("ghost setup".into()),
            ]
        );

        // A ghost here whose models are all signed out or missing offers just those; one that can answer, nothing.
        let runtime =
            |id: &str, available: bool, signed_out: bool| json!({ "id": id, "available": available, "exhausted": false, "signedOut": signed_out });
        let stuck = json!({ "runtimes": [runtime("local", true, false), runtime("agy", true, true), runtime("claude", false, false), runtime("codex", true, false)] });
        assert!(ways_in_for(&stuck).is_empty(), "local and Codex can answer");
        let stuck = json!({
            "runtimes": [runtime("local", false, false), runtime("agy", true, true), runtime("claude", false, false), runtime("codex", true, true)],
            "localSetup": { "summary": "Ghost Agent E2B · 4.1 GB (text + images)" }
        });
        let stuck_ways = ways_in_for(&stuck);
        assert_eq!(
            labels(&stuck_ways),
            ["Sign in with Gemini", "Sign in with Claude", "Sign in with ChatGPT", "Set up a local model", "Guided setup"]
        );
        assert_eq!(stuck_ways[3].0.1.as_deref(), Some("Ghost Agent E2B · 4.1 GB (text + images)"));
        let exhausted =
            json!({ "runtimes": [{ "id": "claude", "available": true, "exhausted": true, "signedOut": false }, runtime("codex", false, false)] });
        assert_eq!(labels(&ways_in_for(&exhausted)), ["Sign in with ChatGPT"], "an exhausted plan needs no sign-in, and Gemini is not in the order");
        assert!(ways_in_for(&json!({})).is_empty(), "an older ghost that does not say");
    }

    #[test]
    fn a_running_call_is_shown_across_all_agy_tools() {
        let start = |name: &str, arguments: Value| json!({ "type": "tool_execution_start", "toolName": name, "arguments": arguments });
        assert_eq!(
            call_shown(&start("bash", json!({ "command": "gcalcli agenda", "description": "Reading your calendar" }))),
            "Reading your calendar"
        );
        assert_eq!(call_shown(&start("bash", json!({ "command": "gcalcli agenda\n--tsv" }))), "$ gcalcli agenda");
        assert_eq!(call_shown(&start("ask_question", json!({ "questions": [{ "question": "Which?" }] }))), "Asking you");
        assert_eq!(call_shown(&start("read_file", json!({ "Path": "/home/x/Documents/Notes/Ferry.md" }))), "Reading Ferry.md");
        assert_eq!(call_shown(&start("search_web", json!({ "query": "ferry times" }))), "Searching web: ferry times");
        assert_eq!(call_shown(&start("update_steps", json!({ "steps": [{ "title": "Check", "status": "in_progress" }] }))), "Steps (0/1): Check");
        assert_eq!(call_shown(&json!({ "toolName": "bash" })), "Running…");
    }

    #[test]
    fn a_transcript_is_all_that_was_said_under_what_it_answered() {
        let transcript = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "When?" }] },
            { "role": "assistant", "content": [
                { "type": "thinking", "text": "The note says." },
                { "type": "text", "text": "I will look." },
                { "type": "toolCall", "name": "bash", "arguments": { "command": "cat note" }, "output": "nine" },
                { "type": "text", "text": "At **nine**." },
            ] },
            // A tool-only pass with no text must not append trailing blank lines.
            { "role": "assistant", "content": [{ "type": "toolCall", "name": "bash", "arguments": { "command": "true" } }] },
            { "role": "user", "content": [{ "type": "text", "text": "And then?" }] },
            { "role": "assistant", "content": [], "errorMessage": "The model stopped." },
            { "role": "user", "content": [{ "type": "text", "text": "Unanswered" }] },
        ] });
        let got = exchanges_of(&transcript, &[]);
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].asked.as_str(), got[0].said.as_str(), got[0].failed), ("When?", "I will look.\n\nAt **nine**.", false));
        assert_eq!(got[0].segments.len(), 4);
        assert!(matches!(&got[0].segments[0], AnswerSegment::Work(s) if s.len() == 1 && s[0].kind == WorkKind::Thinking));
        assert_eq!(got[0].segments[1], AnswerSegment::Text("I will look.".into()));
        assert!(matches!(&got[0].segments[2], AnswerSegment::Work(s) if s.len() == 1 && s[0].kind == WorkKind::Bash && s[0].detail == "nine"));
        assert_eq!(got[0].segments[3], AnswerSegment::Text("At **nine**.".into()));
        assert_eq!((got[1].asked.as_str(), got[1].said.as_str(), got[1].failed), ("And then?", "The model stopped.", true));
        assert_eq!(got[1].segments, vec![AnswerSegment::Text("The model stopped.".into())]);

        // Interleaved parallel lanes pair each answer back to its own lane's prompt, in query-sent order.
        let interleaved = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Refactor auth" }] },
            { "role": "user", "lane": "l2", "content": [{ "type": "text", "text": "Flight?" }] },
            { "role": "assistant", "lane": "l2", "content": [{ "type": "text", "text": "NH848." }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "Auth done." }] },
        ] });
        let paired = exchanges_of(&interleaved, &[]);
        assert_eq!(paired.len(), 2);
        assert_eq!((paired[0].lane.as_str(), paired[0].asked.as_str(), paired[0].said.as_str()), ("main", "Refactor auth", "Auth done."));
        assert_eq!((paired[1].lane.as_str(), paired[1].asked.as_str(), paired[1].said.as_str()), ("l2", "Flight?", "NH848."));

        // A lane still running stays in query-sent order with its live `doing` status instead of dropping out.
        let in_flight = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Refactor auth" }] },
            { "role": "user", "lane": "l2", "content": [{ "type": "text", "text": "Flight?" }] },
            { "role": "assistant", "lane": "l2", "content": [{ "type": "text", "text": "NH848." }] },
        ] });
        let active = vec![Running {
            lane: "main".into(),
            asked: "Refactor auth".into(),
            doing: Some("Running cargo test".into()),
            said: "Draft ready to send.".into(),
            question_said: None,
            parts: Vec::new(),
            drafts: Vec::new(),
            question: None,
            queued: vec!["And the docs".into()],
            steering: Vec::new(),
        }];
        let with_running = exchanges_of(&in_flight, &active);
        assert_eq!(with_running.len(), 2);
        assert_eq!(
            (
                with_running[0].lane.as_str(),
                with_running[0].asked.as_str(),
                with_running[0].running,
                with_running[0].doing.as_deref(),
                with_running[0].said.as_str()
            ),
            ("main", "Refactor auth", true, Some("Running cargo test"), "Draft ready to send.")
        );
        assert_eq!(running_note(&with_running[0]), "Running cargo test");
        assert_eq!(with_running[0].queued, ["And the docs"]);
        assert_eq!(
            (queued_label("And the docs\nand more", false), queued_label("And the docs", true)),
            ("Queued: And the docs".into(), "Steering: And the docs".into())
        );
        assert_eq!(
            (with_running[1].lane.as_str(), with_running[1].asked.as_str(), with_running[1].running, with_running[1].said.as_str()),
            ("l2", "Flight?", false, "NH848.")
        );
    }

    #[test]
    fn what_the_ghost_looked_at_is_the_exchanges_cards() {
        let sources = json!({ "type": "sources", "cited": [
            { "app": "cloudmail", "id": "m1", "read": true, "title": "Ferry tickets", "from": "Sara", "text": "Two for the 9:10." },
            { "app": "files", "id": "/home/owner/Documents/Notes/Ferry trip.md", "read": true, "title": "Ferry trip" },
            { "id": "no app or title" },
        ], "also": [{ "app": "cloudmail", "id": "m3", "title": "Newsletter" }] });
        let transcript = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "When?" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "At nine." }, sources] },
        ] });
        let exchanges = exchanges_of(&transcript, &[]);
        assert_eq!((exchanges[0].said.as_str(), exchanges[0].also.len(), exchanges[0].also[0].title.as_str()), ("At nine.", 1, "Newsletter"));
        let card = |app: &str, id: &str, title: &str, about: &str, text: &str| Card {
            app: app.into(),
            id: id.into(),
            title: title.into(),
            about: about.into(),
            text: text.into(),
        };
        assert_eq!(
            exchanges[0].sources,
            [
                card("cloudmail", "m1", "Ferry tickets", "Sara", "Two for the 9:10."),
                card("files", "/home/owner/Documents/Notes/Ferry trip.md", "Ferry trip", "", "")
            ]
        );
        assert_eq!((glyph(&card("cloudmail", "m1", "", "", "")), glyph(&card("an app not known", "", "", "", ""))), ("\u{f01f0}", "\u{f0349}"));
        // An item of `icloud` has the glyph of the app before the colon of its id, else iCloud's own.
        let icloud = |id: &str| glyph(&card("icloud", id, "", "", ""));
        assert_eq!(
            [icloud("notes:Groceries.md"), icloud("mail:t1"), icloud("findmy:d1"), icloud("files:x"), icloud("")],
            ["\u{f039b}", "\u{f01f0}", "\u{f034e}", "\u{f0163}", "\u{f0163}"]
        );
        // A file opens in its program, Recall's item being one; an item opens by its app's command, where the
        // app has one, and its id is never read as a flag or traversal path.
        assert_eq!(here(&card("files", "/home/owner/Ferry trip.md", "", "", "")), Some(Open::File("file:///home/owner/Ferry%20trip.md".into())));
        assert!(matches!(here(&card("recall", "/home/owner/scan.pdf", "", "", "")), Some(Open::File(_))));
        assert_eq!(here(&card("files", "/home/owner/../etc/passwd", "", "", "")), None);
        assert_eq!(here(&card("files", "/home/owner/bad\nid", "", "", "")), None);
        assert_eq!(here(&card("lastbook", "read:burns:3", "", "", "")), Some(Open::Item("lastbook".into(), "read:burns:3".into())));
        assert_eq!(here(&card("lastbook", "--dry-run", "", "", "")), None);
        assert_eq!(here(&card("lastbook", " --dry-run", "", "", "")), None);
        assert_eq!(here(&card("lastbook", "ok\n--dry-run", "", "", "")), None);
        assert_eq!(here(&card("lastbook", "", "", "", "")), None);
        // `icloud open` takes the whole `<app>:<id>` as its one argument.
        assert_eq!(here(&card("icloud", "notes:Groceries.md", "", "", "")), Some(Open::Item("icloud".into(), "notes:Groceries.md".into())));
        assert_eq!(here(&card("icloud-notes", "Groceries.md", "", "", "")), None);
        assert_eq!(here(&card("an-app-not-known", "m1", "", "", "")), None);
        assert_eq!(here(&card("recall", "not a path", "", "", "")), None);
    }

    #[test]
    fn prompt_and_panel_footers_surface_only_contextual_cues() {
        // Fresh empty prompt: no inline key noise.
        assert_eq!(prompt_hint(false, false, false, false, false, 0, None, 0, 0), "");
        // Idle prompt with prior turns: only the non-obvious history cue (and threads shortcut when 2+ open).
        assert_eq!(prompt_hint(false, false, false, false, false, 3, None, 0, 1), "↑ earlier");
        assert_eq!(prompt_hint(false, false, false, false, false, 3, None, 0, 2), "↑ earlier · Ctrl+Tab threads");
        // While stepping through turns, the panel owns the counter; only show thread rotation cue if 2+ open.
        assert_eq!(prompt_hint(false, false, false, false, false, 3, Some(1), 0, 1), "");
        assert_eq!(prompt_hint(false, false, false, false, false, 3, Some(1), 0, 2), "Ctrl+Tab threads");
        // Stepping onto a still-running background turn surfaces Ctrl+C stop.
        assert_eq!(prompt_hint(false, true, false, false, false, 3, Some(0), 1, 1), "Ctrl+C stop");
        assert_eq!(prompt_hint(false, true, false, false, false, 3, Some(0), 2, 2), "1 other running · Ctrl+C stop");
        // Single-select question / machine picker: option chips carry their own keycaps, even mid-turn.
        assert_eq!(prompt_hint(false, false, true, false, false, 3, None, 0, 1), "");
        assert_eq!(prompt_hint(true, false, true, false, false, 3, None, 1, 1), "");
        // Multi-select question: surface the Space toggle + Enter confirm cue.
        assert_eq!(prompt_hint(true, false, true, true, false, 3, None, 1, 1), "Space toggle · Enter confirm");
        // Ambiguous routing disambiguation picker surfaces its concise shortcuts.
        assert_eq!(prompt_hint(false, false, true, false, true, 3, None, 0, 2), "Enter pick · N new · Esc cancel");
        // Mid-turn prompt (follow-up): only Ctrl+C stop, or quiet count when parallel lanes run.
        assert_eq!(prompt_hint(true, false, false, false, false, 3, None, 1, 1), "Ctrl+C stop");
        assert_eq!(prompt_hint(true, false, false, false, false, 3, None, 2, 2), "1 other running · Ctrl+C stop");
        assert_eq!(prompt_hint(false, false, false, false, false, 3, None, 1, 1), "1 running in background");

        // Panel turn counter appears only while stepping through history.
        assert_eq!(turn_counter(None, 3), "");
        assert_eq!(turn_counter(Some(0), 0), "");
        assert_eq!(turn_counter(Some(0), 1), "1 / 1");
        assert_eq!(turn_counter(Some(2), 5), "3 / 5");

        // Dictation shortcut belongs in the microphone tooltip, never inline text.
        assert_eq!(dictate_tooltip(None), "Dictate");
        assert_eq!(dictate_tooltip(Some(&[])), "Dictate");
        assert_eq!(dictate_tooltip(Some(&["Alt".into(), "Space".into()])), "Dictate (Alt+Space)");
    }

    #[test]
    fn panel_and_prompt_fit_within_the_monitor_height_on_tall_questions() {
        // On a 720px–1440px layer-shell display with tall sources, 4 tall multi-line options, and a visible two-row
        // prompt card, the budgeted heights of sources + options + scroll + fixed chrome + prompt + bottom margin stay
        // within screen_h.
        for screen_h in [720, 864, 900, 1080, 1440] {
            for sources_natural in [0, 260] {
                let prompt_h = 84;
                let gaps = if sources_natural > 0 { 3 } else { 2 };
                let fixed_h = PANEL_CHROME_Y + gaps * PANEL_GAP + ASKED_MAX;
                let options_natural = 310;
                let (sources_cap, options_cap, scroll_cap) = panel_heights(screen_h, true, prompt_h, fixed_h, sources_natural, options_natural, true);
                let used = (f64::from(screen_h) * RAISED) as i32
                    + ROOT_PAD_Y
                    + TOP_GAP
                    + prompt_h
                    + ROOT_GAP
                    + fixed_h
                    + sources_natural.min(sources_cap)
                    + options_natural.min(options_cap)
                    + scroll_cap;
                assert!(
                    used <= screen_h,
                    "screen_h={screen_h} sources={sources_natural}: used={used} (sources_cap={sources_cap}, options_cap={options_cap}, scroll_cap={scroll_cap})"
                );
                assert!(scroll_cap >= MIN_SCROLL);
            }
        }
        // Without options, sources, or a visible prompt, an answer still gets the full TALLEST share on 1080p.
        let (_, _, scroll_cap) = panel_heights(1080, true, 0, PANEL_CHROME_Y + PANEL_GAP + 24, 0, 0, true);
        assert_eq!(scroll_cap, (1080.0 * TALLEST) as i32);
        // Zero/short monitor geometry before compositor settles must never panic on clamp.
        for short in [0, 100, 174] {
            let (_, _, cap) = panel_heights(short, true, 84, PANEL_CHROME_Y, 0, 0, true);
            assert!(cap >= MIN_SCROLL);
        }
    }

    #[test]
    fn fixed_width_clamp_holds_bar_constant_on_wide_screens_without_underallocating() {
        // Inside a 1920px full-screen layer-shell overlay, both bar width and vertical wrap width stay at WIDTH (760).
        assert_eq!(clamped_widths(WIDTH, 280, -1), (WIDTH, WIDTH));
        assert_eq!(clamped_widths(WIDTH, 280, 1920), (WIDTH, WIDTH));
        assert_eq!(clamped_widths(WIDTH, 280, WIDTH), (WIDTH, WIDTH));
        // A narrower allocation than WIDTH is respected down to child_min, never below child_min.
        assert_eq!(clamped_widths(WIDTH, 280, 500), (WIDTH, 500));
        assert_eq!(clamped_widths(WIDTH, 280, 200), (WIDTH, 280));
        // If child_min exceeds a narrow monitor cap, never return less than child_min.
        assert_eq!(clamped_widths(240, 320, 240), (320, 320));
    }

    #[test]
    fn attention_tabs_include_open_lanes_and_parse_disambiguation_options() {
        let conv = json!({
            "activeLanes": [
                { "lane": "l3", "asked": "Deploy build", "doing": "Running tests", "question": null, "followUp": [], "steering": [] }
            ],
            "unreadLanes": [
                { "lane": "l2", "title": "Flight check", "preview": "NH848 at 09:10", "updatedAt": "2026-06-01T10:05:00.000Z", "failed": false },
                { "lane": "main", "title": "Refactor auth", "preview": "Build failed", "updatedAt": "2026-06-01T10:02:00.000Z", "failed": true }
            ],
            "openLanes": [
                { "lane": "l2", "title": "Flight check", "preview": "NH848 at 09:10", "updatedAt": "2026-06-01T10:05:00.000Z", "unread": true, "failed": false, "ageSecs": 120 },
                { "lane": "l4", "title": "Weekend hike", "preview": "Pack rain jacket", "updatedAt": "2026-05-30T09:00:00.000Z", "unread": false, "failed": false, "ageSecs": 172800 }
            ]
        });
        let active = active_lanes_of(Some(&conv));
        let unread = unread_lanes_of(Some(&conv));
        let open = open_lanes_of(Some(&conv));
        assert_eq!(unread.len(), 2);
        assert_eq!(unread[0].lane, "l2");
        assert!(unread[1].failed);
        assert_eq!(open.len(), 2);
        assert_eq!(format_age_secs(open[1].age_secs), "2d");
        assert_eq!(format_age_secs(14 * 86_400), "2w");

        // Single lane never renders a tab bar.
        assert!(attention_tabs(&[], &[], &unread[..1], &[], &[], Some("l2"), None).is_empty());

        // Multiple parallel/open lanes render pills with urgent/working dots, open idle lanes, and active highlight.
        let tabs = attention_tabs(&["l2".into(), "main".into()], &active, &unread, &open, &[], Some("l2"), None);
        assert_eq!(tabs.len(), 4);
        assert_eq!((tabs[0].lane.as_str(), tabs[0].urgent, tabs[0].working, tabs[0].active), ("l2", true, false, true));
        assert_eq!((tabs[1].lane.as_str(), tabs[1].urgent, tabs[1].working, tabs[1].active), ("main", true, false, false));
        assert_eq!((tabs[2].lane.as_str(), tabs[2].urgent, tabs[2].working, tabs[2].active), ("l3", false, true, false));
        assert_eq!((tabs[3].lane.as_str(), tabs[3].urgent, tabs[3].working, tabs[3].label.as_str()), ("l4", false, false, "Weekend hike"));

        // After marking `l2` read, keeping it in `session_lanes` preserves both pills so the owner can flip back.
        let after_read = attention_tabs(&["l2".into(), "main".into()], &[], &unread[1..], &[], &[], Some("l2"), None);
        assert_eq!(after_read.len(), 2);
        assert_eq!((after_read[0].lane.as_str(), after_read[0].urgent, after_read[0].active), ("main", true, false));
        assert_eq!((after_read[1].lane.as_str(), after_read[1].urgent, after_read[1].active), ("l2", false, true));

        // Ambiguous routing `choose_lane` SSE payload parses options and builds clean subtitles.
        let choose_ev = json!({
            "type": "choose_lane",
            "auditId": "aud-1",
            "options": [
                { "lane": "l2", "title": "Flight check", "preview": "NH848 at 09:10", "unread": true, "ageSecs": 120 },
                { "lane": "l3", "title": "Deploy build", "preview": "Running tests", "running": true, "ageSecs": 5 },
                { "lane": "new", "title": "New conversation" }
            ]
        });
        let opts = disambig_options_of(&choose_ev);
        assert_eq!(opts.len(), 3);
        assert_eq!(disambig_subtitle(&opts[0]).as_deref(), Some("Unread · 2m · NH848 at 09:10"));
        assert_eq!(disambig_subtitle(&opts[1]).as_deref(), Some("Working · Running tests"));
        assert_eq!(disambig_subtitle(&opts[2]), None);
    }

    #[test]
    fn typing_grace_guards_click_off_briefly_after_typing_keys() {
        let none = gdk::ModifierType::empty();
        assert!(is_typing_key(gdk::Key::a, none));
        assert!(is_typing_key(gdk::Key::A, gdk::ModifierType::SHIFT_MASK));
        assert!(is_typing_key(gdk::Key::space, none));
        assert!(is_typing_key(gdk::Key::BackSpace, none));
        assert!(is_typing_key(gdk::Key::Delete, none));
        assert!(is_typing_key(gdk::Key::Left, none));
        assert!(!is_typing_key(gdk::Key::Escape, none));
        assert!(!is_typing_key(gdk::Key::Return, none));
        assert!(!is_typing_key(gdk::Key::Shift_L, none));
        assert!(!is_typing_key(gdk::Key::a, gdk::ModifierType::CONTROL_MASK));
        assert!(!is_typing_key(gdk::Key::g, gdk::ModifierType::ALT_MASK));

        let now = Instant::now();
        assert!(!within_typing_grace(None, now));
        assert!(within_typing_grace(Some(now), now));
        assert!(within_typing_grace(Some(now), now + CLICK_OFF_GRACE - Duration::from_millis(1)));
        assert!(!within_typing_grace(Some(now), now + CLICK_OFF_GRACE));
    }

    #[test]
    fn relocate_exchange_tracks_stepped_turn_by_entry_id_across_sliding_page_shifts() {
        let mk = |id: &str, lane: &str, asked: &str, running: bool| Exchange {
            id: id.into(),
            lane: lane.into(),
            asked: asked.into(),
            said: if running { String::new() } else { "done".into() },
            segments: if running { Vec::new() } else { vec![AnswerSegment::Text("done".into())] },
            running,
            doing: running.then(|| "Thinking…".into()),
            queued: Vec::new(),
            steering: Vec::new(),
            failed: false,
            sources: Vec::new(),
            also: Vec::new(),
            drafts: Vec::new(),
        };
        // Window slid forward by 1 when a new running turn appended: `e2` moved from index 1 -> 0.
        let shifted = vec![mk("e2", "main", "Prev", false), mk("e3", "l2", "Running", true)];
        assert_eq!(relocate_exchange(&shifted, "e2", "main", "Prev"), Some(0));
        // Fallback by `(lane, asked)` still works when a mock transcript omits `entryId`.
        assert_eq!(relocate_exchange(&shifted, "", "main", "Prev"), Some(0));
        // An exchange that dropped off the window returns None.
        assert_eq!(relocate_exchange(&shifted, "e1", "main", "Oldest"), None);
    }

    #[test]
    fn image_attachment_sniffing_composing_and_asked_formatting() {
        assert_eq!(image_mime_from_bytes(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(image_mime_from_bytes(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(image_mime_from_bytes(b"GIF89a..."), Some("image/gif"));
        assert_eq!(image_mime_from_bytes(b"RIFF1234WEBP"), Some("image/webp"));
        assert_eq!(image_mime_from_bytes(b"plain text"), None);

        let composed = compose_prompt_with_attachments("What is this error?", &["attachments/a.png".into(), "attachments/b.jpg".into()]);
        assert_eq!(composed, "What is this error?\n\n![image](attachments/a.png)\n\n![image](attachments/b.jpg)");
        assert_eq!(format_asked_display(&composed), "What is this error?  [2 images]");
        assert_eq!(MAX_ATTACHMENT_BYTES, ghostd::attachments::MAX_ATTACHMENT_BYTES);
        let many: Vec<String> = (0..10).map(|i| format!("attachments/img-{i}.png")).collect();
        let composed_many = compose_prompt_with_attachments("Batch", &many);
        assert_eq!(format_asked_display(&composed_many), "Batch  [10 images]");
        assert_eq!(format_asked_display("![image](attachments/a.png)"), "[Image]");
        assert_eq!(format_asked_display("Just text"), "Just text");
    }

    #[test]
    fn active_lanes_of_parses_multiple_staged_drafts_and_falls_back_to_single_draft() {
        let conv = json!({
            "activeLanes": [
                {
                    "lane": "l3",
                    "asked": "Review",
                    "doing": "Asking you",
                    "drafts": [
                        { "app": "wacli", "id": "c1", "title": "Emy", "text": "Photo of envelope?" },
                        { "app": "wacli", "id": "c2", "title": "Rentokil", "text": "Update on lamps?" }
                    ]
                },
                {
                    "lane": "main",
                    "asked": "Legacy",
                    "draft": { "app": "cloudmail", "id": "d1", "title": "Invoice", "text": "Attached." }
                }
            ]
        });
        let lanes = active_lanes_of(Some(&conv));
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0].drafts.len(), 2);
        assert_eq!(lanes[0].drafts[0].title, "Emy");
        assert_eq!(lanes[0].drafts[1].title, "Rentokil");
        assert_eq!(lanes[1].drafts.len(), 1);
        assert_eq!(lanes[1].drafts[0].app, "cloudmail");

        // Running lane with no unanswered user row in the transcript still synthesizes an exchange so context/drafts stay visible.
        let synthetic = json!({
            "activeLanes": [{
                "lane": "l4",
                "asked": "Review",
                "doing": "Asking you",
                "questionSaid": "Decision 3/8 context for Sara.",
                "drafts": [{ "app": "wacli", "id": "c3", "title": "Sara", "text": "Sounds good" }]
            }]
        });
        let running = active_lanes_of(Some(&synthetic));
        assert_eq!(running[0].said, "Decision 3/8 context for Sara.");
        let ex = exchanges_of(&json!({ "messages": [] }), &running);
        assert_eq!(ex.len(), 1);
        assert_eq!(ex[0].lane, "l4");
        assert_eq!(ex[0].said, "Decision 3/8 context for Sara.");
        assert_eq!(ex[0].drafts.len(), 1);
    }

    #[test]
    fn inline_work_segments_and_summaries_cover_multi_output_notices_live_parts_and_questions() {
        // Active lane with structured `parts` preserves work rows between outputs while keeping `said` prose-only.
        let conv = json!({
            "activeLanes": [{
                "lane": "main",
                "asked": "Run tests",
                "doing": "Waiting on Cargo test…",
                "said": "Started tests.\n\nAll passed.",
                "parts": [
                    { "type": "thinking", "text": "Let's run cargo test." },
                    { "type": "toolCall", "id": "c1", "name": "bash", "arguments": { "command": "cargo test", "description": "Cargo test" }, "output": "running in background" },
                    { "type": "text", "text": "Started tests." },
                    { "type": "notice", "text": "Cargo test finished", "detail": "42 passed" },
                    { "type": "text", "text": "All passed." }
                ]
            }]
        });
        let active = active_lanes_of(Some(&conv));
        let ex = exchanges_of(&json!({ "messages": [{ "role": "user", "content": [{ "type": "text", "text": "Run tests" }] }] }), &active);
        assert_eq!(ex.len(), 1);
        assert_eq!(ex[0].said, "Started tests.\n\nAll passed.");
        assert_eq!(ex[0].segments.len(), 4);
        let AnswerSegment::Work(ref lead) = ex[0].segments[0] else { panic!("leading work") };
        assert_eq!(work_summary_parts(lead), ("Thought, ran 1 command".into(), None));
        assert_eq!(ex[0].segments[1], AnswerSegment::Text("Started tests.".into()));
        let AnswerSegment::Work(ref mid) = ex[0].segments[2] else { panic!("middle notice") };
        assert_eq!(work_summary_parts(mid), ("Cargo test finished".into(), None));
        assert_eq!(ex[0].segments[3], AnswerSegment::Text("All passed.".into()));

        // Answered `ask_question` exposes the exact owner answer beside the summary,
        // while an unanswered in-flight `ask_question` is hidden until answered so it doesn't duplicate the open prompt.
        let pending_ask = vec![AnswerSegment::Work(vec![WorkStep {
            id: "q1".into(),
            kind: WorkKind::Ask,
            label: "Asking you".into(),
            detail: String::new(),
            failed: false,
            running: true,
        }])];
        assert!(visible_segments(&pending_ask).is_empty());
        let ask_steps = vec![WorkStep {
            id: "q1".into(),
            kind: WorkKind::Ask,
            label: "Asking you".into(),
            detail: "The south pier".into(),
            failed: false,
            running: false,
        }];
        assert_eq!(visible_segments(&[AnswerSegment::Work(ask_steps.clone())]).len(), 1);
        assert_eq!(work_summary_parts(&ask_steps), ("Asked you →".into(), Some("The south pier".into())));

        // Back-to-back assistant entries (e.g. post-`end_turn` proactive wakeup) insert a quiet follow-up divider.
        let proactive = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "Start server" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "Server started." }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "Server exited with code 1." }] }
        ] });
        let merged = exchanges_of(&proactive, &[]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].said, "Server started.\n\nServer exited with code 1.");
        assert_eq!(merged[0].segments.len(), 3);
        let AnswerSegment::Work(ref div) = merged[0].segments[1] else { panic!("follow-up divider") };
        assert_eq!(work_summary_parts(div), ("Follow-up update".into(), None));

        // Open `ask_question` scopes the displayed context strictly to `questionSaid` (excluding earlier decisions and diffs),
        // even when `questionSaid` is empty on a self-contained question.
        let q2_conv = json!({
            "activeLanes": [{
                "lane": "l8",
                "asked": "Daily review",
                "doing": "Asking you",
                "said": "Decision 1 context\n\nReminders/Bills.md +1 -1\n\nDecision 2 context",
                "questionSaid": "Decision 2 context",
                "question": { "id": "q2", "text": "Handle Decision 2?", "questions": [{ "id": "q1", "text": "Handle Decision 2?", "options": [{ "value": "1", "label": "Yes" }] }] },
                "parts": [
                    { "type": "text", "text": "Decision 1 context" },
                    { "type": "toolCall", "id": "q1", "name": "ask_question", "arguments": {}, "output": "Approved 1" },
                    { "type": "text", "text": "Reminders/Bills.md +1 -1", "change": { "path": "Reminders/Bills.md", "added": 1, "removed": 1 } },
                    { "type": "text", "text": "Decision 2 context" },
                    { "type": "toolCall", "id": "q2", "name": "ask_question", "arguments": {}, "running": true }
                ]
            }]
        });
        let q2_active = active_lanes_of(Some(&q2_conv));
        let q2_ex = exchanges_of(
            &json!({ "messages": [{ "role": "user", "lane": "l8", "content": [{ "type": "text", "text": "Daily review" }] }] }),
            &q2_active,
        );
        assert_eq!(q2_ex[0].said, "Decision 2 context");
        assert_eq!(q2_ex[0].segments, vec![AnswerSegment::Text("Decision 2 context".into())]);

        let empty_q_conv = json!({
            "activeLanes": [{
                "lane": "l8",
                "asked": "Daily review",
                "doing": "Asking you",
                "said": "Decision 1 context\n\nDecision 2 context",
                "questionSaid": "",
                "question": { "id": "q3", "text": "Archive 5 newsletters?", "questions": [{ "id": "q1", "text": "Archive 5 newsletters?", "options": [{ "value": "1", "label": "Archive" }] }] },
                "parts": [
                    { "type": "text", "text": "Decision 1 context" },
                    { "type": "toolCall", "id": "q1", "name": "ask_question", "arguments": {}, "output": "Approved 1" }
                ]
            }]
        });
        let empty_q_active = active_lanes_of(Some(&empty_q_conv));
        let empty_q_ex = exchanges_of(
            &json!({ "messages": [{ "role": "user", "lane": "l8", "content": [{ "type": "text", "text": "Daily review" }] }] }),
            &empty_q_active,
        );
        assert_eq!(empty_q_ex[0].said, "");
        assert!(empty_q_ex[0].segments.is_empty());

        // Between answering Decision 1 and opening Decision 2, earlier decided prose stays hidden while the answered ask & live tool stay visible.
        let between_conv = json!({
            "activeLanes": [{
                "lane": "l8",
                "asked": "Daily review",
                "doing": "Running bash",
                "said": "Decision 1 context",
                "parts": [
                    { "type": "text", "text": "Decision 1 context" },
                    { "type": "toolCall", "id": "q1", "name": "ask_question", "arguments": {}, "output": "Approved 1" },
                    { "type": "toolCall", "id": "b1", "name": "bash", "arguments": { "command": "send-mail" }, "running": true }
                ]
            }]
        });
        let between_active = active_lanes_of(Some(&between_conv));
        let between_ex = exchanges_of(
            &json!({ "messages": [{ "role": "user", "lane": "l8", "content": [{ "type": "text", "text": "Daily review" }] }] }),
            &between_active,
        );
        assert_eq!(between_ex[0].said, "");
        assert_eq!(between_ex[0].segments.len(), 1);
        let AnswerSegment::Work(ref after_steps) = between_ex[0].segments[0] else { panic!("work after answer") };
        assert_eq!(work_summary_parts(after_steps), ("Ran 1 command, asked you →".into(), Some("Approved 1".into())));
    }

    #[test]
    fn stop_withdrawn_follow_ups_merge_ahead_of_existing_composer_draft() {
        // Absent or empty `withdrawn` leaves the composer untouched.
        assert_eq!(merge_withdrawn_follow_ups(&json!({ "stopped": true }), "draft"), None);
        assert_eq!(merge_withdrawn_follow_ups(&json!({ "stopped": true, "withdrawn": [] }), "draft"), None);
        assert_eq!(merge_withdrawn_follow_ups(&json!({ "stopped": true, "withdrawn": [{ "lane": "main", "texts": ["", "   "] }] }), "draft"), None);

        // Single and multiple withdrawn follow-ups restore cleanly when composer is empty or whitespace.
        let one = json!({ "stopped": true, "withdrawn": [{ "lane": "main", "texts": ["Check the ferry"] }] });
        assert_eq!(merge_withdrawn_follow_ups(&one, "").as_deref(), Some("Check the ferry"));
        assert_eq!(merge_withdrawn_follow_ups(&one, "   ").as_deref(), Some("Check the ferry"));

        // Non-empty existing draft stays after withdrawn texts, separated by `\n\n`.
        assert_eq!(merge_withdrawn_follow_ups(&one, "And pack rain gear").as_deref(), Some("Check the ferry\n\nAnd pack rain gear"));

        // Multiple follow-ups across lanes preserve order ahead of the existing draft.
        let multi = json!({
            "stopped": true,
            "withdrawn": [
                { "lane": "main", "texts": [" First follow-up ", "Second follow-up"] },
                { "lane": "l2", "texts": ["Third from l2"] }
            ]
        });
        assert_eq!(
            merge_withdrawn_follow_ups(&multi, "Current draft").as_deref(),
            Some("First follow-up\n\nSecond follow-up\n\nThird from l2\n\nCurrent draft")
        );
    }

    #[test]
    fn model_named_and_ways_in_for_handle_multi_account_subscriptions_and_api_keys() {
        // Legacy/default stand-in keeps exact label so Broadway QA matches unchanged.
        assert_eq!(model_named(&json!({ "model": { "where": "cloud", "name": "Stand-in", "chosen": null } })), format!("{CLOUD}  Stand-in"));
        // Main subscription omits redundant "Main" suffix; secondary account shows its label.
        assert_eq!(
            model_named(&json!({ "model": { "where": "cloud", "name": "claude-opus-4-6", "account": "Main", "auth": "sub" } })),
            format!("{CLOUD}  claude-opus-4-6")
        );
        assert_eq!(
            model_named(&json!({ "model": { "where": "cloud", "name": "claude-opus-4-6", "account": "SummonGhost", "auth": "sub" } })),
            format!("{CLOUD}  claude-opus-4-6 · SummonGhost")
        );
        // API-key account clearly shows `API` suffix.
        assert_eq!(
            model_named(&json!({ "model": { "where": "cloud", "name": "claude-sonnet-4-6", "account": "Work", "auth": "api" } })),
            format!("{CLOUD}  claude-sonnet-4-6 · Work · API")
        );
        assert_eq!(
            model_named(&json!({ "model": { "where": "cloud", "name": "Anthropic", "account": "Anthropic", "auth": "api" } })),
            format!("{CLOUD}  Anthropic · API")
        );
        // A ready API key satisfies `ways_in_for` so the bar does not claim no model can answer.
        let ghost_with_api = json!({
            "runtimes": [
                { "id": "local", "available": false, "exhausted": false, "signedOut": false },
                { "id": "agy", "available": false, "exhausted": false, "signedOut": false }
            ],
            "accounts": [
                { "target": "api:anthropic", "auth": "api", "available": true, "exhausted": false, "signedOut": false }
            ]
        });
        assert!(ways_in_for(&ghost_with_api).is_empty());
    }
}
