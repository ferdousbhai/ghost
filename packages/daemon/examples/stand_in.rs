//! Stand-ins for the bar's scripted QA (`packages/bar/dev/stand-in.sh`):
//!
//!   stand_in agy [args...]               a fake `agy` CLI (`models` and `acp` stdio JSON-RPC server)
//!                                        that reasons, runs one shell command and streams one short reply without calling
//!                                        any network model; told "Which pier?", it writes `$GHOST_QUESTION` to ask the owner
//!   stand_in port                        a loopback port that is free now
//!   stand_in serve <port> <to> <login>   what Tailscale Serve is to a daemon on loopback port <to>, but for the TLS:
//!                                        every request to <port> is passed on, stamped as that tailnet login's
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const REPLY: &str =
    "The boat leaves at **nine**, from the north pier (Documents/Notes/Ferry trip.md).\n\n- Bring the tickets.\n- Sara is meeting you there.";

/// What the owner says to have it put a question back, and the question it puts.
const ASK_FOR: &str = "Which pier?";
const QUESTION: &str = "There are two piers. Which do you mean?";
const ANSWERS: [&str; 3] = ["The north pier", "The south pier", "Neither"];

/// The command its one tool call runs: a shell command that reads a note where
/// the scratch home has one, and records two items in `$GHOST_SOURCES` for the bar's cards.
const COMMAND: &str = concat!(
    "cat \"$HOME/Documents/Notes/Timetable.md\" 2>/dev/null; echo 'The boat leaves at nine from the north pier.'; ",
    "[ -z \"$GHOST_SOURCES\" ] || printf '%s\\n' ",
    r#"'{"app":"cloudmail","id":"m1","how":"read","title":"Your ferry tickets","from":"Sara","at":1764800000000,"text":"Two tickets for the 9:10, attached."}'"#,
    " ",
    r#"'{"app":"icloud","id":"calendar:home/standup","how":"listed","title":"Standup","from":"Work","at":1764800000000}'"#,
    " >> \"$GHOST_SOURCES\""
);
/// What the owner says to have it write a note, and the command that writes it: a document changed, for the bar to show.
const NOTE_FOR: &str = "Note the trip.";
const NOTE: &str = "mkdir -p \"$HOME/Documents/Notes\" && printf '# Ferry trip\\n\\nLeaves at nine.\\nBring the tickets.\\n' > \"$HOME/Documents/Notes/Ferry trip.md\"";

fn emit(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn agy_acp() {
    let slow = std::env::var("STAND_IN_SLOW").is_ok_and(|v| v == "1");
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_reader = cancelled.clone();
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in BufReader::new(stdin.lock()).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
            if msg["method"].as_str() == Some("session/cancel") {
                cancel_reader.store(true, Ordering::SeqCst);
                continue;
            }
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    let mut step = 0u64;
    while let Ok(msg) = rx.recv() {
        let Some(req_id) = msg.get("id").cloned() else { continue };
        let method = msg["method"].as_str().unwrap_or("");
        let params = &msg["params"];
        match method {
            "initialize" => {
                emit(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "loadSession": true,
                            "promptCapabilities": { "image": true },
                            "_meta": { "antigravity": { "tier": true, "systemPrompt": { "append": true } } }
                        },
                        "agentInfo": { "name": "Stand-in ACP", "version": "1.0.0" }
                    }
                }));
            }
            "session/new" | "session/resume" => {
                let sid = params["sessionId"].as_str().filter(|s| !s.is_empty()).unwrap_or("stand-in-conv").to_string();
                emit(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "sessionId": sid,
                        "models": {
                            "availableModels": [{ "modelId": "stand-in", "name": "Stand-in" }],
                            "currentModelId": "stand-in"
                        },
                        "modes": { "currentModeId": "auto", "availableModes": [{ "id": "auto", "name": "Auto" }] }
                    }
                }));
                emit(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": sid, "update": { "sessionUpdate": "usage_update", "used": 0, "size": 1048576 } }
                }));
            }
            "session/set_mode" | "session/set_model" | "session/close" => {
                emit(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
            }
            "session/prompt" => {
                cancelled.store(false, Ordering::SeqCst);
                let sid = params["sessionId"].as_str().unwrap_or("stand-in-conv");
                let prompt = params["prompt"]
                    .as_array()
                    .and_then(|arr| arr.iter().find_map(|b| (b["type"] == "text").then(|| b["text"].as_str()).flatten()))
                    .unwrap_or("");
                step += 1;

                if prompt.contains(ASK_FOR) {
                    if let Ok(path) = std::env::var("GHOST_QUESTION") {
                        let payload = json!({
                            "text": QUESTION,
                            "options": ANSWERS.map(|label| json!({ "label": label })),
                        });
                        let _ = std::fs::write(&path, payload.to_string());
                    }
                    let call_id = format!("call-ask-{step}");
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": call_id,
                                "name": "run_command",
                                "args": { "CommandLine": "ghost ask", "toolSummary": "Asking you" },
                                "status": "in_progress"
                            }
                        }
                    }));
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call_update",
                                "toolCallId": call_id,
                                "name": "run_command",
                                "status": "completed",
                                "rawOutput": { "output": "Question recorded.", "exit_code": 0 }
                            }
                        }
                    }));
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline && !cancelled.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "stopReason": if cancelled.load(Ordering::SeqCst) { "cancelled" } else { "end_turn" } }
                    }));
                    continue;
                }

                let noting = prompt.contains(NOTE_FOR);
                let (command, description) = if noting { (NOTE, "Noting the trip") } else { (COMMAND, "Reading the timetable") };
                let thought_id = format!("thought-{step}");
                for thought in ["The ferry note should say. ", "I will read it."] {
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "agent_thought_chunk",
                                "content": { "type": "text", "text": thought },
                                "messageId": thought_id
                            }
                        }
                    }));
                }

                let call_id = format!("call-{step}");
                emit(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": call_id,
                            "name": "run_command",
                            "args": { "CommandLine": command, "toolSummary": description },
                            "status": "in_progress"
                        }
                    }
                }));

                let ran = Command::new("sh").arg("-c").arg(command).stdin(Stdio::null()).output();
                let (output, exit_code) = match ran {
                    Ok(out) => {
                        let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                        let err = String::from_utf8_lossy(&out.stderr);
                        if !err.is_empty() {
                            combined.push_str(&err);
                        }
                        (combined, out.status.code().unwrap_or(1))
                    }
                    Err(err) => (err.to_string(), 1),
                };

                emit(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": call_id,
                            "name": "run_command",
                            "status": if exit_code == 0 { "completed" } else { "failed" },
                            "rawOutput": { "output": output, "exit_code": exit_code }
                        }
                    }
                }));

                let msg_id = format!("msg-{step}");
                for word in REPLY.split_inclusive(' ') {
                    if cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": word },
                                "messageId": msg_id
                            }
                        }
                    }));
                    if slow {
                        for _ in 0..4 {
                            if cancelled.load(Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
                let stop_reason = if cancelled.load(Ordering::SeqCst) { "cancelled" } else { "end_turn" };
                emit(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "stopReason": stop_reason,
                        "usage": { "inputTokens": 120, "cachedReadTokens": 0, "cachedWriteTokens": 0, "outputTokens": 30 }
                    }
                }));
            }
            _ => {
                emit(&json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32601, "message": "Method not found" } }));
            }
        }
    }
}

fn agy(args: &[String]) {
    if args.first().map(String::as_str) == Some("models") {
        println!("stand-in\tStand-in");
        return;
    }
    if args.first().map(String::as_str) == Some("acp") {
        agy_acp();
        return;
    }
    eprintln!("stand_in agy: unsupported args: {args:?}");
    std::process::exit(2);
}

/// One request, passed on with `Tailscale-User-Login` after its request line, and its answer passed back as it
/// comes; either side closing closes the other, so a reader that leaves a stream is gone for the daemon too.
fn pass_on(mut client: TcpStream, to: u16, login: &str) -> std::io::Result<()> {
    let mut daemon = TcpStream::connect(("127.0.0.1", to))?;
    let (mut line, mut byte) = (Vec::new(), [0u8; 1]);
    while byte[0] != b'\n' {
        client.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    daemon.write_all(&line)?;
    daemon.write_all(format!("tailscale-user-login: {login}\r\n").as_bytes())?;
    let (mut asking, mut asked) = (client.try_clone()?, daemon.try_clone()?);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut asking, &mut asked);
        let _ = asked.shutdown(Shutdown::Both);
    });
    let _ = std::io::copy(&mut daemon, &mut client);
    client.shutdown(Shutdown::Both)
}

fn serve(args: &[String]) {
    let [port, to, login] = args else { panic!("serve <port> <to> <login>") };
    let (port, to): (u16, u16) = (port.parse().expect("a port"), to.parse().expect("a port"));
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("the port is free");
    for client in listener.incoming().flatten() {
        let login = login.clone();
        std::thread::spawn(move || pass_on(client, to, &login));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("agy") => agy(&args[1..]),
        Some("serve") => serve(&args[1..]),
        Some("port") => {
            println!("{}", std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|listener| listener.local_addr()).expect("a free port").port())
        }
        _ => {
            eprintln!("usage: stand_in agy [args...] | port | serve <port> <to> <login>");
            std::process::exit(2);
        }
    }
}
