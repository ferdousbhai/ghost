//! `ghost say`: send a turn and print it as it streams, or queue a follow-up
//! into a running one.
use super::common::{stdin_text, typed_line};
use super::output::{Rendered, dim};
use super::{CliError, Context, EXIT_FAILURE, EXIT_INTERRUPTED, EXIT_SUCCESS};
use crate::abort::Abort;
use crate::client::{Client, ClientError};
use crate::turn::{OwnerQuestion, call_shown, format_steps_lines, steps_of};
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

// ── Ctrl-C ──────────────────────────────────────────────────────────────
//
// The turn outlives this process, so the first Ctrl-C asks ghostd to stop it
// and the command keeps reading: the stream then ends with the turn's own
// `aborted` error and the command exits 130. A second Ctrl-C ends the process.
//
// All of it is here. The signal handler does the one thing a handler safely
// can, setting a flag; `SA_RESETHAND` puts the default action back as the
// handler is entered, which is what makes the second Ctrl-C fatal. A watcher
// thread polls the flag and sends the stop request. Dropping the watch ends
// the watcher and restores the action that was in place before.

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

struct InterruptWatch {
    previous: libc::sigaction,
    done: Abort,
    watcher: Option<JoinHandle<()>>,
}

impl InterruptWatch {
    /// Catch the next SIGINT and run `stop` once when it arrives.
    fn install(stop: impl FnOnce() + Send + 'static) -> Self {
        INTERRUPTED.store(false, Ordering::SeqCst);
        // SAFETY: both structs are plain data that zeroes initialise; the
        // handler only stores to an atomic, which is async-signal-safe.
        let previous = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigint as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESETHAND;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGINT, &action, &mut previous);
            previous
        };
        let done = Abort::new();
        let ended = done.clone();
        let watcher = std::thread::spawn(move || {
            while !INTERRUPTED.load(Ordering::SeqCst) {
                if ended.wait(Duration::from_millis(25)) {
                    return;
                }
            }
            stop();
        });
        Self { previous, done, watcher: Some(watcher) }
    }

    fn interrupted(&self) -> bool {
        INTERRUPTED.load(Ordering::SeqCst)
    }
}

impl Drop for InterruptWatch {
    fn drop(&mut self) {
        self.done.abort();
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        // SAFETY: `previous` is the action `sigaction` itself reported at install.
        unsafe {
            libc::sigaction(libc::SIGINT, &self.previous, std::ptr::null_mut());
        }
    }
}

// ── The turn ────────────────────────────────────────────────────────────

/// Maximum bytes accepted on stdin for `ghost say` (1 MiB).
const MAX_SAY_STDIN_BYTES: u64 = 1_048_576;

/// The message: the words on the command line, or stdin when the only word
/// is `-` or there are none and stdin is not a terminal.
fn message_text(ctx: &mut Context) -> Result<String, CliError> {
    let (words, stdin) = (&ctx.parsed.positionals, &mut ctx.runtime.stdin);
    match words.as_slice() {
        [] if stdin.is_tty => Ok(String::new()),
        [] => stdin_text(stdin, Some(MAX_SAY_STDIN_BYTES)).map_err(CliError::usage),
        [only] if only == "-" => stdin_text(stdin, Some(MAX_SAY_STDIN_BYTES)).map_err(CliError::usage),
        words => Ok(words.join(" ")),
    }
}

fn tool_name(event: &Value) -> &str {
    event.get("toolName").and_then(Value::as_str).unwrap_or("tool")
}

/// A call as it is shown: a shell command whole as a shell echoes it, or the shared 15-tool label.
fn tool_description(event: &Value) -> String {
    let name = tool_name(event);
    let args = event.get("arguments").unwrap_or(&Value::Null);
    if name == "bash"
        && let Some(command) = args.get("command").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty())
    {
        return format!("$ {command}");
    }
    format!("⚙ {}", call_shown(name, args))
}

fn prompt_question_tty(ctx: &mut Context, answer_client: &mut Client, timeout: Option<Duration>, question: &OwnerQuestion) {
    let multi_q = question.questions.len() > 1;
    let mut answers = Map::new();
    for (q_idx, item) in question.questions.iter().enumerate() {
        if multi_q {
            ctx.err(&format!("\n[{}/{}] {}\n", q_idx + 1, question.questions.len(), item.text));
        } else {
            ctx.err(&format!("\n{}\n", item.text));
        }
        for (i, opt) in item.options.iter().enumerate() {
            match &opt.description {
                Some(desc) => ctx.err(&format!("  {}. {} — {desc}\n", i + 1, opt.label)),
                None => ctx.err(&format!("  {}. {}\n", i + 1, opt.label)),
            }
        }
        let cue = if item.multi_select {
            "Answer (comma-separated numbers or text, Enter to cancel): "
        } else {
            "Answer (number or text, Enter to cancel): "
        };
        ctx.err(cue);
        let typed = typed_line(&mut ctx.runtime.stdin.reader);
        if typed.is_empty() {
            let _ = answer_client.request("POST", "/api/conversation/answer", Some(&json!({ "id": question.id, "cancel": true })), timeout);
            return;
        }
        if !multi_q {
            let body = json!({ "id": question.id, "text": typed });
            let _ = answer_client.request("POST", "/api/conversation/answer", Some(&body), timeout);
            return;
        }
        if item.multi_select {
            let tokens: Vec<&str> = typed.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            if tokens.len() > 1 {
                answers.insert(item.id.clone(), json!(tokens));
            } else {
                answers.insert(item.id.clone(), json!(typed));
            }
        } else {
            answers.insert(item.id.clone(), json!(typed));
        }
    }
    let body = json!({ "id": question.id, "answers": answers });
    let _ = answer_client.request("POST", "/api/conversation/answer", Some(&body), timeout);
}

/// What one turn's events add up to.
#[derive(Default)]
struct Turn {
    /// An owner `!command` streams as one bash card before any pass starts;
    /// its output is the card's summary (its tail), and it is this turn's
    /// whole answer. ghostd alone decides what a command is.
    pass_started: bool,
    owner_command: bool,
    final_text: String,
    /// The terminal event seen: true for `done`, false for `error`.
    done: Option<bool>,
    /// Reasoning as it streams, printed whole when something else follows it.
    thinking: String,
    /// Interactive disambiguation request returned when automatic lane routing was ambiguous.
    choose_lane: Option<Value>,
}

impl Turn {
    fn on_event(&mut self, ctx: &mut Context, answer_client: &mut Client, timeout: Option<Duration>, event: &Value) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let text = |key: &str| event.get(key).and_then(Value::as_str);
        if kind == "pass" {
            self.pass_started = true;
        } else if kind == "tool_execution_start" && !self.pass_started {
            self.owner_command = true;
        }
        if kind == "choose_lane" {
            self.choose_lane = Some(event.clone());
            return;
        }
        if kind == "error" {
            self.done = Some(false);
            let why = text("errorMessage").or(text("reason")).unwrap_or("turn failed");
            ctx.err(&format!("ghost: {why}\n"));
        } else if kind == "done" && self.done != Some(false) {
            self.done = Some(true);
        }
        ctx.emit(event, || {
            let (mut human, mut quiet) = (String::new(), String::new());
            match kind {
                // A new text block after a tool call or another block starts its own paragraph.
                "text_start" if !self.final_text.is_empty() => {
                    self.final_text.push_str("\n\n");
                    human = "\n\n".to_string();
                }
                "text_delta" => {
                    human = text("delta").unwrap_or("").to_string();
                    self.final_text.push_str(&human);
                }
                // The owner's message, sent while the turn ran, is a paragraph of its own, as the answer's next text is.
                "owner_message" => {
                    let said = text("text").unwrap_or_default();
                    human = match (self.final_text.is_empty(), self.final_text.ends_with('\n')) {
                        (true, _) => format!("{said}\n"),
                        (false, true) => format!("\n{said}"),
                        (false, false) => format!("\n\n{said}"),
                    };
                }
                "tool_execution_end" if self.owner_command => {
                    human = text("summary").map_or_else(String::new, |summary| format!("{summary}\n"));
                    quiet = human.clone();
                }
                "done" => {
                    let newline = if self.final_text.ends_with('\n') { "" } else { "\n" };
                    if !self.final_text.is_empty() {
                        human = newline.to_string();
                        quiet = format!("{}{newline}", self.final_text);
                    }
                }
                _ => {}
            }
            Rendered::Both { human, quiet }
        });
        // Everything else the turn holds goes to stderr, dimmed and whole: the
        // model's reasoning, each command, and what the command printed.
        let secondary = !ctx.parsed.boolean("json") && !ctx.parsed.boolean("quiet");
        let tty = ctx.runtime.stdout_is_tty;
        if !secondary {
            return;
        }
        if kind == "thinking" {
            self.thinking.push_str(text("delta").unwrap_or(""));
            return;
        }
        let thought = std::mem::take(&mut self.thinking);
        if !thought.trim().is_empty() {
            ctx.err(&format!("{}\n", dim(thought.trim(), tty)));
        }
        if kind == "tool_execution_start" {
            let name = tool_name(event);
            let args = event.get("arguments").unwrap_or(&Value::Null);
            ctx.err(&format!("{}\n", dim(&tool_description(event), tty)));
            if let Some(steps) = steps_of(name, args) {
                let body = format_steps_lines(&steps).lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
                ctx.err(&format!("{}\n", dim(&body, tty)));
            }
        } else if kind == "question" {
            if let Some(q) = OwnerQuestion::from_json(&event["question"]) {
                if ctx.runtime.stdin.is_tty && ctx.runtime.stdout_is_tty {
                    prompt_question_tty(ctx, answer_client, timeout, &q);
                } else {
                    ctx.err(&format!("\n{}\n", q.text));
                    for (i, opt) in q.questions.first().map(|item| item.options.as_slice()).unwrap_or_default().iter().enumerate() {
                        ctx.err(&format!("  {}. {}\n", i + 1, opt.label));
                    }
                    ctx.err(&format!("{}\n", dim("(waiting for answer: run `ghost answer <choice>`)", tty)));
                }
            }
        } else if kind == "question_answered" {
            let note = if event["cancelled"] == true {
                "✗ Question cancelled".to_string()
            } else if let Some(summary) = text("summary").filter(|s| !s.is_empty()) {
                format!("✓ Answered: {summary}")
            } else {
                "✓ Answered".to_string()
            };
            ctx.err(&format!("{}\n", dim(&note, tty)));
        } else if kind == "notice" {
            if let Some(label) = text("text").map(str::trim).filter(|s| !s.is_empty()) {
                let mark = if event.get("failed") == Some(&Value::Bool(true)) { "✗" } else { "▸" };
                ctx.err(&format!("{}\n", dim(&format!("{mark} {label}"), tty)));
                if let Some(detail) = text("detail").map(str::trim_end).filter(|s| !s.is_empty()) {
                    ctx.err(&format!("{}\n", dim(detail, tty)));
                }
            }
        } else if kind == "tool_execution_end" && !self.owner_command {
            let name = tool_name(event);
            let quiet_tool = matches!(name, "ask_question" | "update_steps") && event.get("isError") != Some(&Value::Bool(true));
            if let Some(output) = text("output").map(str::trim_end).filter(|output| !output.is_empty() && !quiet_tool) {
                ctx.err(&format!("{}\n", dim(output, tty)));
            }
            if event.get("isError") == Some(&Value::Bool(true)) {
                ctx.err(&format!("{}\n", dim(&format!("✗ {name}"), tty)));
            }
        }
    }
}

fn prompt_choose_lane_tty(ctx: &mut Context, event: &Value) -> Option<(Option<String>, String)> {
    let options = event.get("options").and_then(Value::as_array)?;
    if options.is_empty() {
        return None;
    }
    let audit_id = event.get("auditId").and_then(Value::as_str).unwrap_or_default().to_string();
    ctx.err("\nWhich conversation?\n");
    for (idx, opt) in options.iter().enumerate() {
        let lane = opt["lane"].as_str().unwrap_or("");
        let title = opt["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(lane);
        let preview = opt["preview"].as_str().map(str::trim).filter(|s| !s.is_empty());
        match preview {
            Some(p) => ctx.err(&format!("  {}. {title} — {p}\n", idx + 1)),
            None => ctx.err(&format!("  {}. {title}\n", idx + 1)),
        }
    }
    ctx.err("Conversation (number, Enter for 1, n for new, q to cancel): ");
    let typed = typed_line(&mut ctx.runtime.stdin.reader);
    let trimmed = typed.trim();
    if trimmed.eq_ignore_ascii_case("q") || trimmed.eq_ignore_ascii_case("cancel") {
        return None;
    }
    let chosen_lane = if trimmed.is_empty() {
        options[0]["lane"].as_str().unwrap_or("new").to_string()
    } else if trimmed.eq_ignore_ascii_case("n") || trimmed.eq_ignore_ascii_case("new") {
        "new".to_string()
    } else if let Ok(n) = trimmed.parse::<usize>()
        && n >= 1
        && n <= options.len()
    {
        options[n - 1]["lane"].as_str().unwrap_or("new").to_string()
    } else {
        let found = options.iter().find(|o| o["lane"].as_str() == Some(trimmed))?;
        found["lane"].as_str().unwrap_or("new").to_string()
    };
    Some(((chosen_lane != "new").then_some(chosen_lane), audit_id))
}

/// How long a follow-up waits for a conversation that is busy with something it cannot join.
const FOLLOW_UP_PATIENCE: std::time::Duration = std::time::Duration::from_secs(600);
const FOLLOW_UP_RETRY: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 10 } else { 1000 });

pub fn say_command(ctx: &mut Context) -> Result<i32, CliError> {
    // Steering is a follow-up handed to the running turn at once, where what answers takes one mid-turn.
    let steer = ctx.parsed.boolean("steer");
    let follow_up = steer || ctx.parsed.boolean("follow-up");
    let no_wait = ctx.parsed.boolean("no-wait");
    let aside = ctx.parsed.boolean("aside");
    let target_lane = match ctx.parsed.string("lane").map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(id) if crate::lanes::is_valid_lane_id(id) => Some(id.to_string()),
        Some(_) => return Err(CliError::usage("--lane must be a valid lane identifier.")),
    };
    if follow_up && aside {
        return Err(CliError::usage("--follow-up and --steer cannot be used with --aside."));
    }
    if target_lane.is_some() && aside {
        return Err(CliError::usage("--lane cannot be used with --aside."));
    }
    let caller_lane = crate::env::var(ctx.runtime.env, "GHOST_LANE").map(str::trim).filter(|s| crate::lanes::is_valid_lane_id(s)).map(str::to_string);
    if let Some(ref from) = caller_lane
        && !follow_up
        && target_lane.as_deref() == Some(from.as_str())
    {
        return Err(CliError::usage(format!(
            "Already running on lane {from}; pass --follow-up to queue for your next pass, or --lane <other-id> to message another thread."
        )));
    }
    let raw_text = message_text(ctx)?;
    if raw_text.trim().is_empty() {
        return Err(CliError::usage("Message text cannot be empty. Try: ghost say \"<message>\" (or pipe via stdin)"));
    }
    let text = match (&caller_lane, &target_lane) {
        (Some(from), Some(target)) if target != from && !raw_text.trim_start().starts_with("[From thread ") => {
            format!("[From thread {from}] {}", raw_text.trim())
        }
        _ => raw_text,
    };
    // The stream borrows the runtime for printing, so the client is this command's own from here.
    let (mut client, timeout) = (ctx.client()?.clone(), Some(ctx.timeout));

    let busy = |error: &ClientError| matches!(error, ClientError::Status { code: Some(code), .. } if code == "conversation_busy");
    // A follow-up is often a background command waking the ghost with nobody watching, so it is not lost to a
    // conversation that is between turns or running the owner's own command: it waits for it.
    // Never spin-wait when called synchronously from inside a running Ghost turn (`caller_lane.is_some()`) or with `--no-wait`.
    let waited = std::time::Instant::now();
    let patient = |error: &ClientError| follow_up && !no_wait && caller_lane.is_none() && busy(error) && waited.elapsed() < FOLLOW_UP_PATIENCE;

    let mut answer_client = client.clone();
    let active_lane: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(target_lane.clone()));
    let watch = (!no_wait).then(|| {
        let mut stopper = client.clone();
        let stop_lane = active_lane.clone();
        InterruptWatch::install(move || {
            let body = match stop_lane.lock().unwrap().clone() {
                Some(lane) => json!({ "lane": lane }),
                None => json!({}),
            };
            let _ = stopper.request("POST", "/api/conversation/stop", Some(&body), timeout);
        })
    });
    let is_interrupted = || watch.as_ref().is_some_and(InterruptWatch::interrupted);
    let mut turn = Turn::default();
    let interactive_confirm = !no_wait
        && caller_lane.is_none()
        && ctx.runtime.stdin.is_tty
        && ctx.runtime.stdout_is_tty
        && !ctx.parsed.boolean("json")
        && !ctx.parsed.boolean("quiet")
        && !aside
        && target_lane.is_none();
    let mut req_body = json!({ "prompt": text });
    if aside {
        req_body["aside"] = json!(true);
    }
    if let Some(ref lane) = target_lane {
        req_body["lane"] = json!(lane);
    }
    if let Some(ref from) = caller_lane {
        req_body["fromLane"] = json!(from);
    }
    if no_wait && !aside {
        req_body["queueIfBusy"] = json!(true);
    }
    if interactive_confirm {
        req_body["confirmAmbiguous"] = json!(true);
    }
    loop {
        if follow_up {
            let mut queue_body = json!({ "text": text });
            if let Some(ref lane) = target_lane {
                queue_body["lane"] = json!(lane);
            }
            if let Some(ref from) = caller_lane {
                queue_body["fromLane"] = json!(from);
            }
            match client.request("POST", "/api/conversation/queue", Some(&queue_body), timeout) {
                Ok(queued) => {
                    let steered = steer.then(|| {
                        let body = json!({ "text": text.trim(), "lane": queued.get("lane") });
                        client.request("POST", "/api/conversation/steer", Some(&body), timeout)
                    });
                    let (response, said) = match steered {
                        Some(Ok(steering)) => (steering, "Steering.\n"),
                        // It is queued all the same, and runs when the turn ends.
                        Some(Err(ClientError::Status { code: Some(code), .. })) if code == "cannot_steer" || code == "not_queued" => {
                            (queued, "Queued: what is answering takes it when this turn ends.\n")
                        }
                        Some(Err(error)) => return Err(error.into()),
                        None => (queued, "Queued.\n"),
                    };
                    ctx.emit(&response, || Rendered::Secondary(said.to_string()));
                    return Ok(EXIT_SUCCESS);
                }
                // A follow-up with no turn running is the next turn: this is how a
                // background command or sibling thread wakes an idle thread.
                Err(ClientError::Status { code: Some(code), .. }) if code == "conversation_not_streaming" => {}
                Err(error) if patient(&error) && !is_interrupted() => {
                    std::thread::sleep(FOLLOW_UP_RETRY);
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if no_wait {
            let payload = client.request("POST", "/api/messages", Some(&req_body), timeout)?;
            let human = if payload["queued"] == Value::Bool(true) {
                "Queued.\n".to_string()
            } else if let Some(lane) = payload["lane"].as_str() {
                format!("Started on lane {lane}.\n")
            } else {
                "Started.\n".to_string()
            };
            ctx.emit(&payload, || Rendered::Secondary(human));
            return Ok(EXIT_SUCCESS);
        }
        match client.stream("/api/messages", Some(&req_body), None, &mut |event| {
            if event.get("type").and_then(Value::as_str) == Some("start")
                && let Some(lane) = event.get("lane").and_then(Value::as_str).filter(|s| !s.is_empty())
            {
                *active_lane.lock().unwrap() = Some(lane.to_string());
            }
            turn.on_event(ctx, &mut answer_client, timeout, event);
        }) {
            Err(error) if patient(&error) && !is_interrupted() => std::thread::sleep(FOLLOW_UP_RETRY),
            Ok(()) => {
                if let Some(choose) = turn.choose_lane.take() {
                    let Some((picked_lane, audit_id)) = prompt_choose_lane_tty(ctx, &choose) else {
                        ctx.err("Cancelled.\n");
                        return Ok(EXIT_SUCCESS);
                    };
                    req_body = json!({ "prompt": text });
                    if let Some(lane) = picked_lane {
                        req_body["lane"] = json!(lane);
                    } else {
                        req_body["aside"] = json!(true);
                    }
                    if !audit_id.is_empty() {
                        req_body["auditId"] = json!(audit_id);
                    }
                    turn = Turn::default();
                    continue;
                }
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let interrupted = is_interrupted();
    drop(watch);
    if turn.done.is_none() {
        ctx.err("ghost: turn stream ended without a terminal event\n");
    }
    if interrupted {
        return Ok(EXIT_INTERRUPTED);
    }
    Ok(if turn.done == Some(true) { EXIT_SUCCESS } else { EXIT_FAILURE })
}
