//! The CLI against a scripted daemon: every test starts its own tiny server
//! on a free loopback port, with a scratch home, config path and token file,
//! and points the CLI at it through the runtime's environment.
use super::args::parse_args;
use super::output::relative_time;
use super::{CliRuntime, EXIT_CODES, Stdin, commands, ghost_cli};
use crate::abort::Abort;
use crate::client::tests::refusing;
use crate::env::Env;
use crate::help_topics::{HELP_TOPICS, render_help_topic};
use crate::http::{Request, Responder, Server};
use serde_json::{Value, json};
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// SIGINT reaches every `ghost say` in the process, so the one test that
/// raises it runs alone: it writes this lock, every other run reads it.
static SIGNALS: RwLock<()> = RwLock::new(());

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

/// Stdin as a terminal nobody types at, the default of every run.
fn terminal() -> Stdin<'static> {
    Stdin { reader: Box::new(std::io::empty()), is_tty: true }
}

/// Stdin as a pipe that holds `text`.
fn piped(text: &str) -> Stdin<'static> {
    Stdin { reader: Box::new(Cursor::new(text.to_string())), is_tty: false }
}

fn run_unlocked(command: fn(&[String], CliRuntime) -> i32, args: &[&str], env: &Env, home: &Path, stdin: Stdin) -> Output {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let runtime = CliRuntime { env, home, stdout: &mut stdout, stderr: &mut stderr, stdin, stdout_is_tty: false };
    let code = command(&strings(args), runtime);
    Output { code, stdout: String::from_utf8(stdout).unwrap(), stderr: String::from_utf8(stderr).unwrap() }
}

fn run_with(args: &[&str], env: &Env, home: &Path, stdin: Stdin) -> Output {
    let _shared = SIGNALS.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    run_unlocked(ghost_cli, args, env, home, stdin)
}

fn run_with_tty(args: &[&str], env: &Env, home: &Path, stdin: Stdin) -> Output {
    let _shared = SIGNALS.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let runtime = CliRuntime { env, home, stdout: &mut stdout, stderr: &mut stderr, stdin, stdout_is_tty: true };
    let code = ghost_cli(&strings(args), runtime);
    Output { code, stdout: String::from_utf8(stdout).unwrap(), stderr: String::from_utf8(stderr).unwrap() }
}

/// One request as the fake daemon saw it.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    /// The known query parameters, in the order the CLI writes them.
    query: String,
    body: Option<Value>,
    authorization: Option<String>,
}

impl Seen {
    fn line(&self) -> String {
        format!("{} {}", self.method, self.path)
    }
}

/// A scripted daemon and the scratch directory its client runs in.
struct Fake {
    server: Server,
    seen: Arc<Mutex<Vec<Seen>>>,
    dir: PathBuf,
    env: Env,
}

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ghost-cli-{}", crate::random::uuid()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An environment that keeps the CLI inside `dir`: no real config, token or port.
fn scratch_env(dir: &Path, port: u16) -> Env {
    let mut env = Env::new();
    env.insert("GHOSTD_PORT".into(), port.to_string());
    env.insert("GHOSTD_CONFIG".into(), dir.join("config.json").display().to_string());
    env.insert("GHOSTD_API_TOKEN_FILE".into(), dir.join("api-token").display().to_string());
    env.insert("HOME".into(), dir.display().to_string());
    env
}

fn fake(handle: impl Fn(&Seen, Responder) + Send + Sync + 'static) -> Fake {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let server = Server::start("127.0.0.1:0".parse().unwrap(), move |mut request: Request, responder| {
        let query: Vec<String> = ["index", "q", "all", "closed", "session", "lane", "view", "tail", "role", "since", "until", "limit", "offset"]
            .iter()
            .filter_map(|key| Some(format!("{key}={}", request.query(key)?)))
            .collect();
        let request = Seen {
            method: request.method.clone(),
            path: request.path.clone(),
            query: query.join("&"),
            body: request.read_body(1 << 20).ok().map(|bytes| serde_json::from_slice(&bytes).unwrap()),
            authorization: request.header("authorization").map(str::to_string),
        };
        record.lock().unwrap().push(request.clone());
        handle(&request, responder);
    })
    .unwrap();
    let dir = scratch();
    let env = scratch_env(&dir, server.address.port());
    Fake { server, seen, dir, env }
}

impl Fake {
    fn run(&self, args: &[&str]) -> Output {
        run_with(args, &self.env, &self.dir, terminal())
    }

    fn run_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut env = self.env.clone();
        env.extend(extra.iter().map(|(key, value)| (key.to_string(), value.to_string())));
        run_with(args, &env, &self.dir, terminal())
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn lines(&self) -> Vec<String> {
        self.seen().iter().map(Seen::line).collect()
    }

    /// Every request in order, each as its line and the JSON it carried.
    fn requests(&self) -> Vec<(String, Option<Value>)> {
        self.seen().into_iter().map(|request| (request.line(), request.body)).collect()
    }

    fn token_file(&self) -> PathBuf {
        self.dir.join("api-token")
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.server.close();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unexpected(responder: Responder) {
    responder.json(500, &json!({ "error": { "message": "unexpected request" } }));
}

fn events(responder: Responder, events: &[Value]) {
    let mut stream = responder.event_stream().unwrap();
    for event in events {
        stream.write(&format!("data: {event}\n\n")).unwrap();
    }
}

/// The conversation's row as ghostd sends it before anything is said.
fn empty_conversation() -> Value {
    json!({ "preview": null, "updatedAt": null, "messageCount": 0, "unread": false, "running": false, "question": null })
}

fn sent(line: &str, body: Value) -> (String, Option<Value>) {
    (line.to_string(), Some(body))
}

fn write_token(path: &Path, letter: char) {
    std::fs::write(path, format!("{}\n", letter.to_string().repeat(64))).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

// ── The conversation ────────────────────────────────────────────────────

#[test]
fn answer_posts_single_multi_keyed_and_cancel_answers() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/conversation/answer" => responder.json(200, &json!({ "ok": true, "id": "q1", "summary": "North" })),
        _ => unexpected(responder),
    });
    let single = daemon.run(&["answer", "North", "pier"]);
    assert_eq!((single.code, single.stdout.as_str()), (0, "Answered.\n"));
    let multi = daemon.run(&["answer", "--id", "q-1", "--pick", "1", "--pick", "2", "-q"]);
    assert_eq!((multi.code, multi.stdout.as_str()), (0, ""));
    let keyed = daemon.run(&["answer", "--set", "q1=1", "--set", "q2=1,3", "--other", "q2=Mint"]);
    assert_eq!((keyed.code, keyed.stdout.as_str()), (0, "Answered.\n"));
    let cancelled = daemon.run(&["answer", "--cancel"]);
    assert_eq!((cancelled.code, cancelled.stdout.as_str()), (0, "Cancelled.\n"));
    assert_eq!(
        daemon.requests(),
        vec![
            sent("POST /api/conversation/answer", json!({ "text": "North pier" })),
            sent("POST /api/conversation/answer", json!({ "id": "q-1", "selected": ["1", "2"] })),
            sent(
                "POST /api/conversation/answer",
                json!({ "answers": { "q1": { "selected": ["1"] }, "q2": { "selected": ["1", "3"], "other": "Mint" } } })
            ),
            sent("POST /api/conversation/answer", json!({ "cancel": true })),
        ]
    );
    assert_eq!(daemon.run(&["answer"]).code, 2);
    assert_eq!(daemon.run(&["answer", "--cancel", "North"]).code, 2);
}

#[test]
fn stop_stops_the_running_turn_in_a_sentence_and_q_prints_nothing() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/conversation/stop" => responder.json(200, &json!({ "stopped": true })),
        _ => unexpected(responder),
    });
    let said = daemon.run(&["stop"]);
    assert_eq!((said.code, said.stdout.as_str()), (0, "Stopped.\n"));
    let quiet = daemon.run(&["stop", "-q"]);
    assert_eq!((quiet.code, quiet.stdout.as_str()), (0, ""));
    let json = daemon.run(&["stop", "--json"]);
    assert_eq!((json.code, json.stdout.as_str()), (0, "{\"stopped\":true}\n"));
    let all = daemon.run(&["stop", "--all"]);
    assert_eq!((all.code, all.stdout.as_str()), (0, "Stopped.\n"));
    assert_eq!(
        daemon.requests(),
        vec![
            sent("POST /api/conversation/stop", json!({})),
            sent("POST /api/conversation/stop", json!({})),
            sent("POST /api/conversation/stop", json!({})),
            sent("POST /api/conversation/stop", json!({ "all": true })),
        ]
    );
}

#[test]
fn say_aside_sets_aside_flag_and_refuses_combining_with_follow_up() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/messages" => events(
            responder,
            &[
                json!({ "type": "start", "lane": "l2", "runningCount": 2 }),
                json!({ "type": "text_delta", "delta": "9:10." }),
                json!({ "type": "done" }),
            ],
        ),
        _ => unexpected(responder),
    });
    let both = daemon.run(&["say", "--aside", "--follow-up", "hi"]);
    assert_eq!((both.code, both.stderr.as_str()), (2, "ghost: --follow-up and --steer cannot be used with --aside.\n"));
    assert!(daemon.seen().is_empty());

    let aside = daemon.run(&["say", "--aside", "ferry", "time?"]);
    assert_eq!((aside.code, aside.stdout.as_str()), (0, "9:10.\n"));
    assert_eq!(daemon.requests(), vec![sent("POST /api/messages", json!({ "prompt": "ferry time?", "aside": true }))]);
}

// Starting over is the one verb that discards something, so it asks nothing of the daemon until --yes is given.
#[test]
fn new_starts_over_only_behind_yes() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "DELETE /api/conversation" => responder.json(200, &json!({ "ok": true })),
        _ => unexpected(responder),
    });
    let unconfirmed = daemon.run(&["new"]);
    assert_eq!(
        (unconfirmed.code, unconfirmed.stdout.as_str(), unconfirmed.stderr.as_str()),
        (2, "", "ghost: Nothing was changed: `ghost new` moves the conversation to Trash and requires --yes. Try: ghost new --yes\n")
    );
    assert_eq!(daemon.run(&["new", "--json", "-q"]).code, 2);
    assert_eq!(daemon.run(&["new", "casper", "--yes"]).stderr, "ghost: Usage: ghost new --yes [--json] [-q]\n");
    assert!(daemon.seen().is_empty());
    let started = daemon.run(&["new", "--yes"]);
    assert_eq!((started.code, started.stdout.as_str()), (0, "Started over; the conversation so far is in Trash.\n"));
    let quiet = daemon.run(&["new", "--yes", "-q"]);
    assert_eq!((quiet.code, quiet.stdout.as_str()), (0, ""));
    let json = daemon.run(&["new", "--yes", "--json"]);
    assert_eq!((json.code, json.stdout.as_str()), (0, "{\"ok\":true}\n"));
    assert_eq!(daemon.requests(), vec![("DELETE /api/conversation".to_string(), None); 3]);
}

#[test]
fn new_exits_5_with_nothing_to_start_over_and_6_while_a_turn_runs() {
    let refusing = |status: u16, code: &'static str, message: &'static str| {
        let daemon = fake(move |_, responder| responder.json(status, &json!({ "error": { "code": code, "message": message } })));
        let result = daemon.run(&["new", "--yes"]);
        assert_eq!(daemon.lines(), ["DELETE /api/conversation"]);
        (result.code, result.stdout, result.stderr)
    };
    assert_eq!(refusing(404, "not_found", "There is no conversation."), (5, String::new(), "ghost: There is no conversation.\n".to_string()));
    assert_eq!(refusing(409, "conversation_busy", "A turn is running."), (6, String::new(), "ghost: A turn is running.\n".to_string()));
}

#[test]
fn turns_a_follow_up_with_no_turn_running_into_the_next_turn() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/conversation/queue" => responder.json(409, &json!({ "error": { "code": "conversation_not_streaming", "message": "idle" } })),
        "POST /api/messages" => events(responder, &[json!({ "type": "text_delta", "delta": "Noted." }), json!({ "type": "done" })]),
        _ => unexpected(responder),
    });
    let result = daemon.run(&["say", "--follow-up", "-q", "job finished"]);
    assert_eq!((result.code, result.stdout.as_str()), (0, "Noted.\n"));
    assert_eq!(
        daemon.requests(),
        [sent("POST /api/conversation/queue", json!({ "text": "job finished" })), sent("POST /api/messages", json!({ "prompt": "job finished" }))]
    );
}

#[test]
fn steer_queues_the_message_then_steers_it_and_says_when_what_answers_takes_none_mid_turn() {
    let queued = json!({ "streaming": true, "followUp": ["and the ferry"], "lane": "l2" });
    let asked = vec![
        sent("POST /api/conversation/queue", json!({ "text": "and the ferry" })),
        sent("POST /api/conversation/steer", json!({ "text": "and the ferry", "lane": "l2" })),
    ];
    let reply = queued.clone();
    let daemon = fake(move |request, responder| match request.line().as_str() {
        "POST /api/conversation/queue" => responder.json(200, &reply),
        "POST /api/conversation/steer" => {
            responder.json(200, &json!({ "streaming": true, "followUp": ["and the ferry"], "steering": ["and the ferry"], "lane": "l2" }))
        }
        _ => unexpected(responder),
    });
    let steered = daemon.run(&["say", "--steer", "and the ferry"]);
    assert_eq!((steered.code, steered.stdout.as_str()), (0, "Steering.\n"));
    assert_eq!(daemon.requests(), asked);

    let daemon = fake(move |request, responder| match request.line().as_str() {
        "POST /api/conversation/queue" => responder.json(200, &queued),
        "POST /api/conversation/steer" => responder.json(409, &json!({ "error": { "code": "cannot_steer", "message": "It stays queued." } })),
        _ => unexpected(responder),
    });
    let kept = daemon.run(&["say", "--steer", "and the ferry"]);
    assert_eq!((kept.code, kept.stdout.as_str()), (0, "Queued: what is answering takes it when this turn ends.\n"));
}

#[test]
fn acknowledges_a_follow_up_queued_into_a_live_turn_and_q_prints_nothing() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/conversation/queue" => responder.json(200, &json!({ "streaming": true, "followUp": ["job finished"] })),
        _ => unexpected(responder),
    });
    let human = daemon.run(&["say", "--follow-up", "job finished"]);
    assert_eq!((human.code, human.stdout.as_str()), (0, "Queued.\n"));
    let quiet = daemon.run(&["say", "--follow-up", "-q", "job finished"]);
    assert_eq!((quiet.code, quiet.stdout.as_str()), (0, ""));
    assert_eq!(daemon.requests(), vec![sent("POST /api/conversation/queue", json!({ "text": "job finished" })); 2]);
}

#[test]
fn show_prints_a_long_conversations_newest_page_and_says_which_messages_it_is() {
    let daemon = fake(|request, responder| {
        let parameter = |key: &str, fallback: i64| {
            request.query.split('&').find_map(|pair| pair.strip_prefix(&format!("{key}="))).map_or(fallback, |value| value.parse().unwrap())
        };
        let (total, limit, offset) = (5, parameter("limit", 1000), parameter("offset", 0));
        let messages: Vec<Value> = (offset..(offset + limit).min(total))
            .map(|index| json!({ "role": "user", "entryId": format!("e{index}"), "content": [{ "type": "text", "text": format!("message {}", index + 1) }] }))
            .collect();
        responder.json(200, &json!({ "truncated": (messages.len() as i64) < total, "messages": messages, "total": total, "readThrough": null }));
    });
    let queries = |daemon: &Fake| -> Vec<String> {
        let seen = std::mem::take(&mut *daemon.seen.lock().unwrap());
        seen.into_iter()
            .map(|request| {
                assert_eq!(request.line(), "GET /api/conversation/transcript");
                request.query
            })
            .collect()
    };
    let newest = daemon.run(&["show", "--limit", "2"]);
    assert_eq!(newest.code, 0);
    assert_eq!(queries(&daemon), ["limit=2", "limit=2&offset=3"]);
    assert_eq!(newest.stdout, "**you:**\n\nmessage 4\n\n**you:**\n\nmessage 5\n\n(messages 4–5 of 5; --offset/--limit for others)\n");

    let oldest = daemon.run(&["show", "--limit", "2", "--offset", "0"]);
    assert_eq!(queries(&daemon), ["limit=2&offset=0"]);
    assert!(oldest.stdout.contains("message 1"));
    assert!(oldest.stdout.contains("(messages 1–2 of 5; --offset/--limit for others)"));

    let whole = daemon.run(&["show"]);
    assert_eq!(queries(&daemon), [""]);
    assert!(!whole.stdout.contains("(messages"));

    let past = daemon.run(&["show", "--offset", "9"]);
    assert_eq!((past.code, past.stdout.as_str()), (0, "(no messages from 10; 5 in all)\n"));
    let quiet = daemon.run(&["show", "--offset", "9", "-q"]);
    assert_eq!((quiet.code, quiet.stdout.as_str()), (0, ""));
}

#[test]
fn show_renders_tool_calls_inbox_messages_and_an_empty_conversation() {
    let daemon = answering(json!({ "total": 2, "truncated": false, "readThrough": null, "messages": [
        { "role": "assistant", "content": [
            { "type": "text", "text": "On it." },
            { "type": "thinking", "text": "List it.\nThen say." },
            { "type": "toolCall", "name": "update_steps", "arguments": { "steps": [{ "title": "List files", "status": "done" }, { "title": "Ask owner", "status": "in_progress" }] } },
            { "type": "toolCall", "name": "read_file", "arguments": { "Path": "/home/x/Documents/Notes/Ferry.md" } },
            { "type": "toolCall", "name": "bash", "arguments": { "command": "ls" }, "output": "a.txt\n" },
            { "type": "text", "text": "" },
            { "type": "toolCall", "name": "ask_question", "arguments": { "questions": [{ "question": "Which?" }] }, "output": "North" },
            { "type": "text", "text": "Done." }
        ] },
        { "role": "inbox", "content": [{ "type": "text", "text": "Not done." }] },
    ] }));
    let shown = daemon.run(&["show"]);
    assert_eq!(
        shown.stdout,
        "**ghost:**\n\nOn it.\n> List it.\n> Then say.\n> Steps (1/2): Ask owner\n>   ✓ List files\n>   ▸ Ask owner\n> ⚙ Reading Ferry.md\n```\n$ ls\na.txt\n```\n> ⚙ Asking you → North\nDone.\n\n**Inbox:**\n\nNot done.\n"
    );
    assert_eq!(daemon.lines(), ["GET /api/conversation/transcript"]);
    let empty = answering(json!({ "total": 0, "truncated": false, "readThrough": null, "messages": [] })).run(&["show"]);
    assert_eq!((empty.code, empty.stdout.as_str()), (0, "No messages.\n"));
}

#[test]
fn show_renders_notice_parts_between_outputs() {
    let daemon = answering(json!({ "total": 1, "truncated": false, "readThrough": null, "messages": [
        { "role": "assistant", "content": [
            { "type": "text", "text": "Build kicked off." },
            { "type": "notice", "text": "cargo test finished", "detail": "12 passed" },
            { "type": "notice", "text": "deploy failed", "failed": true },
            { "type": "text", "text": "Tests passed, deploy needs retry." }
        ] }
    ] }));
    let shown = daemon.run(&["show"]);
    assert_eq!(
        shown.stdout,
        "**ghost:**\n\nBuild kicked off.\n> ▸ cargo test finished\n```\n12 passed\n```\n> ▸ deploy failed ✗\nTests passed, deploy needs retry.\n"
    );
}

#[test]
fn show_search_encodes_query_and_renders_offsets_for_context_jumps() {
    let daemon = answering(json!({
        "query": "blue bottle",
        "totalMatches": 1,
        "total": 42,
        "matches": [
            { "offset": 7, "entryId": "e8", "at": "2026-12-10T08:00:00Z", "role": "user", "lane": "l2", "snippet": "Still using Blue Bottle when out early." }
        ]
    }));
    let out = daemon.run(&["show", "--search", "blue bottle", "--lane", "l2", "--since", "2026-12-01", "--until", "2026-12-14", "--limit", "5"]);
    assert_eq!(out.code, 0);
    let seen = daemon.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].line(), seen[0].query.as_str()),
        ("GET /api/conversation/transcript".to_string(), "q=blue bottle&lane=l2&since=2026-12-01&until=2026-12-14&limit=5")
    );
    drop(seen);
    assert!(out.stdout.contains("#7  2026-12-10 08:00 [l2]  user: Still using Blue Bottle when out early."));
    assert!(out.stdout.contains("ghost show --around <n>"));

    // `--around 10` requests a centered 7-message verbatim window (offset=7, limit=7).
    let window = answering(json!({ "total": 42, "truncated": true, "readThrough": null, "messages": [] }));
    let res = window.run(&["show", "--around", "10"]);
    assert_eq!(res.code, 0);
    let seen = window.seen.lock().unwrap();
    assert_eq!(seen[0].query.as_str(), "limit=7&offset=7");
    drop(seen);
    assert_ne!(window.run(&["show", "--around", "10", "--offset", "2"]).code, 0);

    // Cross-session `--all`, `--sessions`, and `ghost archive delete` privacy wipes.
    let multi = answering(json!({
        "query": "invoice",
        "all": true,
        "totalMatches": 1,
        "total": 100,
        "matches": [
            { "session": "2026-12-10T08-00-00Z", "offset": 4, "entryId": "e5", "at": "2026-12-10T08:05:00Z", "role": "user", "snippet": "invoice paid" }
        ]
    }));
    let all_out = multi.run(&["show", "--search", "invoice", "--all"]);
    assert_eq!(all_out.code, 0);
    assert_eq!(multi.seen.lock().unwrap()[0].query.as_str(), "q=invoice&all=1");
    assert!(all_out.stdout.contains("#4 (2026-12-10T08-00-00Z)"));

    let sessions = answering(json!({
        "sessions": [
            { "id": "current", "current": true, "updatedAt": "2026-12-14T03:00:00Z", "messageCount": 12, "preview": "today", "bytes": 1024 },
            { "id": "2026-12-10T08-00-00Z", "current": false, "updatedAt": "2026-12-10T09:00:00Z", "messageCount": 8, "preview": "earlier", "bytes": 512 }
        ]
    }));
    let listed = sessions.run(&["archive"]);
    assert_eq!(listed.code, 0);
    assert!(listed.stdout.contains("current (live)") && listed.stdout.contains("2026-12-10T08-00-00Z"));
    assert_eq!(sessions.run(&["show", "--sessions"]).code, 2);
    let wiped = answering(json!({ "ok": true, "deleted": 1, "id": "2026-12-10T08-00-00Z" }));

    // `--role` filter, `--index` timeline buckets, and verbatim non-bash tool outputs.
    let role_out = daemon.run(&["show", "--search", "invoice", "--role", "command"]);
    assert_eq!(role_out.code, 0);
    assert_eq!(daemon.seen.lock().unwrap().last().unwrap().query.as_str(), "q=invoice&role=command");
    assert_ne!(daemon.run(&["show", "--search", "invoice", "--role", "bogus"]).code, 0);

    let indexed = answering(json!({
        "all": true,
        "totalBuckets": 1,
        "total": 20,
        "buckets": [
            { "session": "current", "date": "2026-12-10", "lane": "l2", "messages": 8, "firstOffset": 12, "lastOffset": 19, "firstAt": "2026-12-10T08:00:00Z", "lastAt": "2026-12-10T09:00:00Z", "preview": "Lisbon flat" }
        ]
    }));
    let idx_out = indexed.run(&["show", "--index", "--all", "--since", "2026-12-01", "--offset", "2", "--limit", "5"]);
    assert_eq!(idx_out.code, 0);
    assert_eq!(indexed.seen.lock().unwrap()[0].query.as_str(), "index=1&all=1&since=2026-12-01&limit=5&offset=2");
    assert!(idx_out.stdout.contains("2026-12-10 [l2]  #12..#19 (8 msgs)  Lisbon flat"));
    let search_paged = daemon.run(&["show", "--search", "invoice", "--offset", "10", "--limit", "5"]);
    assert_eq!(search_paged.code, 0);
    assert_eq!(daemon.seen.lock().unwrap().last().unwrap().query.as_str(), "q=invoice&limit=5&offset=10");
    assert_ne!(indexed.run(&["show", "--index", "--search", "foo"]).code, 0);

    let with_tool_out = answering(json!({ "total": 1, "truncated": false, "readThrough": null, "messages": [
        { "role": "assistant", "content": [
            { "type": "toolCall", "name": "read_file", "arguments": { "Path": "/tmp/a.md" }, "output": "exact line 42\n" }
        ] }
    ] }));
    let tool_shown = with_tool_out.run(&["show", "--around", "0"]);
    assert_eq!(tool_shown.code, 0);
    assert!(tool_shown.stdout.contains("> ⚙ Reading a.md\n```\nexact line 42\n```"), "{}", tool_shown.stdout);
    assert_ne!(wiped.run(&["archive", "delete", "2026-12-10T08-00-00Z"]).code, 0);
    let ok_wipe = wiped.run(&["archive", "delete", "2026-12-10T08-00-00Z", "--yes"]);
    assert_eq!(ok_wipe.code, 0);
    assert_eq!(wiped.lines(), ["DELETE /api/conversation/sessions/2026-12-10T08-00-00Z"]);
}

#[test]
fn q_keeps_a_read_verbs_primary_output() {
    let daemon = fake(|request, responder| match request.path.as_str() {
        "/api/instructions" => responder.json(200, &json!({ "body": "# Casper\nFriendly.\n" })),
        "/api/conversation/transcript" => {
            let offset: i64 = request.query.split('&').find_map(|pair| pair.strip_prefix("offset=")).map_or(0, |value| value.parse().unwrap());
            let message = json!({ "role": "user", "entryId": format!("e{offset}"), "content": [{ "type": "text", "text": format!("message {}", offset + 1) }] });
            responder.json(200, &json!({ "messages": [message], "total": 3, "truncated": true, "readThrough": null }));
        }
        _ => unexpected(responder),
    });
    let show = daemon.run(&["show", "-q", "--limit", "1"]);
    assert_eq!((show.code, show.stdout.as_str()), (0, "**you:**\n\nmessage 3\n"));
    let instructions = daemon.run(&["instructions", "show", "-q"]);
    assert_eq!((instructions.code, instructions.stdout.as_str()), (0, "# Casper\nFriendly.\n"));
}

#[test]
fn a_follow_up_waits_for_a_conversation_it_cannot_join_yet() {
    // An owner command is running, then the conversation is between turns, then it is free.
    let asked = Arc::new(Mutex::new(0));
    let daemon = fake(move |request, responder| {
        let nth = {
            let mut asked = asked.lock().unwrap();
            *asked += 1;
            *asked
        };
        match (request.line().as_str(), nth) {
            ("POST /api/conversation/queue", 1) => responder.json(409, &json!({ "error": { "code": "conversation_busy", "message": "busy" } })),
            ("POST /api/conversation/queue", _) => {
                responder.json(409, &json!({ "error": { "code": "conversation_not_streaming", "message": "idle" } }))
            }
            ("POST /api/messages", 3) => responder.json(409, &json!({ "error": { "code": "conversation_busy", "message": "busy" } })),
            ("POST /api/messages", _) => events(responder, &[json!({ "type": "text_delta", "delta": "Noted." }), json!({ "type": "done" })]),
            _ => unexpected(responder),
        }
    });
    let result = daemon.run(&["say", "--follow-up", "-q", "job finished"]);
    assert_eq!((result.code, result.stdout.as_str()), (0, "Noted.\n"));
    assert_eq!(
        daemon.lines(),
        ["POST /api/conversation/queue", "POST /api/conversation/queue", "POST /api/messages", "POST /api/conversation/queue", "POST /api/messages"]
    );
}

#[test]
fn a_turn_of_its_own_does_not_wait_for_a_busy_conversation() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/messages" => responder.json(409, &json!({ "error": { "code": "conversation_busy", "message": "busy" } })),
        _ => unexpected(responder),
    });
    let result = daemon.run(&["say", "x"]);
    assert_eq!(Some(&(result.code, "busy or conflict")), EXIT_CODES.iter().find(|(_, meaning)| *meaning == "busy or conflict"));
    assert_eq!(result.stderr, "ghost: busy\n");
    assert_eq!(daemon.lines(), ["POST /api/messages"]);
}

// ── Offline: help, usage, the parser, the helpers ───────────────────────

/// A run that must not reach a daemon: nothing listens on the port it is given.
fn offline(args: &[&str], extra: &[(&str, &str)]) -> Output {
    let dir = scratch();
    let nobody = refusing();
    let mut env = scratch_env(&dir, nobody.port);
    env.extend(extra.iter().map(|(key, value)| (key.to_string(), value.to_string())));
    let output = run_with(args, &env, &dir, terminal());
    std::fs::remove_dir_all(dir).unwrap();
    output
}

#[test]
fn help_renders_every_recipe_without_a_daemon() {
    for topic in HELP_TOPICS {
        let result = offline(&["help", topic], &[("PATH", "/nonexistent")]);
        assert_eq!((result.code, result.stderr.as_str()), (0, ""), "{topic}");
        assert_eq!(Some(result.stdout), render_help_topic(topic), "{topic}");
    }
}

const PAGING: [&str; 2] = ["limit", "offset"];

fn parse_error(args: &[&str]) -> String {
    let error = parse_args(&strings(args), &["yes"], &PAGING).unwrap_err();
    assert_eq!(error.exit_code, 2);
    error.message
}

#[test]
fn parses_flags_with_and_without_values_short_flags_and_words_after_the_terminator() {
    let parse = |args: &[&str]| parse_args(&strings(args), &["yes"], &PAGING).unwrap();
    let parsed = parse(&["--offset=3", "word", "--limit", "5", "--json", "-q", "-", "--", "--literal", "-x"]);
    assert_eq!(parsed.positionals, ["word", "-", "--literal", "-x"]);
    assert_eq!(parsed.flags, [("offset", Some("3".to_string())), ("limit", Some("5".to_string())), ("json", None), ("quiet", None)]);
    assert!(parsed.boolean("json") && parsed.boolean("quiet") && !parsed.boolean("help") && !parsed.boolean("yes"));
    assert_eq!((parsed.number("limit").unwrap(), parsed.number("offset").unwrap()), (Some(5), Some(3)));
    let short = parse(&["-h", "-v", "--yes"]);
    assert!(short.boolean("help") && short.boolean("version") && short.boolean("yes"));
    // The last value given wins, and a flag not given has none.
    assert_eq!(parse(&["--limit", "5", "--limit=9"]).number("limit").unwrap(), Some(9));
    assert_eq!(parse(&[]).number("limit").unwrap(), None);
}

#[test]
fn says_what_is_wrong_with_a_flag() {
    assert_eq!(parse_error(&["--wat"]), "Unknown option '--wat'.");
    assert_eq!(parse_error(&["--wat=1"]), "Unknown option '--wat'.");
    assert_eq!(parse_error(&["-g", "x"]), "Unknown option '-g'.");
    assert_eq!(parse_error(&["-qh"]), "Unknown option '-qh'.");
    assert_eq!(parse_error(&["--limit"]), "--limit needs a value.");
    assert_eq!(parse_error(&["--limit="]), "--limit needs a value.");
    assert_eq!(parse_error(&["--json=true"]), "--json takes no value.");
    assert_eq!(parse_error(&["--help=x"]), "--help takes no value.");
    assert_eq!(parse_error(&["--yes=1"]), "--yes takes no value.");
    for value in ["-5", "five", "1.5", "--json"] {
        let number = parse_args(&strings(&["--limit", value]), &[], &PAGING).unwrap().number("limit").unwrap_err();
        assert_eq!((number.exit_code, number.message.as_str()), (2, "--limit must be a whole number."), "{value}");
    }
}

#[test]
fn formats_relative_times() {
    let now = crate::clock::parse_iso("2026-08-29T12:00:00.000Z").unwrap();
    assert_eq!(relative_time("2026-08-29T11:57:00.000Z", now), "3m");
    assert_eq!(relative_time("2026-08-29T10:00:00.000Z", now), "2h");
    assert_eq!(relative_time("2026-08-25T12:00:00.000Z", now), "4d");
    assert_eq!(relative_time("2026-08-29T11:59:30.000Z", now), "now");
    assert_eq!(relative_time("soon", now), "—");
}

#[test]
fn help_is_available_without_contacting_the_daemon_for_every_command() {
    for command in commands() {
        let result = offline(&[command.doc.verb, "--help"], &[]);
        assert_eq!(result.code, 0, "{}", command.doc.verb);
        assert!(result.stdout.starts_with(&format!("Usage: ghost {}", command.doc.verb)), "{}", result.stdout);
    }
    let say = offline(&["say", "-h"], &[]);
    assert_eq!(
        say.stdout,
        "Usage: ghost say [text] [--lane <id>] [--follow-up] [--steer] [--no-wait] [--aside] [--json] [-q]\n\nSend a turn, target a thread with --lane, queue a follow-up, steer one into the running turn, or ask a parallel aside.\n\nExample: ghost say \"What is on today?\"\n"
    );
    let new = offline(&["new", "--help"], &[]);
    assert_eq!(
        new.stdout,
        "Usage: ghost new --yes [--json] [-q]\n\nStart over: move the conversation to recoverable Trash.\n\nExample: ghost new --yes\n"
    );
}

#[test]
fn prints_the_usage_screen_with_no_verb() {
    let bare = offline(&[], &[]);
    assert_eq!(bare.code, 0);
    assert_eq!(bare.stdout, offline(&["help"], &[]).stdout);
    assert!(bare.stdout.starts_with("ghost — talk to your ghost through ghostd\n\nUsage:\n  ghost <verb> [args] [flags]\n"));
    // Progressive disclosure: top-level usage lists compact verbs aligned to the longest verb name, not full flag strings.
    let widest = commands().iter().map(|command| command.doc.verb.chars().count()).max().unwrap();
    assert!(
        bare.stdout.contains(&format!("\n  {:<widest$}  Stop the running turn, one specific lane, or all running turns with --all.\n", "stop")),
        "{}",
        bare.stdout
    );
    assert!(bare.stdout.contains(&format!(
        "\n  {:<widest$}  Send a turn, target a thread with --lane, queue a follow-up, steer one into the running turn, or ask a parallel aside.\n",
        "say"
    )));
    assert!(bare.stdout.contains(&format!("\n  {:<widest$}  Start over: move the conversation to recoverable Trash.\n", "new")));
    let listed = bare.stdout.split_once("\nCommands:\n").unwrap().1.split_once("\n\n").unwrap().0;
    let verbs: Vec<&str> = listed.lines().map(|line| line.split_whitespace().next().unwrap()).collect();
    assert_eq!(
        verbs,
        [
            "say",
            "stop",
            "lane",
            "show",
            "archive",
            "new",
            "answer",
            "instructions",
            "learn",
            "status",
            "use",
            "model",
            "account",
            "setup",
            "decide",
            "world",
            "cloud",
            "help"
        ]
    );
    assert!(bare.stdout.contains("\n  -v, --version            Show the ghost package version\n"));
    assert!(bare.stdout.contains("\nRun `ghost help <verb>` for flags and examples.\n"));
    assert!(bare.stdout.ends_with(
        "ghostd holds the conversation and answers each turn on a model on its machine;\nghost talks to it: this machine's, or another machine's once `ghost use <machine>`\nsays so ($GHOST_AT=<address> does for one command; `local` is this machine).\n"
    ));
}

#[test]
fn refuses_a_malformed_verb_before_asking_the_daemon_anything() {
    let daemon = fake(|_, responder| unexpected(responder));
    let cases: [&[&str]; 11] = [
        &["show", "--limit", "many"],
        &["show", "--offset=-1"],
        &["instructions", "edit"],
        &["instructions", "set"],
        &["instructions", "show", "extra"],
        &["say", "hello", "-m", "world"],
        &["say", "--follow-up"],
        &["say"],
        &["show", "extra"],
        &["new", "extra", "--yes"],
        &["status", "extra"],
    ];
    for args in cases {
        let result = daemon.run(args);
        assert_eq!(result.code, 2, "{args:?}: {}", result.stderr);
    }
    assert!(daemon.seen().is_empty());
    assert_eq!(daemon.run(&["stop", "now"]).stderr, "ghost: Usage: ghost stop [--lane <id>] [--all] [--json] [-q]\n");
    assert_eq!(daemon.run(&["say"]).stderr, "ghost: Message text cannot be empty. Try: ghost say \"<message>\" (or pipe via stdin)\n");
    assert_eq!(
        daemon.run(&["instructions", "edit"]).stderr,
        "ghost: ghost instructions takes `show`, `set <file>`, or `learn`. Try: ghost instructions show\n"
    );
    assert_eq!(daemon.run(&["show", "--limit", "many"]).stderr, "ghost: --limit must be a whole number.\n");
    assert!(daemon.seen().is_empty());
}

#[test]
fn refuses_another_verbs_flag_on_a_verb_whose_usage_does_not_list_it() {
    let daemon = fake(|_, responder| unexpected(responder));
    let cases: [(&[&str], &str, &str); 5] = [
        (&["stop", "--yes"], "--yes", "stop"),
        (&["status", "--follow-up"], "--follow-up", "status"),
        (&["say", "hi", "--limit", "5"], "--limit", "say"),
        (&["instructions", "--offset=2"], "--offset", "instructions"),
        (&["show", "--yes"], "--yes", "show"),
    ];
    for (args, flag, verb) in cases {
        let result = daemon.run(args);
        assert_eq!(
            (result.code, result.stderr),
            (2, format!("ghost: Unknown option '{flag}' for `ghost {verb}`. Try: ghost help {verb}\n")),
            "{args:?}"
        );
    }
    assert_eq!(daemon.run(&["say", "hi", "-s", "conv-1"]).stderr, "ghost: Unknown option '-s' for `ghost say`. Try: ghost help say\n");
    assert!(daemon.seen().is_empty());
}

#[test]
fn refuses_a_missing_or_malformed_input_file_before_asking_the_daemon_anything() {
    let daemon = fake(|_, responder| unexpected(responder));
    let missing = daemon.dir.join("missing.json").display().to_string();
    let instructions = daemon.run(&["instructions", "set", &missing]);
    assert_eq!((instructions.code, instructions.stderr), (2, format!("ghost: Cannot read {missing}: No such file or directory (os error 2)\n")));
    assert!(daemon.seen().is_empty());
}

#[test]
fn prints_the_embedded_version_and_stable_exit_code_reference_offline() {
    for flag in ["--version", "-v"] {
        let version = offline(&[flag], &[]);
        assert_eq!((version.code, version.stdout), (0, format!("{}\n", crate::VERSION)));
    }
    let codes = offline(&["help", "exit-codes"], &[]);
    assert_eq!(codes.code, 0);
    assert_eq!(
        codes.stdout,
        "ghost exit codes\n\n    0  success\n    1  turn or action failed\n    2  usage error\n    3  daemon unreachable\n    4  unauthorized\n    5  not found\n    6  busy or conflict\n  130  interrupted at the terminal (Ctrl-C)\n"
    );
}

#[test]
fn lists_the_recipes_in_its_usage() {
    assert!(offline(&["help", "help"], &[]).stdout.contains(&format!("help [command|exit-codes|{}]", HELP_TOPICS.join("|"))));
}

#[test]
fn refuses_a_topic_or_a_verb_it_does_not_know() {
    let topic = offline(&["help", "memor"], &[]);
    assert_eq!((topic.code, topic.stdout.as_str(), topic.stderr.as_str()), (2, "", "ghost: Unknown help topic: memor. Try: ghost help memory\n"));
    let verb = offline(&["list", "--json"], &[]);
    assert_eq!(
        (verb.code, verb.stdout.as_str(), verb.stderr.as_str()),
        (2, "", "ghost: Unknown command: list. Try: ghost lane list (or `ghost show --index`)\n")
    );
}

// ── How the CLI reads the API ───────────────────────────────────────────

fn answering(body: Value) -> Fake {
    fake(move |_, responder| responder.json(200, &body))
}

const SERVE_COMMAND: &str = "tailscale serve --bg --https=443 http://127.0.0.1:7717";

/// `GET /api/ghost`: the ghost's name, what answers it, and where its notes are.
fn casper() -> Value {
    let model = json!({ "where": "local", "name": "Inkling 2 Mini" });
    json!({ "owner": "dous", "machine": "casper", "model": model, "notes": { "path": "/home/owner/Documents/Notes" } })
}

/// A daemon answering `ghost status`'s four reads, `/api/status` with `daemon`, while Tailscale is stopped.
fn status_daemon(ghost: Value, daemon: Value, conversation: Value) -> Fake {
    let stopped = json!({ "state": "unavailable", "hostname": null, "owner": null, "app": null, "command": SERVE_COMMAND,
        "problem": { "code": "tailscale_stopped", "message": "Tailscale is not running." } });
    status_daemon_with(ghost, daemon, stopped, conversation)
}

fn status_daemon_with(ghost: Value, daemon: Value, remote: Value, conversation: Value) -> Fake {
    fake(move |request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(200, &ghost),
        "GET /api/status" => responder.json(200, &daemon),
        "GET /api/remote" => responder.json(200, &remote),
        "GET /api/conversation" => responder.json(200, &conversation),
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "Not found." } })),
    })
}

// Remote access is Tailscale Serve, the owner's to turn on: status names the
// command while it is off, and the app's link to this machine once it is on.
#[test]
fn status_names_tailscales_command_while_serve_is_off_and_the_app_link_once_it_is_on() {
    let running =
        json!({ "version": "1.4.0", "source": { "commit": null, "root": null }, "startedAt": "2026-10-28T12:40:53.000Z", "restartNeeded": false });
    let app = |url: Value| json!({ "origin": "https://summonghost.com", "url": url });
    let off = json!({ "state": "off", "hostname": "box.tail.ts.net", "app": app(Value::Null), "command": SERVE_COMMAND, "problem": null });
    let stdout = status_daemon_with(casper(), running.clone(), off, empty_conversation()).run(&["status"]).stdout;
    assert!(stdout.ends_with(&format!("\nremote         off; turn on: {SERVE_COMMAND}\nconversation   empty\n")), "{stdout}");
    let on = json!({ "state": "on", "hostname": "box.tail.ts.net", "app": app(json!("https://summonghost.com/#add=box.tail.ts.net")),
        "command": SERVE_COMMAND, "problem": null });
    let stdout = status_daemon_with(casper(), running, on, empty_conversation()).run(&["status"]).stdout;
    assert!(
        stdout.ends_with("\nremote         on box.tail.ts.net\napp            https://summonghost.com/#add=box.tail.ts.net\nconversation   empty\n"),
        "{stdout}"
    );
}

#[test]
fn reports_the_running_daemons_version_commit_source_root_and_remote_access() {
    let source = json!({ "commit": "0123456789abcdef0123456789abcdef01234567", "root": "/home/owner/src/ghost" });
    let running = json!({ "version": "1.4.0", "source": source, "startedAt": "2026-10-28T12:40:53.000Z", "restartNeeded": false });
    let daemon = status_daemon(casper(), running, empty_conversation());
    let response = daemon.run(&["status"]);
    let version = crate::VERSION;
    let (url, token) = (format!("http://127.0.0.1:{}", daemon.server.address.port()), daemon.token_file().display().to_string());
    assert_eq!(
        response.stdout,
        format!(
            "daemon         {url}\ntoken file     {token}\nghost          of dous on casper\nmodel          Inkling 2 Mini answers, on this machine.\n\
             notes          /home/owner/Documents/Notes\nusage          —\nversion        {version}\ndaemon version 1.4.0\n\
             daemon commit  0123456789abcdef0123456789abcdef01234567\ndaemon source  /home/owner/src/ghost\n\
             daemon started 2026-10-28T12:40:53.000Z\nremote         unavailable (Tailscale is not running.)\nconversation   empty\n"
        )
    );
    assert_eq!(daemon.lines(), ["GET /api/ghost", "GET /api/remote", "GET /api/status", "GET /api/conversation"]);
    assert_eq!(daemon.run(&["status", "-q"]).stdout, "ok\n");
    let json: Value = serde_json::from_str(&daemon.run(&["status", "--json"]).stdout).unwrap();
    let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "daemon",
            "tokenFile",
            "ghost",
            "model",
            "notes",
            "version",
            "daemonVersion",
            "source",
            "daemonStartedAt",
            "restartNeeded",
            "remote",
            "conversation"
        ]
    );
    assert_eq!(
        (&json["daemon"], &json["tokenFile"], &json["ghost"], &json["notes"], &json["version"]),
        (&json!(url), &json!(token), &json!({ "owner": "dous", "machine": "casper" }), &casper()["notes"], &json!(version))
    );
    assert_eq!((&json["daemonVersion"], &json["source"], &json["restartNeeded"]), (&json!("1.4.0"), &source, &json!(false)));
    assert_eq!(json["remote"]["state"], "unavailable");
    assert_eq!(json["conversation"], empty_conversation());
}

// An update that was not restarted into still answers under the same
// version; status says so, and points at the safe way to restart.
#[test]
fn says_when_the_code_on_disk_is_newer_than_the_running_daemon() {
    let running =
        json!({ "version": "1.4.0", "source": { "commit": null, "root": null }, "startedAt": "2026-10-28T12:40:53.000Z", "restartNeeded": true });
    let stdout = status_daemon(json!([]), running, empty_conversation()).run(&["status"]).stdout;
    assert!(stdout.contains("\nghost          —\nmodel          —\nnotes          —\n"), "{stdout}");
    assert!(stdout.contains("\ndaemon commit  unknown\ndaemon source  packaged install\ndaemon started 2026-10-28T12:40:53.000Z\n"), "{stdout}");
    assert!(stdout.contains("\nrestart needed code on disk is newer than this daemon (ghost help self)\n"), "{stdout}");
}

// The last line is the conversation: its length, then when it last moved,
// then what it waits on, running before asking before unread.
#[test]
fn status_says_how_long_the_conversation_is_when_it_moved_and_what_it_waits_on() {
    let running =
        json!({ "version": "1.4.0", "source": { "commit": null, "root": null }, "startedAt": "2026-10-28T12:40:53.000Z", "restartNeeded": false });
    let status = |conversation: &Value, args: &[&str]| {
        let result = status_daemon(casper(), running.clone(), conversation.clone()).run(args);
        assert_eq!((result.code, result.stderr.as_str()), (0, ""));
        result.stdout
    };
    let last_line = |conversation: &Value| {
        let stdout = status(conversation, &["status"]);
        let (before, line) = stdout.trim_end_matches('\n').rsplit_once('\n').unwrap();
        assert!(before.ends_with("\nremote         unavailable (Tailscale is not running.)"), "{stdout}");
        line.to_string()
    };
    let ago = |minutes: i64| json!(crate::clock::iso(crate::clock::now_ms() - minutes * 60_000));
    let row = |count: u64, updated: Value, running: bool, question: Value, unread: bool| json!({ "preview": "Ship it?", "updatedAt": updated, "messageCount": count, "unread": unread, "running": running, "question": question });
    let question = json!({ "text": "Ship it?", "options": ["Yes", "No"], "askedAt": "2026-11-26T09:00:00.000Z" });

    assert_eq!(last_line(&empty_conversation()), "conversation   empty");
    assert_eq!(last_line(&row(1, ago(0), false, Value::Null, false)), "conversation   1 message, updated now");
    let busy = row(12, ago(150), true, question.clone(), true);
    assert_eq!(last_line(&busy), "conversation   12 messages, updated 2h, running, asking, unread");
    assert_eq!(last_line(&row(2, ago(3 * 24 * 60 + 5), false, Value::Null, true)), "conversation   2 messages, updated 3d, unread");
    assert_eq!(last_line(&row(4, ago(7), false, question, false)), "conversation   4 messages, updated 7m, asking");
    assert_eq!(last_line(&row(3, ago(0), true, Value::Null, false)), "conversation   3 messages, updated now, running");

    // --json carries the row as ghostd sent it; -q stays the one word.
    assert_eq!(serde_json::from_str::<Value>(&status(&busy, &["status", "--json"])).unwrap()["conversation"], busy);
    assert_eq!(status(&busy, &["status", "-q"]), "ok\n");

    // --conversation fetches ONLY GET /api/conversation (never /api/remote, /api/ghost, or /api/status).
    let conv_only = busy.clone();
    let only_conv_daemon = fake(move |request, responder| match request.line().as_str() {
        "GET /api/conversation" => responder.json(200, &conv_only),
        _ => unexpected(responder),
    });
    let res_json = only_conv_daemon.run(&["status", "--conversation", "--json"]);
    assert_eq!((res_json.code, res_json.stderr.as_str()), (0, ""));
    assert_eq!(serde_json::from_str::<Value>(&res_json.stdout).unwrap(), json!({ "conversation": busy }));
    let res_human = only_conv_daemon.run(&["status", "--conversation"]);
    assert_eq!((res_human.code, res_human.stderr.as_str()), (0, ""));
    assert_eq!(res_human.stdout, "conversation   12 messages, updated 2h, running, asking, unread\n");
}

// ── ghost say ───────────────────────────────────────────────────────────

/// A daemon that plays `turn` for a turn.
fn turn_daemon(turn: Vec<Value>) -> Fake {
    fake(move |request, responder| match request.line().as_str() {
        "POST /api/messages" => events(responder, &turn),
        _ => unexpected(responder),
    })
}

fn success_events() -> Vec<Value> {
    vec![
        json!({ "type": "start" }),
        json!({ "type": "pass" }),
        json!({ "type": "text_delta", "contentIndex": 0, "delta": "hel" }),
        json!({ "type": "text_delta", "contentIndex": 0, "delta": "lo " }),
        json!({ "type": "text_delta", "contentIndex": 0, "delta": "there" }),
        json!({ "type": "tool_execution_start", "id": "1", "toolName": "bash", "arguments": { "command": "pwd\nwhoami" }, "cwd": "/tmp" }),
        json!({ "type": "tool_execution_end", "id": "1", "toolName": "bash", "isError": false }),
        json!({ "type": "done", "usage": {} }),
    ]
}

fn posted(daemon: &Fake) -> Value {
    daemon.seen().into_iter().find(|request| request.path == "/api/messages").unwrap().body.unwrap()
}

fn json_lines(text: &str) -> Vec<Value> {
    text.trim().split('\n').map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn say_renders_agy_tools_and_answers_live_questions_on_tty() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/messages" => events(
            responder,
            &[
                json!({ "type": "start" }),
                json!({ "type": "pass" }),
                json!({ "type": "tool_execution_start", "id": "s1", "toolName": "update_steps", "arguments": { "steps": [{ "title": "Ask pier", "status": "in_progress" }] }, "cwd": "/tmp" }),
                json!({ "type": "tool_execution_end", "id": "s1", "toolName": "update_steps", "isError": false, "output": "ok" }),
                json!({ "type": "tool_execution_start", "id": "1", "toolName": "ask_question", "arguments": { "questions": [{ "question": "Which pier?" }] }, "cwd": "/tmp" }),
                json!({ "type": "question", "question": { "id": "q-live", "text": "Which pier?", "multiSelect": false, "allowOther": true, "options": [{ "value": "1", "label": "North" }, { "value": "2", "label": "South" }], "questions": [{ "id": "q1", "text": "Which pier?", "multiSelect": false, "allowOther": true, "options": [{ "value": "1", "label": "North" }, { "value": "2", "label": "South" }] }], "askedAt": "2026-12-11T10:00:00.000Z" } }),
                json!({ "type": "question_answered", "id": "q-live", "summary": "South" }),
                json!({ "type": "tool_execution_end", "id": "1", "toolName": "ask_question", "isError": false, "output": "South" }),
                json!({ "type": "text_delta", "contentIndex": 0, "delta": "Booked South." }),
                json!({ "type": "done", "usage": {} }),
            ],
        ),
        "POST /api/conversation/answer" => responder.json(200, &json!({ "ok": true, "id": "q-live", "summary": "South" })),
        _ => unexpected(responder),
    });
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let stdin = Stdin { reader: Box::new(Cursor::new("2\n")), is_tty: true };
    let _signals = SIGNALS.read().unwrap();
    let runtime = CliRuntime { env: &daemon.env, home: &daemon.dir, stdout: &mut stdout, stderr: &mut stderr, stdin, stdout_is_tty: true };
    let code = ghost_cli(&["say".into(), "book".into(), "the".into(), "boat".into()], runtime);
    let out = String::from_utf8(stdout).unwrap();
    let err = String::from_utf8(stderr).unwrap();
    assert_eq!((code, out.as_str()), (0, "Booked South.\n"));
    assert!(err.contains("Steps (0/1): Ask pier") && err.contains("▸ Ask pier"), "{err}");
    assert!(err.contains("Which pier?") && err.contains("✓ Answered: South"), "{err}");
    assert!(daemon.requests().contains(&sent("POST /api/conversation/answer", json!({ "id": "q-live", "text": "2" }))));
}

// The turn is the only request: nothing is listed first and no conversation is named, there being one.
#[test]
fn say_streams_text_reports_tool_activity_and_posts_the_prompt_alone() {
    let daemon = turn_daemon(success_events());
    let result = daemon.run(&["say", "hello", "there"]);
    assert_eq!((result.code, result.stdout.as_str(), result.stderr.as_str()), (0, "hello there\n", "$ pwd\nwhoami\n"));
    assert_eq!(daemon.requests(), [sent("POST /api/messages", json!({ "prompt": "hello there" }))]);
}

#[test]
fn say_prints_an_owner_commands_output_the_turns_whole_answer() {
    let daemon = turn_daemon(vec![
        json!({ "type": "start" }),
        json!({ "type": "tool_execution_start", "id": "bash-1", "toolName": "bash", "arguments": { "command": "ls" }, "cwd": "/home/owner" }),
        json!({ "type": "tool_execution_update", "id": "bash-1", "summary": "a" }),
        json!({ "type": "tool_execution_end", "id": "bash-1", "toolName": "bash", "isError": true, "summary": "a\nb\nls: c: No such file" }),
        json!({ "type": "done" }),
    ]);
    let result = daemon.run(&["say", "!ls"]);
    assert_eq!((result.code, result.stdout.as_str()), (0, "a\nb\nls: c: No such file\n"));
    assert!(!result.stderr.contains('✗'));
    assert_eq!(daemon.run(&["say", "!ls", "-q"]).stdout, "a\nb\nls: c: No such file\n");
}

#[test]
fn say_reports_a_failed_tool_and_the_other_secondary_lines() {
    let daemon = turn_daemon(vec![
        json!({ "type": "pass" }),
        json!({ "type": "owner_message", "text": "and another thing" }),
        json!({ "type": "thinking", "delta": "It should " }),
        json!({ "type": "thinking", "delta": "be there." }),
        json!({ "type": "tool_execution_start", "id": "1", "toolName": "bash", "arguments": { "command": "cat /x\nls /" } }),
        json!({ "type": "tool_execution_end", "id": "1", "toolName": "bash", "isError": true, "summary": "no such file", "output": "cat: /x: no such file\n(exit 1)\n" }),
        json!({ "type": "done" }),
    ]);
    let result = daemon.run(&["say", "go"]);
    assert_eq!(result.stdout, "and another thing\n");
    // Nothing is held back: the reasoning, the whole command, and all it printed.
    assert_eq!(result.stderr, "It should be there.\n$ cat /x\nls /\ncat: /x: no such file\n(exit 1)\n✗ bash\n");
    let quiet = daemon.run(&["say", "go", "-q"]);
    assert_eq!((quiet.code, quiet.stdout.as_str(), quiet.stderr.as_str()), (0, "", ""));
}

#[test]
fn say_prints_a_message_the_harness_took_mid_answer_as_a_paragraph_of_its_own() {
    let daemon = turn_daemon(vec![
        json!({ "type": "pass" }),
        json!({ "type": "text_start", "contentIndex": 0 }),
        json!({ "type": "text_delta", "contentIndex": 0, "delta": "Checking the pier." }),
        json!({ "type": "text_end", "contentIndex": 0 }),
        json!({ "type": "owner_message", "text": "And the ferry?" }),
        json!({ "type": "text_start", "contentIndex": 1 }),
        json!({ "type": "text_delta", "contentIndex": 1, "delta": "Both are open." }),
        json!({ "type": "done" }),
    ]);
    assert_eq!(daemon.run(&["say", "go"]).stdout, "Checking the pier.\n\nAnd the ferry?\n\nBoth are open.\n");
    // Only the answer, as before.
    assert_eq!(daemon.run(&["say", "go", "-q"]).stdout, "Checking the pier.\n\nBoth are open.\n");
}

#[test]
fn say_starts_each_text_block_on_its_own_paragraph() {
    let daemon = turn_daemon(vec![
        json!({ "type": "start" }),
        json!({ "type": "pass" }),
        json!({ "type": "text_start", "contentIndex": 0 }),
        json!({ "type": "text_delta", "contentIndex": 0, "delta": "I'll check the log." }),
        json!({ "type": "tool_execution_start", "id": "1", "toolName": "bash", "arguments": { "command": "tail log" } }),
        json!({ "type": "tool_execution_end", "id": "1", "toolName": "bash", "isError": false }),
        json!({ "type": "text_start", "contentIndex": 1 }),
        json!({ "type": "text_delta", "contentIndex": 1, "delta": "It failed at 3am." }),
        json!({ "type": "done" }),
    ]);
    assert_eq!(daemon.run(&["say", "why", "-q"]).stdout, "I'll check the log.\n\nIt failed at 3am.\n");
    assert_eq!(daemon.run(&["say", "why"]).stdout, "I'll check the log.\n\nIt failed at 3am.\n");
}

#[test]
fn say_prints_notice_events_on_stderr_and_keeps_stdout_prose_only() {
    let daemon = turn_daemon(vec![
        json!({ "type": "start" }),
        json!({ "type": "pass" }),
        json!({ "type": "text_start", "contentIndex": 0 }),
        json!({ "type": "text_delta", "contentIndex": 0, "delta": "Started the build." }),
        json!({ "type": "text_end", "contentIndex": 0 }),
        json!({ "type": "notice", "text": "cargo test finished", "detail": "ok: 12", "failed": false }),
        json!({ "type": "notice", "text": "lint failed", "failed": true }),
        json!({ "type": "text_start", "contentIndex": 1 }),
        json!({ "type": "text_delta", "contentIndex": 1, "delta": "Build passed; lint needs a fix." }),
        json!({ "type": "done" }),
    ]);
    let human = daemon.run(&["say", "ship"]);
    assert_eq!(human.code, 0);
    assert_eq!(human.stdout, "Started the build.\n\nBuild passed; lint needs a fix.\n");
    assert_eq!(human.stderr, "▸ cargo test finished\nok: 12\n✗ lint failed\n");

    let quiet = daemon.run(&["say", "ship", "-q"]);
    assert_eq!(quiet.code, 0);
    assert_eq!(quiet.stdout, "Started the build.\n\nBuild passed; lint needs a fix.\n");
    assert_eq!(quiet.stderr, "");
}

#[test]
fn say_stops_the_turn_in_ghostd_on_ctrl_c_and_exits_interrupted() {
    let _alone = SIGNALS.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (opened, stopped) = (Abort::new(), Abort::new());
    let (turn_open, stop_seen) = (opened.clone(), stopped.clone());
    let daemon = fake(move |request, responder| {
        if request.path == "/api/messages" {
            let mut stream = responder.event_stream().unwrap();
            stream.write(&format!("data: {}\n\n", json!({ "type": "start" }))).unwrap();
            turn_open.abort();
            assert!(stop_seen.wait(Duration::from_secs(20)));
            stream.write(&format!("data: {}\n\n", json!({ "type": "error", "reason": "aborted", "errorMessage": "Turn aborted." }))).unwrap();
        } else {
            responder.json(200, &json!({}));
            stop_seen.abort();
        }
    });
    let result = std::thread::scope(|scope| {
        let running = scope.spawn(|| run_unlocked(ghost_cli, &["say", "hold on"], &daemon.env, &daemon.dir, terminal()));
        // The stream is open, so the command's handler is in place: the signal sets its flag and kills nothing.
        assert!(opened.wait(Duration::from_secs(20)));
        // SAFETY: raises a signal this process is handling.
        unsafe { libc::raise(libc::SIGINT) };
        running.join().unwrap()
    });
    assert_eq!((result.code, result.stderr.as_str()), (130, "ghost: Turn aborted.\n"));
    assert_eq!(daemon.requests(), [sent("POST /api/messages", json!({ "prompt": "hold on" })), sent("POST /api/conversation/stop", json!({}))]);
}

#[test]
fn say_emits_every_event_as_one_json_line() {
    let daemon = turn_daemon(success_events());
    let result = daemon.run(&["say", "hello", "--json"]);
    assert_eq!((result.code, result.stderr.as_str()), (0, ""));
    assert_eq!(json_lines(&result.stdout), success_events());
}

#[test]
fn say_reads_piped_stdin() {
    let daemon = turn_daemon(success_events());
    assert_eq!(run_with(&["say", "-q"], &daemon.env, &daemon.dir, piped("from stdin")).code, 0);
    assert_eq!(posted(&daemon)["prompt"], "from stdin");
    assert_eq!(run_with(&["say", "-q", "-"], &daemon.env, &daemon.dir, piped("from a dash")).code, 0);
    assert_eq!(daemon.seen().last().unwrap().body.as_ref().unwrap()["prompt"], "from a dash");
    // A terminal is never waited on: no words and nothing piped is no message.
    assert_eq!(daemon.run(&["say"]).stderr, "ghost: Message text cannot be empty. Try: ghost say \"<message>\" (or pipe via stdin)\n");
}

#[test]
fn say_returns_one_for_an_error_event() {
    let failing = vec![json!({ "type": "start" }), json!({ "type": "error", "reason": "model", "errorMessage": "broken", "usage": {} })];
    let daemon = turn_daemon(failing.clone());
    let result = daemon.run(&["say", "hello"]);
    assert_eq!((result.code, result.stderr.as_str()), (1, "ghost: broken\n"));
    // JSON error events stay machine-readable, and the failure is still reported on stderr.
    let json = daemon.run(&["say", "hello", "--json"]);
    assert_eq!((json.code, json.stderr.as_str()), (1, "ghost: broken\n"));
    assert_eq!(json_lines(&json.stdout), failing);
}

#[test]
fn say_fails_a_stream_that_ends_without_a_terminal_event_or_is_refused() {
    let cut = turn_daemon(vec![json!({ "type": "text_delta", "delta": "half" })]).run(&["say", "hello"]);
    assert_eq!((cut.code, cut.stdout.as_str(), cut.stderr.as_str()), (1, "half", "ghost: turn stream ended without a terminal event\n"));
    let busy =
        fake(|_, responder| responder.json(409, &json!({ "error": { "code": "conversation_busy", "message": "A turn is already running." } })));
    let refused = busy.run(&["say", "hello"]);
    assert_eq!((refused.code, refused.stderr.as_str()), (6, "ghost: A turn is already running.\n"));
    let garbled = fake(|_, responder| responder.event_stream().unwrap().write("data: {not json\n\n").unwrap());
    let invalid = garbled.run(&["say", "hello"]);
    assert_eq!((invalid.code, invalid.stderr.as_str()), (1, "ghost: daemon sent invalid SSE JSON\n"));
}

// ── The daemon's verbs, its token, and a daemon that is gone ────────────

/// A daemon holding instructions, which checks the bearer token like ghostd.
fn guarded_daemon() -> Fake {
    let instructions = Mutex::new("# Casper\n".to_string());
    let daemon = fake(move |request, responder| {
        if request.authorization.as_deref() != Some(&format!("Bearer {}", "a".repeat(64))) {
            return responder.json(401, &json!({ "error": { "code": "unauthorized", "message": "Unauthorized." } }));
        }
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/instructions") => responder.json(200, &json!({ "body": *instructions.lock().unwrap() })),
            ("PUT", "/api/instructions") => {
                *instructions.lock().unwrap() = request.body.as_ref().unwrap()["body"].as_str().unwrap().to_string();
                responder.json(200, &json!({ "ok": true }));
            }
            _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "Not found." } })),
        }
    });
    write_token(&daemon.token_file(), 'a');
    daemon
}

#[test]
fn prints_and_replaces_the_instructions_through_its_verb() {
    let daemon = guarded_daemon();
    assert_eq!(daemon.run(&["instructions"]).stdout, "# Casper\n");
    let file = daemon.dir.join("instructions.md").display().to_string();
    std::fs::write(&file, "# Casper\n\nA quiet ghost.\n").unwrap();
    assert_eq!(daemon.run(&["instructions", "set", &file, "--json"]).stdout, "{\"ok\":true}\n");
    assert_eq!(daemon.run(&["instructions", "set", &file]).stdout, "Instructions replaced.\n");
    assert_eq!(daemon.run(&["instructions"]).stdout, "# Casper\n\nA quiet ghost.\n");

    let refused = daemon.run(&["stop"]);
    assert_eq!((refused.code, refused.stderr.as_str()), (5, "ghost: Not found.\n"));
}

#[test]
fn instructions_learn_runs_offline_validates_flags_and_persists_only_when_asked() {
    let dir = scratch();
    let data = dir.join("data");
    let state = dir.join("state");
    let conv_dir = data.join("ghost/conversation");
    std::fs::create_dir_all(&conv_dir).unwrap();
    let now = crate::clock::now_iso();
    let line = json!({ "type": "user", "at": now, "text": "Wrong tone — always keep replies short and direct." });
    std::fs::write(conv_dir.join(".conversation.jsonl"), format!("{line}\n")).unwrap();

    let nobody = refusing();
    let mut env = scratch_env(&dir, nobody.port);
    env.insert("XDG_DATA_HOME".into(), data.display().to_string());
    env.insert("XDG_STATE_HOME".into(), state.display().to_string());

    // Read-only default works offline (no daemon) and never writes cursor.
    let first = run_with(&["instructions", "learn", "--json"], &env, &dir, terminal());
    assert_eq!((first.code, first.stderr.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&first.stdout).unwrap();
    assert_eq!(parsed["cursorWritten"], json!(false));
    assert_eq!(parsed["signals"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["readiness"]["signalsTotal"], json!(1));
    assert_eq!(parsed["readiness"]["ready"], json!(false));
    assert_eq!(parsed["readiness"]["urgency"], json!("none"));
    assert_eq!(parsed["readiness"]["reason"], json!("insufficient_data"));
    assert!(!state.join("ghost/learn-cursor.json").exists());

    // `--min-signals 1` flips readiness to normal.
    let min_one = run_with(&["instructions", "learn", "--min-signals", "1", "--json"], &env, &dir, terminal());
    assert_eq!(min_one.code, 0);
    let parsed_min: Value = serde_json::from_str(&min_one.stdout).unwrap();
    assert_eq!(parsed_min["readiness"]["ready"], json!(true));
    assert_eq!(parsed_min["readiness"]["urgency"], json!("normal"));

    // `--reject` writes mode-0600 rejected_rules.jsonl and deduplicates cleanly.
    let rej1 = run_with(&["instructions", "learn", "--reject", "- Never use emojis!", "--json"], &env, &dir, terminal());
    assert_eq!((rej1.code, rej1.stderr.as_str()), (0, ""));
    let rej_json: Value = serde_json::from_str(&rej1.stdout).unwrap();
    assert_eq!(rej_json["written"], json!(true));
    assert_eq!(rej_json["rejectedRules"].as_array().unwrap().len(), 1);
    let rej_path = state.join("ghost/rejected_rules.jsonl");
    assert_eq!(std::fs::metadata(&rej_path).unwrap().permissions().mode() & 0o777, 0o600);

    let rej_dup = run_with(&["instructions", "learn", "--reject", "never use emojis"], &env, &dir, terminal());
    assert_eq!((rej_dup.code, rej_dup.stdout.as_str()), (0, "Already rejected (1 duplicate skipped).\n"));

    // `--advance` writes mode-0600 cursor; next run returns 0 signals.
    let adv = run_with(&["instructions", "learn", "--advance", "--json"], &env, &dir, terminal());
    assert_eq!(adv.code, 0);
    let adv_json: Value = serde_json::from_str(&adv.stdout).unwrap();
    assert_eq!(adv_json["cursorWritten"], json!(true));
    assert_eq!(adv_json["rejectedRules"].as_array().unwrap().len(), 1);
    assert_eq!(std::fs::metadata(state.join("ghost/learn-cursor.json")).unwrap().permissions().mode() & 0o777, 0o600);

    let after = run_with(&["instructions", "learn", "-q"], &env, &dir, terminal());
    assert_eq!((after.code, after.stdout.as_str()), (0, "0\n"));

    // Usage errors on invalid flags or arguments.
    for bad in [
        &["instructions", "learn", "extra"][..],
        &["instructions", "show", "--advance"][..],
        &["instructions", "learn", "--since", "not-a-date"][..],
        &["instructions", "learn", "--max", "0"][..],
        &["instructions", "learn", "--min-signals", "0"][..],
        &["instructions", "learn", "--reject", "   "][..],
    ] {
        let out = run_with(bad, &env, &dir, terminal());
        assert_eq!(out.code, 2, "{bad:?}: {}", out.stderr);
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn maps_a_wrong_token_to_exit_4_with_the_owner_hint() {
    let daemon = guarded_daemon();
    write_token(&daemon.token_file(), 'b');
    let result = daemon.run(&["instructions"]);
    let hint = format!("ghost: unauthorized; run `ghostd api-token` as the machine owner (token file: {})\n", daemon.token_file().display());
    assert_eq!((result.code, result.stderr), (4, hint));
    // Asked once, then once more with the token read again.
    assert_eq!(daemon.lines(), ["GET /api/instructions", "GET /api/instructions"]);
}

#[test]
fn re_reads_a_rotated_token_once_after_a_401() {
    let dir = scratch();
    let token_file = dir.join("rotated-token");
    write_token(&token_file, 'b');
    let rotate = token_file.clone();
    let daemon = fake(move |request, responder| {
        if request.authorization.as_deref() == Some(&format!("Bearer {}", "a".repeat(64))) {
            return responder.json(200, &json!({ "body": "# Casper\n" }));
        }
        write_token(&rotate, 'a');
        responder.json(401, &json!({ "error": { "code": "unauthorized", "message": "Unauthorized." } }));
    });
    let result = daemon.run_env(&["instructions", "-q"], &[("GHOSTD_API_TOKEN_FILE", token_file.to_str().unwrap())]);
    assert_eq!((result.code, result.stdout.as_str(), result.stderr.as_str()), (0, "# Casper\n", ""));
    assert_eq!(daemon.lines(), ["GET /api/instructions"; 2]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn maps_a_closed_daemon_to_exit_3_and_other_refusals_to_their_codes() {
    let gone = offline(&["status"], &[]);
    assert_eq!(gone.code, 3);
    assert!(gone.stderr.starts_with("ghost: cannot reach ghostd: "), "{}", gone.stderr);
    for (status, code) in [(403, 4), (404, 5), (409, 6), (400, 1), (500, 1)] {
        let refused = fake(move |_, responder| responder.json(status, &json!({ "error": { "code": "x", "message": "Refused." } }))).run(&["stop"]);
        assert_eq!((refused.code, refused.stderr.as_str()), (code, "ghost: Refused.\n"), "{status}");
    }
    let bare = fake(|_, responder| responder.empty(502)).run(&["stop"]);
    assert_eq!((bare.code, bare.stderr.as_str()), (1, "ghost: daemon returned HTTP 502\n"));
    let config = offline(&["status"], &[("GHOSTD_PORT", "70000")]);
    assert_eq!(config.code, 2);
    assert!(config.stderr.starts_with("ghost: invalid daemon configuration: Invalid port from GHOSTD_PORT"), "{}", config.stderr);
}

// ── A ghost on another machine ──────────────────────────────────────────

/// A ghost at another address, which takes a request for its owner's only when it carries no token (as its Serve
/// address takes a signed-in owner), and the client's environment: `GHOST_AT` names that address, while this
/// machine's own port answers nothing and its token file is one that cannot be read as a token.
fn elsewhere(handle: impl Fn(&Seen, Responder) + Send + Sync + 'static) -> (Fake, crate::client::tests::Refusing) {
    let mut there = fake(move |request, responder| match &request.authorization {
        Some(_) => responder.json(401, &json!({ "error": { "code": "unauthorized", "message": "Unauthorized." } })),
        None => handle(request, responder),
    });
    let nobody = refusing();
    there.env.insert("GHOST_AT".into(), format!("http://127.0.0.1:{}", there.server.address.port()));
    there.env.insert("GHOSTD_PORT".into(), nobody.port.to_string());
    std::fs::write(there.token_file(), "short\n").unwrap();
    (there, nobody)
}

// Every verb asks the ghost where `GHOST_AT` says it is, with no token; status leads with the address and marks
// what is about that machine, and a change that lands in a place there names the machine.
#[test]
fn a_ghost_on_another_machine_answers_every_verb_and_status_says_where_it_is() {
    let source = json!({ "commit": null, "root": null });
    let running = json!({ "version": "1.4.0", "source": source, "startedAt": "2026-10-28T12:40:53.000Z", "restartNeeded": true });
    let serve = json!({ "state": "off", "hostname": "box.tail.ts.net", "app": null, "command": SERVE_COMMAND, "problem": null });
    let (there, _nobody) = elsewhere(move |request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(200, &casper()),
        "GET /api/status" => responder.json(200, &running),
        "GET /api/remote" => responder.json(200, &serve),
        "GET /api/conversation" => responder.json(200, &empty_conversation()),
        "DELETE /api/conversation" => responder.json(200, &json!({ "ok": true })),
        "POST /api/messages" => events(responder, &success_events()),
        _ => unexpected(responder),
    });
    let (address, version) = (format!("http://127.0.0.1:{}", there.server.address.port()), crate::VERSION);
    let status = there.run(&["status"]);
    assert_eq!(
        (status.code, status.stdout.as_str(), status.stderr.as_str()),
        (
            0,
            format!(
                "ghost at       {address}\nghost          of dous on casper\nmodel          Inkling 2 Mini answers, on 127.0.0.1.\n\
                 notes          /home/owner/Documents/Notes (on 127.0.0.1)\nusage          — (on 127.0.0.1)\nversion        {version} (this machine)\n\
                 daemon version 1.4.0 (on 127.0.0.1)\ndaemon commit  unknown (on 127.0.0.1)\ndaemon source  packaged install (on 127.0.0.1)\n\
                 daemon started 2026-10-28T12:40:53.000Z (on 127.0.0.1)\n\
                 restart needed code on disk is newer than this daemon (ghost help self) (on 127.0.0.1)\n\
                 remote         off; on 127.0.0.1, turn on: {SERVE_COMMAND}\nconversation   empty\n"
            )
            .as_str(),
            ""
        )
    );
    let json: Value = serde_json::from_str(&there.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!((&json["daemon"], &json["machine"], json.get("tokenFile")), (&json!(address), &json!("127.0.0.1"), None));

    assert_eq!(there.run(&["new", "--yes"]).stdout, "Started over; the conversation so far is in Trash on 127.0.0.1.\n");
    // A turn streams from there as from here.
    let said = there.run(&["say", "hello"]);
    assert_eq!((said.code, said.stdout.as_str(), said.stderr.as_str()), (0, "hello there\n", "$ pwd\nwhoami\n"));
    assert!(there.seen().iter().all(|request| request.authorization.is_none()));

    // The config's key does what the variable does, and the variable wins over it: `local` is this machine's
    // daemon, which here is not running and whose token file cannot be used.
    std::fs::write(there.dir.join("config.json"), json!({ "ghost": address }).to_string()).unwrap();
    assert_eq!(there.run_env(&["status", "-q"], &[("GHOST_AT", "")]).stdout, "ok\n");
    let local = there.run_env(&["status"], &[("GHOST_AT", "local")]);
    assert_eq!(local.code, 2);
    assert!(local.stderr.starts_with("ghost: Token file "), "{}", local.stderr);
    let unusable = there.run_env(&["status"], &[("GHOST_AT", "not an address")]);
    assert_eq!(
        (unusable.code, unusable.stderr.as_str()),
        (2, "ghost: invalid daemon configuration: Invalid address from GHOST_AT: \"not an address\"\n")
    );
}

#[test]
fn a_ghost_on_another_machine_that_refuses_or_is_not_there_says_so_in_one_sentence() {
    let (there, nobody) = elsewhere(|_, responder| responder.json(401, &json!({ "error": { "code": "unauthorized", "message": "Unauthorized." } })));
    let address = format!("http://127.0.0.1:{}", there.server.address.port());
    for verb in [&["status"][..], &["say", "hello"], &["show"]] {
        let refused = there.run(verb);
        assert_eq!(
            (refused.code, refused.stdout.as_str(), refused.stderr.as_str()),
            (
                4,
                "",
                format!(
                    "ghost: the ghost at {address} refused this machine: it must be signed in to the same tailnet as the ghost's owner, and the ghost's machine must have Tailscale Serve on (`ghost status` there says how)\n"
                )
                .as_str()
            ),
            "{verb:?}"
        );
    }
    // Asked once each: there is no token to read again.
    assert_eq!(there.lines().len(), 3);
    let gone = format!("http://127.0.0.1:{}", nobody.port);
    let lost = there.run_env(&["status"], &[("GHOST_AT", &gone)]);
    assert_eq!(lost.code, 3);
    assert!(lost.stderr.starts_with(&format!("ghost: cannot reach the ghost at {gone}: ")), "{}", lost.stderr);
}

// ── ghost use ───────────────────────────────────────────────────────────

/// A `tailscale` on the run's PATH, and nothing else there, that prints `status` for whatever it is asked.
fn tailscale_on_path(daemon: &mut Fake, status: &Value) {
    let bin = daemon.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("tailscale"), format!("#!/bin/sh\nprintf '%s' '{status}'\n")).unwrap();
    std::fs::set_permissions(bin.join("tailscale"), std::fs::Permissions::from_mode(0o755)).unwrap();
    daemon.env.insert("PATH".into(), bin.display().to_string());
}

/// A ghost on another machine that takes its owner, on a machine of the client's with no daemon and no `GHOST_AT`.
fn another_machine(ghost: Value) -> (Fake, crate::client::tests::Refusing) {
    let (mut there, nobody) = elsewhere(move |request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(200, &ghost),
        "GET /api/conversation" => responder.json(200, &empty_conversation()),
        _ => responder.json(200, &json!({})),
    });
    there.env.remove("GHOST_AT");
    (there, nobody)
}

fn config_of(daemon: &Fake) -> Option<String> {
    std::fs::read_to_string(daemon.dir.join("config.json")).ok()
}

/// A run with someone at the terminal on both sides, who types `typed`.
fn run_at_a_terminal(daemon: &Fake, args: &[&str], typed: &str) -> Output {
    let _shared = SIGNALS.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let stdin = Stdin { reader: Box::new(Cursor::new(typed.to_string())), is_tty: true };
    let runtime = CliRuntime { env: &daemon.env, home: &daemon.dir, stdout: &mut stdout, stderr: &mut stderr, stdin, stdout_is_tty: true };
    let code = ghost_cli(&strings(args), runtime);
    Output { code, stdout: String::from_utf8(stdout).unwrap(), stderr: String::from_utf8(stderr).unwrap() }
}

// ── ghost model ─────────────────────────────────────────────────────────

// `ghost model list` queries `agy models` directly (and `ghost decide model list` runs in pure Rust).
#[test]
fn model_list_queries_agy_and_decide_list_runs_without_node() {
    let mut daemon = fake(|_, responder| responder.json(404, &json!({ "error": { "code": "not_found", "message": "Not found." } })));
    let bin = daemon.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_agy = bin.join("agy");
    std::fs::write(
        &fake_agy,
        "#!/bin/sh\nif [ \"$1\" = models ]; then\n  printf 'gemini-4-neon-high\\tGemini 4 Neon (High)\\nclaude-opus-5-5-high\\tClaude Opus 5.5 (High)\\n'\n  exit 0\nfi\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    daemon.env.insert("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display()));
    daemon.env.insert("GHOST_AGENT".to_string(), fake_agy.display().to_string());
    daemon.env.insert("GHOST_CLAUDE".to_string(), bin.join("missing-claude").display().to_string());
    daemon.env.insert("GHOST_CODEX".to_string(), bin.join("missing-codex").display().to_string());
    daemon.env.insert("LLAMA_BASE_URL".to_string(), "http://127.0.0.1:1".to_string());
    daemon.env.insert("LITERT_LM_BASE_URL".to_string(), "none".to_string());

    let listed = daemon.run(&["model", "list"]);
    assert_eq!(
        (listed.code, listed.stdout.as_str()),
        (
            0,
            "MODEL                 WHERE  NAME\ngemini-4-neon-high    cloud  Gemini 4 Neon (High)\nclaude-opus-5-5-high  cloud  Claude Opus 5.5 (High)\n"
        ),
        "{}",
        listed.stderr
    );
    assert_eq!(daemon.run(&["model", "list", "opus", "-q"]).stdout, "claude-opus-5-5-high\n");
    assert_eq!(
        serde_json::from_str::<Value>(&daemon.run(&["model", "list", "--json"]).stdout).unwrap(),
        json!({
            "models": [
                { "id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)", "where": "cloud", "runtime": "agy", "auth": "sub" },
                { "id": "claude-opus-5-5-high", "name": "Claude Opus 5.5 (High)", "where": "cloud", "runtime": "agy", "auth": "sub" },
            ]
        })
    );
    // Remote ghost refuses local `model list` cleanly.
    let refused = daemon.run_env(&["model", "list"], &[("GHOST_AT", "alarm.tail.ts.net")]);
    assert_eq!(refused.code, 2);
    assert!(refused.stderr.contains("on alarm"), "{}", refused.stderr);

    // Pure-Rust `ghost decide model list` surfaces `google/gemini-decision-2` whenever `GEMINI_API_KEY` is set.
    let dec = daemon.run_env(&["decide", "model", "list", "--json"], &[("GEMINI_API_KEY", "test-key"), ("LLAMA_BASE_URL", "http://127.0.0.1:1")]);
    assert_eq!(dec.code, 0, "{}", dec.stderr);
    let dec_json: Value = serde_json::from_str(&dec.stdout).unwrap();
    assert_eq!(dec_json["models"][0]["provider"], "google");
    assert_eq!(dec_json["models"][0]["model"], "gemini-decision-2");

    // Without local models or `agy` installed, `ghost model list` reports an empty list cleanly.
    daemon.env.remove("GHOST_AGENT");
    daemon.env.insert("PATH".to_string(), "/nonexistent".to_string());
    let none = daemon.run(&["model", "list"]);
    assert_eq!(none.code, 0);
    assert!(none.stdout.contains("No models found."), "{}", none.stdout);
    assert_eq!(daemon.run(&["model", "list", "-q"]).stdout, "");
}

// `ghost model`: what answers, in a sentence; choosing default or an `agy` model id.
#[test]
fn model_says_what_answers_and_switches_model_or_default() {
    let default_model = json!({ "where": "cloud", "name": "agy", "chosen": null });
    let pinned = json!({ "where": "cloud", "name": "Gemini 4 Neon (High)", "chosen": "gemini-4-neon-high" });
    let (def, pin) = (default_model.clone(), pinned.clone());
    let daemon = fake(move |request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(200, &json!({ "owner": "dous", "machine": "casper", "model": def })),
        "PUT /api/ghost/model" => {
            let chosen = request.body.as_ref().is_some_and(|body| body["model"] != "default");
            responder.json(200, &json!({ "model": if chosen { &pin } else { &def } }))
        }
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "Not found." } })),
    });
    let said = daemon.run(&["model"]);
    assert_eq!((said.code, said.stdout.as_str()), (0, "agy answers, a cloud model: every turn leaves this machine.\n"));
    assert_eq!(daemon.run(&["model", "-q"]).stdout, "cloud\n");
    assert_eq!(serde_json::from_str::<Value>(&daemon.run(&["model", "--json"]).stdout).unwrap(), json!({ "model": default_model }));

    let named = daemon.run(&["model", "gemini-4-neon-high"]);
    assert_eq!(
        (named.code, named.stdout.as_str()),
        (0, "Gemini 4 Neon (High) answers, a cloud model: every turn leaves this machine.\n"),
        "{}",
        named.stderr
    );
    assert_eq!(daemon.requests().last(), Some(&("PUT /api/ghost/model".to_string(), Some(json!({ "model": "gemini-4-neon-high" })))));
    let asked_of = daemon.requests().len();
    // Bare "cloud" and extra words outside `list` ask nothing.
    for wrong in [&["model", "cloud"][..], &["model", "default", "extra"][..]] {
        let unknown = daemon.run(wrong);
        assert_eq!((unknown.code, unknown.stdout.as_str()), (2, ""), "{wrong:?}");
    }
    assert!(daemon.run(&["model", "cloud"]).stderr.contains("`ghost model list`"));
    assert_eq!(daemon.requests().len(), asked_of);

    // Pinning local or agy sends `"local"` / `"agy"` verbatim.
    let local_pin = daemon.run(&["model", "local"]);
    assert_eq!(local_pin.code, 0, "{}", local_pin.stderr);
    assert_eq!(daemon.requests().last(), Some(&("PUT /api/ghost/model".to_string(), Some(json!({ "model": "local" })))));
    let agy_pin = daemon.run(&["model", "agy"]);
    assert_eq!(agy_pin.code, 0, "{}", agy_pin.stderr);
    assert_eq!(daemon.requests().last(), Some(&("PUT /api/ghost/model".to_string(), Some(json!({ "model": "agy" })))));

    // Back to automatic default (local if available, else agy).
    let back = daemon.run(&["model", "default"]);
    assert_eq!((back.code, back.stdout.as_str()), (0, "agy answers, a cloud model: every turn leaves this machine.\n"));
    assert_eq!(daemon.requests().last(), Some(&("PUT /api/ghost/model".to_string(), Some(json!({ "model": "default" })))));
    assert_eq!(daemon.run(&["model", "default", "-q"]).stdout, "");
}

#[test]
fn what_answers_is_one_sentence_that_says_when_a_turn_leaves_the_machine() {
    let answers = commands::answers;
    assert_eq!(answers(&json!({ "where": "local", "name": "Inkling" }), Some("alarm")), "Inkling answers, on alarm.");
    assert_eq!(
        answers(&json!({ "where": "cloud", "name": null, "chosen": "gemini-4-neon-high" }), Some("alarm")),
        "gemini-4-neon-high answers, a cloud model: every turn leaves alarm."
    );
    assert_eq!(
        answers(&json!({ "where": "cloud", "name": "Gemini 4 Neon (XHigh)", "tier": "Google AI Ultra", "context": 1_048_576 }), None),
        "Gemini 4 Neon (XHigh) (Google AI Ultra, 1M context) answers, a cloud model: every turn leaves this machine."
    );
    assert_eq!(
        answers(&json!(false), None),
        "No model answers on this machine: run `ghost setup` to sign in to Gemini, Claude, or ChatGPT or set up a local model."
    );
}

#[test]
fn model_order_lists_sets_and_resets_runtime_priority() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(
            200,
            &json!({
                "owner": "dous",
                "machine": "casper",
                "model": { "where": "cloud", "runtime": "agy", "name": "Gemini 4", "chosen": null },
                "modelOrder": ["agy", "claude", "codex", "local"],
                "runtimes": [
                    { "id": "agy", "available": true, "active": true, "exhausted": false, "remainingPercent": 58, "tier": "Google AI Ultra" },
                    { "id": "claude", "available": true, "active": false, "exhausted": true, "remainingPercent": 0, "tier": "Max 20x" },
                    { "id": "codex", "available": true, "active": false, "exhausted": false, "remainingPercent": 100, "tier": "Free" },
                    { "id": "local", "available": false, "active": false, "exhausted": false }
                ]
            }),
        ),
        "PUT /api/ghost/model-order" => {
            let body = request.body.clone().unwrap_or(Value::Null);
            let order = if body["order"] == "default" { json!(["agy", "claude", "codex", "local"]) } else { body["order"].clone() };
            responder.json(200, &json!({ "modelOrder": order, "model": { "where": "cloud", "name": "Claude", "chosen": null }, "runtimes": [] }))
        }
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "Not found." } })),
    });

    let listed = daemon.run(&["model", "order"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    assert!(listed.stdout.contains("active, 58% left, Google AI Ultra"), "{}", listed.stdout);
    assert!(listed.stdout.contains("quota exhausted, Max 20x"), "{}", listed.stdout);
    assert_eq!(daemon.run(&["model", "order", "-q"]).stdout, "agy\nclaude\ncodex\nlocal\n");

    let set = daemon.run(&["model", "order", "claude", "agy", "codex", "local"]);
    assert_eq!((set.code, set.stdout.as_str()), (0, "Model order set to claude → agy → codex → local.\n"), "{}", set.stderr);
    assert_eq!(
        daemon.requests().last(),
        Some(&("PUT /api/ghost/model-order".to_string(), Some(json!({ "order": ["claude", "agy", "codex", "local"] }))))
    );

    let comma = daemon.run(&["model", "order", "codex,claude"]);
    assert_eq!((comma.code, comma.stdout.as_str()), (0, "Model order set to codex → claude.\n"), "{}", comma.stderr);

    let reset = daemon.run(&["model", "order", "default"]);
    assert_eq!((reset.code, reset.stdout.as_str()), (0, "Model order set to agy → claude → codex → local.\n"), "{}", reset.stderr);
    assert_eq!(daemon.requests().last(), Some(&("PUT /api/ghost/model-order".to_string(), Some(json!({ "order": "default" })))));

    // Invalid or duplicate runtimes fail before contacting the daemon.
    for bad in [&["model", "order", "bogus"][..], &["model", "order", "agy", "agy"][..]] {
        let res = daemon.run(bad);
        assert_eq!(res.code, 2, "{bad:?}");
    }
}

// `ghost use <machine>`: a short name is looked up in Tailscale, the ghost there is asked, and only then is it saved;
// every verb after it goes there. `local`, or this machine's own name, is the way back.
#[test]
fn use_saves_the_ghost_on_a_named_machine_once_it_has_answered_and_local_takes_it_back() {
    use crate::ghosts::tests::{machine, status};
    let (mut there, _nobody) = another_machine(casper());
    let port = there.server.address.port();
    let by_name = format!("http://localhost:{port}");
    tailscale_on_path(&mut there, &status("laptop.tail.ts.net", &[machine(&by_name)]));

    let used = there.run(&["use", "localhost"]);
    assert_eq!((used.code, used.stdout.as_str(), used.stderr.as_str()), (0, "The ghost on localhost answers here now.\n", ""));
    assert_eq!(config_of(&there), Some(format!("{{\n  \"ghost\": \"{by_name}\"\n}}\n")));
    assert_eq!(std::fs::metadata(there.dir.join("config.json")).unwrap().permissions().mode() & 0o777, 0o600);
    // It was asked once, as its owner is: no token.
    assert_eq!((there.lines(), there.seen()[0].authorization.clone()), (vec!["GET /api/ghost".to_string()], None));
    // Every verb now goes there, with nothing in the environment saying so.
    assert_eq!(there.run(&["status", "-q"]).stdout, "ok\n");

    // This machine's own name, and `local`, are this machine's own ghost: the key goes, and no ghost is asked.
    let asked = there.lines().len();
    let back = there.run(&["use", "laptop"]);
    assert_eq!((back.code, back.stdout.as_str()), (0, "This machine's own ghost answers here now.\n"));
    assert_eq!(config_of(&there), Some("{}\n".to_string()));
    // An address needs no Tailscale. --json says where the ghost now is, and -q nothing.
    let numbered = format!("http://127.0.0.1:{port}");
    let json = there.run_env(&["use", &numbered, "--json"], &[("PATH", "/nonexistent")]);
    assert_eq!((json.code, json.stdout), (0, format!("{}\n", json!({ "ghost": numbered, "machine": "127.0.0.1" }))));
    assert_eq!(there.run(&["use", "local", "--json"]).stdout, "{\"ghost\":null,\"machine\":null}\n");
    let quiet = there.run(&["use", &numbered, "-q"]);
    assert_eq!((quiet.code, quiet.stdout.as_str(), quiet.stderr.as_str()), (0, "", ""));
    assert_eq!(there.lines().len(), asked + 2);
    // While `GHOST_AT` is set it still wins in that shell, and the command says so.
    let overridden = there.run_env(&["use", "local"], &[("GHOST_AT", "elsewhere.invalid")]);
    assert_eq!(
        (overridden.code, overridden.stdout.as_str(), overridden.stderr.as_str()),
        (0, "This machine's own ghost answers here now.\n", "ghost: GHOST_AT is set in this shell, and still says where the ghost is here.\n")
    );
}

// Whatever is wrong is one sentence that says which thing it was, with its own exit code, and nothing is written.
#[test]
fn use_writes_nothing_and_says_which_thing_failed() {
    use crate::ghosts::tests::{machine, status};
    let (mut there, nobody) = another_machine(json!({ "owner": "dous", "machine": "casper", "model": false }));
    let stranger = fake(|_, responder| responder.json(401, &json!({ "error": { "code": "unauthorized", "message": "Unauthorized." } })));
    let (no_model, gone, refusing) = (
        format!("http://127.0.0.1:{}", there.server.address.port()),
        format!("http://127.0.0.1:{}", nobody.port),
        format!("http://127.0.0.1:{}", stranger.server.address.port()),
    );
    tailscale_on_path(&mut there, &status("laptop.tail.ts.net", &[machine("alarm.tail.ts.net")]));
    let failed_with = |args: &[&str], extra: &[(&str, &str)]| {
        let result = there.run_env(args, extra);
        assert_eq!((result.stdout.as_str(), config_of(&there)), ("", None), "{args:?}");
        (result.code, result.stderr)
    };
    let failed = |args: &[&str]| failed_with(args, &[]);
    let (code, lost) = failed(&["use", &gone]);
    assert!(code == 3 && lost.starts_with(&format!("ghost: No ghost answers at {gone} (")) && lost.contains("), so nothing was saved: "), "{lost}");
    assert_eq!(
        failed(&["use", &refusing]),
        (
            4,
            format!(
                "ghost: The ghost at {refusing} does not take this machine for its owner's, so nothing was saved: sign this machine in to the Tailscale account that machine is on.\n"
            )
        )
    );
    assert_eq!(
        failed(&["use", &no_model]),
        (
            1,
            "ghost: The ghost on 127.0.0.1 has no model to answer with, so nothing was saved: run `ghost setup` there to install a local model or sign in to Gemini, Claude, or ChatGPT.\n"
                .to_string()
        )
    );
    assert_eq!(
        failed(&["use", "beelink"]),
        (1, "ghost: No machine on your tailnet is named \"beelink\" (`tailscale status` lists them).\n".to_string())
    );
    assert_eq!(failed(&["use", "bee/link"]).0, 2);
    assert_eq!(failed(&["use", "alarm", "beelink"]), (2, "ghost: Usage: ghost use [machine|local] [--json] [-q]\n".to_string()));
    // No Tailscale to look a short name up in: the full address still works, and the sentence says so.
    assert_eq!(
        failed_with(&["use", "alarm"], &[("PATH", "/nonexistent")]),
        (
            1,
            "ghost: Tailscale is not installed here, so \"alarm\" cannot be looked up: give the machine's full address (`ghost use alarm.<tailnet>.ts.net`).\n"
                .to_string()
        )
    );
    // A config that does not parse is left as it is.
    std::fs::write(there.dir.join("config.json"), "{ not json").unwrap();
    let broken = there.run(&["use", "local"]);
    assert!(
        broken.code == 1 && broken.stderr.starts_with("ghost: Nothing was saved: ") && broken.stderr.contains("is not valid JSON"),
        "{}",
        broken.stderr
    );
    assert_eq!(config_of(&there), Some("{ not json".to_string()));
}

// `ghost use`: the ghosts that answer on the owner's machines, this machine's own first, the one in use marked. Only
// someone at a terminal is asked to pick; a pipe, `--json` and `-q` get the list and nothing is changed.
#[test]
fn use_lists_the_ghosts_on_the_tailnet_and_a_terminal_picks_one_by_number() {
    use crate::ghosts::tests::{Machine, machine, status};
    // This machine's own daemon, which has a model, and another machine's ghost under two names.
    let mut here = fake(|request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(200, &casper()),
        _ => unexpected(responder),
    });
    let (there, nobody) = another_machine(casper());
    let port = there.server.address.port();
    let (by_name, numbered, off) =
        (format!("http://localhost:{port}"), format!("http://127.0.0.1:{port}"), format!("http://127.0.0.1:{}", nobody.port));
    let phone = Machine { os: "iOS", ..machine(&numbered) };
    tailscale_on_path(&mut here, &status("laptop.tail.ts.net", &[machine(&by_name), machine(&off), phone]));
    let listing = "1  laptop     this machine, in use\n2  localhost\n";

    let listed = here.run(&["use"]);
    assert_eq!((listed.code, listed.stdout.as_str(), listed.stderr.as_str()), (0, listing, ""));
    assert_eq!(here.run(&["use", "-q"]).stdout, "laptop\nlocalhost\n");
    let json: Value = serde_json::from_str(&here.run(&["use", "--json"]).stdout).unwrap();
    assert_eq!(
        json,
        json!({ "inUse": null, "ghosts": [
            { "machine": "laptop", "address": null, "here": true, "inUse": true },
            { "machine": "localhost", "address": by_name, "here": false, "inUse": false },
        ] })
    );
    // A terminal on one side only is not someone to ask, and neither are --json and -q at one.
    assert_eq!(run_with(&["use"], &here.env, &here.dir, piped("2\n")).stdout, listing);
    assert_eq!(run_at_a_terminal(&here, &["use", "-q"], "2\n").stdout, "laptop\nlocalhost\n");
    assert!(run_at_a_terminal(&here, &["use", "--json"], "2\n").stdout.ends_with("}\n"));
    assert_eq!(config_of(&here), None);

    // At a terminal: Enter changes nothing, a number that is not listed is refused, and a number is that ghost.
    let ask = "Number to use (Enter changes nothing): ";
    let kept = run_at_a_terminal(&here, &["use"], "\n");
    assert_eq!((kept.code, kept.stdout, config_of(&here)), (0, format!("{listing}{ask}"), None));
    let wrong = run_at_a_terminal(&here, &["use"], "3\n");
    assert_eq!((wrong.code, wrong.stderr.as_str(), config_of(&here)), (2, "ghost: \"3\" is not a number from 1 to 2; nothing was changed.\n", None));
    let picked = run_at_a_terminal(&here, &["use"], "2\n");
    assert_eq!((picked.code, picked.stdout), (0, format!("{listing}{ask}The ghost on localhost answers here now.\n")));
    assert_eq!(config_of(&here), Some(format!("{{\n  \"ghost\": \"{by_name}\"\n}}\n")));
    // The mark has moved, and the first is the way back.
    assert_eq!(here.run(&["use"]).stdout, "1  laptop     this machine\n2  localhost  in use\n");
    let back = run_at_a_terminal(&here, &["use"], "1\n");
    assert!(back.stdout.ends_with("This machine's own ghost answers here now.\n"), "{}", back.stdout);
    assert_eq!(config_of(&here), Some("{}\n".to_string()));

    // One in use that does not answer is not in the list, and the list says so.
    std::fs::write(here.dir.join("config.json"), json!({ "ghost": off }).to_string()).unwrap();
    assert_eq!(here.run(&["use"]).stdout, format!("1  laptop     this machine\n2  localhost\nIn use: the ghost at {off}, which does not answer.\n"));
}

#[test]
fn use_says_when_no_ghost_answers_and_when_tailscale_cannot_be_asked() {
    use crate::ghosts::tests::status;
    // No daemon here, and no other machine: nothing to list, said in a sentence (and not under -q).
    let (mut there, _nobody) = another_machine(casper());
    tailscale_on_path(&mut there, &status("laptop.tail.ts.net", &[]));
    let none = there.run(&["use"]);
    assert_eq!(
        (none.code, none.stdout.as_str()),
        (0, "No ghost answers on your tailnet.\nIn use: this machine's own ghost, which does not answer.\n")
    );
    assert_eq!(there.run(&["use", "-q"]).stdout, "");
    assert_eq!(there.run(&["use", "--json"]).stdout, "{\"inUse\":null,\"ghosts\":[]}\n");
    // With no one to pick from, a terminal is asked nothing.
    assert_eq!(run_at_a_terminal(&there, &["use"], "1\n").stdout, none.stdout);

    // Not signed in, and not installed: one sentence, which says what still works.
    let mut signed_out = status("laptop.tail.ts.net", &[]);
    signed_out["BackendState"] = json!("NeedsLogin");
    tailscale_on_path(&mut there, &signed_out);
    let rest = ", so the ghosts on your tailnet cannot be listed; `ghost use <address>` still works.\n";
    for flags in [&["use"][..], &["use", "--json"]] {
        let result = there.run(flags);
        assert_eq!((result.code, result.stdout.as_str(), result.stderr), (1, "", format!("ghost: Tailscale is not signed in here{rest}")));
    }
    let missing = there.run_env(&["use"], &[("PATH", "/nonexistent")]);
    assert_eq!((missing.code, missing.stderr), (1, format!("ghost: Tailscale is not installed here{rest}")));
    assert!(there.lines().is_empty());
    assert_eq!(config_of(&there), None);
}

#[test]
fn a_control_request_times_out_at_its_deadline() {
    let control = Duration::from_millis(100);
    let daemon = fake(move |_, responder| {
        std::thread::sleep(control * 4);
        responder.json(200, &json!({ "stopped": true }));
    });
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let runtime =
        CliRuntime { env: &daemon.env, home: &daemon.dir, stdout: &mut stdout, stderr: &mut stderr, stdin: terminal(), stdout_is_tty: false };
    assert_eq!(super::run(&strings(&["stop"]), runtime, control), 3);
    let err_out = String::from_utf8(stderr).unwrap();
    assert!(err_out.starts_with("ghost: cannot reach ghostd: the request timed out. Try: "), "{err_out}");
}

#[test]
fn what_the_model_was_asked_is_one_line_with_the_cached_share_and_the_cost() {
    use super::commands::spent;
    assert_eq!(spent(&json!({ "requests": 0 })), "nothing asked of the model since ghostd started");
    assert_eq!(
        spent(&json!({ "requests": 12, "input": 20_000, "cacheRead": 1_290_000, "cacheWrite": 412, "output": 4_200, "cost": 0.414 })),
        "12 requests since ghostd started: 1,310,412 tokens in (1,290,000 from cache), 4,200 out, $0.41"
    );
    assert_eq!(spent(&json!({ "requests": 1, "input": 900, "output": 30 })), "1 request since ghostd started: 900 tokens in (0 from cache), 30 out");
}

#[test]
fn decide_cli_manages_decision_model_and_rejects_retired_classification_flags() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "GET /api/ghost" => responder.json(
            200,
            &json!({
                "owner": "dous",
                "machine": "casper",
                "model": { "where": "cloud", "name": "Gemini 4 Neon", "chosen": "gemini-4-neon-high" },
                "decisionModel": { "where": "cloud", "name": "Gemini Decision 2", "chosen": "google/gemini-decision-2" },
                "notes": { "path": "/notes" },
                "usage": { "requests": 0, "input": 0, "cacheRead": 0, "cacheWrite": 0, "output": 0, "cost": 0.0 }
            }),
        ),
        "GET /api/remote" => responder.json(200, &json!({ "state": "off", "app": { "origin": "https://summonghost.com", "url": null } })),
        "GET /api/status" => responder.json(
            200,
            &json!({ "version": "0.19.1", "source": { "commit": "abc", "root": null }, "startedAt": "2026-12-10T00:00:00Z", "restartNeeded": false }),
        ),
        "GET /api/conversation" => responder.json(200, &empty_conversation()),
        "PUT /api/ghost/decision-model" => {
            let model = request.body.as_ref().and_then(|b| b["model"].as_str()).unwrap_or("");
            if model == "local" {
                responder.json(200, &json!({ "decisionModel": false }))
            } else {
                responder.json(200, &json!({ "decisionModel": { "where": "cloud", "name": "Gemini Decision 2", "chosen": model } }))
            }
        }
        _ => unexpected(responder),
    });

    // `ghost status` includes the decision model line and JSON field.
    let status = daemon.run(&["status"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert!(status.stdout.contains("decision model Gemini Decision 2 classifies decisions, a cloud model"), "{}", status.stdout);
    let status_json: Value = serde_json::from_str(&daemon.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(status_json["decisionModel"]["chosen"], "google/gemini-decision-2");

    // `ghost decide model` shows, switches, and resets.
    assert!(daemon.run(&["decide", "model"]).stdout.contains("Gemini Decision 2 classifies decisions"));
    assert_eq!(daemon.run(&["decide", "model", "-q"]).stdout, "cloud\n");
    let set = daemon.run(&["decide", "model", "google/gemini-decision-2"]);
    assert_eq!(set.code, 0);
    assert!(set.stdout.contains("Gemini Decision 2 classifies decisions"));
    let reset = daemon.run(&["decide", "model", "local"]);
    assert_eq!(reset.code, 0);
    assert!(reset.stdout.contains("No decision model"));

    // Retired ad-hoc classification flags and invalid usage fail offline with exit 2.
    assert_eq!(daemon.run(&["decide"]).code, 2);
    assert_eq!(daemon.run(&["decide", "--batch"]).code, 2);
    assert_eq!(daemon.run(&["decide", "--spec", "spec.json"]).code, 2);
    assert_eq!(daemon.run(&["decide", "--question", "Pick?", "--choice", "a=1", "--choice", "b=2", "--state", "{}"]).code, 2);
    assert_eq!(daemon.run(&["decide", "model", "bad"]).code, 2);
    assert_eq!(daemon.run(&["decide", "--overrides-only"]).code, 2);
    assert_eq!(daemon.run(&["decide", "model", "--clear"]).code, 2);
}

#[test]
fn decide_audit_cli_summarizes_exports_overrides_only_mode_0600_and_clears() {
    use std::os::unix::fs::PermissionsExt;

    let entries = json!([
        {
            "id": "audit0000001",
            "at": 1765000001000_i64,
            "lane_id": "main",
            "prompt": "Explain Rust pinning",
            "candidates": [
                {
                    "id": "main",
                    "first_user": "Check Lisbon flight",
                    "last_user": "Check Lisbon flight",
                    "last_assistant": "Leaves 19:20.",
                    "running": false,
                    "on_screen": true,
                    "age_secs": 20,
                    "route": "local"
                }
            ],
            "force_new": false,
            "can_route_runtime": true,
            "need_lane": true,
            "need_route": true,
            "model": "ghost-decision-0.8b",
            "lane_probs": { "main": 0.62, "new": 0.38 },
            "route_probs": { "cloud": 0.91, "local": 0.09 },
            "chosen_lane": "main",
            "chosen_route": "cloud",
            "outcome": "override_lane",
            "override_reason": "resend_aside",
            "override_target": "new",
            "outcome_at": 1765000020000_i64
        },
        {
            "id": "audit0000002",
            "at": 1765000000000_i64,
            "lane_id": "main",
            "prompt": "Write a lock-free ring buffer",
            "candidates": [],
            "force_new": false,
            "can_route_runtime": true,
            "need_lane": false,
            "need_route": true,
            "model": "ghost-decision-0.8b",
            "route_probs": { "cloud": 0.96, "local": 0.04 },
            "chosen_lane": "main",
            "chosen_route": "cloud"
        }
    ]);

    let daemon = fake(move |request, responder| match request.line().as_str() {
        "GET /api/decide/audit" => responder.json(200, &json!({ "total": 2, "entries": entries })),
        "DELETE /api/decide/audit" => responder.json(200, &json!({ "ok": true, "cleared": 2 })),
        _ => unexpected(responder),
    });

    let summary = daemon.run(&["decide", "audit"]);
    assert_eq!(summary.code, 0, "{}", summary.stderr);
    assert!(summary.stdout.contains("Lane routing audit: 2 routed"), "{}", summary.stdout);
    assert!(summary.stdout.contains("1 overrides: 1 lane, 0 route"), "{}", summary.stdout);
    assert!(summary.stdout.contains("override_lane"), "{}", summary.stdout);

    let export_ov = daemon.dir.join("lanes-overrides.jsonl");
    let res_ov = daemon.run(&["decide", "audit", "--overrides-only", "--export", export_ov.to_str().unwrap(), "--json"]);
    assert_eq!(res_ov.code, 0, "{}", res_ov.stderr);
    let parsed_ov: Value = serde_json::from_str(&res_ov.stdout).unwrap();
    assert_eq!(parsed_ov["total"], 2);
    assert_eq!(parsed_ov["overrides"], 1);
    assert_eq!(parsed_ov["export"]["rows"], 1);
    assert_eq!(parsed_ov["export"]["overrides"], 1);
    assert_eq!(std::fs::metadata(&export_ov).unwrap().permissions().mode() & 0o777, 0o600);

    let lines: Vec<Value> = std::fs::read_to_string(&export_ov).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["task"], "lanes");
    assert_eq!(lines[0]["track"], "lanes");
    assert!(lines[0]["state"].is_string());
    assert!(lines[0]["questions"]["lane"].is_object());
    assert!(lines[0]["questions"]["route"].is_object());
    assert_eq!(lines[0]["owner_outcome"], "override_lane");
    assert_eq!(lines[0]["label_source"], "owner_override");
    assert_eq!(lines[0]["targets"]["lane"]["new"], 0.9);
    assert_eq!(lines[0]["targets"]["route"]["cloud"], 0.91);
    assert_eq!(lines[0]["targets"]["route"]["local"], 0.09);

    // Exporting without --overrides-only includes all routed entries.
    let export_all = daemon.dir.join("lanes-all.jsonl");
    let res_all = daemon.run(&["decide", "audit", "--export", export_all.to_str().unwrap(), "-q"]);
    assert_eq!((res_all.code, res_all.stdout.as_str()), (0, "2\n"), "{}", res_all.stderr);
    assert_eq!(std::fs::read_to_string(&export_all).unwrap().lines().count(), 2);

    // Clear resets the ring buffer.
    let cleared = daemon.run(&["decide", "audit", "--clear"]);
    assert_eq!((cleared.code, cleared.stdout.as_str()), (0, "Cleared 2 lane-routing audit entries.\n"), "{}", cleared.stderr);

    // Invalid flag combinations fail offline with exit 2.
    assert_eq!(daemon.run(&["decide", "audit", "--clear", "--overrides-only"]).code, 2);
    assert_eq!(daemon.run(&["decide", "audit", "--batch"]).code, 2);
    assert_eq!(daemon.run(&["decide", "audit", "extra"]).code, 2);
}

#[test]
fn lane_and_targeted_stop_cli_round_trip() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "GET /api/conversation" => responder.json(
            200,
            &json!({
                "activeLanes": [{ "lane": "l2", "asked": "Refactor auth", "doing": "Running tests" }],
                "openLanes": [{ "lane": "main", "title": "Flights", "preview": "ANA tomorrow", "unread": false, "failed": false }]
            }),
        ),
        "POST /api/conversation/stop" => responder.json(200, &json!({ "stopped": true })),
        "POST /api/conversation/lanes/close" => responder.json(200, &json!({ "ok": true, "lane": "main", "closed": true })),
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "No." } })),
    });

    let listed = daemon.run(&["lane"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    assert!(listed.stdout.contains("Refactor auth") && listed.stdout.contains("Flights"), "{}", listed.stdout);
    assert_eq!(daemon.run(&["stop", "--lane", "l2", "-q"]).code, 0);
    assert_eq!(daemon.run(&["lane", "close", "main", "-q"]).code, 0);
    assert_eq!(daemon.run(&["lane", "close", "main", "--stop", "-q"]).code, 0);
    assert_eq!(daemon.run(&["lane", "close", "main", "--reopen", "-q"]).code, 0);
    assert_eq!(daemon.run(&["lane", "close", "main", "--no-handoff"]).code, 2);
    assert_eq!(daemon.run(&["lane", "close", "main", "--reopen", "--stop"]).code, 2);
    assert_eq!(daemon.run(&["lane", "handoff", "main"]).code, 2);

    let reqs = daemon.requests();
    assert!(reqs.contains(&sent("POST /api/conversation/stop", json!({ "lane": "l2" }))));
    assert!(reqs.contains(&sent("POST /api/conversation/lanes/close", json!({ "lane": "main" }))));
    assert!(reqs.contains(&sent("POST /api/conversation/lanes/close", json!({ "lane": "main", "stop": true }))));
    assert!(reqs.contains(&sent("POST /api/conversation/lanes/close", json!({ "lane": "main", "reopen": true }))));
}

#[test]
fn show_lane_renders_full_markdown_transcript_and_live_in_flight_work() {
    let daemon = fake(|request, responder| match (request.line().as_str(), request.query.as_str()) {
        ("GET /api/conversation/transcript", "lane=l2&view=messages&tail=1&limit=10") => responder.json(
            200,
            &json!({
                "lane": "l2",
                "total": 1,
                "offset": 0,
                "truncated": false,
                "messages": [
                    { "role": "user", "lane": "l2", "content": [{ "type": "text", "text": "Send from my Bali WhatsApp" }] }
                ],
                "active": {
                    "lane": "l2",
                    "asked": "Send from my Bali WhatsApp",
                    "doing": "Asking you",
                    "parts": [
                        {
                            "type": "toolCall",
                            "id": "c1",
                            "name": "bash",
                            "arguments": { "command": "wacli chats --limit 5" },
                            "output": "+628174194763 Made"
                        },
                        {
                            "type": "toolCall",
                            "id": "c2",
                            "name": "ask_question",
                            "arguments": {},
                            "running": true
                        }
                    ],
                    "drafts": [
                        { "app": "wacli", "id": "d1", "title": "Made (+628174194763)", "text": "Available at 3:30pm?" }
                    ],
                    "question": {
                        "id": "q1",
                        "text": "Send this WhatsApp message?",
                        "questions": [{
                            "id": "q1",
                            "text": "Send this WhatsApp message?",
                            "options": [
                                { "value": "1", "label": "(Recommended) Send as written" },
                                { "value": "2", "label": "Cancel" }
                            ]
                        }]
                    },
                    "followUp": ["Also log it in Review.md"]
                }
            }),
        ),
        ("GET /api/conversation", "") => responder.json(
            200,
            &json!({
                "activeLanes": [{
                    "lane": "l2",
                    "asked": "Send from my Bali WhatsApp",
                    "doing": "Asking you",
                    "question": { "id": "q1", "text": "Send this WhatsApp message?" }
                }],
                "openLanes": []
            }),
        ),
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "No." } })),
    });

    let shown = daemon.run(&["show", "--lane", "l2", "--limit", "10"]);
    assert_eq!(shown.code, 0, "{}", shown.stderr);
    assert!(shown.stdout.contains("**you:**\n\nSend from my Bali WhatsApp"), "{}", shown.stdout);
    assert!(shown.stdout.contains("**ghost (working — Asking you):**"), "{}", shown.stdout);
    assert!(shown.stdout.contains("$ wacli chats --limit 5\n+628174194763 Made"), "{}", shown.stdout);
    assert!(shown.stdout.contains("> ⚙ Asking you (running)"), "{}", shown.stdout);
    assert!(shown.stdout.contains("> Draft (wacli · Made (+628174194763)):") && shown.stdout.contains("Available at 3:30pm?"), "{}", shown.stdout);
    assert!(shown.stdout.contains("> ⚙ Open question: Send this WhatsApp message?"), "{}", shown.stdout);
    assert!(shown.stdout.contains(">   1. (Recommended) Send as written"), "{}", shown.stdout);
    assert!(shown.stdout.contains("> Queued follow-ups: Also log it in Review.md"), "{}", shown.stdout);

    // Invalid lane id fails cleanly offline with exit 2.
    assert_eq!(daemon.run(&["show", "--lane", "bad lane"]).code, 2);

    // `ghost lane` surfaces `asking` state and the open question text when a thread is paused on `ask_question`.
    let listed = daemon.run(&["lane"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    assert!(listed.stdout.contains("asking") && listed.stdout.contains("Asking you: Send this WhatsApp message?"), "{}", listed.stdout);
}

#[test]
fn say_cross_lane_passes_provenance_and_no_wait_detaches_on_start() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "POST /api/conversation/queue" => {
            responder.json(409, &json!({ "error": { "code": "conversation_not_streaming", "message": "No turn is running." } }))
        }
        "POST /api/messages" => responder.json(200, &json!({ "started": true, "lane": "l2" })),
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "No." } })),
    });

    // Self-lane synchronous call without `--follow-up` is rejected offline before deadlocking.
    let self_call = daemon.run_env(&["say", "--lane", "l3", "oops"], &[("GHOST_LANE", "l3")]);
    assert_eq!(self_call.code, 2, "{}", self_call.stderr);
    assert!(self_call.stderr.contains("Already running on lane l3"), "{}", self_call.stderr);

    // Cross-lane `--steer --no-wait` from `GHOST_LANE=l3` to idle `l2` attaches `[From thread l3]`, `fromLane`,
    // falls back from queue to `/api/messages` with `queueIfBusy: true`, and returns immediately on `started`.
    let passed = daemon.run_env(&["say", "--lane", "l2", "--steer", "--no-wait", "Mover number is +628174194763"], &[("GHOST_LANE", "l3")]);
    assert_eq!(passed.code, 0, "{}", passed.stderr);
    assert_eq!(passed.stdout, "Started on lane l2.\n");
    assert_eq!(passed.stderr, "");

    let reqs = daemon.requests();
    assert!(reqs.contains(&sent(
        "POST /api/conversation/queue",
        json!({ "text": "[From thread l3] Mover number is +628174194763", "lane": "l2", "fromLane": "l3" }),
    )));
    assert!(reqs.contains(&sent(
        "POST /api/messages",
        json!({
            "prompt": "[From thread l3] Mover number is +628174194763",
            "lane": "l2",
            "fromLane": "l3",
            "queueIfBusy": true,
        }),
    )));
}

#[test]
fn say_lane_disambiguation_and_lane_list_closed_filters() {
    let daemon = fake(|request, responder| match (request.line().as_str(), request.query.as_str()) {
        ("GET /api/conversation", "closed=1") => responder.json(
            200,
            &json!({
                "activeLanes": [],
                "openLanes": [{ "lane": "l2", "title": "Active thread", "preview": "Still open", "unread": false, "failed": false }],
                "closedLanes": [{ "lane": "main", "title": "Old flights", "preview": "Done", "unread": false, "failed": false }]
            }),
        ),
        ("POST /api/messages", _) => {
            let body = request.body.as_ref().unwrap();
            events(
                responder,
                &[
                    json!({ "type": "text_delta", "delta": "Picked!" }),
                    json!({ "type": "done", "lane": body.get("lane").and_then(Value::as_str).unwrap_or("l2") }),
                ],
            );
        }
        _ => responder.json(404, &json!({ "error": { "code": "not_found", "message": "No." } })),
    });

    // `ghost lane list --closed` and `--all` pass `closed=1` and filter appropriately.
    let closed_only = daemon.run(&["lane", "list", "--closed"]);
    assert_eq!(closed_only.code, 0, "{}", closed_only.stderr);
    assert!(closed_only.stdout.contains("Old flights"), "{}", closed_only.stdout);
    assert!(!closed_only.stdout.contains("Active thread"), "{}", closed_only.stdout);

    let all_lanes = daemon.run(&["lane", "list", "--all"]);
    assert_eq!(all_lanes.code, 0, "{}", all_lanes.stderr);
    assert!(all_lanes.stdout.contains("Active thread") && all_lanes.stdout.contains("Old flights"), "{}", all_lanes.stdout);
    assert_eq!(daemon.run(&["lane", "list", "--all", "--closed"]).code, 2);

    // `ghost say --lane l2` targets the lane directly; plain TTY `ghost say` sends directly without `confirmAmbiguous`.
    let pinned = daemon.run(&["say", "--lane", "l2", "check this"]);
    assert_eq!(pinned.code, 0, "{}", pinned.stderr);
    assert_eq!(pinned.stdout, "Picked!\n");
    assert_eq!(daemon.run(&["say", "--lane", "l2", "--aside", "nope"]).code, 2);

    let tty_in = Stdin { reader: Box::new(Cursor::new(String::new())), is_tty: true };
    let plain = run_with_tty(&["say", "what about tomorrow?"], &daemon.env, &daemon.dir, tty_in);
    assert_eq!(plain.code, 0, "{}", plain.stderr);
    assert_eq!(plain.stdout, "Picked!\n");

    let reqs = daemon.requests();
    assert!(reqs.contains(&sent("POST /api/messages", json!({ "prompt": "check this", "lane": "l2" }))));
    assert!(reqs.contains(&sent("POST /api/messages", json!({ "prompt": "what about tomorrow?" }))));
}

#[test]
fn world_cli_manages_map_skills_run_passthrough_and_verify_offline() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let nobody = refusing();
    let mut env = scratch_env(&dir, nobody.port);
    env.insert("PATH".to_string(), std::env::var("PATH").unwrap_or_default());
    let map_src = dir.join("map-in.json");
    std::fs::write(&map_src, r#"{"apps":["sh"],"quirks":{"hey":"move --to feed"}}"#).unwrap();

    let set = run_with(&["world", "map", "set", &map_src.display().to_string()], &env, &dir, terminal());
    assert_eq!(set.code, 0, "{}", set.stderr);
    let shown_map = run_with(&["world", "map"], &env, &dir, terminal());
    assert_eq!(shown_map.code, 0, "{}", shown_map.stderr);
    assert!(shown_map.stdout.contains("move --to feed"), "{}", shown_map.stdout);

    let skill_path = dir.join(".local/share/ghost/world/skills/demo");
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    std::fs::write(
        &skill_path,
        "#!/bin/sh\n# when: Demo check\n# safety: read-only\nif [ \"$1\" = \"--check\" ]; then echo 'ok'; exit 0; fi\nprintf 'args=%s\\n' \"$*\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&skill_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Flags pass through directly to the skill without needing `--`.
    let ran = run_with(&["world", "run", "demo", "--apply", "foo"], &env, &dir, terminal());
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, "args=--apply foo\n");

    let overview = run_with(&["world", "--json"], &env, &dir, terminal());
    assert_eq!(overview.code, 0, "{}", overview.stderr);
    assert!(overview.stdout.contains("\"demo\""), "{}", overview.stdout);
    assert_eq!(run_with(&["world", "-q"], &env, &dir, terminal()).stdout, "demo\n");
    let hidden_show = run_with(&["world", "show"], &env, &dir, terminal());
    assert_eq!(hidden_show.code, 2);
    assert!(hidden_show.stderr.contains("Try: ghost world"), "{}", hidden_show.stderr);

    let verified = run_with(&["world", "verify", "--json"], &env, &dir, terminal());
    assert_eq!(verified.code, 0, "{}", verified.stderr);
    assert!(verified.stdout.contains("\"ok\":true") || verified.stdout.contains("\"ok\": true"), "{}", verified.stdout);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn setup_cli_reports_status_plans_configures_google_decision_and_removes_local_offline() {
    let dir = scratch();
    let nobody = refusing();
    let mut env = scratch_env(&dir, nobody.port);
    // Keep PATH isolated so local host binaries never interfere with this offline test.
    env.insert("PATH".into(), dir.join("empty-bin").display().to_string());
    env.insert("LLAMA_BASE_URL".into(), format!("http://127.0.0.1:{}", nobody.port));
    env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", nobody.port));
    env.insert("LITERT_LM_BASE_URL".into(), "off".into());

    // `--status --json` works without ghostd running and emits hardware + recommendations.
    let status = run_with(&["setup", "--status", "--json"], &env, &dir, terminal());
    assert_eq!(status.code, 0, "{}", status.stderr);
    let parsed: Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(parsed["ready"], false);
    assert_eq!(parsed["daemonRunning"], false);
    assert!(parsed["hardware"]["ramGib"].as_f64().is_some());
    assert!(parsed["recommended"]["decision"]["id"].is_string());

    // `--plan --local --json` previews Gemma 4 E2B without writing files, and rejects retired Qwen3-4B / Gemma 4 E4B.
    let plan = run_with(&["setup", "--local", "--local-model", "ghost-agent-e2b", "--plan", "--json"], &env, &dir, terminal());
    assert_eq!(plan.code, 0, "{}", plan.stderr);
    let plan_json: Value = serde_json::from_str(&plan.stdout).unwrap();
    let steps = plan_json["plan"]["steps"].as_array().unwrap();
    assert!(steps.iter().any(|s| s["kind"] == "install_local_chat" && s["id"] == "ghost-agent-e2b"), "{plan_json}");
    assert!(!dir.join("config.json").exists(), "--plan must not mutate config");
    assert_ne!(run_with(&["setup", "--local", "--local-model", "ghost-agent-4b", "--plan"], &env, &dir, terminal()).code, 0);
    assert_ne!(run_with(&["setup", "--local", "--local-model", "ghost-agent-e4b", "--plan"], &env, &dir, terminal()).code, 0);
    if parsed["hardware"]["ramGib"].as_f64().unwrap_or(0.0) >= 7.0 {
        let default_plan = run_with(&["setup", "--local", "--plan", "--json"], &env, &dir, terminal());
        assert_eq!(default_plan.code, 0, "{}", default_plan.stderr);
        let default_json: Value = serde_json::from_str(&default_plan.stdout).unwrap();
        let default_steps = default_json["plan"]["steps"].as_array().unwrap();
        assert!(default_steps.iter().any(|s| s["kind"] == "install_local_chat" && s["id"] == "ghost-agent-e2b"), "{default_json}");
    }

    // Non-TTY without flags fails with usage exit code 2 (never blocks on stdin).
    assert_eq!(run_with(&["setup"], &env, &dir, piped("")).code, 2);
    // Mutually exclusive flags fail with usage exit code 2.
    assert_eq!(run_with(&["setup", "--remove-local", "--local"], &env, &dir, piped("")).code, 2);
    assert_eq!(run_with(&["setup", "--mode", "bogus"], &env, &dir, piped("")).code, 2);

    // `--decision google --yes --json` persists `decisionModel` into config.json cleanly.
    let google = run_with(&["setup", "--decision", "google", "--yes", "--json"], &env, &dir, piped(""));
    assert_eq!(google.code, 0, "{}", google.stderr);
    let g_json: Value = serde_json::from_str(&google.stdout).unwrap();
    assert_eq!(g_json["ok"], true);
    let saved = std::fs::read_to_string(dir.join("config.json")).unwrap();
    assert!(saved.contains("google/gemini-decision-2"), "{saved}");

    // `--remove-local --yes --json` removes Ghost-managed units & models dir without touching unmanaged files.
    let unit_dir = dir.join(".config/systemd/user");
    let models_dir = dir.join(".local/share/ghost/models/ghost-agent-e2b");
    std::fs::create_dir_all(&unit_dir).unwrap();
    std::fs::create_dir_all(&models_dir).unwrap();
    std::fs::write(unit_dir.join(crate::setup::LOCAL_AGENT_UNIT), format!("{}\n[Unit]\nDescription=Managed\n", crate::setup::MANAGED_UNIT_MARKER))
        .unwrap();
    std::fs::write(models_dir.join("dummy.gguf"), "weights").unwrap();

    let rm = run_with(&["setup", "--remove-local", "--yes", "--json"], &env, &dir, piped(""));
    assert_eq!(rm.code, 0, "{}", rm.stderr);
    #[cfg(not(target_os = "macos"))]
    assert!(!unit_dir.join(crate::setup::LOCAL_AGENT_UNIT).exists());
    assert!(!dir.join(".local/share/ghost/models").exists());

    // Interactive TTY wizard prompts cleanly and cancels without mutating when user answers `n`.
    let tty_in = Stdin { reader: Box::new(Cursor::new("2\nskip\n2\nn\n".to_string())), is_tty: true };
    let wiz = run_with_tty(&["setup"], &env, &dir, tty_in);
    assert_eq!(wiz.code, 0, "{}", wiz.stderr);
    assert!(wiz.stdout.contains("How should Ghost answer?"), "{}", wiz.stdout);
    assert!(wiz.stdout.contains("Cancelled."), "{}", wiz.stdout);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_empathy_gives_self_healing_hints_bounded_audit_footer_and_clean_non_tty_errors() {
    // Common verb guesses and flag typos yield direct runnable `Try:` hints.
    let search = offline(&["search", "invoice"], &[]);
    assert_eq!(search.code, 2);
    assert!(search.stderr.contains("Try: ghost show --search"), "{}", search.stderr);

    let doctor = offline(&["doctor"], &[]);
    assert_eq!(doctor.code, 2);
    assert!(doctor.stderr.contains("Try: ghost status"), "{}", doctor.stderr);

    let typo_flag = offline(&["show", "--seach", "foo"], &[]);
    assert_eq!(typo_flag.code, 2);
    assert!(typo_flag.stderr.contains("Did you mean `--search`?") && typo_flag.stderr.contains("Try: ghost help show"), "{}", typo_flag.stderr);

    // Destructive `archive delete` without `--yes` explicitly says nothing was deleted and echoes target.
    let arch = offline(&["archive", "delete", "2026-12-10"], &[]);
    assert_eq!(arch.code, 2);
    assert!(arch.stderr.contains("Nothing was deleted") && arch.stderr.contains("Try: ghost archive delete 2026-12-10 --yes"), "{}", arch.stderr);

    // `ghost decide audit` bounds table output to 20 rows with an explicit `showing 20 of N` footer.
    let entries: Vec<Value> = (0..25)
        .map(|i| {
            json!({
                "id": format!("a{i}"),
                "at": 1000 + i,
                "lane_id": "main",
                "prompt": format!("Prompt {i}"),
                "candidates": [],
                "force_new": false,
                "can_route_runtime": true,
                "need_lane": false,
                "need_route": true,
                "chosen_lane": "main",
                "chosen_route": "local",
            })
        })
        .collect();
    let audit_daemon = fake(move |req, resp| match req.line().as_str() {
        "GET /api/decide/audit" => resp.json(200, &json!({ "entries": entries })),
        _ => unexpected(resp),
    });
    let audit = audit_daemon.run(&["decide", "audit"]);
    assert_eq!(audit.code, 0, "{}", audit.stderr);
    assert!(audit.stdout.contains("(showing 20 of 25 entries; use `--json` for all)"), "{}", audit.stdout);
    assert!(!audit.stdout.contains("\x1b["), "non-TTY output must contain zero ANSI escapes: {}", audit.stdout);
}

#[test]
fn ghost_cloud_cli_handles_dry_run_artifact_out_sensitive_block_and_quota_failover() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("ghost-cli-cloud-{}", crate::random::uuid()));
    let repo = dir.join("src/demo");
    let docs = dir.join("Documents");
    let usage_dir = dir.join("state/omarchy/agents/usage");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::create_dir_all(&usage_dir).unwrap();

    // Exhaust `agy` so `ghost cloud` selects `codex`.
    std::fs::write(
        usage_dir.join("agy.json"),
        json!({ "schemaVersion": 1, "limits": [{ "label": "Session", "percent": 1.0, "resetsAt": "2099-01-01T00:00:00Z" }] }).to_string(),
    )
    .unwrap();
    let fake_agy = dir.join("fake-agy");
    std::fs::write(&fake_agy, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fake_codex = dir.join("fake-codex");
    std::fs::write(
        &fake_codex,
        r##"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
assert "--ephemeral" in args and "--no-read-memories" in args, args
out_file = args[args.index("-o") + 1] if "-o" in args else None
prompt = sys.stdin.read().strip().splitlines()[-1]
text = f"# Report\n{prompt}\n"
if out_file:
    with open(out_file, "w", encoding="utf-8") as f:
        f.write(text)
else:
    sys.stdout.write(text)
"##,
    )
    .unwrap();
    std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

    let env = Env::from([
        ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
        ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
        ("GHOST_CLAUDE".into(), dir.join("missing-claude").to_string_lossy().into_owned()),
        ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
        ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
    ]);

    // 1. Unambiguous private dir `--cwd ~/Documents` blocks cleanly with exit 2 and actionable `Try:`.
    let blocked = run_with(&["cloud", "--cwd", &docs.display().to_string(), "Summarize"], &env, &dir, piped(""));
    assert_eq!(blocked.code, 2);
    assert!(blocked.stderr.contains("Nothing was sent to cloud") && blocked.stderr.contains("--allow-sensitive"), "{}", blocked.stderr);

    // 2. Unambiguous inline API key blocks cleanly with exit 2.
    let secret = run_with(&["cloud", "Use key AIzaSyD1234567890abcdef"], &env, &dir, piped(""));
    assert_eq!(secret.code, 2);
    assert!(secret.stderr.contains("Nothing was sent to cloud") && secret.stderr.contains("api_key_or_token"), "{}", secret.stderr);

    // 3. Dry run succeeds without running cloud CLI and shows selected non-exhausted runtime.
    let dry = run_with(&["cloud", "--dry-run", "--json", "Draft a spec"], &env, &dir, piped(""));
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    let dry_json: Value = serde_json::from_str(&dry.stdout).unwrap();
    assert_eq!(dry_json["dryRun"], true);
    assert_eq!(dry_json["runtime"], "codex");
    assert_eq!(dry_json["isolated"], true);

    // 4. Artifact `--out` writes full artifact and emits a compact bounded summary on stdout.
    let out_file = dir.join("spec.md");
    let wrote = run_with(&["cloud", "Draft a clean spec", "--out", &out_file.display().to_string()], &env, &dir, piped(""));
    assert_eq!(wrote.code, 0, "{}", wrote.stderr);
    assert!(wrote.stdout.starts_with("Wrote ") && wrote.stdout.contains("via codex."), "{}", wrote.stdout);
    assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "# Report\nDraft a clean spec\n");

    // 5. Normal repo `--cwd` works frictionlessly (even with numbers & `@scope/pkg`).
    let coding = run_with(&["cloud", "--cwd", &repo.display().to_string(), "Upgrade @types/node and fix 4096 buffer"], &env, &dir, piped(""));
    assert_eq!(coding.code, 0, "{}", coding.stderr);
    assert!(coding.stdout.contains("# Report\nUpgrade @types/node"), "{}", coding.stdout);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn account_cli_lists_switches_adds_interactively_and_removes_api_accounts() {
    let daemon = fake(|request, responder| match request.line().as_str() {
        "GET /api/accounts" => responder.json(
            200,
            &json!({
                "accounts": [
                    {
                        "target": "claude@summonghost",
                        "id": "summonghost",
                        "provider": "claude",
                        "label": "SummonGhost",
                        "auth": "sub",
                        "plan": "Team 5x",
                        "available": true,
                        "active": true,
                        "exhausted": false,
                        "signedOut": false,
                        "remainingPercent": 82
                    },
                    {
                        "target": "api:anthropic",
                        "id": "anthropic",
                        "provider": "anthropic",
                        "label": "Anthropic",
                        "auth": "api",
                        "defaultModel": "claude-sonnet-4-6",
                        "available": true,
                        "active": false,
                        "exhausted": false,
                        "signedOut": false
                    }
                ]
            }),
        ),
        "PUT /api/ghost/model" => {
            let chosen = request.body.as_ref().and_then(|b| b["model"].as_str()).unwrap_or("default");
            responder.json(
                200,
                &json!({
                    "model": {
                        "where": "cloud",
                        "name": chosen,
                        "chosen": chosen,
                        "provider": "claude",
                        "account": "SummonGhost",
                        "auth": "sub"
                    },
                    "accounts": []
                }),
            )
        }
        "POST /api/accounts/api" => {
            let body = request.body.as_ref().unwrap();
            let provider = body["provider"].as_str().unwrap_or("custom");
            let id = body["id"].as_str().unwrap_or(provider);
            let label = body["label"].as_str().unwrap_or(provider);
            responder.json(
                201,
                &json!({
                    "account": {
                        "target": format!("api:{id}"),
                        "id": id,
                        "label": label,
                        "provider": provider,
                        "auth": "api",
                        "defaultModel": body["defaultModel"]
                    }
                }),
            )
        }
        "DELETE /api/accounts/api/anthropic" => responder.json(200, &json!({ "removed": "anthropic" })),
        _ => unexpected(responder),
    });

    // 1. `ghost account` lists sub and API accounts with status and quiet target ids.
    let listed = daemon.run(&["account"]);
    assert_eq!(listed.code, 0, "{}", listed.stderr);
    assert!(
        listed.stdout.contains("claude@summonghost") && listed.stdout.contains("82% left") && listed.stdout.contains("api:anthropic"),
        "{}",
        listed.stdout
    );
    assert_eq!(daemon.run(&["account", "list", "-q"]).stdout, "claude@summonghost\napi:anthropic\n");

    // 2. Switching to an account target goes through `ghost model <target>`, not removed `ghost account use`.
    let switched = daemon.run(&["model", "claude@summonghost"]);
    assert_eq!(switched.code, 0, "{}", switched.stderr);
    assert!(switched.stdout.contains("claude@summonghost"), "{}", switched.stdout);
    let old_use = daemon.run(&["account", "use", "claude@summonghost"]);
    assert_eq!(old_use.code, 2);
    assert!(old_use.stderr.contains("Try: ghost model claude@summonghost"), "{}", old_use.stderr);

    // 3. `ghost account add anthropic --api --key-stdin --no-verify` reads the secret from stdin without echoing it.
    let added = run_with(
        &["account", "add", "anthropic", "Work API", "--api", "--key-stdin", "--no-verify", "--model", "claude-sonnet-4-6"],
        &daemon.env,
        &daemon.dir,
        piped("sk-ant-test-secret-123\n"),
    );
    assert_eq!(added.code, 0, "{}", added.stderr);
    assert!(!added.stdout.contains("sk-ant-test-secret-123"), "API key leaked to stdout: {}", added.stdout);
    assert!(added.stdout.contains("api:anthropic"), "{}", added.stdout);

    // 4. Interactive `ghost account add --api` (used by Omarchy plugin's `+ API key` button) prompts for provider, label, model, key.
    let interactive =
        run_at_a_terminal(&daemon, &["account", "add", "--api", "--no-verify"], "4\nMy Router\nanthropic/claude-sonnet-4.6\nsk-or-secret-999\n");
    assert_eq!(interactive.code, 0, "{}", interactive.stderr);
    assert!(interactive.stdout.contains("api:openrouter"), "{}", interactive.stdout);
    assert!(!interactive.stdout.contains("sk-or-secret-999") && !interactive.stderr.contains("sk-or-secret-999"));

    // 5. `ghost account remove` requires `--yes`, deletes cleanly when confirmed, and rejects removed `rm`/`delete` aliases.
    assert_eq!(daemon.run(&["account", "remove", "api:anthropic"]).code, 2);
    for alias in ["rm", "delete"] {
        let res = daemon.run(&["account", alias, "api:anthropic", "--yes"]);
        assert_eq!(res.code, 2, "{alias}: {}", res.stderr);
        assert!(res.stderr.contains("Try: ghost account remove api:anthropic --yes"), "{alias}: {}", res.stderr);
    }
    let removed = daemon.run(&["account", "remove", "api:anthropic", "--yes"]);
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    assert!(removed.stdout.contains("Removed API account api:anthropic"), "{}", removed.stdout);
}

#[test]
fn ghost_learn_cli_status_key_overnight_now_and_undo_round_trip() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    let dir = scratch();
    let nobody = refusing();
    let mut env = scratch_env(&dir, nobody.port);
    env.insert("XDG_CONFIG_HOME".into(), dir.join("config").display().to_string());
    env.insert("XDG_DATA_HOME".into(), dir.join("data").display().to_string());
    env.insert("XDG_STATE_HOME".into(), dir.join("state").display().to_string());
    env.insert("GHOST_LEARN_POLL_MS".into(), "10".into());
    env.insert("GHOST_LEARN_SKIP_RELOAD".into(), "1".into());
    env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());

    // 1. Save key (`0600` inside `$XDG_CONFIG_HOME/summonghost/api-key`) without echoing it.
    let saved_key = run_with(&["learn", "--key", "sg_live_cli_secret_777"], &env, &dir, terminal());
    assert_eq!(saved_key.code, 0, "{}", saved_key.stderr);
    assert!(!saved_key.stdout.contains("sg_live_cli_secret_777"), "key must not echo to stdout");
    let key_file = dir.join("config/summonghost/api-key");
    assert_eq!(std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777, 0o600);

    // 2. Toggle overnight updates and inspect `ghost learn --json`.
    let off = run_with(&["learn", "--overnight", "off"], &env, &dir, terminal());
    assert_eq!((off.code, off.stdout.as_str()), (0, "Update overnight: off.\n"));
    let st = run_with(&["learn", "--json"], &env, &dir, terminal());
    assert_eq!(st.code, 0, "{}", st.stderr);
    let st_val: Value = serde_json::from_str(&st.stdout).unwrap();
    assert_eq!(st_val["updateOvernight"], false);
    assert_eq!(st_val["apiKeyConfigured"], true);
    assert_eq!(st_val["pendingOverrides"], 0);

    // 3. Seed 25 Ghost overrides, run `ghost learn --now` against mock `SUMMONGHOST_ORIGIN`, then `ghost learn undo`.
    let ghost_home = crate::home::resolve_home_dir(&env, &dir);
    let ov_file = ghost_home.join("decision_overrides.jsonl");
    let recent_base_ms = crate::clock::now_ms().saturating_sub(60_000);
    for i in 0..25 {
        crate::lanes::append_or_update_override(
            &ov_file,
            &crate::lanes::LaneAuditEntry {
                id: format!("cliov{i:03}"),
                at: recent_base_ms + i * 100,
                lane_id: "main".into(),
                prompt: format!("Check personal tax notes #{i}"),
                candidates: Vec::new(),
                force_new: false,
                can_route_runtime: true,
                need_lane: false,
                need_route: true,
                model: Some("ghost-decision-0.8b".into()),
                lane_probs: None,
                route_probs: Some(std::collections::BTreeMap::from([("cloud".into(), 0.82), ("local".into(), 0.18)])),
                chosen_lane: "main".into(),
                chosen_route: "cloud".into(),
                outcome: Some("override_route".into()),
                override_reason: Some("model_switch:local".into()),
                override_target: Some("local".into()),
                outcome_at: Some(recent_base_ms + 50 + i * 100),
                consolidated_run_id: None,
            },
        );
    }

    let lora = b"GGUF\x03\x00\x00\x00cli-lora".to_vec();
    let digest = Sha256::digest(&lora);
    let mut sha = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut sha, "{b:02x}");
    }
    let sha_srv = sha.clone();
    let lora_srv = lora.clone();
    let sg_srv = crate::http::Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, res| {
        assert_eq!(req.header("authorization"), Some("Bearer sg_live_cli_secret_777"));
        let _ = req.read_optional_body(1024 * 1024);
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/api/training/runs") => res.json(
                201,
                &json!({
                    "run": {
                        "id": "run_cli_1",
                        "status": "succeeded",
                        "promotionPassed": true,
                        "artifactSha256": sha_srv,
                        "baseRevision": crate::setup::GHOST_DECISION_08B.rev
                    }
                }),
            ),
            ("GET", "/api/training/runs/run_cli_1/download") => res.bytes(200, &[("content-type", "application/octet-stream")], &lora_srv),
            ("PUT", "/api/account/memory") => res.json(200, &json!({ "ok": true })),
            _ => res.empty(404),
        }
    })
    .unwrap();
    env.insert("SUMMONGHOST_ORIGIN".into(), format!("http://{}", sg_srv.address));

    let now_res = run_with(&["learn", "--now"], &env, &dir, terminal());
    assert_eq!(now_res.code, 0, "{}", now_res.stderr);
    assert!(now_res.stdout.contains("Updated For you"), "{}", now_res.stdout);
    assert!(now_res.stdout.contains("Routes private notes & finance turns locally"), "{}", now_res.stdout);

    let undo_res = run_with(&["learn", "undo"], &env, &dir, terminal());
    assert_eq!(undo_res.code, 0, "{}", undo_res.stderr);
    assert!(undo_res.stdout.contains("Reverted For you memory to base model."), "{}", undo_res.stdout);

    // `ghost learn instructions` aliases cleanly to symbolic `ghost instructions learn`.
    let sym = run_with(&["learn", "instructions", "--json"], &env, &dir, terminal());
    assert_eq!(sym.code, 0, "{}", sym.stderr);
    let sym_val: Value = serde_json::from_str(&sym.stdout).unwrap();
    assert_eq!(sym_val["audit"]["ghostLanesOverrides"], 25);

    sg_srv.close();
    std::fs::remove_dir_all(dir).unwrap();
}
