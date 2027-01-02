//! The conversation host over a scripted answerer: what a turn hands a pass
//! (persona, cwd, env), what it streams back, and what the conversation log keeps.
use super::fake_answerer::{Fake, FakeTurn, Gate, Seen, replies, said, says};
use super::*;
use crate::sidecars::read_path;
use crate::turn::{Answerer, ElicitationReply, OwnerQuestion, PassEvent, QuestionItem, QuestionOption};
use std::thread::JoinHandle;

// ── Helpers ────────────────────────────────────────────────────────────

/// A scratch directory holding the ghost home `casper`, an owner home, and the
/// data directory `gio trash` is pointed at, so nothing reaches the owner's
/// own home or Trash. Removed when dropped.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        Self::with_instructions("# Casper\n\nYou are Casper, a letterpress printer.\n")
    }

    fn with_instructions(instructions: &str) -> Self {
        let root = std::env::temp_dir().join(format!("ghostd-conversation-host-{}", crate::random::uuid()));
        let home = Self { root };
        std::fs::create_dir_all(home.ghost().dir()).unwrap();
        std::fs::create_dir_all(home.owner_home()).unwrap();
        std::fs::write(home.ghost().instructions_file(), instructions).unwrap();
        home
    }

    fn ghost(&self) -> Home {
        Home { dir: self.root.join("casper") }
    }

    fn owner_home(&self) -> PathBuf {
        self.root.join(".owner")
    }

    /// The freedesktop home trash a deleted conversation lands in.
    fn trash_dir(&self) -> PathBuf {
        self.root.join(".data/Trash")
    }

    /// The one conversation's directory: the model's cwd, its log and its sidecars.
    fn conversation_dir(&self) -> PathBuf {
        self.ghost().conversation_dir()
    }

    /// Where the ghost's notes are: the `Notes` folder of the owner's documents.
    fn notes_dir(&self) -> PathBuf {
        self.owner_home().join("Documents").join("Notes")
    }

    fn env(&self) -> Env {
        #[cfg(target_os = "macos")]
        let path = {
            use std::os::unix::fs::PermissionsExt;
            let bin = self.root.join(".bin");
            let trash = bin.join("trash");
            if !trash.exists() {
                std::fs::create_dir_all(&bin).unwrap();
                let files = self.trash_dir().join("files");
                std::fs::write(
                    &trash,
                    format!("#!/bin/sh\nset -e\n[ \"$1\" = -s ] && shift\nmkdir -p '{}'\nmv \"$1\" '{}'/\n", files.display(), files.display()),
                )
                .unwrap();
                std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())
        };
        #[cfg(not(target_os = "macos"))]
        let path = std::env::var("PATH").unwrap_or_default();
        Env::from([
            ("PATH".to_string(), path),
            ("HOME".to_string(), self.owner_home().display().to_string()),
            // Whose ghost it is and where, said rather than read from the machine the tests run on.
            ("USER".to_string(), "dous".to_string()),
            ("HOSTNAME".to_string(), "testbox".to_string()),
            ("XDG_DATA_HOME".to_string(), self.root.join(".data").display().to_string()),
        ])
    }

    /// The options of a host over this home with `answerer` in place of `agy`.
    fn options(&self, answerer: Option<Arc<Fake>>) -> ConversationHostOptions {
        ConversationHostOptions {
            ghost: self.ghost(),
            owner_home: self.owner_home(),
            logger: Logger::silent(),
            app_url: None,
            answerer: answerer.map(|fake| fake as Arc<dyn Answerer>),
            env: self.env(),
            // No device is subscribed, so nothing is ever sent.
            push: crate::push::Push::with_sender(self.root.join("push.json"), Logger::silent(), Box::new(|_, _| crate::push::Sent::Delivered)),
            // No desktop is told anything by a test.
            notifier: None,
            running_source: None,
        }
    }

    fn host(&self, fake: &Arc<Fake>) -> ConversationHost {
        ConversationHost::new(self.options(Some(fake.clone())))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn emitter(events: &Arc<Seen<Value>>) -> Emit {
    let events = events.clone();
    Arc::new(move |event| {
        events.push(event);
    })
}

/// Admit a turn and run it on this thread.
fn run(host: &ConversationHost, prompt: &str, emit: Emit) {
    host.admit_turn(prompt).unwrap_or_else(|refusal| panic!("the turn is admitted, not refused: {}", refusal.message)).run(emit);
}

/// Run a turn to its end and return what it streamed.
fn turn(host: &ConversationHost, prompt: &str) -> Vec<Value> {
    let events = Seen::new();
    run(host, prompt, emitter(&events));
    events.all()
}

/// Start a turn on its own thread: its stream so far, and the thread to join for its end.
fn start(host: &ConversationHost, prompt: &str) -> (Arc<Seen<Value>>, JoinHandle<()>) {
    let events = Seen::new();
    let (host, prompt, emit) = (host.clone(), prompt.to_string(), emitter(&events));
    (events, std::thread::spawn(move || run(&host, &prompt, emit)))
}

fn wait_for_event(events: &Seen<Value>, kind: &str) {
    events.wait(&format!("a {kind} event"), |events| events.iter().any(|event| event["type"] == kind));
}

fn of_type(events: &[Value], kinds: &[&str]) -> Vec<Value> {
    events.iter().filter(|event| kinds.iter().any(|kind| event["type"] == *kind)).cloned().collect()
}

/// Every text delta of a stream, joined.
fn text(events: &[Value]) -> String {
    events.iter().filter(|event| event["type"] == "text_delta").filter_map(|event| event["delta"].as_str()).collect()
}

/// `actual` is an object carrying every field of `expected` with the same value.
fn carries(actual: &Value, expected: &Value) -> bool {
    expected.as_object().expect("an object").iter().all(|(key, value)| actual.get(key) == Some(value))
}

#[track_caller]
fn assert_carries(actual: &Value, expected: Value) {
    assert!(carries(actual, &expected), "{actual} does not carry {expected}");
}

#[track_caller]
fn assert_has(events: &[Value], expected: Value) {
    assert!(events.iter().any(|event| carries(event, &expected)), "no event carries {expected} in {events:?}");
}

fn messages(host: &ConversationHost) -> Vec<Value> {
    host.read_transcript(None, None).unwrap()["messages"].as_array().unwrap().clone()
}

/// The conversation as `GET /api/conversation` gives it.
fn conversation(host: &ConversationHost) -> Value {
    host.conversation().unwrap()
}

/// The conversation before anything is said.
fn nothing_said() -> Value {
    json!({ "preview": null, "updatedAt": null, "messageCount": 0, "unread": false, "failed": false, "unreadLanes": [], "openLanes": [], "running": false, "runningCount": 0, "activeLanes": [], "question": null })
}

/// A sidecar as it is on disk, or None when there is no such file.
fn stored(path: &std::path::Path) -> Option<Value> {
    std::fs::read_to_string(path).ok().map(|text| serde_json::from_str(&text).unwrap())
}

fn code<T>(result: Result<T>) -> String {
    result.err().map(|error| error.code).unwrap_or_else(|| "no error".to_string())
}

// ── A turn ─────────────────────────────────────────────────────────────

#[test]
fn a_turn_runs_in_the_conversation_directory_with_the_ghosts_persona() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["I set type."]));
    let host = home.host(&fake);
    let events = turn(&host, "What do you do?");

    assert_eq!(events[0], json!({ "type": "start", "lane": "main", "runningCount": 1 }));
    assert_eq!(text(&events), "I set type.");
    assert_eq!(events.last().unwrap(), &json!({ "type": "done" }));
    let call = &fake.calls()[0];
    assert_eq!(call.prompt, "What do you do?");
    assert_eq!(call.cwd, home.conversation_dir());
    // The owner's environment, and where the turn's commands say what they showed.
    let mut env = home.env();
    env.insert("GHOST_SOURCES".to_string(), home.conversation_dir().join(".sources.jsonl").to_string_lossy().into_owned());
    env.insert("GHOST_LANE".to_string(), "main".to_string());
    assert_eq!(call.env, env);
    assert!(call.persona.contains("You are Casper, a letterpress printer."));
    assert!(call.persona.contains("## Ghost\n- Instructions: "));
}

#[test]
fn a_turn_streams_its_text_as_one_block_between_a_start_and_an_end() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["I set type."])));
    assert_eq!(
        turn(&host, "What do you do?"),
        vec![
            json!({ "type": "start", "lane": "main", "runningCount": 1 }),
            json!({ "type": "pass" }),
            json!({ "type": "text_start", "contentIndex": 0 }),
            json!({ "type": "text_delta", "contentIndex": 0, "delta": "I set type." }),
            json!({ "type": "text_end", "contentIndex": 0, "content": "I set type." }),
            json!({ "type": "done" }),
        ]
    );
}

#[test]
fn the_persona_is_rendered_again_every_turn_so_a_rewritten_instructions_is_who_the_ghost_is_next() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["one", "two"]));
    let host = home.host(&fake);
    turn(&host, "first");
    std::fs::write(home.ghost().instructions_file(), "# Casper\n\nYou are Casper, now a bookbinder.\n").unwrap();
    turn(&host, "second");
    assert!(fake.calls()[1].persona.contains("now a bookbinder"));
}

#[test]
fn persona_reflects_active_or_absent_decision_model() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["one", "two", "three"]));
    let host = home.host(&fake);

    turn(&host, "first");
    assert!(!fake.calls()[0].persona.contains("Decision model:"), "{}", fake.calls()[0].persona);

    host.choose_decision(Some("google/gemini-decision-2".to_string()));
    turn(&host, "second");
    assert!(
        fake.calls()[1].persona.contains("- Decision model: google/gemini-decision-2 (cloud; leaves machine) — `ghost decide model`"),
        "{}",
        fake.calls()[1].persona
    );

    host.choose_decision(Some("llama.cpp/qev-0.8b".to_string()));
    turn(&host, "third");
    assert!(fake.calls()[2].persona.contains("- Decision model: llama.cpp/qev-0.8b (local) — `ghost decide model`"), "{}", fake.calls()[2].persona);
}

#[test]
fn multiple_turns_are_recorded_in_the_log() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["pong", "pong again"]));
    let host = home.host(&fake);
    turn(&host, "ping");
    turn(&host, "again");

    assert_eq!(fake.prompts(), ["ping", "again"]);
    let transcript: Vec<Value> = messages(&host).iter().map(|message| json!([message["role"], message["content"]])).collect();
    assert_eq!(
        transcript,
        vec![
            json!(["user", [{ "type": "text", "text": "ping" }]]),
            json!(["assistant", [{ "type": "text", "text": "pong" }]]),
            json!(["user", [{ "type": "text", "text": "again" }]]),
            json!(["assistant", [{ "type": "text", "text": "pong again" }]]),
        ]
    );
}

#[test]
fn tool_calls_stream_as_cards_and_a_failed_one_stays_marked_in_the_log() {
    let home = Scratch::new();
    let fake = Fake::new(vec![FakeTurn {
        events: vec![
            PassEvent::ToolStart { id: "t1".to_string(), name: "Bash".to_string(), args: json!({ "command": "false" }) },
            PassEvent::ToolEnd { id: "t1".to_string(), is_error: true, output: "exit 1".to_string() },
            said("a", "It failed."),
        ],
        ..Default::default()
    }]);
    let host = home.host(&fake);
    let events = turn(&host, "run false");

    let cwd = home.conversation_dir();
    let cards = of_type(&events, &["tool_execution_start", "tool_execution_end"]);
    assert_eq!(
        cards,
        vec![
            json!({ "type": "tool_execution_start", "id": "t1", "toolName": "Bash", "arguments": { "command": "false" }, "cwd": cwd.to_string_lossy() }),
            json!({ "type": "tool_execution_end", "id": "t1", "toolName": "Bash", "isError": true, "summary": "exit 1", "output": "exit 1" }),
        ]
    );
    let logged = messages(&host);
    let assistant = logged.iter().find(|message| message["role"] == "assistant").unwrap();
    assert_eq!(
        assistant["content"],
        json!([
            { "type": "toolCall", "id": "t1", "name": "Bash", "arguments": { "command": "false" }, "failed": true, "output": "exit 1" },
            { "type": "text", "text": "It failed." },
        ])
    );
}

#[test]
fn reasoning_streams_and_is_logged_and_a_running_tool_shows_the_tail_of_its_output() {
    let home = Scratch::new();
    let thought = |block: &str, delta: &str| PassEvent::Thinking { block: block.to_string(), delta: delta.to_string() };
    let started = || PassEvent::ToolStart { id: "t1".to_string(), name: "bash".to_string(), args: json!({ "command": "make" }) };
    let fake = Fake::new(vec![FakeTurn {
        events: vec![
            thought("r1", "Let me "),
            thought("r1", ""),
            thought("r1", "see."),
            thought("r2", "Next."),
            started(),
            // A tool is one card however often it is announced, and only a known one is updated or ended.
            started(),
            PassEvent::ToolUpdate { id: "t1".to_string(), output: format!("{}\n", "x".repeat(900)) },
            PassEvent::ToolUpdate { id: "t1".to_string(), output: "  \n".to_string() },
            PassEvent::ToolUpdate { id: "t9".to_string(), output: "stray".to_string() },
            PassEvent::ToolEnd { id: "t9".to_string(), is_error: true, output: "stray".to_string() },
            PassEvent::ToolEnd { id: "t1".to_string(), is_error: false, output: "made\n".to_string() },
            said("a", ""),
            said("a", "Built."),
        ],
        ..Default::default()
    }]);
    let host = home.host(&fake);
    let events = turn(&host, "build it");
    assert_eq!(
        events[2..events.len() - 1],
        [
            json!({ "type": "thinking", "delta": "Let me " }),
            json!({ "type": "thinking", "delta": "see." }),
            json!({ "type": "thinking", "delta": "\nNext." }),
            json!({ "type": "tool_execution_start", "id": "t1", "toolName": "bash", "arguments": { "command": "make" }, "cwd": home.conversation_dir().to_string_lossy() }),
            json!({ "type": "tool_execution_update", "id": "t1", "summary": format!("…{}", "x".repeat(800)) }),
            json!({ "type": "tool_execution_end", "id": "t1", "toolName": "bash", "isError": false, "summary": "made", "output": "made\n" }),
            json!({ "type": "text_start", "contentIndex": 0 }),
            json!({ "type": "text_delta", "contentIndex": 0, "delta": "Built." }),
            json!({ "type": "text_end", "contentIndex": 0, "content": "Built." }),
        ]
    );
    assert_eq!(
        messages(&host).last().unwrap()["content"],
        json!([
            { "type": "thinking", "text": "Let me see.\nNext." },
            { "type": "toolCall", "id": "t1", "name": "bash", "arguments": { "command": "make" }, "output": "made\n" },
            { "type": "text", "text": "Built." }
        ])
    );
}

#[test]
fn a_transcript_is_read_a_page_at_a_time() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["one", "two"])));
    // Before anything is said it reads as empty.
    assert_eq!(host.read_transcript(None, None).unwrap(), json!({ "messages": [], "total": 0, "truncated": false }));
    turn(&host, "first");
    turn(&host, "second");
    let page = |limit: Option<usize>, offset: Option<usize>| {
        let read = host.read_transcript(limit, offset).unwrap();
        (read["messages"].as_array().unwrap().len(), read["total"].clone(), read["truncated"].clone())
    };
    assert_eq!(page(None, None), (4, json!(4), json!(false)));
    assert_eq!(page(Some(usize::MAX), Some(0)), (4, json!(4), json!(false)));
    assert_eq!(page(Some(3), None), (3, json!(4), json!(true)));
    // A page holds at least one message, and one past the end holds none.
    assert_eq!(page(Some(0), None), (1, json!(4), json!(true)));
    assert_eq!(page(None, Some(1)), (3, json!(4), json!(true)));
    assert_eq!(page(None, Some(9)), (0, json!(4), json!(true)));
    assert_eq!(page(Some(usize::MAX), Some(usize::MAX)), (0, json!(4), json!(true)));
}

#[test]
fn a_turn_ends_in_an_error_that_keeps_what_was_said_before_it() {
    let home = Scratch::new();
    let fake = Fake::new(vec![FakeTurn { fail: Some("connection reset".to_string()), ..says("partial") }]);
    let host = home.host(&fake);
    let events = turn(&host, "hello");

    assert_eq!(events.last().unwrap(), &json!({ "type": "error", "reason": "error", "errorMessage": "connection reset" }));
    let logged = messages(&host);
    let assistant = logged.iter().find(|message| message["role"] == "assistant").unwrap();
    assert_carries(assistant, json!({ "errorMessage": "connection reset", "content": [{ "type": "text", "text": "partial" }] }));
}

#[test]
fn a_turn_fails_plainly_when_nothing_can_answer_it() {
    let home = Scratch::new();
    let host = ConversationHost::new(home.options(None));
    let events = turn(&host, "hi");
    let last = events.last().unwrap();
    assert_eq!(last["type"], "error");
    assert_eq!(last["errorMessage"], crate::turn::NO_MODEL);
    assert!(crate::turn::NO_MODEL.contains("`ghost setup`") && crate::turn::NO_MODEL.contains("`ghost use`"));
}

// ── Queued follow-ups and aborts ───────────────────────────────────────

#[test]
fn a_follow_up_queued_during_a_pass_runs_right_after_it_in_the_same_stream() {
    let home = Scratch::new();
    let gate = Gate::default();
    let fake = Fake::new([vec![FakeTurn { gate: Some(gate.clone()), ..says("first") }], replies(&["second"])].concat());
    let host = home.host(&fake);
    let (events, running) = start(&host, "one");
    fake.wait_for_calls(1);
    assert_eq!(host.queued_messages(), json!({ "streaming": true, "followUp": [], "lane": "main" }));
    assert_eq!(host.queue_message("two").unwrap(), json!({ "streaming": true, "followUp": ["two"], "lane": "main" }));
    // Any client sees it wait there, the bar too when the turn is not the one it carries.
    assert_eq!(
        conversation(&host)["activeLanes"],
        json!([{ "lane": "main", "asked": "one", "doing": null, "question": null, "followUp": ["two"], "steering": [] }])
    );
    gate.release();
    running.join().unwrap();
    let events = events.all();

    // The stream announces the queue as it grows and as it drains, then the message.
    assert_eq!(
        of_type(&events, &["queue", "owner_message"]),
        vec![
            json!({ "type": "queue", "lane": "main", "followUp": ["two"] }),
            json!({ "type": "queue", "lane": "main", "followUp": [] }),
            json!({ "type": "owner_message", "text": "two" })
        ]
    );
    assert_eq!(text(&events), "firstsecond");
    // The second pass's text is a new block of the same stream.
    assert_eq!(
        of_type(&events, &["text_start"]),
        vec![json!({ "type": "text_start", "contentIndex": 0 }), json!({ "type": "text_start", "contentIndex": 1 })]
    );
    let last_lines: Vec<String> = fake.prompts().iter().map(|prompt| prompt.rsplit('\n').next().unwrap().to_string()).collect();
    assert_eq!(last_lines, ["one", "two"]);
    assert_eq!(of_type(&events, &["done", "error"]).len(), 1);
    assert_eq!(host.queued_messages(), json!({ "streaming": false, "followUp": [] }));
}

#[test]
fn a_queued_message_the_owner_steers_joins_the_running_pass_and_is_logged_where_it_was_taken() {
    let home = Scratch::new();
    let gate = Gate::default();
    // As a CLI harness takes a message mid-turn: into the turn that is running.
    let fake = Fake::new(vec![FakeTurn { gate: Some(gate.clone()), takes: Some(says("second").events), ..says("first") }]);
    let host = home.host(&fake);
    let (events, running) = start(&host, "one");
    fake.wait_for_calls(1);
    // Queued, it waits for the pass to end, as ever, until the owner steers it.
    assert_eq!(host.steer_message("two", None).unwrap_err().code, "not_queued");
    host.queue_message("two").unwrap();
    let steering = json!({ "streaming": true, "followUp": ["two"], "steering": ["two"], "lane": "main" });
    assert_eq!(host.steer_message("two", None).unwrap(), steering);
    // Asked twice, it is handed over once.
    assert_eq!(host.steer_message("two", None).unwrap(), steering);
    assert_eq!(conversation(&host)["activeLanes"][0]["steering"], json!(["two"]));
    gate.release();
    running.join().unwrap();
    let events = events.all();

    // No pass of its own: it was queued, then the owner's message of the running pass, where the harness took it.
    assert_eq!(fake.prompts().len(), 1);
    assert_eq!(of_type(&events, &["pass"]).len(), 1);
    assert_eq!(
        of_type(&events, &["queue", "owner_message"]),
        vec![
            json!({ "type": "queue", "lane": "main", "followUp": ["two"] }),
            json!({ "type": "queue", "lane": "main", "followUp": ["two"], "steering": ["two"] }),
            json!({ "type": "queue", "lane": "main", "followUp": [] }),
            json!({ "type": "owner_message", "text": "two" })
        ]
    );
    assert_eq!(text(&events), "firstsecond");
    let transcript: Vec<Value> = messages(&host).iter().map(|message| json!([message["role"], message["content"]])).collect();
    assert_eq!(
        transcript,
        vec![
            json!(["user", [{ "type": "text", "text": "one" }]]),
            json!(["assistant", [{ "type": "text", "text": "first" }]]),
            json!(["user", [{ "type": "text", "text": "two" }]]),
            json!(["assistant", [{ "type": "text", "text": "second" }]]),
        ]
    );
    assert_eq!(of_type(&events, &["done", "error"]).len(), 1);
    assert_eq!(host.queued_messages(), json!({ "streaming": false, "followUp": [] }));
}

#[test]
fn a_message_steered_at_what_takes_none_mid_turn_stays_queued_and_runs_after_the_pass() {
    let home = Scratch::new();
    let gate = Gate::default();
    // As the local model: it takes nothing while it works.
    let fake = Fake::new(vec![FakeTurn { gate: Some(gate.clone()), ..says("first") }, says("second")]);
    let host = home.host(&fake);
    let (events, running) = start(&host, "one");
    fake.wait_for_calls(1);
    host.queue_message("two").unwrap();
    assert_eq!(host.steer_message("two", None).unwrap_err().code, "cannot_steer");
    assert_eq!(host.queued_messages(), json!({ "streaming": true, "followUp": ["two"], "lane": "main" }));
    gate.release();
    running.join().unwrap();
    assert_eq!(fake.prompts().len(), 2);
    assert_eq!(text(&events.all()), "firstsecond");
}

#[test]
fn a_turns_start_is_announced_with_its_prompt_already_in_the_transcript() {
    let home = Scratch::new();
    let gate = Gate::default();
    let fake = Fake::new(vec![FakeTurn { gate: Some(gate.clone()), ..says("ok") }]);
    let host = home.host(&fake);
    // What the owner had said, as a client that reads on each announcement sees it.
    let seen: Arc<Seen<Vec<String>>> = Seen::new();
    let (reader, kept) = (host.clone(), seen.clone());
    let subscription = host.subscribe(
        move |_event| {
            let said = messages(&reader);
            let owner = said
                .iter()
                .filter(|message| message["role"] == "user")
                .map(|message| message["content"].as_array().unwrap().iter().map(|part| part["text"].as_str().unwrap_or("")).collect::<String>());
            kept.push(owner.collect());
        },
        || {},
    );
    let (_events, running) = start(&host, "check the issues");
    fake.wait_for_calls(1);
    assert_eq!(seen.all()[0], ["check the issues"]);
    gate.release();
    running.join().unwrap();
    host.unsubscribe(subscription);
}

#[test]
fn text_after_a_tool_call_is_logged_as_its_own_part_when_the_block_key_is_reused() {
    let home = Scratch::new();
    let fake = Fake::new(vec![FakeTurn {
        events: vec![
            said("run", "Let me check."),
            PassEvent::ToolStart { id: "t1".to_string(), name: "bash".to_string(), args: json!({ "command": "ls" }) },
            PassEvent::ToolEnd { id: "t1".to_string(), is_error: false, output: "ok".to_string() },
            said("run", "Done: X"),
        ],
        ..Default::default()
    }]);
    let host = home.host(&fake);
    let events = turn(&host, "check it");
    let logged = messages(&host);
    let parts: Vec<&str> =
        logged.last().unwrap()["content"].as_array().unwrap().iter().map(|part| part["text"].as_str().unwrap_or("toolCall")).collect();
    assert_eq!(parts, ["Let me check.", "toolCall", "Done: X"]);
    // As the stream showed it: the block closes before the card and a new one opens after.
    let kinds: Vec<&str> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "start",
            "pass",
            "text_start",
            "text_delta",
            "text_end",
            "tool_execution_start",
            "tool_execution_end",
            "text_start",
            "text_delta",
            "text_end",
            "done"
        ]
    );
    assert_has(&events, json!({ "type": "text_end", "contentIndex": 1, "content": "Done: X" }));
    assert_has(&events, json!({ "type": "tool_execution_end", "id": "t1", "toolName": "bash", "isError": false, "summary": "ok" }));
}

#[test]
fn a_follow_up_queued_behind_a_pass_that_failed_still_runs() {
    let home = Scratch::new();
    let gate = Gate::default();
    let failing = FakeTurn { fail: Some("crashed".to_string()), gate: Some(gate.clone()), ..says("half") };
    let fake = Fake::new([vec![failing], replies(&["second"])].concat());
    let host = home.host(&fake);
    let (events, running) = start(&host, "one");
    fake.wait_for_calls(1);
    host.queue_message("two").unwrap();
    gate.release();
    running.join().unwrap();

    assert_eq!(fake.prompts(), ["one", "two"]);
    assert_eq!(events.all().last().unwrap(), &json!({ "type": "done" }));
    let logged: Vec<Value> = messages(&host).iter().map(|message| json!([message["role"], message["errorMessage"]])).collect();
    assert_eq!(logged, vec![json!(["user", null]), json!(["assistant", "crashed"]), json!(["user", null]), json!(["assistant", null])]);
}

#[test]
fn a_stop_stops_the_pass_and_ends_the_turn_aborted() {
    let home = Scratch::new();
    let fake = Fake::new(vec![FakeTurn { gate: Some(Gate::default()), ..Default::default() }]);
    let host = home.host(&fake);
    let (events, running) = start(&host, "wait");
    fake.wait_for_calls(1);
    assert_eq!(conversation(&host)["running"], true);
    // The conversation is held: a second turn is refused, and so is starting over.
    let refusal = host.admit_turn("again").err().expect("a second turn is refused");
    assert_eq!((refusal.code.as_str(), refusal.status), ("conversation_busy", 409));
    let refusal = host.delete_conversation().unwrap_err();
    assert_eq!((refusal.code.as_str(), refusal.status), ("conversation_busy", 409));
    assert!(log_path(&home.conversation_dir()).exists());
    host.stop_turn().unwrap();
    running.join().unwrap();
    assert_eq!(events.all().last().unwrap(), &json!({ "type": "error", "reason": "aborted", "errorMessage": "Turn aborted." }));
    assert_eq!(conversation(&host)["running"], false);
    // What the stopped pass leaves in the log says so.
    assert_eq!(messages(&host).last().unwrap()["errorMessage"], "Turn aborted.");
}

// ── Owner commands ─────────────────────────────────────────────────────

#[test]
fn an_owner_command_runs_in_the_owner_home_and_its_output_is_handed_to_the_next_turn() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["seen"]));
    let host = home.host(&fake);
    let events = turn(&host, "!echo printed");
    assert_has(
        &events,
        json!({ "type": "tool_execution_start", "toolName": "bash", "arguments": { "command": "echo printed" }, "cwd": home.owner_home().to_string_lossy() }),
    );
    assert_has(&events, json!({ "type": "tool_execution_end", "toolName": "bash", "isError": false, "summary": "printed" }));
    assert_eq!(events.last().unwrap(), &json!({ "type": "done" }));
    assert!(fake.calls().is_empty());
    // Read back as the live turn showed it: the owner's `!command`, then its output.
    let logged = messages(&host);
    let read: Vec<Value> = logged.iter().map(|message| json!([message["role"], message["entryId"]])).collect();
    assert_eq!(read, vec![json!(["user", "e1"]), json!(["assistant", "e1o"])]);
    assert_eq!(logged[0]["content"], json!([{ "type": "text", "text": "!echo printed" }]));

    turn(&host, "what did I run?");
    let prompt = &fake.calls()[0].prompt;
    assert!(prompt.starts_with("I ran this myself:\n$ echo printed\n<output>printed\n</output>"), "{prompt}");
    assert!(prompt.ends_with("\n\nwhat did I run?"), "{prompt}");
}

#[test]
fn a_command_that_fails_is_a_failed_card_and_an_empty_one_is_refused() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(Vec::new()));
    let events = turn(&host, "!exit 3");
    assert_has(&events, json!({ "type": "tool_execution_end", "toolName": "bash", "isError": true, "summary": "Exit 3" }));
    assert_eq!(events.last().unwrap(), &json!({ "type": "done" }));
    for empty in ["!", "!!", " !!  "] {
        let refusal = host.admit_turn(empty).err().expect("an empty command is refused");
        assert_eq!((refusal.code.as_str(), refusal.message.as_str()), ("invalid_request", "Write a command after ! or !!."));
    }
    // A refused command holds nothing: the conversation takes the next turn.
    assert!(host.admit_turn("!true").is_ok());
}

#[test]
fn a_newline_free_commands_output_is_bounded_and_keeps_its_actual_trailing_bytes() {
    let home = Scratch::new();
    // Nothing answers here, so the long output is not a conversation to hand off.
    let host = ConversationHost::new(home.options(None));
    turn(&host, "!printf '%0600000d' 0; printf tail");
    let entries = crate::conversation_log::read_log(&home.conversation_dir()).unwrap().unwrap();
    let Some(LogEntry::Command { output, .. }) = entries.iter().find(|entry| matches!(entry, LogEntry::Command { .. })) else {
        panic!("Owner command was not logged.");
    };
    assert_eq!(text::len(output), crate::conversation_log::MAX_LOG_TEXT);
    assert!(output.starts_with(crate::conversation_log::TRUNCATED_COMMAND_PREFIX), "{output}");
    assert!(output.ends_with("tail"));
    // The spill file holds every raw byte of the command output and transcript marks it truncated.
    let spill_path = output.split("full: ").nth(1).unwrap().split(']').next().unwrap();
    let spilled = std::fs::read_to_string(spill_path).unwrap();
    assert_eq!(spilled.len(), 600_004);
    assert!(spilled.ends_with("tail"));
    let _ = std::fs::remove_file(spill_path);
    let page = host.read_transcript(None, None).unwrap();
    let out_msg = page["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(out_msg["contentTruncated"], json!(true));
}

#[test]
fn a_running_command_is_stopped() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(Vec::new()));
    let (events, running) = start(&host, "!sleep 30");
    wait_for_event(&events, "tool_execution_start");
    // A command has no passes to queue after; it is busy, not idle.
    assert_eq!(code(host.queue_message("after")), "conversation_busy");
    assert_eq!(host.queued_messages(), json!({ "streaming": false, "followUp": [] }));
    host.stop_turn().unwrap();
    running.join().unwrap();
    assert_eq!(events.all().last().unwrap(), &json!({ "type": "error", "reason": "aborted", "errorMessage": "Command aborted." }));
}

#[test]
fn the_conversation_shows_an_owner_command_while_it_runs_and_after() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["on it"])));
    let (events, running) = start(&host, "!sleep 30");
    wait_for_event(&events, "tool_execution_start");
    // A command is logged when it ends: until then only `running` says it is there.
    let mut only_running = nothing_said();
    only_running["running"] = json!(true);
    only_running["runningCount"] = json!(1);
    only_running["activeLanes"] = json!([{ "lane": "main", "asked": "!sleep 30", "doing": null, "question": null, "followUp": [], "steering": [] }]);
    assert_eq!(conversation(&host), only_running);
    host.stop_turn().unwrap();
    running.join().unwrap();
    assert_carries(&conversation(&host), json!({ "running": false, "messageCount": 2, "preview": "!sleep 30" }));

    // The command keeps the preview when the owner's first words come after it.
    turn(&host, "fix the failing build please");
    assert_carries(&conversation(&host), json!({ "messageCount": 4, "preview": "!sleep 30" }));

    // `!!` output is kept from the transcript too, so it alone leaves nothing said.
    let other = Scratch::new();
    let host = other.host(&Fake::new(Vec::new()));
    turn(&host, "!!echo hidden");
    assert_eq!(conversation(&host), nothing_said());
}

#[test]
fn a_message_that_is_only_a_photo_goes_to_the_model_not_to_bash() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["a red bicycle"]));
    let host = home.host(&fake);
    let events = turn(&host, "![image](attachments/k1-photo.jpg)");
    assert!(of_type(&events, &["tool_execution_start"]).is_empty());
    assert!(fake.calls()[0].prompt.contains("![image](attachments/k1-photo.jpg)"));

    // `!!` keeps a command whose text opens with `[` out of the ghost's context.
    let before = messages(&host);
    let kept = turn(&host, "!![ -d / ] && echo kept");
    assert_has(&kept, json!({ "type": "tool_execution_end", "toolName": "bash", "isError": false, "summary": "kept" }));
    assert_eq!(messages(&host), before);
}

#[test]
fn the_output_of_an_excluded_command_is_kept_from_the_ghost() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["ok", "ok"]));
    let host = home.host(&fake);
    turn(&host, "hello");
    turn(&host, "!!echo secret");
    turn(&host, "next");
    let call = &fake.calls()[1];
    assert_eq!(call.prompt, "next");
    assert!(!call.prompt.contains("secret"));
}

// Starting over clears the conversation, not what the ghost knows: its notes stay where they are, and a new
// conversation is told nothing of them, since the ghost finds a note when it needs one.
#[test]
fn starting_over_leaves_the_notes_and_a_new_conversation_is_handed_only_the_owners_words() {
    let home = Scratch::new();
    std::fs::create_dir_all(home.notes_dir()).unwrap();
    std::fs::write(home.notes_dir().join("boat-trip.md"), "# The Heron, north pier at nine\n").unwrap();
    let fake = Fake::new(replies(&["Hello.", "Hello again."]));
    let host = home.host(&fake);
    turn(&host, "hello");
    assert_eq!(fake.calls()[0].prompt, "hello");
    #[cfg(not(target_os = "macos"))]
    if crate::env::which("gio", &home.env()).is_none() {
        eprintln!("skipped: gio is not installed");
        return;
    }
    host.delete_conversation().unwrap();
    turn(&host, "hello");
    assert_eq!(fake.calls()[1].prompt, "hello");
    assert!(home.notes_dir().join("boat-trip.md").is_file());
}

// A pass puts a live mid-turn `ask_question` elicitation to the owner; answering it unblocks the turn in-place.
#[test]
fn a_live_elicitation_pauses_the_turn_and_answering_it_resumes_in_place() {
    let home = Scratch::new();
    let reply_sink = Arc::new(Mutex::new(None::<ElicitationReply>));
    let question = OwnerQuestion::single(
        "q-pier",
        "Which pier?",
        vec![
            QuestionOption { value: "1".into(), label: "(Recommended) North pier".into(), description: None },
            QuestionOption { value: "2".into(), label: "South pier".into(), description: None },
        ],
        "2026-12-11T10:00:00.000Z",
    );
    let asking = FakeTurn {
        elicit: Some(question.clone()),
        elicit_reply: Some(reply_sink.clone()),
        events: vec![PassEvent::Text { block: "a".into(), delta: "Booked.".into() }],
        ..Default::default()
    };
    let fake = Fake::new(vec![asking]);
    let host = home.host(&fake);

    // No open question before a turn runs.
    assert_eq!(code(host.answer_question(json!({ "text": "1" }).as_object().unwrap())), "no_open_question");

    let (events, running) = start(&host, "book the boat");
    events.wait("question event", |evs| evs.iter().any(|e| e["type"] == "question"));

    // While paused mid-turn, `GET /api/conversation` exposes `running: true` and the live question.
    let mid = conversation(&host);
    assert_eq!(mid["running"], true);
    assert_carries(&mid["question"], json!({ "id": "q-pier", "text": "Which pier?", "multiSelect": false, "allowOther": true }));

    // Stale id is refused cleanly without unblocking the real question.
    assert_eq!(code(host.answer_question(json!({ "id": "wrong", "text": "1" }).as_object().unwrap())), "no_open_question");
    // Empty answer is invalid.
    assert_eq!(code(host.answer_question(json!({ "text": "   " }).as_object().unwrap())), "invalid_request");

    // Answering unblocks the turn and emits `question_answered` before the continuation reply.
    let answered = host.answer_question(json!({ "id": "q-pier", "text": "South pier" }).as_object().unwrap()).unwrap();
    assert_eq!(answered, json!({ "ok": true, "id": "q-pier", "summary": "South pier" }));

    running.join().unwrap();
    assert_eq!(conversation(&host)["question"], Value::Null);
    assert_eq!(conversation(&host)["running"], false);
    assert_eq!(
        *reply_sink.lock().unwrap(),
        Some(ElicitationReply::Accept { content: json!({ "q1": "2" }).as_object().unwrap().clone(), summary: "South pier".to_string() })
    );
    let seen = events.all();
    assert!(seen.iter().any(|e| e["type"] == "question_answered" && e["summary"] == "South pier"), "{seen:?}");
    assert_eq!(text(&seen), "Booked.");
}

// Stopping a turn while a question waits immediately cancels the elicitation so the turn exits cleanly.
#[test]
fn stopping_a_turn_cancels_any_waiting_elicitation_and_supports_multi_question_answers() {
    let home = Scratch::new();
    let reply_sink = Arc::new(Mutex::new(None::<ElicitationReply>));
    let multi = OwnerQuestion {
        id: "q-multi".into(),
        text: "Which pier?".into(),
        questions: vec![
            QuestionItem {
                id: "q1".into(),
                text: "Which pier?".into(),
                multi_select: false,
                options: vec![QuestionOption { value: "1".into(), label: "North".into(), description: None }],
                other_key: Some("q1_other".into()),
            },
            QuestionItem {
                id: "q2".into(),
                text: "Which snacks?".into(),
                multi_select: true,
                options: vec![
                    QuestionOption { value: "1".into(), label: "Tea".into(), description: None },
                    QuestionOption { value: "2".into(), label: "Cake".into(), description: None },
                ],
                other_key: Some("q2_other".into()),
            },
        ],
        asked_at: "2026-12-11T10:00:00.000Z".into(),
    };
    let cancel_sink = Arc::new(Mutex::new(None::<ElicitationReply>));
    let fake = Fake::new(vec![
        FakeTurn { elicit: Some(multi.clone()), elicit_reply: Some(reply_sink.clone()), ..says("Packed.") },
        FakeTurn { elicit: Some(multi), elicit_reply: Some(cancel_sink.clone()), ..Default::default() },
    ]);
    let host = home.host(&fake);

    // First turn: multi-question + multi-select + free-form Other answered cleanly.
    let (events, running) = start(&host, "picnic");
    events.wait("question event", |evs| evs.iter().any(|e| e["type"] == "question"));
    let res = host
        .answer_question(
            json!({
                "id": "q-multi",
                "answers": {
                    "q1": { "other": "East dock" },
                    "q2": { "selected": ["1", "2"] }
                }
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
    assert_eq!(res["summary"], "East dock; Tea, Cake");
    running.join().unwrap();
    assert_eq!(
        *reply_sink.lock().unwrap(),
        Some(ElicitationReply::Accept {
            content: json!({ "q1_other": "East dock", "q2": ["1", "2"] }).as_object().unwrap().clone(),
            summary: "East dock; Tea, Cake".to_string(),
        })
    );

    // Second turn: stopping cancels the waiting elicitation immediately.
    let (events2, running2) = start(&host, "picnic again");
    events2.wait("question event", |evs| evs.iter().any(|e| e["type"] == "question"));
    host.stop_turn().unwrap();
    running2.join().unwrap();
    assert_eq!(*cancel_sink.lock().unwrap(), Some(ElicitationReply::Cancel));
    assert_eq!(conversation(&host)["question"], Value::Null);
}

// A document a command changed is shown in the reply where it happened, and never handed back to the model.
#[test]
fn a_document_the_ghost_changes_is_shown_in_the_reply_with_its_lines_and_a_link() {
    let home = Scratch::new();
    let notes = home.owner_home().join("Documents").join("Notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("trip.md"), "# Trip\n\nLeaves at nine.\n").unwrap();
    let gate = Gate::default();
    let writing = FakeTurn {
        gate: Some(gate.clone()),
        events: vec![
            PassEvent::ToolStart { id: "c1".into(), name: "bash".into(), args: json!({ "command": "sed -i s/nine/ten/ trip.md" }) },
            PassEvent::ToolEnd { id: "c1".into(), is_error: false, output: String::new() },
            PassEvent::Text { block: "a".into(), delta: "Moved to ten.".into() },
        ],
        ..FakeTurn::default()
    };
    let fake = Fake::new([vec![writing], replies(&["Yes."])].concat());
    let host = home.host(&fake);
    // An edit of the owner's own before the turn is not the ghost's, and is not shown.
    std::fs::write(notes.join("mine.md"), "The owner's own.\n").unwrap();
    let (events, running) = start(&host, "move the boat to ten");
    fake.wait_for_calls(1);
    // The command writes while the pass runs.
    std::fs::write(notes.join("trip.md"), "# Trip\n\nLeaves at ten.\n").unwrap();
    gate.release();
    running.join().unwrap();
    let shown = format!("[Notes/trip.md](file://{}) +1 −1\n```diff\n-Leaves at nine.\n+Leaves at ten.\n```", notes.join("trip.md").display());
    assert_eq!(text(&events.all()), format!("{shown}Moved to ten."));
    // The transcript carries it as text any client shows, marked as a change.
    let transcript = host.read_transcript(None, None).unwrap();
    let parts = transcript["messages"][1]["content"].as_array().unwrap();
    assert_eq!(parts[1], json!({ "type": "text", "text": shown, "change": { "path": notes.join("trip.md"), "added": 1, "removed": 1 } }));
    assert_eq!(parts[2]["text"], "Moved to ten.");
    // The model wrote it and is not told again.
    turn(&host, "done?");
    assert_eq!(fake.calls()[1].prompt, "done?");
}

// A turn that failed is something to act on: the desktop is told what went wrong, in a notice that stays.
#[test]
fn a_failed_turn_is_said_in_a_desktop_notification_and_a_turn_that_worked_is_not() {
    use std::os::unix::fs::PermissionsExt;
    let home = Scratch::new();
    let (notifier, log) = (home.root.join("notify"), home.root.join("notified"));
    std::fs::write(
        &notifier,
        format!("#!/bin/sh\nfor word in \"$@\"; do printf '%s\\n' \"$word\"; done >> '{}'\necho --- >> '{}'\n", log.display(), log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&notifier, std::fs::Permissions::from_mode(0o755)).unwrap();
    let failing = FakeTurn { fail: Some("-Your credit <b>balance</b> is too low.".to_string()), ..Default::default() };
    let fake = Fake::new([replies(&["Fine."]), vec![failing]].concat());
    let mut env = home.env();
    env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    let host = ConversationHost::new(ConversationHostOptions { notifier: Some(notifier), env, ..home.options(Some(fake.clone())) });
    turn(&host, "hello");
    turn(&host, "and now?");
    let mut said = String::new();
    for _ in 0..100 {
        said = std::fs::read_to_string(&log).unwrap_or_default();
        if said.ends_with("---\n") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // One notice, for the turn that failed: it stays, takes the place of the one before, and a click summons the bar.
    assert_eq!(said.matches("---").count(), 1, "{said}");
    let words: Vec<&str> = said.lines().collect();
    assert_eq!(&words[..9], ["--app-name", "Ghost", "-g", "\u{f02a0}", "-u", "critical", "--sticky", "-r", "771700"]);
    assert_eq!(words[9], "Your ghost is stuck");
    // What went wrong, with nothing in it the notifier would read as an option or as markup.
    assert_eq!(words[10], "\u{2060}-Your credit \u{2039}b\u{203a}balance\u{2039}/b\u{203a} is too low.");
    assert_eq!(&words[11..13], ["--exec", "ghost-bar"]);
}

// The widget's tooltip says what the ghost is doing: the last line it is thinking or writing, about once a second.
#[test]
fn what_the_ghost_is_thinking_or_writing_is_said_a_line_at_a_time_and_not_at_every_word() {
    let home = Scratch::new();
    let runtime = home.root.join("run");
    std::fs::create_dir_all(&runtime).unwrap();
    let mut env = home.env();
    env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
    let host = ConversationHost::new(ConversationHostOptions { env, ..home.options(Some(Fake::new(Vec::new()))) });
    let _turn = host.admit_turn("Check timetable").unwrap();
    let doing = || {
        host.flush_publish();
        stored(&runtime.join("ghost").join("state.json")).unwrap_or(Value::Null)["doing"].clone()
    };
    let mut told = None;
    host.doing_words("main", "Thinking", "The owner wants a boat.\n\nI will check the timetable\n", &mut told);
    assert_eq!(doing(), "Thinking: I will check the timetable");
    // More words at once change nothing: the file is not written for each.
    host.doing_words("main", "Thinking", "I will check the timetable for Friday", &mut told);
    assert_eq!(doing(), "Thinking: I will check the timetable");
    // Later they do, and a long line is its end.
    told = Some(std::time::Instant::now() - DOING_EVERY);
    host.doing_words("main", "Writing", &format!("{} leaves at nine.", "x".repeat(400)), &mut told);
    let said = doing().as_str().unwrap().to_string();
    assert!(said.starts_with("Writing: ") && said.ends_with("leaves at nine.") && said.chars().count() <= 220, "{said}");
    // Nothing but space says nothing.
    told = None;
    host.doing_words("main", "Thinking", " \n ", &mut told);
    assert!(told.is_none());
}

// The widget in the desktop's bar reads this file: how the ghost stands, and nothing that was said but a question.
#[test]
fn the_ghost_says_how_it_stands_in_a_file_of_the_sessions_runtime_directory() {
    let home = Scratch::new();
    let runtime = home.root.join("run");
    std::fs::create_dir_all(&runtime).unwrap();
    let gate = Gate::default();
    let question = OwnerQuestion::single(
        "q-state",
        "Which pier?",
        vec![
            QuestionOption { value: "1".into(), label: "North".into(), description: None },
            QuestionOption { value: "2".into(), label: "South".into(), description: None },
        ],
        "2026-12-11T10:00:00.000Z",
    );
    let working = FakeTurn {
        gate: Some(gate.clone()),
        elicit: Some(question),
        events: vec![PassEvent::ToolStart { id: "c1".into(), name: "bash".into(), args: json!({ "command": "cat trip.md\nrm it" }) }],
        ..FakeTurn::default()
    };
    let fake = Fake::new(vec![working]);
    let mut env = home.env();
    env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
    let host = ConversationHost::new(ConversationHostOptions { env, ..home.options(Some(fake.clone())) });
    let file = runtime.join("ghost").join("state.json");
    let said = || {
        host.flush_publish();
        stored(&file).unwrap_or(Value::Null)
    };
    let (events, running) = start(&host, "book the boat");
    fake.wait_for_calls(1);
    // While the turn runs before asking.
    assert_carries(&said(), json!({ "running": true, "doing": null, "question": null }));
    assert_eq!(said()["model"], json!({ "where": "cloud", "name": "agy", "chosen": null }));
    gate.release();
    events.wait("question event", |evs| evs.iter().any(|e| e["type"] == "question"));
    // While the live mid-turn question waits: state.json exposes both `running: true` and `question`.
    let asking = said();
    assert_carries(&asking, json!({ "running": true, "doing": "Asking you" }));
    assert_carries(
        &asking["question"],
        json!({ "id": "q-state", "text": "Which pier?", "options": [{ "value": "1", "label": "North" }, { "value": "2", "label": "South" }] }),
    );
    host.answer_question(json!({ "id": "q-state", "text": "1" }).as_object().unwrap()).unwrap();
    running.join().unwrap();
    // The turn over, it is doing nothing and the question is cleared.
    let after = said();
    assert_carries(&after, json!({ "running": false, "doing": null, "question": null, "unread": true }));
    assert!(clock::now_ms() / 1000 - after["at"].as_i64().unwrap() < 60, "{after}");
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(file.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }
    // A ghost that is stopping says nothing more: the file goes with it.
    host.shut_down();
    assert!(!file.exists());
}

// The widget's state file reports when a newer executable is on disk than the one running.
#[test]
fn state_file_reports_when_a_newer_binary_is_on_disk() {
    let home = Scratch::new();
    let runtime = home.root.join("run");
    std::fs::create_dir_all(&runtime).unwrap();
    let entry = home.root.join("ghostd");
    std::fs::write(&entry, "bin").unwrap();
    let mut env = home.env();
    env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
    let file = runtime.join("ghost").join("state.json");

    let current = crate::running_source::RunningSource {
        version: "0.19.0".into(),
        commit: None,
        root: None,
        entry: entry.clone(),
        started_at: clock::now_ms() + 60_000,
    };
    let host = ConversationHost::new(ConversationHostOptions { env: env.clone(), running_source: Some(current), ..home.options(None) });
    host.publish();
    host.flush_publish();
    assert_eq!(stored(&file).unwrap()["restartNeeded"], false);

    let stale =
        crate::running_source::RunningSource { version: "0.19.0".into(), commit: None, root: None, entry, started_at: clock::now_ms() - 60_000 };
    let host = ConversationHost::new(ConversationHostOptions { env, running_source: Some(stale), ..home.options(None) });
    host.publish();
    host.flush_publish();
    assert_eq!(stored(&file).unwrap()["restartNeeded"], true);
}

// Standalone `for-youd` is never auto-called via `POST /api/context` before turns; Ghost queries `for-you` via CLI on demand.
#[test]
fn turns_never_auto_inject_context_from_for_youd() {
    use crate::http::Server;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let home = Scratch::new();
    let token_path = home.root.join("state/for-you/api-token");
    let (_token, _) = crate::token::ensure_api_token(&token_path).unwrap();
    let calls_seen = Arc::new(AtomicUsize::new(0));
    let seen = calls_seen.clone();
    let server = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
        let _ = req.read_optional_body(64 * 1024);
        seen.fetch_add(1, Ordering::SeqCst);
        res.json(200, &json!({ "block": "<for-you>\nmail · Dana: Lunch?\n</for-you>", "source": "for-you" }));
    })
    .unwrap();

    let fake = Fake::new(replies(&["Hello.", "Booked."]));
    let mut opts = home.options(Some(fake.clone()));
    opts.env.insert("XDG_STATE_HOME".into(), home.root.join("state").display().to_string());
    opts.env.insert("FOR_YOU_PORT".into(), server.address.port().to_string());
    let host = ConversationHost::new(opts);

    turn(&host, "hello");
    turn(&host, "book the boat");
    assert_eq!(fake.calls()[0].prompt, "hello");
    assert_eq!(fake.calls()[1].prompt, "book the boat");
    assert_eq!(calls_seen.load(Ordering::SeqCst), 0, "turns must not auto-call for-youd /api/context");
    let transcript = host.read_transcript(None, None).unwrap();
    let roles: Vec<&str> = transcript["messages"].as_array().unwrap().iter().map(|message| message["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
    server.close();
}

// ── The conversation's state ───────────────────────────────────────────

#[test]
fn the_conversation_has_no_preview_and_no_time_until_something_is_said() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["hi"])));
    assert_eq!(conversation(&host), nothing_said());
    // Asking for it makes nothing.
    assert!(!home.conversation_dir().exists());

    let before = clock::now_ms();
    turn(&host, "Plan the zine\nwith details");
    let row = conversation(&host);
    assert_carries(
        &row,
        json!({ "preview": "Plan the zine", "messageCount": 2, "unread": true, "failed": false, "running": false, "question": null }),
    );
    assert!(clock::parse_iso(row["updatedAt"].as_str().unwrap()).is_some_and(|at| at >= before), "{row}");
    assert_eq!(row.as_object().unwrap().len(), 11);

    host.mark_read(clock::now_ms() + 60_000).unwrap();
    assert_carries(&conversation(&host), json!({ "preview": "Plan the zine", "messageCount": 2, "unread": false }));
}

#[test]
fn starting_over_moves_the_whole_conversation_directory_to_trash() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["hi", "hello again"]));
    let host = home.host(&fake);
    #[cfg(not(target_os = "macos"))]
    if crate::env::which("gio", &home.env()).is_none() {
        eprintln!("skipped: gio is not installed");
        return;
    }
    turn(&host, "Plan the zine");
    let photo = host.save_attachment(b"\x89PNG\r\n\x1a\nrest").unwrap();
    host.mark_read(clock::now_ms()).unwrap();
    let dir = home.conversation_dir();
    let kept = [log_path(&dir), dir.join(&photo), read_path(&dir)];
    for path in &kept {
        assert!(path.exists(), "{}", path.display());
    }
    let photo_name = photo.strip_prefix("attachments/").unwrap();
    assert!(host.read_attachment(photo_name).is_ok());

    host.delete_conversation().unwrap();
    assert!(!dir.exists());
    let trashed = home.trash_dir().join("files").join(dir.file_name().unwrap());
    for path in &kept {
        let moved = trashed.join(path.strip_prefix(&dir).unwrap());
        assert!(moved.exists(), "{}", moved.display());
    }
    // Nothing of it is left to read: not its messages, its question, its read mark, or its photo.
    assert_eq!(conversation(&host), nothing_said());
    assert_eq!(host.read_transcript(None, None).unwrap(), json!({ "messages": [], "total": 0, "truncated": false }));
    assert_eq!(code(host.read_attachment(photo_name)), "not_found");
    let refusal = host.delete_conversation().unwrap_err();
    assert_eq!((refusal.code.as_str(), refusal.status), ("not_found", 404));

    // The next message makes a new one, handed nothing of the old.
    turn(&host, "Start again");
    assert_eq!(fake.calls()[1].prompt, "Start again");
    assert_carries(&conversation(&host), json!({ "preview": "Start again", "messageCount": 2, "unread": true, "question": null }));
}

#[test]
fn nothing_is_marked_or_trashed_before_there_is_a_conversation() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["hi"])));
    for refusal in [host.mark_read(0).unwrap_err(), host.delete_conversation().unwrap_err()] {
        assert_eq!((refusal.code.as_str(), refusal.status, refusal.message.as_str()), ("not_found", 404, "There is no conversation yet."));
    }
    // A sidecar is written beside a log, never into a directory that has none.
    assert!(!home.conversation_dir().exists());
}

#[test]
fn a_late_read_receipt_does_not_move_the_read_watermark_backwards() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["done"])));
    turn(&host, "Do it");
    let latest = clock::now_ms();
    assert_eq!(host.mark_read(latest).unwrap(), clock::iso(latest));
    assert_eq!(host.mark_read(0).unwrap(), clock::iso(latest));
    // The mark is kept beside the log.
    assert_eq!(stored(&home.conversation_dir().join(".read.json")), Some(json!({ "readAt": clock::iso(latest) })));
}

#[test]
fn read_marks_that_race_leave_the_latest() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["done"])));
    turn(&host, "Do it");
    let latest = clock::now_ms();
    std::thread::scope(|scope| {
        for earlier in 0..8 {
            let host = &host;
            scope.spawn(move || host.mark_read(latest - earlier * 1_000).unwrap());
        }
    });
    assert_eq!(stored(&read_path(&home.conversation_dir())), Some(json!({ "readAt": clock::iso(latest) })));
}

// ── Conversation events and unread state ───────────────────────────────

#[test]
fn subscribers_hear_small_invalidations_for_turns_and_read_changes_until_they_leave() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["hello"])));
    let (heard, left): (Arc<Seen<Value>>, Arc<Seen<Value>>) = (Seen::new(), Seen::new());
    let (keep, closed) = (heard.clone(), Seen::new());
    let ended = closed.clone();
    host.subscribe(
        move |event| {
            keep.push(event.clone());
        },
        move || {
            ended.push(());
        },
    );
    let keep = left.clone();
    let leaving = host.subscribe(
        move |event| {
            keep.push(event.clone());
        },
        || panic!("a subscriber that left is not closed"),
    );

    turn(&host, "Who are you?");
    // Its prompt was logged, and it ended: each a change to read again.
    let turned = heard.all();
    assert_eq!(turned.len(), 2);
    for (idx, event) in turned.iter().enumerate() {
        assert_eq!(event["type"], "conversation-updated");
        assert!(clock::parse_iso(event["updatedAt"].as_str().unwrap()).is_some(), "{event}");
        assert_eq!(event["messageCount"], (idx + 1) as u64, "{event}");
        assert!(event["rev"].as_u64().is_some_and(|r| r >= 1), "{event}");
        assert_eq!(event.as_object().unwrap().len(), 4);
    }
    assert!(turned[1]["rev"].as_u64().unwrap() > turned[0]["rev"].as_u64().unwrap());
    assert_eq!(left.all(), turned);

    host.unsubscribe(leaving);
    host.mark_read(clock::now_ms()).unwrap();
    assert_eq!(heard.all().len(), 3);
    assert_eq!(left.all().len(), 2);

    // Shutdown ends the streams still open and refuses another turn.
    host.shut_down();
    assert_eq!(closed.all().len(), 1);
    host.mark_read(clock::now_ms()).unwrap();
    assert_eq!(heard.all().len(), 3);
    let refusal = host.admit_turn("again").err().expect("a stopping daemon admits no turn");
    assert_eq!((refusal.code.as_str(), refusal.status), ("shutting_down", 503));
}

#[test]
fn shutdown_aborts_the_turn_that_is_running() {
    let home = Scratch::new();
    let fake = Fake::new(vec![FakeTurn { gate: Some(Gate::default()), ..Default::default() }]);
    let host = home.host(&fake);
    let (events, running) = start(&host, "wait");
    fake.wait_for_calls(1);
    host.shut_down();
    running.join().unwrap();
    assert_carries(events.all().last().unwrap(), json!({ "type": "error", "reason": "aborted" }));
}

// ── Alerts when a turn ends ─────────────────────────────────────────────

/// A host whose one subscribed device's alerts are kept in the returned list
/// instead of being sent; `hold` keeps each send waiting until released.
fn alerting(home: &Scratch, fake: &Arc<Fake>, link: bool, hold: Option<Gate>) -> (ConversationHost, Arc<Seen<Value>>) {
    let alerts = Seen::new();
    let kept = alerts.clone();
    let push = crate::push::Push::with_sender(
        home.root.join("push.json"),
        Logger::silent(),
        Box::new(move |_, alert| {
            kept.push(alert.clone());
            if let Some(gate) = &hold {
                let _ = gate.hold(&Abort::new());
            }
            crate::push::Sent::Delivered
        }),
    );
    push.subscribe(
        crate::push::Subscription::parse(&json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/phone",
            "p256dh": "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "auth": "BTBZMqHH6r4Tts7J_aSIgg",
            "vapidKey": "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw",
        }))
        .unwrap(),
    )
    .unwrap();
    let host = ConversationHost::new(ConversationHostOptions {
        push,
        app_url: link.then(|| Box::new(|| Some("https://summonghost.com/#/ghost.example.ts.net".to_string())) as AppUrl),
        ..home.options(Some(fake.clone()))
    });
    (host, alerts)
}

#[test]
fn a_turn_that_ends_alerts_the_owners_devices_once_with_the_ghosts_name_a_bounded_excerpt_and_the_apps_link() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&[&format!("Finished.\n{}", "a".repeat(400))]));
    let (host, alerts) = alerting(&home, &fake, true, None);
    let events = turn(&host, "Make the report");
    let sent = alerts.wait("the alert", |seen| !seen.is_empty());
    assert_eq!(sent.len(), 1);
    let body = sent[0]["body"].as_str().unwrap();
    // The whole alert: nothing in it names a conversation.
    assert_eq!(sent[0], json!({ "title": "Ghost on testbox", "body": body, "url": "https://summonghost.com/#/ghost.example.ts.net" }));
    assert_eq!(text::len(body), 280);
    assert!(body.starts_with("Finished. aaaa"), "{body}");
    assert_eq!(events.last().unwrap()["type"], "done");
}

#[test]
fn the_owner_can_prompt_again_while_a_slow_push_service_is_still_delivering() {
    let home = Scratch::new();
    let held = Gate::default();
    let (host, alerts) = alerting(&home, &Fake::new(replies(&["One.", "Two."])), false, Some(held.clone()));
    turn(&host, "First");
    alerts.wait("the first alert", |seen| seen.len() == 1);
    assert_eq!(turn(&host, "Second").last().unwrap()["type"], "done");
    alerts.wait("the second alert", |seen| seen.len() == 2);
    held.release();
}

#[test]
fn a_failed_turn_alerts_with_what_failed() {
    let home = Scratch::new();
    let failing = Fake::new(vec![FakeTurn { fail: Some("service unavailable".to_string()), ..Default::default() }]);
    let (host, alerts) = alerting(&home, &failing, false, None);
    let events = turn(&host, "Try it");
    let sent = alerts.wait("the alert", |seen| !seen.is_empty());
    assert_eq!(sent[0], json!({ "title": "Ghost on testbox", "body": "Failed: service unavailable", "url": null }));
    assert_carries(events.last().unwrap(), json!({ "type": "error" }));
}

#[test]
fn a_turn_that_fails_outside_its_passes_still_alerts() {
    use std::os::unix::fs::PermissionsExt;
    let home = Scratch::new();
    let (host, alerts) = alerting(&home, &Fake::new(replies(&["hi"])), false, None);
    turn(&host, "hello");
    alerts.wait("the first turn's alert", |seen| seen.len() == 1);
    // The owner command runs, and then cannot be logged.
    let log = log_path(&home.conversation_dir());
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o400)).unwrap();
    if std::fs::OpenOptions::new().append(true).open(&log).is_ok() {
        eprintln!("skipped: this user writes to a read-only file");
        return;
    }
    let events = turn(&host, "!echo ran");
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
    let last = events.last().unwrap();
    assert_carries(last, json!({ "type": "error", "reason": "error" }));
    let sent = alerts.wait("the failed turn's alert", |seen| seen.len() == 2);
    assert_eq!(sent[1]["body"], format!("Failed: {}", last["errorMessage"].as_str().unwrap()));
    // The conversation is not left held.
    assert_eq!(turn(&host, "still there?").last().unwrap(), &json!({ "type": "done" }));
}

#[test]
fn a_cancelled_turn_is_kept_quiet() {
    let home = Scratch::new();
    let fake = Fake::new(vec![FakeTurn { gate: Some(Gate::default()), ..Default::default() }]);
    let (host, alerts) = alerting(&home, &fake, false, None);
    let (events, running) = start(&host, "wait");
    fake.wait_for_calls(1);
    host.stop_turn().unwrap();
    running.join().unwrap();
    assert_carries(events.all().last().unwrap(), json!({ "type": "error", "reason": "aborted" }));
    // A turn that ends after it alerts first, so an alert for the cancelled one would be here by then.
    fake.then(says("after"));
    turn(&host, "again");
    let sent = alerts.wait("the later turn's alert", |seen| !seen.is_empty());
    assert_eq!(sent.len(), 1);
    assert_carries(&sent[0], json!({ "body": "after" }));
}

#[test]
fn the_requests_to_the_model_and_their_tokens_are_added_up() {
    let home = Scratch::new();
    let usage = |input, cache_read| PassEvent::Usage(crate::turn::Usage { input, cache_read, cache_write: 10, output: 5, cost: 0.25 });
    let fake = Fake::new(vec![
        FakeTurn { events: vec![usage(100, 0), said("a", "one")], ..Default::default() },
        FakeTurn { events: vec![usage(20, 110), said("a", "two")], ..Default::default() },
    ]);
    let host = home.host(&fake);
    assert_eq!(host.spent()["requests"], 0);
    turn(&host, "hello");
    turn(&host, "again");
    assert_eq!(host.spent(), json!({ "requests": 2, "input": 120, "cacheRead": 110, "cacheWrite": 20, "output": 10, "cost": 0.5 }));
}

// What the ghost looked at is the answer's last part and an event of its own: what an app said its command
// showed, and a file of the documents a command named. The model is handed none of it back.
#[test]
fn what_a_turns_commands_showed_is_logged_with_the_answer_as_its_sources() {
    let home = Scratch::new();
    std::fs::create_dir_all(home.notes_dir()).unwrap();
    let note = home.notes_dir().join("Ferry trip.md");
    std::fs::write(&note, "It leaves at nine.").unwrap();
    let call = PassEvent::ToolStart { id: "c1".into(), name: "bash".into(), args: json!({ "command": format!("cat '{}'", note.display()) }) };
    let ended = PassEvent::ToolEnd { id: "c1".into(), is_error: false, output: "It leaves at nine.".into() };
    // An app's command, run by the ghost's shell, says what it showed.
    let line = json!({ "app": "cloudmail", "id": "m1", "how": "listed", "title": "Ferry tickets", "from": "Sara" });
    // Another program printed JSON: ghostd reads its items itself. Not those of the app that said its own.
    let printed = |id: &str, command: &str, output: Value| {
        [
            PassEvent::ToolStart { id: id.into(), name: "bash".into(), args: json!({ "command": command }) },
            PassEvent::ToolEnd { id: id.into(), is_error: false, output: output.to_string() },
        ]
    };
    let [list, listed] = printed("c2", "mailtool list --json", json!([{ "id": 7, "subject": "Pier times", "from": { "name": "Imran Khan" } }]));
    let [twice, again] = printed("c3", "cloudmail list --json", json!([{ "id": "t_1", "subject": "Tickets again", "from": "Sara" }]));
    let looked = FakeTurn {
        events: vec![call, ended, list, listed, twice, again, said("a", "Sara sent the tickets; it leaves at nine, says Imran Khan.")],
        shows: Some(line.to_string()),
        ..Default::default()
    };
    let fake = Fake::new([vec![looked], replies(&["Yes."])].concat());
    let host = home.host(&fake);
    let events = turn(&host, "When does the ferry leave?");
    let sources = of_type(&events, &["sources"]);
    assert_eq!(sources.len(), 1, "{events:?}");
    let cited: Vec<(&str, &str)> =
        sources[0]["cited"].as_array().unwrap().iter().map(|s| (s["app"].as_str().unwrap(), s["title"].as_str().unwrap())).collect();
    // The file was read; the mail was only listed, and the answer names who sent it.
    assert_eq!(cited, [("files", "Ferry trip"), ("cloudmail", "Ferry tickets"), ("mailtool", "Pier times")]);
    assert_eq!(sources[0]["also"], json!([]));
    assert_eq!(messages(&host)[1]["content"].as_array().unwrap().last().unwrap()["type"], "sources");
    // A turn that looked at nothing has none, and the earlier turn's are not handed to the model.
    let events = turn(&host, "Sure?");
    assert!(of_type(&events, &["sources"]).is_empty());
    assert_eq!(fake.calls()[1].prompt, "Sure?");
}

#[test]
fn a_retry_notice_after_reasoning_keeps_its_doing_status_in_state_json() {
    struct RetryingAnswerer(Abort);
    impl crate::turn::Answerer for RetryingAnswerer {
        fn turn(&self, _input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> std::result::Result<(), String> {
            on_event(PassEvent::Thinking { block: "r1".into(), delta: "Planning the check.".into() });
            // Past DOING_EVERY so `doing_words` would overwrite `doing` if the load branch fell through.
            std::thread::sleep(DOING_EVERY + Duration::from_millis(50));
            on_event(PassEvent::Thinking { block: "load".into(), delta: "Retrying, 1 of 3: 529 overloaded".into() });
            self.0.wait(Duration::from_secs(5));
            on_event(PassEvent::Text { block: "t1".into(), delta: "Done.".into() });
            Ok(())
        }
    }
    let home = Scratch::new();
    let runtime = home.root.join("run");
    std::fs::create_dir_all(&runtime).unwrap();
    let mut env = home.env();
    env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
    let release = Abort::new();
    let host =
        ConversationHost::new(ConversationHostOptions { env, answerer: Some(Arc::new(RetryingAnswerer(release.clone()))), ..home.options(None) });
    let (_events, running) = start(&host, "hello");
    let state_file = runtime.join("ghost/state.json");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let doing = loop {
        if let Some(state) = stored(&state_file)
            && state["doing"].as_str().is_some_and(|doing| doing.starts_with("Retrying"))
        {
            break state["doing"].as_str().unwrap().to_string();
        }
        assert!(std::time::Instant::now() < deadline, "state.json never showed retry notice: {:?}", stored(&state_file));
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!(doing, "Retrying, 1 of 3: 529 overloaded");
    release.abort();
    running.join().unwrap();
}

#[test]
fn a_dropped_admission_releases_the_conversation_and_log_cache_follows_external_writes() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["First.", "Second."]));
    let host = home.host(&fake);
    // Dropping an admission without running it must not leave the conversation permanently busy.
    let admitted = host.admit_turn("never ran").unwrap();
    drop(admitted);
    turn(&host, "hello");
    assert_eq!(host.conversation().unwrap()["messageCount"], 2);
    // An external append to the log file is visible immediately on the next read.
    append_log(&home.ghost().conversation_dir(), &[LogEntry::user("from outside", None)]).unwrap();
    assert_eq!(host.conversation().unwrap()["messageCount"], 3);
    assert_eq!(messages(&host).len(), 3);
}

#[test]
fn read_file_under_documents_produces_a_files_source_card() {
    let home = Scratch::new();
    let note = home.owner_home().join("Documents/Notes/Ferry.md");
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    std::fs::write(&note, "# Ferry\n\nLeaves at nine.\n").unwrap();

    let fake = Fake::new(vec![FakeTurn {
        events: vec![
            PassEvent::ToolStart { id: "r1".into(), name: "read_file".into(), args: json!({ "Path": note.display().to_string() }) },
            PassEvent::ToolEnd { id: "r1".into(), is_error: false, output: "Leaves at nine.".into() },
            said("a1", "The ferry leaves at nine."),
        ],
        ..FakeTurn::default()
    }]);
    let host = home.host(&fake);
    let events = turn(&host, "When is the ferry?");
    let sources = events.iter().find(|e| e["type"] == "sources").expect("sources event");
    assert_eq!(sources["cited"][0]["app"], "files");
    assert_eq!(sources["cited"][0]["title"], "Ferry");
    assert_eq!(sources["cited"][0]["from"], "Notes");
}

#[test]
fn local_agent_end_to_end_updates_notes_emits_diff_and_sources_and_answers_live_question_with_history_replay() {
    use crate::http::Server;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let home = Scratch::new();
    let notes_dir = home.owner_home().join("Documents/Notes");
    std::fs::create_dir_all(&notes_dir).unwrap();
    let note_path = notes_dir.join("Trip.md");
    let guide_path = notes_dir.join("Guide.md");
    std::fs::write(&note_path, "# Trip\n\nPier: TBD\n").unwrap();
    std::fs::write(&guide_path, "# Guide\n\nSouth pier is closer.\n").unwrap();

    let seen_msgs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let round = Arc::new(AtomicUsize::new(0));
    let note_arg = note_path.display().to_string();
    let guide_arg = guide_path.display().to_string();
    let seen_srv = seen_msgs.clone();
    let round_srv = round.clone();

    let server = Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, responder| {
        if req.path.ends_with("/models") {
            responder.json(200, &json!({ "data": [{ "id": "qwen3-8b", "name": "Qwen3 8B", "meta": { "n_ctx_train": 65536 } }] }));
            return;
        }
        if !req.path.ends_with("/chat/completions") {
            responder.empty(404);
            return;
        }
        let raw = req.read_body(1024 * 1024).unwrap();
        let body: Value = serde_json::from_slice(&raw).unwrap();
        seen_srv.lock().unwrap().push(body);
        let n = round_srv.fetch_add(1, Ordering::SeqCst);
        let mut stream = responder.event_stream().unwrap();
        let chunks: Vec<Value> = match n {
            0 => vec![
                json!({ "choices": [{ "delta": { "content": "Found North and South pier options." } }] }),
                json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                { "index": 0, "id": "r1", "function": { "name": "read_file", "arguments": json!({ "path": note_arg }).to_string() } },
                                { "index": 1, "id": "r2", "function": { "name": "read_file", "arguments": json!({ "path": guide_arg }).to_string() } },
                                { "index": 2, "id": "q1", "function": { "name": "ask_question", "arguments": json!({ "questions": [{ "question": "Which pier?", "options": ["(Recommended) North pier", "South pier"] }] }).to_string() } }
                            ]
                        }
                    }]
                }),
            ],
            1 => vec![json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [
                            { "index": 0, "id": "e1", "function": { "name": "edit_file", "arguments": json!({ "path": note_arg, "old_text": "Pier: TBD", "new_text": "Pier: South pier" }).to_string() } }
                        ]
                    }
                }]
            })],
            2 => vec![json!({ "choices": [{ "delta": { "content": "Updated Trip.md for South pier." } }] })],
            _ => vec![json!({ "choices": [{ "delta": { "content": "You picked South pier earlier." } }] })],
        };
        let mut payload = String::new();
        for c in chunks {
            payload.push_str("data: ");
            payload.push_str(&c.to_string());
            payload.push_str("\n\n");
        }
        payload.push_str("data: [DONE]\n\n");
        stream.write(&payload).unwrap();
    })
    .unwrap();

    let mut opts = home.options(None);
    opts.env.insert("LLAMA_BASE_URL".into(), format!("http://{}", server.address));
    opts.env.insert("GHOST_AGENT".into(), "/nonexistent".into());
    opts.answerer = Some(Arc::new(crate::answerer::GhostAnswerer::new(opts.env.clone(), home.owner_home(), Some("local".into()), None, None)));
    let host = ConversationHost::new(opts);

    // Run turn 1 on a background thread and answer the live `ask_question` via `ConversationHost::answer_question`.
    let turn_host = host.clone();
    let admitted = host.admit_turn("Update my trip note").unwrap();
    let handle = std::thread::spawn(move || {
        let mut collected = Vec::new();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let s = sink.clone();
        admitted.run(Arc::new(move |ev| s.lock().unwrap().push(ev)));
        collected.extend(sink.lock().unwrap().clone());
        collected
    });

    // Wait for live question, then answer "2" (South pier).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Ok(conv) = turn_host.conversation()
            && let Some(q) = crate::turn::OwnerQuestion::from_json(&conv["question"])
        {
            assert_eq!(q.text, "Which pier?");
            assert_eq!(conv["activeLanes"][0]["said"], "Found North and South pier options.");
            turn_host.answer_question(json!({ "text": "2" }).as_object().unwrap()).unwrap();
            break;
        }
        if handle.is_finished() {
            panic!("turn finished before opening ask_question: {:?}", handle.join().unwrap());
        }
        assert!(std::time::Instant::now() < deadline, "local ask_question never opened");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let events = handle.join().unwrap();

    // Verify note edited, inline diff emitted, and final answer delivered.
    assert_eq!(std::fs::read_to_string(&note_path).unwrap(), "# Trip\n\nPier: South pier\n");
    assert!(events.iter().any(|e| e["type"] == "question"));
    assert!(events.iter().any(|e| e["type"] == "question_answered" && e["summary"] == "South pier"));
    assert!(events.iter().any(|e| e["type"] == "text_end" && e["content"].as_str().is_some_and(|s| s.contains("+Pier: South pier"))));
    assert!(events.iter().any(|e| e["type"] == "text_end" && e["content"] == "Updated Trip.md for South pier."));
    let sources = events.iter().find(|e| e["type"] == "sources").expect("sources event for Guide.md");
    assert!(sources["cited"].as_array().unwrap().iter().chain(sources["also"].as_array().unwrap().iter()).any(|c| c["title"] == "Guide"));
    assert_eq!(events.last().unwrap()["type"], "done");

    // Turn 2 replays turn 1's conversation history cleanly without duplicating the prompt.
    let events2 = turn(&host, "Which pier did I pick?");
    assert!(events2.iter().any(|e| e["type"] == "text_end" && e["content"] == "You picked South pier earlier."));
    let bodies = seen_msgs.lock().unwrap();
    let turn2_msgs = bodies.last().unwrap()["messages"].as_array().unwrap();
    assert!(turn2_msgs.iter().any(|m| m["role"] == "user" && m["content"] == "Update my trip note"));
    assert!(turn2_msgs.iter().any(|m| m["role"] == "assistant" && m["content"] == "Updated Trip.md for South pier."));
    assert_eq!(turn2_msgs.last().unwrap()["content"], "Which pier did I pick?");
    // Ensure "Which pier did I pick?" appears only once (no duplicate from log + prompt).
    assert_eq!(turn2_msgs.iter().filter(|m| m["content"] == "Which pier did I pick?").count(), 1);

    server.close();
}

#[test]
fn mutated_source_apps_detects_cli_writes_and_skips_reads() {
    assert_eq!(mutated_source_apps("gwscli gmail unlabel_thread --threadId t1 --labelIds INBOX"), [("gwscli", Some("gmail"))]);
    assert_eq!(mutated_source_apps("gwscli gmail search_threads --query 'is:unread'"), []);
    assert_eq!(mutated_source_apps("gwscli gmail create_draft --to a@b.com"), []);
    assert_eq!(mutated_source_apps("gh api -X PATCH notifications/threads/42"), [("gh", None)]);
    assert_eq!(mutated_source_apps("gh api notifications"), []);
    assert_eq!(
        mutated_source_apps("hey move --to feed 71 && icloud mail edit m1 --mailbox archive && cloudmail thread archive t1"),
        [("hey", None), ("icloud", Some("mail")), ("cloudmail", None)]
    );
    assert_eq!(mutated_source_apps("icloud mail list --unread --quiet"), []);
}

#[test]
fn push_bounded_tail_retains_newest_text_on_utf8_and_line_boundaries() {
    let mut buf = String::new();
    super::push_bounded_tail(&mut buf, "line 1 — αβγ", true, 32);
    super::push_bounded_tail(&mut buf, "line 2 — δϵζ\nline 3 — newest", true, 32);
    assert!(buf.len() <= 32, "len={} buf={buf:?}", buf.len());
    assert!(buf.ends_with("line 3 — newest"), "{buf:?}");
    assert!(!buf.contains("line 1"), "{buf:?}");
}

#[test]
fn sequential_questions_scope_question_said_and_drafts_per_decision_and_exclude_diffs() {
    struct ReviewAnswerer {
        reminder_path: std::path::PathBuf,
    }
    impl Answerer for ReviewAnswerer {
        fn answering(&self) -> Option<crate::turn::Answering> {
            Some(crate::turn::Answering { cloud: false, runtime: Some("fake".into()), name: Some("fake".into()), ..Default::default() })
        }
        fn turn(&self, input: &crate::turn::PassInput, on_event: &mut dyn FnMut(PassEvent)) -> std::result::Result<(), String> {
            let opt = |value: &str, label: &str| QuestionOption { value: value.into(), label: label.into(), description: None };
            // 1. Prep edits a reminder (produces an inline diff) and stages draft #1 for Decision 1/2.
            on_event(PassEvent::ToolStart { id: "t-rem".into(), name: "bash".into(), args: json!({ "command": "edit reminder" }) });
            std::fs::create_dir_all(self.reminder_path.parent().unwrap()).unwrap();
            std::fs::write(&self.reminder_path, "- [ ] Pay Villa float 📅 2026-12-15\n").unwrap();
            on_event(PassEvent::ToolEnd { id: "t-rem".into(), is_error: false, output: "ok".into() });

            on_event(PassEvent::ToolStart {
                id: "t-d1".into(),
                name: "bash".into(),
                args: json!({ "command": r#"wacli draft create --to "Martine" -m "Topping up""# }),
            });
            on_event(PassEvent::ToolEnd {
                id: "t-d1".into(),
                is_error: false,
                output: r#"{"ok":true,"data":{"id":"+1437/martine@g.us","name":"Martine","text":"Topping up float"}}"#.into(),
            });
            on_event(PassEvent::Text { block: "b1".into(), delta: "Decision 1/2 context: Martine float is in red.".into() });
            let q1 =
                OwnerQuestion::single("q-one", "Decision 1/2: Martine float", vec![opt("1", "Send"), opt("2", "Snooze")], "2026-12-14T10:00:00Z");
            let _ = (input.elicit)(q1);

            // 2. Owner snoozed Decision 1/2 (draft #1 stays on disk). Now stage draft #2 for Decision 2/2.
            on_event(PassEvent::ToolStart {
                id: "t-d2".into(),
                name: "bash".into(),
                args: json!({ "command": r#"wacli draft create --to "Sara" -m "Sounds good""# }),
            });
            on_event(PassEvent::ToolEnd {
                id: "t-d2".into(),
                is_error: false,
                output: r#"{"ok":true,"data":{"id":"+62821/sara@s.whatsapp.net","name":"Sara","text":"Sounds good tonight"}}"#.into(),
            });
            on_event(PassEvent::Text { block: "b2".into(), delta: "Decision 2/2 context: Sara asked about Yunita and SKTT papers.".into() });
            let q2 = OwnerQuestion::single(
                "q-two",
                "Decision 2/2: Sara Adolfsen",
                vec![opt("1", "Handle in person"), opt("2", "Send draft")],
                "2026-12-14T10:05:00Z",
            );
            let _ = (input.elicit)(q2);

            // 3. Self-contained question with no prose before it must still expose `questionSaid: ""` (never falling back to past decisions).
            let q3 = OwnerQuestion::single(
                "q-three",
                "Decision 3/3: Archive 5 newsletters?",
                vec![opt("1", "Archive all"), opt("2", "Keep")],
                "2026-12-14T10:06:00Z",
            );
            let _ = (input.elicit)(q3);
            on_event(PassEvent::Text { block: "b3".into(), delta: "Review complete.".into() });
            Ok(())
        }
    }

    let home = Scratch::new();
    let reminder_path = home.owner_home().join("Documents/Reminders/Bills.md");
    let mut opts = home.options(None);
    opts.answerer = Some(Arc::new(ReviewAnswerer { reminder_path }));
    let host = ConversationHost::new(opts);
    let admitted = host.admit_turn("Run review").unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let handle = std::thread::spawn(move || {
        admitted.run(Arc::new(move |ev| sink.lock().unwrap().push(ev)));
    });

    let wait_question = |expected_id: &str| -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let conv = conversation(&host);
            if conv["question"]["id"].as_str() == Some(expected_id) {
                return conv;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {expected_id}: {conv}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    // Decision 1/2: questionSaid has Decision 1/2 prose (without the Bills.md diff), drafts has Martine only.
    let c1 = wait_question("q-one");
    let lane1 = &c1["activeLanes"][0];
    assert!(lane1["said"].as_str().unwrap().contains("Reminders/Bills.md"));
    assert!(lane1["said"].as_str().unwrap().contains("Martine float is in red."));
    assert_eq!(lane1["questionSaid"], "Decision 1/2 context: Martine float is in red.");
    assert_eq!(lane1["drafts"].as_array().unwrap().len(), 1);
    assert_eq!(lane1["drafts"][0]["title"], "Martine");
    host.answer_question(json!({ "id": "q-one", "text": "2" }).as_object().unwrap()).unwrap();

    // Decision 2/2: questionSaid and drafts reset after q-one, so ONLY Sara's context & draft appear (no Martine leak).
    let c2 = wait_question("q-two");
    let lane2 = &c2["activeLanes"][0];
    assert_eq!(lane2["questionSaid"], "Decision 2/2 context: Sara asked about Yunita and SKTT papers.");
    assert!(!lane2["questionSaid"].as_str().unwrap().contains("Martine"));
    assert!(!lane2["questionSaid"].as_str().unwrap().contains("Bills.md"));
    assert_eq!(lane2["drafts"].as_array().unwrap().len(), 1);
    assert_eq!(lane2["drafts"][0]["title"], "Sara");
    // Full pass `said` still retains both decisions for scrollable views.
    assert!(lane2["said"].as_str().unwrap().contains("Martine float is in red."));
    assert!(lane2["said"].as_str().unwrap().contains("Sara asked about Yunita"));
    host.answer_question(json!({ "id": "q-two", "text": "1" }).as_object().unwrap()).unwrap();

    // Decision 3/3: self-contained question with zero prose still carries explicit empty `questionSaid: ""`.
    let c3 = wait_question("q-three");
    let lane3 = &c3["activeLanes"][0];
    assert_eq!(lane3["questionSaid"], "");
    host.answer_question(json!({ "id": "q-three", "text": "1" }).as_object().unwrap()).unwrap();

    handle.join().unwrap();
    let seen = events.lock().unwrap();
    let q_events: Vec<&Value> = seen.iter().filter(|e| e["type"] == "question").collect();
    assert_eq!(q_events.len(), 3);
    assert_eq!(q_events[0]["questionSaid"], "Decision 1/2 context: Martine float is in red.");
    assert_eq!(q_events[1]["questionSaid"], "Decision 2/2 context: Sara asked about Yunita and SKTT papers.");
    assert_eq!(q_events[2]["questionSaid"], "");
    assert!(seen.iter().any(|e| e["type"] == "text_start" && e["change"] == true));
    assert!(seen.iter().any(|e| e["type"] == "draft" && e["drafts"] == json!([])));
    assert_eq!(seen.last().unwrap()["type"], "done");
}

#[test]
fn multi_output_turn_exposes_live_parts_updates_waiting_doing_alerts_with_latest_output_and_logs_idle_wakeups() {
    struct BgAnswerer {
        gate: Gate,
        idle_sink: Mutex<Option<crate::turn::IdleSink>>,
    }
    impl Answerer for BgAnswerer {
        fn set_idle_sink(&self, sink: crate::turn::IdleSink) {
            *self.idle_sink.lock().unwrap() = Some(sink);
        }
        fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> std::result::Result<(), String> {
            on_event(PassEvent::ToolStart {
                id: "bg1".into(),
                name: "bash".into(),
                args: json!({ "command": "cargo test", "description": "Cargo test" }),
            });
            on_event(PassEvent::ToolEnd {
                id: "bg1".into(),
                is_error: false,
                output: "Command is still running in the background as task cmd-1.".into(),
            });
            on_event(PassEvent::Text { block: "m1".into(), delta: format!("Started tests.\n{}", "x".repeat(320)) });
            on_event(PassEvent::StepEnd);
            let _ = self.gate.hold(&input.abort);
            on_event(PassEvent::Notice { text: "Cargo test finished".into(), detail: Some("42 passed".into()), failed: false });
            on_event(PassEvent::Text { block: "m2".into(), delta: "All 42 tests passed.".into() });
            Ok(())
        }
    }

    let home = Scratch::new();
    let gate = Gate::default();
    let answerer = Arc::new(BgAnswerer { gate: gate.clone(), idle_sink: Mutex::new(None) });
    let alerts = Seen::new();
    let kept = alerts.clone();
    let push = crate::push::Push::with_sender(
        home.root.join("push.json"),
        Logger::silent(),
        Box::new(move |_, alert| {
            kept.push(alert.clone());
            crate::push::Sent::Delivered
        }),
    );
    push.subscribe(
        crate::push::Subscription::parse(&json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/phone",
            "p256dh": "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "auth": "BTBZMqHH6r4Tts7J_aSIgg",
            "vapidKey": "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw",
        }))
        .unwrap(),
    )
    .unwrap();
    let mut opts = home.options(None);
    opts.push = push;
    opts.answerer = Some(answerer.clone());
    let host = ConversationHost::new(opts);

    let admitted = host.admit_turn("Run the suite").unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let handle = std::thread::spawn(move || {
        admitted.run(Arc::new(move |ev| sink.lock().unwrap().push(ev)));
    });

    // Wait until StepEnd has closed Output #1 and transitioned `doing` from "Writing: …" to "Waiting on Cargo test…".
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mid_conv = loop {
        let conv = conversation(&host);
        if conv["activeLanes"][0]["doing"].as_str() == Some("Waiting on Cargo test…") {
            break conv;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for waiting-doing state: {conv}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let live_parts = mid_conv["activeLanes"][0]["parts"].as_array().expect("live parts");
    assert_eq!(live_parts.len(), 2);
    assert_eq!(live_parts[0]["type"], "toolCall");
    assert_eq!(live_parts[1]["type"], "text");
    assert!(live_parts[1]["text"].as_str().unwrap().starts_with("Started tests."));

    gate.release();
    handle.join().unwrap();

    // Push alert carries the final output ("All 42 tests passed."), NOT the first 280 chars of Output #1.
    let first_alert = alerts.wait("turn alert", |seen| !seen.is_empty());
    assert_eq!(first_alert[0]["body"], "All 42 tests passed.");

    // Unread preview also uses the latest output, and the transcript retains Output #1, Notice, and Output #2.
    let conv_after = conversation(&host);
    assert_eq!(conv_after["unreadLanes"][0]["preview"], "All 42 tests passed.");

    // Mark read, then fire an unsolicited post-`end_turn` idle wakeup via `idle_sink`.
    host.mark_read(clock::now_ms()).unwrap();
    assert_eq!(conversation(&host)["unread"], false);
    std::thread::sleep(std::time::Duration::from_millis(2));
    let idle = answerer.idle_sink.lock().unwrap().clone().expect("idle sink registered");
    idle(
        "main",
        vec![AssistantPart::Notice { text: "Dev server stopped".into(), detail: None, failed: true }, AssistantPart::text("Dev server exited.")],
    );

    let after_idle = conversation(&host);
    assert_eq!(after_idle["unread"], true);
    assert_eq!(after_idle["unreadLanes"][0]["preview"], "Dev server exited.");
    let second_alert = alerts.wait("idle alert", |seen| seen.len() >= 2);
    assert_eq!(second_alert[1]["body"], "Dev server exited.");
}

#[test]
fn hot_doing_and_announce_never_run_probes_inline_and_coalesce_state_writes_while_dirty_wakes_refresh() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SlowProbeAnswerer {
        probes: AtomicUsize,
        model_label: Mutex<String>,
        probe_delay: Duration,
    }
    impl Answerer for SlowProbeAnswerer {
        fn turn(&self, _input: &crate::turn::PassInput, on_event: &mut dyn FnMut(PassEvent)) -> std::result::Result<(), String> {
            *self.model_label.lock().unwrap() = "after-turn".to_string();
            on_event(PassEvent::Text { block: "b".into(), delta: "ok".into() });
            Ok(())
        }
        fn choose_model(&self, named: Option<String>) {
            *self.model_label.lock().unwrap() = named.unwrap_or_else(|| "default".to_string());
        }
        fn snapshot(&self) -> crate::turn::RuntimeSnapshot {
            let count = self.probes.fetch_add(1, Ordering::SeqCst);
            if count > 0 {
                std::thread::sleep(self.probe_delay);
            }
            let name = self.model_label.lock().unwrap().clone();
            crate::turn::RuntimeSnapshot {
                model: Some(crate::turn::Answering { cloud: false, runtime: Some("local".into()), name: Some(name), ..Default::default() }),
                model_order: crate::quota::default_order_entries(),
                runtimes: Vec::new(),
                accounts: Vec::new(),
                deciding: None,
            }
        }
    }

    let home = Scratch::new();
    let runtime = home.root.join("run");
    std::fs::create_dir_all(&runtime).unwrap();
    let mut env = home.env();
    env.insert("XDG_RUNTIME_DIR".into(), runtime.display().to_string());
    let answerer = Arc::new(SlowProbeAnswerer {
        probes: AtomicUsize::new(0),
        model_label: Mutex::new("initial".into()),
        probe_delay: Duration::from_millis(80),
    });
    let host = ConversationHost::new(ConversationHostOptions { env, answerer: Some(answerer.clone()), ..home.options(None) });
    host.keep_saying();

    // Wait for the initial background discovery probe to land in the cached snapshot.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while answerer.probes.load(Ordering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < deadline, "background runtime probe did not start");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.answering().and_then(|a| a.name).as_deref(), Some("initial"));
    let probes_after_init = answerer.probes.load(Ordering::SeqCst);

    // Burst of 20 hot `doing()` updates + `announce()` must return immediately without re-probing.
    let _admitted = host.admit_turn("burst").unwrap();
    let started = std::time::Instant::now();
    for i in 0..20 {
        host.doing("main", Some(format!("Step {i}")));
    }
    host.announce();
    assert!(started.elapsed() < Duration::from_millis(50), "hot path blocked for {:?}", started.elapsed());
    assert_eq!(answerer.probes.load(Ordering::SeqCst), probes_after_init, "hot doing/announce must not run probes");
    host.flush_publish();
    let state = stored(&runtime.join("ghost/state.json")).unwrap();
    assert_eq!(state["doing"], "Step 19");
    drop(_admitted);

    // Explicit `choose_model` immediately refreshes the snapshot and publishes the new model.
    host.choose_model(Some("pinned-model".into()));
    assert_eq!(host.answering().and_then(|a| a.name).as_deref(), Some("pinned-model"));
    host.flush_publish();
    assert_eq!(stored(&runtime.join("ghost/state.json")).unwrap()["model"]["name"], "pinned-model");

    // Completing a turn triggers a non-blocking dirty-wake of the background discovery loop.
    let before_turn = answerer.probes.load(Ordering::SeqCst);
    turn(&host, "trigger turn end refresh");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while host.answering().and_then(|a| a.name).as_deref() != Some("after-turn") {
        assert!(std::time::Instant::now() < deadline, "turn-end dirty-wake did not refresh snapshot");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(answerer.probes.load(Ordering::SeqCst) > before_turn);
    host.shut_down();
}

#[test]
fn read_mark_cache_tracks_writes_and_external_edits_or_deletes() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["hello"]));
    let host = home.host(&fake);
    turn(&host, "hi");
    assert_eq!(host.cached_read_state().read_at, None);

    let first = host.mark_read(1_765_000_000_000).unwrap();
    assert_eq!(host.cached_read_state().read_at.as_deref(), Some(first.as_str()));

    // External update to `.read.json` invalidates the cached stamp cleanly.
    let later = "2026-12-18T12:00:00.000Z";
    std::fs::write(crate::sidecars::read_path(&home.ghost().conversation_dir()), json!({ "readAt": later }).to_string()).unwrap();
    assert_eq!(host.cached_read_state().read_at.as_deref(), Some(later));

    // External removal resets to empty.
    std::fs::remove_file(crate::sidecars::read_path(&home.ghost().conversation_dir())).unwrap();
    assert_eq!(host.cached_read_state().read_at, None);
}

#[test]
fn cached_log_arc_entries_avoid_deep_clones_across_appends() {
    let home = Scratch::new();
    let fake = Fake::new(replies(&["First answer.", "Second answer."]));
    let host = home.host(&fake);

    turn(&host, "First question");
    let before = host.cached_log_snapshot();
    assert!(before.len() >= 2);

    // Hold `before` alive across a second turn; appending must keep every existing `Arc<LogEntry>` pointer identical.
    turn(&host, "Second question");
    let after = host.cached_log_snapshot();
    assert!(after.len() > before.len());
    for (idx, prev) in before.iter().enumerate() {
        assert!(Arc::ptr_eq(prev, &after[idx]), "entry {idx} was unexpectedly deep-cloned across append");
    }
}

#[test]
fn archived_search_and_index_use_rebuildable_fts5_sidecar_and_purge_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    let home = Scratch::new();
    let fake = Fake::new(replies(&["Booked the Lisbon ferry ticket.", "Current session reply about Berlin."]));
    let host = home.host(&fake);

    // Seed a Notes file outside the archive to prove the archive FTS5 sidecar never indexes Documents/Notes.
    let notes_dir = home.owner_home().join("Documents/Notes");
    std::fs::create_dir_all(&notes_dir).unwrap();
    std::fs::write(notes_dir.join("Secret.md"), "ultra-secret-notes-canary-9911").unwrap();

    turn(&host, "Find the Lisbon ferry booking");
    host.delete_conversation().unwrap();

    let archive_dir = home.ghost().archive_dir();
    let db_path = crate::archive_index::index_path(&archive_dir);
    assert!(db_path.exists(), "archiving should populate .search.sqlite");
    assert_eq!(std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777, 0o600);

    // Start a new live conversation so `--all` merges live in-memory hits with FTS5 archived hits.
    turn(&host, "Plan Berlin train");

    let sessions = host.list_sessions().unwrap();
    let list = sessions["sessions"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    let archived_id = list.iter().find(|s| s["current"] == false).unwrap()["id"].as_str().unwrap().to_string();

    // Cross-session search hits both live and archived sessions, never Notes.
    let found_all = host.search_transcript_scoped("Lisbon OR Berlin", None, None, None, None, None, true, None, None).unwrap();
    let matches = found_all["matches"].as_array().unwrap();
    assert!(matches.iter().any(|m| m["session"] == archived_id && m["snippet"].as_str().unwrap().contains("Lisbon")));
    assert!(matches.iter().any(|m| m["session"] == "current" && m["snippet"].as_str().unwrap().contains("Berlin")));

    let notes_search = host.search_transcript_scoped("ultra-secret-notes-canary-9911", None, None, None, None, None, true, None, None).unwrap();
    assert_eq!(notes_search["totalMatches"], 0, "Notes must never be indexed by archive FTS5");

    // Corrupt `.search.sqlite`; next search/index must automatically rebuild and still match.
    std::fs::write(&db_path, b"corrupted-not-sqlite").unwrap();
    let rebuilt = host.search_transcript_scoped("ferry", None, None, None, None, Some(&archived_id), false, None, None).unwrap();
    assert_eq!(rebuilt["totalMatches"], 2);
    assert_eq!(std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777, 0o600);

    let indexed = host.index_transcript_scoped(None, None, None, None, true, None, None).unwrap();
    let buckets = indexed["buckets"].as_array().unwrap();
    assert!(buckets.iter().any(|b| b["session"] == archived_id));
    assert!(buckets.iter().any(|b| b["session"] == "current"));

    // Deleting all archived sessions purges `.search.sqlite`.
    host.delete_archived_session(None).unwrap();
    assert!(!db_path.exists(), "purging archives must remove .search.sqlite");
}

#[test]
fn lanes_audit_captures_privacy_route_overrides_and_wipes_on_delete_conversation() {
    use std::os::unix::fs::PermissionsExt;

    let home = Scratch::new();
    let fake = Fake::new(replies(&["Cloud reply.", "Aside reply."]));
    fake.set_local_available(true);
    let host = home.host(&fake);
    host.choose_decision(Some("llama.cpp/ghost-decision-0.8b".into()));

    // Turn 1: privacy-routed to "cloud".
    fake.set_decision_reply(Ok(crate::decision::DecisionResponse {
        model: "ghost-decision-0.8b".into(),
        cloud: false,
        results: vec![json!({
            "ok": true,
            "answers": {
                "route": { "choice": "cloud", "probabilities": { "cloud": 0.84, "local": 0.16 }, "confidence": 0.84 }
            }
        })],
        usage: crate::turn::Usage::default(),
    }));
    turn(&host, "Refactor my budget script with tax numbers");

    let audit_path = home.ghost().lanes_audit_file();
    assert!(audit_path.exists(), "lanes_audit.jsonl must be persisted in ghost home");
    assert_eq!(std::fs::metadata(&audit_path).unwrap().permissions().mode() & 0o777, 0o600);
    let after_t1 = host.lane_decision_audit();
    assert_eq!(after_t1.len(), 1);
    assert_eq!(after_t1[0].chosen_route, "cloud");
    assert!(after_t1[0].outcome.is_none());

    // Immediately switch model to local -> Turn 1 is auto-tagged `override_route`.
    host.choose_model(Some("local".into()));
    let after_switch = host.lane_decision_audit();
    assert_eq!(after_switch[0].outcome.as_deref(), Some("override_route"));
    assert_eq!(after_switch[0].override_target.as_deref(), Some("local"));

    // Restore automatic default mode for explicit aside (`? `) -> opens `l2` and records privacy route.
    host.choose_model(None);
    fake.set_decision_reply(Ok(crate::decision::DecisionResponse {
        model: "ghost-decision-0.8b".into(),
        cloud: false,
        results: vec![json!({
            "ok": true,
            "answers": {
                "route": { "choice": "local", "probabilities": { "local": 0.90, "cloud": 0.10 }, "confidence": 0.90 }
            }
        })],
        usage: crate::turn::Usage::default(),
    }));
    turn(&host, "? Check my flight receipt");
    let after_t2 = host.lane_decision_audit();
    assert_eq!(after_t2.len(), 2);
    assert_eq!(after_t2[0].lane_id, "l2");
    assert_eq!(after_t2[0].chosen_route, "local");

    let overrides_path = home.ghost().decision_overrides_file();
    let calibration_path = home.ghost().decision_calibration_file();
    assert!(overrides_path.exists(), "decision_overrides.jsonl must persist route overrides");
    assert!(calibration_path.exists(), "decision_calibration.json must be fitted immediately on override");
    assert_eq!(std::fs::metadata(&overrides_path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&calibration_path).unwrap().permissions().mode() & 0o777, 0o600);

    // `ghost new --yes` (`delete_conversation`) preserves personal judgment files across conversation resets!
    host.delete_conversation().unwrap();
    assert!(audit_path.exists(), "lanes_audit.jsonl must survive ghost new --yes");
    assert!(overrides_path.exists(), "decision_overrides.jsonl must survive ghost new --yes");
    assert!(calibration_path.exists(), "decision_calibration.json must survive ghost new --yes");
    assert_eq!(host.lane_decision_audit().len(), 2);
}

#[test]
fn answer_question_logs_compact_metadata_to_decisions_jsonl_rotates_and_wipes_on_reset() {
    use std::os::unix::fs::PermissionsExt;

    let home = Scratch::new();
    let q_pick = crate::turn::OwnerQuestion::single(
        "q-log-1",
        "Archive 4 newsletters from Acme?",
        vec![
            crate::turn::QuestionOption { value: "1".into(), label: "Archive all 4".into(), description: Some("Long description".into()) },
            crate::turn::QuestionOption { value: "2".into(), label: "Keep".into(), description: None },
        ],
        "2026-12-18T08:00:00.000Z",
    );
    let q_other = crate::turn::OwnerQuestion::single(
        "q-log-2",
        "Send reply to Sara?",
        vec![
            crate::turn::QuestionOption { value: "1".into(), label: "Send".into(), description: None },
            crate::turn::QuestionOption { value: "2".into(), label: "Skip".into(), description: None },
        ],
        "2026-12-18T08:01:00.000Z",
    );
    let q_cancel = crate::turn::OwnerQuestion::single(
        "q-log-3",
        "Delete old branch?",
        vec![crate::turn::QuestionOption { value: "1".into(), label: "Delete".into(), description: None }],
        "2026-12-18T08:02:00.000Z",
    );

    let secret_body = "RAW-MAIL-BODY-NEVER-LOG-THIS-987654";
    let fake = Fake::new(vec![
        FakeTurn { elicit: Some(q_pick), ..says(&format!("Mail body: {secret_body}")) },
        FakeTurn { elicit: Some(q_other), ..says("Kept draft.") },
        FakeTurn { elicit: Some(q_cancel), ..says("Cancelled.") },
    ]);
    let host = home.host(&fake);

    // Pre-seed 500 older lines so rotation caps cleanly at 500 when we append 3 new records.
    let decisions_path = home.ghost().decisions_file();
    let seed: String = (0..500)
        .map(|i| format!("{{\"at\":\"2026-12-01T00:00:00Z\",\"lane\":\"main\",\"question\":\"Old {i}\",\"options\":[],\"picked\":[],\"other\":null,\"cancelled\":false}}\n"))
        .collect();
    std::fs::write(&decisions_path, seed).unwrap();

    let run_and_answer = |host: &ConversationHost, prompt: &str, qid: &str, body: Value| {
        let admission = host.admit_turn(prompt).unwrap();
        let h_thread = host.clone();
        let expected_id = qid.to_string();
        let t = std::thread::spawn(move || {
            for _ in 0..200 {
                if h_thread.conversation().unwrap()["question"]["id"] == expected_id {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            // Invalid answer must NOT log anything.
            assert!(h_thread.answer_question(json!({ "id": expected_id, "text": "   " }).as_object().unwrap()).is_err());
            h_thread.answer_question(body.as_object().unwrap()).unwrap();
        });
        admission.run(Arc::new(|_| {}));
        t.join().unwrap();
    };

    run_and_answer(&host, "Check newsletters", "q-log-1", json!({ "id": "q-log-1", "text": "1" }));
    run_and_answer(&host, "Reply to Sara", "q-log-2", json!({ "id": "q-log-2", "text": "Ask her to send the PDF first" }));
    run_and_answer(&host, "Clean branches", "q-log-3", json!({ "id": "q-log-3", "cancel": true }));

    assert_eq!(std::fs::metadata(&decisions_path).unwrap().permissions().mode() & 0o777, 0o600);
    let raw = std::fs::read_to_string(&decisions_path).unwrap();
    assert!(!raw.contains(secret_body), "decisions.jsonl must never log raw mail/chat draft bodies!");
    let lines: Vec<Value> = raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 500, "decisions.jsonl must rotate cleanly at 500 entries");
    // Oldest 3 seed rows (Old 0, Old 1, Old 2) were evicted.
    assert_eq!(lines[0]["question"], "Old 3");

    let r1 = &lines[497];
    assert_eq!(r1["lane"], "main");
    assert_eq!(r1["question"], "Archive 4 newsletters from Acme?");
    assert_eq!(r1["options"], json!(["Archive all 4", "Keep"]));
    assert_eq!(r1["picked"], json!(["Archive all 4"]));
    assert_eq!(r1["other"], Value::Null);
    assert_eq!(r1["cancelled"], false);
    assert!(r1["at"].as_str().is_some_and(|s| !s.is_empty()));

    let r2 = &lines[498];
    assert_eq!(r2["question"], "Send reply to Sara?");
    assert_eq!(r2["picked"], json!([]));
    assert_eq!(r2["other"], "Ask her to send the PDF first");
    assert_eq!(r2["cancelled"], false);

    let r3 = &lines[499];
    assert_eq!(r3["question"], "Delete old branch?");
    assert_eq!(r3["picked"], json!([]));
    assert_eq!(r3["other"], Value::Null);
    assert_eq!(r3["cancelled"], true);

    // `ghost new --yes` (`delete_conversation`) preserves `decisions.jsonl` across conversation resets.
    host.delete_conversation().unwrap();
    assert!(decisions_path.exists(), "decisions.jsonl must survive ghost new --yes");
}

#[test]
fn coalescing_event_subscription_collapses_bursts_for_slow_viewers_without_dropping() {
    let home = Scratch::new();
    let host = home.host(&Fake::new(replies(&["hello"])));
    turn(&host, "seed");

    let sub = host.subscribe_coalesced();
    // Burst 300 rapid invalidations (well past the old 256-slot drop-on-full limit) while the viewer is paused.
    for _ in 0..300 {
        host.announce();
    }
    // The slow viewer receives ONE coalesced event carrying the latest rev and messageCount, and stays subscribed.
    let latest = sub.recv_timeout(Duration::from_secs(1)).unwrap().expect("coalesced invalidation");
    assert_eq!(latest["type"], "conversation-updated");
    let rev_after_burst = latest["rev"].as_u64().unwrap();
    assert!(rev_after_burst >= 300, "{latest}");
    assert_eq!(latest["messageCount"], 2);
    // Nothing stale left queued behind it.
    assert_eq!(sub.recv_timeout(Duration::from_millis(20)), Ok(None));

    // Subscription stays alive and receives subsequent events cleanly, then ends on shut_down().
    host.announce();
    let next = sub.recv_timeout(Duration::from_secs(1)).unwrap().expect("next invalidation");
    assert_eq!(next["rev"].as_u64().unwrap(), rev_after_burst + 1);

    host.shut_down();
    assert_eq!(sub.recv_timeout(Duration::from_secs(1)), Err(()));
}

#[test]
fn request_id_dedup_ring_enforces_64_entry_cap_and_5_minute_ttl() {
    let home = Scratch::new();
    let gate = Gate::default();
    let fake = Fake::new(vec![FakeTurn { gate: Some(gate.clone()), ..says("held") }]);
    let host = home.host(&fake);

    let (_events, running) = start(&host, "work");
    fake.wait_for_calls(1);

    // Fill 65 distinct requestIds -> entry 0 is evicted from the 64-entry ring while entry 64 stays cached.
    for i in 0..65 {
        let id = format!("req-{i}");
        let res = host.queue_message_on_with_request_id(&format!("msg {i}"), None, Some(&id)).unwrap();
        assert_eq!(res["followUp"].as_array().unwrap().len(), i + 1);
    }
    // Replaying req-64 hits the cache and does NOT add a 66th message.
    let cached = host.queue_message_on_with_request_id("msg 64", None, Some("req-64")).unwrap();
    assert_eq!(cached["followUp"].as_array().unwrap().len(), 65);
    assert_eq!(host.queued_messages()["followUp"].as_array().unwrap().len(), 65);

    // Replaying evicted req-0 misses the cache and queues again (66 items).
    let evicted = host.queue_message_on_with_request_id("msg 0 again", None, Some("req-0")).unwrap();
    assert_eq!(evicted["followUp"].as_array().unwrap().len(), 66);

    // Aging past the 5-minute TTL expires req-64 so replaying it queues a 67th item.
    host.age_request_dedup(Duration::from_secs(5 * 60 + 1));
    let expired = host.queue_message_on_with_request_id("msg 64 after ttl", None, Some("req-64")).unwrap();
    assert_eq!(expired["followUp"].as_array().unwrap().len(), 67);

    // Stop drains all 67 queued follow-ups cleanly.
    let withdrawn = host.stop_turn().unwrap();
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(withdrawn[0].lane, "main");
    assert_eq!(withdrawn[0].texts.len(), 67);
    gate.release();
    running.join().unwrap();
}

#[test]
fn shutdown_logs_active_lanes_distinguishes_abort_reasons_drains_log_flush_and_pushes_on_question() {
    let home = Scratch::new();
    let (logger, records) = Logger::recording();
    let pushed: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let pushed_sink = pushed.clone();
    let push_path = home.root.join("push.json");
    let push = crate::push::Push::with_sender(
        push_path,
        Logger::silent(),
        Box::new(move |sub, payload| {
            pushed_sink.lock().unwrap().push((sub.endpoint.clone(), payload.clone()));
            crate::push::Sent::Delivered
        }),
    );
    push.subscribe(
        crate::push::Subscription::parse(&json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/phone",
            "p256dh": "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "auth": "BTBZMqHH6r4Tts7J_aSIgg",
            "vapidKey": "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw",
        }))
        .unwrap(),
    )
    .unwrap();

    let gate = Gate::default();
    let question = OwnerQuestion::single(
        "q-shutdown",
        "Approve deploying release 1.2?",
        vec![
            QuestionOption { value: "1".into(), label: "Approve".into(), description: None },
            QuestionOption { value: "2".into(), label: "Cancel".into(), description: None },
        ],
        "2026-12-23T08:00:00.000Z",
    );
    let fake = Fake::new(vec![FakeTurn { gate: Some(gate.clone()), ..says("main work") }, FakeTurn { elicit: Some(question), ..says("deployed") }]);
    let mut opts = home.options(Some(fake.clone()));
    opts.logger = logger;
    opts.push = push;
    opts.app_url = Some(Box::new(|| Some("https://summonghost.com/#/testbox.ts.net".into())));
    let host = ConversationHost::new(opts);

    let (ev_main, t_main) = start(&host, "long task");
    fake.wait_for_calls(1);

    let l2_admission = match host.admit_turn_with_options("deploy it", TurnOptions { aside: true, ..TurnOptions::default() }, &Abort::new()).unwrap()
    {
        AdmitOutcome::Turn(a) => a,
        _ => panic!("expected turn admission"),
    };
    let ev_l2 = Seen::new();
    let emit_l2 = emitter(&ev_l2);
    let t_l2 = std::thread::spawn(move || l2_admission.run(emit_l2));
    fake.wait_for_calls(2);

    // Wait until `l2` advertises the open question AND fires the non-blocking Web Push alert.
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.conversation().unwrap()["question"]["id"] != "q-shutdown" || pushed.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "timed out waiting for ask_question push alert");
        std::thread::sleep(Duration::from_millis(10));
    }
    {
        let sent = pushed.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "https://fcm.googleapis.com/fcm/send/phone");
        assert_eq!(sent[0].1["title"], "Ghost on testbox");
        assert_eq!(sent[0].1["body"], "Needs your answer: Approve deploying release 1.2?");
        assert_eq!(sent[0].1["url"], "https://summonghost.com/#/testbox.ts.net");
    }

    // `shut_down()` logs active lanes, aborts both, and drains `state.active` before returning!
    host.shut_down();
    assert_eq!(host.conversation().unwrap()["runningCount"], 0, "shut_down() must drain state.active before returning");

    // Verify logged shutdown record carries both lanes with exact `waitingForQuestion` flags.
    let shutdown_log =
        records.lock().unwrap().iter().find(|r| r.message == "aborting active turns on shutdown").cloned().expect("shutdown abort log record");
    assert_eq!(
        shutdown_log.fields["lanes"],
        json!([
            { "lane": "main", "waitingForQuestion": false },
            { "lane": "l2", "waitingForQuestion": true },
        ])
    );

    t_main.join().unwrap();
    t_l2.join().unwrap();

    // Terminal stream events and `.conversation.jsonl` entries carry distinct shutdown abort reasons.
    assert_eq!(ev_main.all().last().unwrap(), &json!({ "type": "error", "reason": "aborted", "errorMessage": "Turn aborted (ghostd stopped)." }));
    assert_eq!(
        ev_l2.all().last().unwrap(),
        &json!({ "type": "error", "reason": "aborted", "errorMessage": "Turn aborted while waiting for your answer (ghostd stopped)." })
    );
    let logged = messages(&host);
    let main_err = logged.iter().find(|m| m["role"] == "assistant" && m.get("lane").is_none()).and_then(|m| m["errorMessage"].as_str());
    let l2_err = logged.iter().find(|m| m["role"] == "assistant" && m["lane"] == "l2").and_then(|m| m["errorMessage"].as_str());
    assert_eq!(main_err, Some("Turn aborted (ghostd stopped)."));
    assert_eq!(l2_err, Some("Turn aborted while waiting for your answer (ghostd stopped)."));

    // Cross-module contract: `conversation_log::is_aborted_error` recognizes both shutdown abort
    // messages so neither lane is marked `failed: true` on disk or in `GET /api/conversation`.
    let entries = crate::conversation_log::read_log(&home.ghost().conversation_dir()).unwrap().expect("conversation log");
    let mut log_state = crate::conversation_log::LogState::default();
    for entry in &entries {
        log_state.observe(entry);
    }
    assert!(!log_state.lanes["main"].failed, "shutdown abort on main must not mark lane failed");
    assert!(!log_state.lanes["l2"].failed, "shutdown abort while waiting for question must not mark lane failed");
    let reopened = ConversationHost::new(home.options(Some(Fake::new(Vec::new()))));
    let conv = reopened.conversation().unwrap();
    let open_lanes = conv["openLanes"].as_array().expect("openLanes");
    for lane_id in ["main", "l2"] {
        let lane = open_lanes.iter().find(|l| l["lane"] == lane_id).unwrap_or_else(|| panic!("missing {lane_id} in {open_lanes:?}"));
        assert_eq!(lane["failed"], json!(false), "shutdown abort on {lane_id} must leave failed == false: {lane}");
    }
    reopened.shut_down();
}

#[test]
fn parallel_turns_see_live_sibling_context_and_lane_transcript_exposes_active_work() {
    let home = Scratch::new();
    let gate_main = Gate::default();
    let fake = Fake::new(vec![
        FakeTurn {
            events: vec![
                PassEvent::ToolStart {
                    id: "t1".into(),
                    name: "bash".into(),
                    args: json!({ "command": "wacli send +628174194763 '3:30pm?'", "description": "Send WhatsApp" }),
                },
                PassEvent::ToolEnd { id: "t1".into(), is_error: false, output: "Sent 3EB0FAB1ED33FD6585A43F".into() },
                PassEvent::Text { block: "0".into(), delta: "Sent to Made (Mover) Purnawan (+628174194763) and started a 2h watcher.".into() },
                PassEvent::ToolStart {
                    id: "t2".into(),
                    name: "bash".into(),
                    args: json!({ "command": "timeout 2h wacli watch --exit-on-first", "description": "Watch reply" }),
                },
            ],
            after_events_gate: Some(gate_main.clone()),
            ..FakeTurn::default()
        },
        says("Checked lane main: Made (+628174194763) was messaged for 3:30pm."),
    ]);
    let host = home.host(&fake);

    // Start `main` and wait until its live streamed text and in-flight watcher tool are visible.
    let (_ev_main, t_main) = start(&host, "ask him if he is available to do another round of moving boxes today at 3:30pm?");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let conv = host.conversation().unwrap();
        if conv["activeLanes"][0]["said"].as_str().is_some_and(|s| s.contains("+628174194763")) {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for main live said");
        std::thread::sleep(Duration::from_millis(10));
    }

    // While `main` is still running, `read_transcript_for_lane` includes live `"active"` parts & streamed text.
    let live_tx = host.read_transcript_for_lane(None, "main", Some(10), None, true).unwrap();
    assert_eq!(live_tx["lane"], "main");
    assert_eq!(live_tx["messages"].as_array().unwrap().len(), 1);
    assert!(live_tx["active"]["said"].as_str().unwrap().contains("Made (Mover) Purnawan (+628174194763)"));
    assert_eq!(live_tx["active"]["doing"], "Watch reply");
    assert!(live_tx["active"]["parts"].as_array().unwrap().iter().any(|p| p["id"] == "t2" && p["running"] == true));

    // A parallel aside (`? `) lands on `l2` with `GHOST_LANE=l2` and immediate `<parallel-threads>` awareness of `main`!
    let l2_events = turn(&host, "? did we message the mover yet and from which number?");
    assert_eq!(text(&l2_events), "Checked lane main: Made (+628174194763) was messaged for 3:30pm.");

    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].lane, "l2");
    assert_eq!(calls[1].env.get("GHOST_LANE").map(String::as_str), Some("l2"));
    assert!(calls[1].prompt.contains("<parallel-threads>"), "{}", calls[1].prompt);
    assert!(calls[1].prompt.contains("lane `l2`"), "{}", calls[1].prompt);
    assert!(calls[1].prompt.contains("- [main] (working: Watch reply)"), "{}", calls[1].prompt);
    assert!(calls[1].prompt.contains("Made (Mover) Purnawan (+628174194763)"), "{}", calls[1].prompt);
    assert!(calls[1].prompt.contains("ghost show --lane <id>"), "{}", calls[1].prompt);
    assert!(calls[1].prompt.contains("ghost say --lane <id> --steer --no-wait"), "{}", calls[1].prompt);

    // `close_lane_with_stop` stops and drains a still-running lane (`main`) and marks it closed in one call!
    assert_eq!(host.close_lane("main", false).unwrap_err().code, "lane_running");
    assert!(host.close_lane_with_stop("main", false, true).unwrap());
    t_main.join().unwrap();
    let after_close = host.conversation_with_closed(true).unwrap();
    assert_eq!(after_close["runningCount"], 0);
    assert!(after_close["closedLanes"].as_array().unwrap().iter().any(|c| c["lane"] == "main"));
}

#[test]
fn cross_lane_context_passing_enforces_local_to_cloud_privacy_boundary() {
    let home = Scratch::new();
    let gate_cloud = Gate::default();
    let fake = Fake::new(vec![
        says("Private passport details saved."),
        FakeTurn { gate: Some(gate_cloud.clone()), ..says("Cloud coding turn.") },
        says("Local follow-up."),
    ]);
    fake.set_local_available(true);
    let host = home.host(&fake);
    host.choose_decision(Some("llama.cpp/ghost-decision-0.8b".into()));

    // 1. Seed `main` as a private `Local` lane.
    fake.set_decision_reply(Ok(crate::decision::DecisionResponse {
        model: "llama.cpp/ghost-decision-0.8b".into(),
        cloud: false,
        results: vec![json!({ "ok": true, "answers": { "route": { "choice": "local", "confidence": 0.99 } } })],
        usage: crate::turn::Usage::default(),
    }));
    let _ = turn(&host, "Check my passport notes");

    // 2. Start `l2` as a running `Cloud` lane via explicit aside (`? `).
    fake.set_decision_reply(Ok(crate::decision::DecisionResponse {
        model: "llama.cpp/ghost-decision-0.8b".into(),
        cloud: false,
        results: vec![json!({
            "ok": true,
            "answers": {
                "route": { "choice": "cloud", "confidence": 0.99 },
            }
        })],
        usage: crate::turn::Usage::default(),
    }));
    let adm_l2 = host.admit_turn("? Write Rust parser").unwrap();
    let t_l2 = std::thread::spawn(move || adm_l2.run(Arc::new(|_| {})));
    fake.wait_for_calls(2);

    // 3. Queueing from `Local` lane `main` into running `Cloud` lane `l2` is refused with `privacy_boundary`!
    let q_err = host.queue_message_from_lane("[From thread main] secret", Some("l2"), None, Some("main")).unwrap_err();
    assert_eq!(q_err.code, "privacy_boundary");

    // 4. Starting a turn from `Local` lane `main` onto settled `Cloud` lane `l2` is also refused with `privacy_boundary`,
    //    whereas `Cloud` lane `l2` passing non-private context into `Local` lane `main` is allowed and stays `Local`.
    gate_cloud.release();
    t_l2.join().unwrap();
    let admit_err = match host.admit_turn_with_options(
        "[From thread main] secret",
        TurnOptions { lane: Some("l2".into()), from_lane: Some("main".into()), ..TurnOptions::default() },
        &Abort::new(),
    ) {
        Err(e) => e,
        Ok(_) => panic!("expected privacy_boundary error"),
    };
    assert_eq!(admit_err.code, "privacy_boundary");

    let cloud_to_local = match host
        .admit_turn_with_options(
            "[From thread l2] parser benchmark done",
            TurnOptions { lane: Some("main".into()), from_lane: Some("l2".into()), ..TurnOptions::default() },
            &Abort::new(),
        )
        .unwrap()
    {
        AdmitOutcome::Turn(a) => a,
        _ => panic!("expected admitted turn"),
    };
    let ev = Seen::new();
    cloud_to_local.run(emitter(&ev));
    assert_eq!(fake.calls()[2].route, crate::turn::RoutePreference::Local);
}

#[test]
fn ask_ghost_prefill_notifies_for_youd_handled_and_overnight_consolidation_appends_quiet_notice() {
    use crate::http::Server;
    use crate::token::ensure_api_token;
    use sha2::{Digest, Sha256};
    use std::net::{Ipv4Addr, SocketAddr};

    let home = Scratch::new();
    let token_path = home.root.join("state/for-you/api-token");
    let (fy_token, _) = ensure_api_token(&token_path).unwrap();
    let expected_fy_auth = format!("Bearer {fy_token}");
    let seen_fy: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let seen_fy_srv = seen_fy.clone();
    let fy_srv = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
        assert_eq!(req.header("authorization"), Some(expected_fy_auth.as_str()));
        let body: Value = serde_json::from_slice(&req.read_optional_body(64 * 1024).unwrap()).unwrap_or(Value::Null);
        seen_fy_srv.lock().unwrap().push((format!("{} {}", req.method, req.path), body));
        res.json(200, &json!({ "ok": true }));
    })
    .unwrap();

    // Mock `SUMMONGHOST_ORIGIN` server for idle overnight consolidation.
    let lora_bytes = b"GGUF\x03\x00\x00\x00overnight-lora".to_vec();
    let digest = Sha256::digest(&lora_bytes);
    let mut lora_sha = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut lora_sha, "{b:02x}");
    }
    let sha_srv = lora_sha.clone();
    let bytes_srv = lora_bytes.clone();
    let remote_overnight = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let remote_overnight_srv = remote_overnight.clone();
    let sg_srv = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
        let _ = req.read_optional_body(1024 * 1024);
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/training/runs") => res.json(
                201,
                &json!({
                    "run": {
                        "id": "run_overnight_1",
                        "status": "succeeded",
                        "promotionPassed": true,
                        "artifactSha256": sha_srv,
                        "baseRevision": crate::setup::GHOST_DECISION_08B.rev
                    }
                }),
            ),
            ("GET", "/api/training/runs/run_overnight_1/download") => {
                res.bytes(200, &[("content-type", "application/octet-stream")], &bytes_srv);
            }
            ("GET", "/api/account/memory") => {
                let on = remote_overnight_srv.load(std::sync::atomic::Ordering::Relaxed);
                res.json(200, &json!({ "ok": true, "updateOvernight": on }))
            }
            ("PUT", "/api/account/memory") => res.json(200, &json!({ "ok": true })),
            _ => res.empty(404),
        }
    })
    .unwrap();

    let fake = Fake::new(replies(&["Drafted reply for item mail-42."]));
    let mut opts = home.options(Some(fake.clone()));
    opts.env.insert("XDG_STATE_HOME".into(), home.root.join("state").display().to_string());
    opts.env.insert("XDG_CONFIG_HOME".into(), home.root.join("config").display().to_string());
    opts.env.insert("GHOST_HOME".into(), home.ghost().dir().display().to_string());
    opts.env.insert("FOR_YOU_PORT".into(), fy_srv.address.port().to_string());
    opts.env.insert("SUMMONGHOST_ORIGIN".into(), format!("http://{}", sg_srv.address));
    opts.env.insert("SUMMONGHOST_API_KEY".into(), "sg_live_overnight_key".into());
    opts.env.insert("GHOST_LEARN_SKIP_RELOAD".into(), "1".into());
    opts.env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());
    let test_env = opts.env.clone();
    let host = ConversationHost::new(opts);

    // 1. Submitting an "Ask Ghost" prompt notifies `for-youd` (`/api/for-you/act` `action: "handle"`).
    turn(&host, "Regarding For you item mail-42: Draft a short reply");
    for _ in 0..40 {
        if !seen_fy.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let calls = seen_fy.lock().unwrap();
        assert!(
            calls.iter().any(|(route, body)| route == "POST /api/for-you/act" && body["id"] == "mail-42" && body["action"] == "handle"),
            "expected POST /api/for-you/act handle call, got {calls:?}"
        );
    }

    // 2. Seed 25 overrides and run idle overnight check -> appends quiet collapsible `Notice` in timeline!
    for i in 0..25 {
        crate::lanes::append_or_update_override(
            &home.ghost().decision_overrides_file(),
            &crate::lanes::LaneAuditEntry {
                id: format!("ov{i:03}"),
                at: 1_765_000_000_000 + i * 1_000,
                lane_id: "main".into(),
                prompt: format!("Check private notes #{i}"),
                candidates: Vec::new(),
                force_new: false,
                can_route_runtime: true,
                need_lane: false,
                need_route: true,
                model: Some("ghost-decision-0.8b".into()),
                lane_probs: None,
                route_probs: Some(std::collections::BTreeMap::from([("cloud".into(), 0.81), ("local".into(), 0.19)])),
                chosen_lane: "main".into(),
                chosen_route: "cloud".into(),
                outcome: Some("override_route".into()),
                override_reason: Some("model_switch:local".into()),
                override_target: Some("local".into()),
                outcome_at: Some(1_765_000_005_000 + i * 1_000),
                consolidated_run_id: None,
            },
        );
    }

    // When `summonghost.com` `GET /api/account/memory` reports `updateOvernight: false`, overnight consolidation
    // must skip AND sync local `learn-state.json` to `false`.
    assert!(host.check_idle_overnight_consolidation(1_765_400_000_000, true).is_none());
    assert!(!crate::learn_decision::learn_status(&test_env, &home.root).update_overnight);

    // Re-enable overnight updates on both `summonghost.com` and locally, then verify overnight consolidation runs.
    remote_overnight.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::learn_decision::set_update_overnight(&test_env, &home.root, true).unwrap();

    let report = host.check_idle_overnight_consolidation(1_765_500_000_000, true).expect("overnight consolidation should run");
    assert_eq!(report.run_id, "run_overnight_1");
    let transcript = host.read_transcript(None, None).unwrap();
    let msgs = transcript["messages"].as_array().unwrap();
    let last_msg = msgs.last().unwrap();
    assert_eq!(last_msg["role"], "assistant");
    assert_eq!(last_msg["content"][0]["type"], "notice");
    assert!(last_msg["content"][0]["text"].as_str().unwrap().starts_with("Updated For you · "));

    fy_srv.close();
    sg_srv.close();
}
