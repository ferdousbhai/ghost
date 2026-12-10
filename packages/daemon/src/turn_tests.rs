use super::*;
use crate::http::Server;
use crate::omarchy_engine::Engine;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ghost-local-turn-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) enum Reply {
    Text(&'static str),
    Call(&'static str, Value),
    Status(u16),
    /// Event frames exactly as written, for a stream in more than one piece.
    Frames(Vec<Value>),
}

pub(crate) fn call(command: &str) -> Reply {
    Reply::Call("bash", json!({ "command": command, "description": "Looking" }))
}

/// An OpenAI-style chat server that streams the scripted replies in order and
/// keeps each request, standing where a model's server would: Omarchy's engine,
/// as `engine` has it, says this is the model set up and running.
pub(crate) struct FakeServer {
    server: Server,
    requests: Arc<Mutex<Vec<Value>>>,
    pub(crate) authorizations: Arc<Mutex<Vec<Option<String>>>>,
    engine_home: crate::omarchy_engine::tests::Scratch,
}

impl FakeServer {
    pub(crate) fn start(script: Vec<Reply>) -> Self {
        let script = Mutex::new(VecDeque::from(script));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let authorizations = Arc::new(Mutex::new(Vec::new()));
        let (kept, presented) = (requests.clone(), authorizations.clone());
        let server = Server::start("127.0.0.1:0".parse().unwrap(), move |mut request, responder| {
            if (request.method.as_str(), request.path.as_str()) != ("POST", "/v1/chat/completions") {
                return responder.empty(if request.path == "/health" { 200 } else { 404 });
            }
            let body = request.read_body(64 * 1024 * 1024).unwrap_or_default();
            let count = {
                let mut kept = kept.lock().unwrap();
                kept.push(serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null));
                kept.len()
            };
            presented.lock().unwrap().push(request.header("authorization").map(str::to_string));
            let frames = match script.lock().unwrap().pop_front().unwrap_or(Reply::Text("(no more replies)")) {
                Reply::Status(status) => return responder.bytes(status, &[], b"model failed"),
                // Each ends as a real server ends it: pi-ai takes a stream without a finish reason for a broken one.
                Reply::Text(text) => {
                    vec![json!({ "choices": [{ "delta": { "content": text } }] }), json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] })]
                }
                Reply::Call(name, args) => vec![
                    json!({ "choices": [{ "delta": { "tool_calls": [{
                        "index": 0, "id": format!("call-{count}"), "function": { "name": name, "arguments": args.to_string() },
                    }] } }] }),
                    json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] }),
                ],
                Reply::Frames(frames) => frames,
            };
            let Ok(mut stream) = responder.event_stream() else { return };
            for frame in frames {
                let _ = stream.write(&format!("data: {frame}\n\n"));
            }
            let _ = stream.write("data: [DONE]\n\n");
        })
        .unwrap();
        // Nothing is started: the engine's record says the model is this server, already answering.
        let model =
            json!({ "kind": "text", "name": "Gemma Test", "ctx": 16384, "endpoint": format!("http://{}/v1", server.address), "unit": "active" });
        let engine_home = crate::omarchy_engine::tests::Scratch::new(Some(json!({ "models": { "gemma-test": model }, "last": "gemma-test" })));
        Self { server, requests, authorizations, engine_home }
    }

    /// Omarchy's engine with this server as its one model, its key `engine-key`.
    pub(crate) fn engine(&self) -> Engine {
        self.engine_home.engine(0)
    }

    pub(crate) fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.server.close();
    }
}

/// A question and the answers offered with it.
pub(crate) type Asked = (String, Vec<String>);

/// An owner's home with one note, and a conversation's directory in it.
pub(crate) struct Home {
    pub(crate) scratch: Scratch,
    pub(crate) cwd: PathBuf,
    /// What the `question` tool put to the owner: each question and its answers.
    pub(crate) asked: std::sync::Arc<Mutex<Vec<Asked>>>,
}

impl Home {
    pub(crate) fn new() -> Self {
        let scratch = Scratch::new();
        let notes = scratch.0.join("Documents").join("Notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("trip.md"), "The boat leaves at nine from the north pier.").unwrap();
        let cwd = scratch.0.join("ghost").join("conversation");
        std::fs::create_dir_all(&cwd).unwrap();
        Self { scratch, cwd, asked: Default::default() }
    }

    pub(crate) fn input(&self, prompt: &str) -> PassInput {
        PassInput {
            prompt: prompt.to_string(),
            history: Vec::new(),
            persona: "# Casper\n\nYou are casper, a letterpress printer.\n\n## Ghost\n\nYou are a ghost.\n\n".to_string(),
            cwd: self.cwd.clone(),
            env: Env::from([("HOME".to_string(), self.scratch.0.display().to_string()), ("PATH".to_string(), "/usr/bin:/bin".to_string())]),
            abort: Abort::new(),
            ask: {
                let asked = self.asked.clone();
                std::sync::Arc::new(move |question, options| {
                    if question.contains("refuse me") {
                        return Err("A question needs text.".to_string());
                    }
                    asked.lock().unwrap().push((question.to_string(), options.iter().map(|option| option.label.clone()).collect()));
                    Ok(())
                })
            },
            tools: PassTools::Turn,
        }
    }
}

// ── The conversation so far, as the messages it was ─────────────────────

pub(crate) fn said_by_owner(text: &str) -> LogEntry {
    LogEntry::User { at: "2026-11-25T08:21:20.123Z".into(), text: text.into(), origin: None }
}

pub(crate) fn pass(content: Vec<AssistantPart>) -> LogEntry {
    LogEntry::Assistant { at: "2026-11-25T08:21:30.123Z".into(), content, error: None }
}

fn ran(id: &str, command: &str, output: Option<&str>) -> AssistantPart {
    AssistantPart::ToolCall {
        id: id.into(),
        name: "bash".into(),
        arguments: json!({ "command": command }),
        failed: false,
        output: output.map(str::to_string),
    }
}

#[test]
fn replays_each_side_and_each_call_with_its_output_in_the_shapes_they_were_sent_in() {
    let entries = [
        LogEntry::Conversation { created_at: "2026-11-25T08:21:00.000Z".into() },
        said_by_owner("When does the boat leave?"),
        pass(vec![
            AssistantPart::Thinking { text: "Read the note.".into() },
            AssistantPart::text("Looking."),
            ran("call-1", "cat trip.md", Some("nine\n")),
            ran("call-2", "date", None),
            AssistantPart::text("At nine."),
        ]),
        LogEntry::Command { at: "now".into(), command: "ls".into(), output: "a.txt\n".into(), exit_code: Some(0), excluded: false },
        LogEntry::Command { at: "now".into(), command: "cat secret".into(), output: "hidden".into(), exit_code: Some(0), excluded: true },
        said_by_owner("And the pier?"),
        pass(vec![AssistantPart::text("North.")]),
        LogEntry::User { at: "now".into(), text: "tests are red".into(), origin: Some(Origin::Hook) },
    ];
    let data = |text: &str| format!("<output>\n{text}\n</output>");
    assert_eq!(
        conversation_messages(&entries),
        vec![
            json!({ "role": "user", "content": "When does the boat leave?" }),
            // The reasoning is not handed on; the text before the calls goes with them, as it was sent.
            json!({ "role": "assistant", "content": "Looking.", "tool_calls": [
                { "id": "call-1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"cat trip.md\"}" } },
                { "id": "call-2", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"date\"}" } },
            ] }),
            json!({ "role": "tool", "tool_call_id": "call-1", "content": data("nine\n") }),
            // A call that never ended still has its answer: the chat format needs one for each.
            json!({ "role": "tool", "tool_call_id": "call-2", "content": "(nothing was recorded)" }),
            json!({ "role": "assistant", "content": "At nine." }),
            // The owner's own command and their next words are one message; an excluded command is not handed on.
            json!({ "role": "user", "content": "I ran this myself:\n$ ls\na.txt\n\n\nAnd the pier?" }),
            json!({ "role": "assistant", "content": "North." }),
            json!({ "role": "user", "content": "Stop hook feedback:\ntests are red" }),
        ]
    );
    assert_eq!(conversation_messages(&[]), Vec::<Value>::new());
}

// A question's preview was shown above it as both were written; the call says both, so neither is replayed as words.
#[test]
fn replays_a_questions_preview_once_in_its_call() {
    let question = json!({ "preview": "Dear Dana,\n\nNoon works.", "question": "Send this?", "options": [{ "label": "Send it" }] });
    let entries = [
        said_by_owner("reply to Dana"),
        pass(vec![
            AssistantPart::text("Here is a draft."),
            AssistantPart::text("Dear Dana,\n\nNoon works.\n\nSend this?"),
            AssistantPart::ToolCall {
                id: "c1".into(),
                name: "question".into(),
                arguments: question.clone(),
                failed: false,
                output: Some("Asked.".into()),
            },
            AssistantPart::text("1. Send it"),
        ]),
    ];
    let messages = conversation_messages(&entries);
    assert_eq!(messages[1]["content"], "Here is a draft.");
    assert_eq!(messages[1]["tool_calls"][0]["function"]["arguments"], question.to_string());
    assert_eq!(messages.iter().filter(|message| message.to_string().contains("Noon works")).count(), 1);
}

#[test]
fn replays_a_question_once_and_what_ghostd_said_of_a_call_as_it_was_first_sent() {
    let called = |id: &str, name: &str, arguments: Value, failed: bool, output: &str| AssistantPart::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        failed,
        output: Some(output.into()),
    };
    let question = json!({ "question": "Which pier?", "options": [{ "label": "North" }, { "label": "South" }] });
    let entries = [
        said_by_owner("book the boat"),
        pass(vec![
            called("c1", "search", json!({ "query": "boat" }), true, "There is no tool named search; the tools are bash and question."),
            // Arguments that were no object are logged as none.
            called("c2", "bash", json!({}), true, "The arguments were not {\"command\": \"…\"}; nothing was run."),
            called("c3", "question", json!({ "question": "Which pier?" }), true, "Error: No options provided"),
            AssistantPart::text("Two piers."),
            called("c4", "question", question.clone(), false, "Asked."),
            // The question as the owner was shown it: the call above already says it.
            AssistantPart::text("Which pier?\n\n1. North\n2. South"),
        ]),
        said_by_owner("2"),
    ];
    let call = |id: &str, name: &str, arguments: &Value| json!({ "id": id, "type": "function", "function": { "name": name, "arguments": arguments.to_string() } });
    assert_eq!(
        conversation_messages(&entries),
        vec![
            json!({ "role": "user", "content": "book the boat" }),
            json!({ "role": "assistant", "content": "", "tool_calls": [
                call("c1", "search", &json!({ "query": "boat" })),
                call("c2", "bash", &json!({})),
                call("c3", "question", &json!({ "question": "Which pier?" })),
            ] }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "There is no tool named search; the tools are bash and question." }),
            json!({ "role": "tool", "tool_call_id": "c2", "content": "The arguments were not {\"command\": \"…\"}; nothing was run." }),
            json!({ "role": "tool", "tool_call_id": "c3", "content": "Error: No options provided" }),
            json!({ "role": "assistant", "content": "Two piers.", "tool_calls": [call("c4", "question", &question)] }),
            // The owner's next message is the question's answer: that call's result, in the words of pi's own tool.
            json!({ "role": "tool", "tool_call_id": "c4", "content": "User selected: 2. South" }),
        ]
    );
    let answered = |answer: LogEntry| conversation_messages(&[entries[..2].to_vec(), vec![answer]].concat());
    // By its label, as a button gives it; anything else is what the owner wrote.
    assert_eq!(answered(said_by_owner(" North "))[6]["content"], "User selected: 1. North");
    assert_eq!(answered(said_by_owner("Neither, cancel it"))[6]["content"], "User wrote: Neither, cancel it");
    assert_eq!(answered(said_by_owner("Neither, cancel it")).len(), 7);
    // A question as it was shown while it was written is in the call alone.
    let shown = [
        said_by_owner("book the boat"),
        pass(vec![
            AssistantPart::text("Two piers.\n\nWhich pier?"),
            called("c4", "question", question.clone(), false, "Asked."),
            AssistantPart::text("1. North\n2. South"),
        ]),
    ];
    assert_eq!(conversation_messages(&shown)[1]["content"], "Two piers.");
    assert_eq!(conversation_messages(&shown)[2]["content"], "Asked.");
    // A stop hook's words answer nothing: the question still waits.
    let hooked = answered(LogEntry::User { at: "now".into(), text: "tests are red".into(), origin: Some(Origin::Hook) });
    assert_eq!((&hooked[6]["content"], &hooked[7]["role"]), (&json!("Asked."), &json!("user")));
}

#[test]
fn an_earlier_output_is_replayed_whole_and_a_handoff_note_stands_for_all_before_it() {
    let long = format!("start{}end", "x".repeat(50_000));
    let replayed = conversation_messages(&[said_by_owner("go"), pass(vec![ran("c", "seq", Some(&long)), AssistantPart::text("done")])]);
    assert!(replayed[2]["content"].as_str().unwrap().contains(&long));

    // Written in the background from the first two entries; "meanwhile" was said before it landed.
    let entries = [
        said_by_owner("old question"),
        pass(vec![AssistantPart::text("old answer")]),
        said_by_owner("meanwhile"),
        pass(vec![AssistantPart::Handoff { text: "The boat is Heron.".into(), covers: 2, notes: None }]),
        pass(vec![AssistantPart::text("noted")]),
        said_by_owner("and the pier?"),
    ];
    // The note stands for what it was written from; what was said meanwhile follows it, and the note's own entry is not a message.
    assert_eq!(
        conversation_messages(&entries),
        vec![
            json!({ "role": "user", "content": "The conversation before this was handed off; `ghost show` prints all of it. Its note:\n\nThe boat is Heron.\n\nmeanwhile" }),
            json!({ "role": "assistant", "content": "noted" }),
            json!({ "role": "user", "content": "and the pier?" }),
        ]
    );
    // The newest note is the one that counts.
    let again = [
        &entries[..],
        &[pass(vec![AssistantPart::text("north")]), pass(vec![AssistantPart::Handoff { text: "Heron, north pier.".into(), covers: 7, notes: None }])],
    ]
    .concat();
    assert_eq!(conversation_messages(&again).len(), 1);
    assert!(conversation_messages(&again)[0]["content"].as_str().unwrap().ends_with("Heron, north pier."));
}

// A handoff note is handed on with the notes its handoff wrote, as the log recorded them.
#[test]
fn a_handoff_note_opens_the_conversation_with_the_notes_it_wrote_and_its_own_pass_is_not_handed_on() {
    let started = LogEntry::Conversation { created_at: "2026-11-27T08:00:00.000Z".into() };
    let entries = [started, said_by_owner("and the pier?"), pass(vec![AssistantPart::text("North.")])];
    assert_eq!(
        conversation_messages(&entries),
        vec![json!({ "role": "user", "content": "and the pier?" }), json!({ "role": "assistant", "content": "North." })]
    );

    // A handoff: its commands kept the documents, and what it said after the last of them is the note.
    let handed_off = [
        &entries[..],
        &[
            pass(vec![
                AssistantPart::text("Writing it down."),
                ran("c1", "cat boat.md", Some("Heron")),
                AssistantPart::Handoff {
                    text: "Nothing is open.".into(),
                    covers: 3,
                    notes: Some("Your notes are in \"/n\". This handoff wrote:\n- boat.md".into()),
                },
            ]),
            said_by_owner("thanks"),
        ],
    ]
    .concat();
    assert_eq!(
        conversation_messages(&handed_off),
        vec![json!({
            "role": "user",
            "content": "The conversation before this was handed off; `ghost show` prints all of it. Its note:\n\nNothing is open.\n\nYour notes are in \"/n\". This handoff wrote:\n- boat.md\n\nthanks",
        })]
    );
}

// Contract text the ghost acts on, word for word: paid for once at each handoff.
#[test]
fn the_handoff_asks_for_the_notes_first_and_then_a_short_note() {
    let dir = Path::new("/home/owner/Documents/Notes");
    let asked = handoff_prompt(dir, None);
    assert_eq!(
        asked,
        "This conversation is being handed off. Your notes and the handoff note that you write now replace it. First, update your notes with read, edit and write, which work only on the files of \"/home/owner/Documents/Notes\". The owner reads them too. Record what matters: what the owner asked for and decided, what you did and found, what is still open, and what you were told to remember. Give exact names, paths, numbers and dates. Update the note that covers a subject; do not write a second. To delete a note, write its file empty. Then reply with only a short handoff note: what you were doing, and what the owner waits for."
    );
    assert_eq!(crate::text::len(&asked), 621);
    // The notes there are, which its writer has no way to list.
    let again = handoff_prompt(dir, Some("- boat.md\n- taxes.md"));
    assert!(again.contains(" write its file empty. The notes are:\n- boat.md\n- taxes.md\nThen reply with only a short handoff note:"), "{again}");
}

#[test]
fn with_no_note_the_newest_turns_within_the_budget_are_kept_from_where_a_turn_starts() {
    // Ten turns of about 1,000 characters each.
    let turns: Vec<LogEntry> = (0..10)
        .flat_map(|turn| [said_by_owner(&format!("question {turn} {}", "q".repeat(480))), pass(vec![AssistantPart::text("a".repeat(500))])])
        .collect();
    let all = conversation_messages(&turns);
    assert_eq!(characters(&all), all.iter().map(|message| message["content"].as_str().unwrap().len()).sum::<usize>());
    let kept = newest(all.clone(), 3_000);
    assert!(characters(&kept) <= 3_000);
    assert!(kept[0]["content"].as_str().unwrap().starts_with("question 7 "), "{}", kept[0]["content"]);
    assert_eq!(kept.last(), all.last());
    // Within the budget nothing goes, and the newest message always stays.
    assert_eq!(newest(all.clone(), 1_000_000), all);
    assert_eq!(newest(vec![json!({ "role": "user", "content": "z".repeat(9_000) })], 5_000).len(), 1);
}

#[test]
fn a_call_is_shown_by_its_description_and_else_by_its_command() {
    let shown = |args: Value| call_shown("bash", &args);
    assert_eq!(shown(json!({"command": "gcalcli agenda\n--tsv", "description": " Reading your calendar \n"})), "Reading your calendar");
    // A model that left it out, or wrote nothing in it: the command, as before.
    assert_eq!(shown(json!({"command": "  gcalcli agenda\n--tsv"})), "$ gcalcli agenda");
    assert_eq!(shown(json!({"command": "ls", "description": "  "})), "$ ls");
    assert_eq!(call_shown("question", &json!({"question": "Which?"})), "question");
}
