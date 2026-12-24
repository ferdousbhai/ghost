//! Stand-ins for the bar's scripted QA (`packages/bar/dev/stand-in.sh`):
//!
//!   stand_in agy [args...]               a fake `agy` CLI (`models` and `acp` stdio JSON-RPC server)
//!                                        that reasons, runs one shell command and streams one short reply without calling
//!                                        any network model; told "Which pier?", it sends an ACP `elicitation/create`
//!                                        `ask_question` prompt; told "Plan the picnic?", it sends `update_steps` plus a
//!                                        multi-question + multi-select ACP `elicitation/create` prompt; told
//!                                        "Wait for the ferry.", it holds its answer 12 s, as a long turn does
//!   stand_in port                        a loopback port that is free now
//!   stand_in serve <port> <to> <login> [host]
//!                                        what Tailscale Serve is to a daemon on loopback port <to>, but for the TLS:
//!                                        every request to <port> is passed on stamped with that tailnet login and
//!                                        the node's `.ts.net` Host header (default `ghostbox.example.ts.net`)
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const REPLY: &str =
    "The boat leaves at **nine**, from the north pier (Documents/Notes/Ferry trip.md).\n\n- Bring the tickets.\n- Sara is meeting you there.";
const TABLE_FOR: &str = "Compare the ferries.";
const TABLE_REPLY: &str = concat!(
    "Four visual elements change between the two ferries:\n",
    "| Element | Express Cat | Slow Timber Ferry | Cost / Look Impact |\n",
    "|---|---|---|---:|\n",
    "| **Roof** | Curved composite canopy | Flat mono-pitch cabin deck | Boxier silhouette unless you add deep eaves |\n",
    "| **Deck** | Cantilevered stern lounge | Extended open timber bench | Lighter structure; saves ~30% in hull weight |\n",
    "| **Hull** | Twin aluminum hulls | Deep-draft cedar ribs | Slower crossing on choppy mornings |\n",
);

/// What the owner says to have it put a question back, and the question it puts.
const ASK_FOR: &str = "Which pier?";
const QUESTION: &str = "There are two piers. Which do you mean?";
const ANSWERS: [&str; 3] = ["The north pier", "The south pier", "Neither"];
const MULTI_FOR: &str = "Plan the picnic?";
const SEQUENTIAL_FOR: &str = "Review two items.";
/// What the owner says to have it hold its answer, and for how long: a turn running long enough for a prompt to wait
/// behind it.
const WAIT_FOR: &str = "Wait for the ferry.";
const WAIT: Duration = Duration::from_secs(12);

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
                    let call_id = format!("call-ask-{step}");
                    let elicit_id = format!("elicit-{step}");
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": call_id,
                                "name": "ask_question",
                                "args": { "questions": [{ "question": QUESTION, "options": ANSWERS, "is_multi_select": false }] },
                                "status": "in_progress"
                            }
                        }
                    }));
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "id": elicit_id,
                        "method": "elicitation/create",
                        "params": {
                            "sessionId": sid,
                            "toolCallId": call_id,
                            "mode": "form",
                            "message": "The agent has a question.",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "q1": {
                                        "type": "string",
                                        "title": QUESTION,
                                        "oneOf": [
                                            { "const": "1", "title": ANSWERS[0] },
                                            { "const": "2", "title": ANSWERS[1] },
                                            { "const": "3", "title": ANSWERS[2] }
                                        ]
                                    },
                                    "q1_other": { "type": "string", "title": "Other" }
                                }
                            }
                        }
                    }));
                    let mut accepted = false;
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while Instant::now() < deadline && !cancelled.load(Ordering::SeqCst) {
                        match rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(reply) if reply["id"] == elicit_id => {
                                accepted = reply["result"]["action"] == "accept";
                                break;
                            }
                            Ok(_) => {}
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call_update",
                                "toolCallId": call_id,
                                "name": "ask_question",
                                "status": if accepted { "completed" } else { "cancelled" },
                                "rawOutput": { "output": if accepted { "Answered." } else { "Cancelled." } }
                            }
                        }
                    }));
                    if accepted && !cancelled.load(Ordering::SeqCst) {
                        let msg_id = format!("msg-ask-{step}");
                        emit(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": REPLY },
                                    "messageId": msg_id
                                }
                            }
                        }));
                    }
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "stopReason": if cancelled.load(Ordering::SeqCst) || !accepted { "cancelled" } else { "end_turn" } }
                    }));
                    continue;
                }

                if prompt.contains(MULTI_FOR) {
                    let steps_id = format!("call-steps-{step}");
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": steps_id,
                                "name": "update_steps",
                                "args": {
                                    "steps": [
                                        { "title": "Pick pier", "status": "in_progress" },
                                        { "title": "Pack snacks", "status": "pending" }
                                    ]
                                },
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
                                "toolCallId": steps_id,
                                "name": "update_steps",
                                "status": "completed",
                                "rawOutput": { "output": "ok" }
                            }
                        }
                    }));
                    let call_id = format!("call-multi-{step}");
                    let elicit_id = format!("elicit-multi-{step}");
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": call_id,
                                "name": "ask_question",
                                "args": {
                                    "questions": [
                                        { "question": "Which pier?", "options": ["North", "South"], "is_multi_select": false },
                                        { "question": "Which snacks?", "options": ["Tea", "Coffee", "Cake"], "is_multi_select": true }
                                    ]
                                },
                                "status": "in_progress"
                            }
                        }
                    }));
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "id": elicit_id,
                        "method": "elicitation/create",
                        "params": {
                            "sessionId": sid,
                            "toolCallId": call_id,
                            "mode": "form",
                            "message": "The agent has 2 questions.",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "q1": {
                                        "type": "string",
                                        "title": "Which pier?",
                                        "oneOf": [
                                            { "const": "1", "title": "North" },
                                            { "const": "2", "title": "South" }
                                        ]
                                    },
                                    "q1_other": { "type": "string", "title": "Other" },
                                    "q2": {
                                        "type": "array",
                                        "title": "Which snacks?",
                                        "items": {
                                            "anyOf": [
                                                { "const": "1", "title": "Tea" },
                                                { "const": "2", "title": "Coffee" },
                                                { "const": "3", "title": "Cake" }
                                            ]
                                        }
                                    },
                                    "q2_other": { "type": "string", "title": "Other" }
                                }
                            }
                        }
                    }));
                    let mut reply_content = Value::Null;
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while Instant::now() < deadline && !cancelled.load(Ordering::SeqCst) {
                        match rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(reply) if reply["id"] == elicit_id => {
                                if reply["result"]["action"] == "accept" {
                                    reply_content = reply["result"]["content"].clone();
                                }
                                break;
                            }
                            Ok(_) => {}
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    let accepted = reply_content.is_object();
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call_update",
                                "toolCallId": call_id,
                                "name": "ask_question",
                                "status": if accepted { "completed" } else { "cancelled" },
                                "rawOutput": { "output": "ok" }
                            }
                        }
                    }));
                    if accepted && !cancelled.load(Ordering::SeqCst) {
                        let pier = match reply_content["q1"].as_str() {
                            Some("1") => "North",
                            Some("2") => "South",
                            _ => reply_content["q1_other"].as_str().unwrap_or("Unknown"),
                        };
                        let snacks: Vec<&str> = reply_content["q2"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| match v.as_str() {
                                Some("1") => Some("Tea"),
                                Some("2") => Some("Coffee"),
                                Some("3") => Some("Cake"),
                                _ => None,
                            })
                            .collect();
                        let text = format!("Picnic ready: {pier} with {}.", snacks.join(" + "));
                        emit(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": text },
                                    "messageId": format!("msg-multi-{step}")
                                }
                            }
                        }));
                    }
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "stopReason": if accepted { "end_turn" } else { "cancelled" } }
                    }));
                    continue;
                }

                if prompt.contains(SEQUENTIAL_FOR) {
                    let ask_one = |idx: usize, context: &str, title: &str, opt1: &str, opt2: &str| -> bool {
                        if !context.is_empty() {
                            emit(&json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": context },
                                        "messageId": format!("msg-seq-{step}-{idx}")
                                    }
                                }
                            }));
                        }
                        let call_id = format!("call-seq-{step}-{idx}");
                        let elicit_id = format!("elicit-seq-{step}-{idx}");
                        emit(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": call_id,
                                    "name": "ask_question",
                                    "args": { "questions": [{ "question": title, "options": [opt1, opt2], "is_multi_select": false }] },
                                    "status": "in_progress"
                                }
                            }
                        }));
                        emit(&json!({
                            "jsonrpc": "2.0",
                            "id": elicit_id,
                            "method": "elicitation/create",
                            "params": {
                                "sessionId": sid,
                                "toolCallId": call_id,
                                "mode": "form",
                                "message": "The agent has a question.",
                                "requestedSchema": {
                                    "type": "object",
                                    "properties": {
                                        "q1": {
                                            "type": "string",
                                            "title": title,
                                            "oneOf": [
                                                { "const": "1", "title": opt1 },
                                                { "const": "2", "title": opt2 }
                                            ]
                                        },
                                        "q1_other": { "type": "string", "title": "Other" }
                                    }
                                }
                            }
                        }));
                        let mut accepted = false;
                        let deadline = Instant::now() + Duration::from_secs(30);
                        while Instant::now() < deadline && !cancelled.load(Ordering::SeqCst) {
                            match rx.recv_timeout(Duration::from_millis(20)) {
                                Ok(reply) if reply["id"] == elicit_id => {
                                    accepted = reply["result"]["action"] == "accept";
                                    break;
                                }
                                Ok(_) => {}
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        emit(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": call_id,
                                    "name": "ask_question",
                                    "status": if accepted { "completed" } else { "cancelled" },
                                    "rawOutput": { "output": if accepted { "Answered." } else { "Cancelled." } }
                                }
                            }
                        }));
                        accepted && !cancelled.load(Ordering::SeqCst)
                    };
                    let ok = ask_one(1, "First decision: Apple pickup is ready.", "Approve Apple pickup?", "Approve pickup", "Skip pickup")
                        && ask_one(2, "Second decision: Renew domain?", "Renew somaregenesis.com?", "Renew domain", "Let expire");
                    if ok {
                        emit(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "Both decisions handled." },
                                    "messageId": format!("msg-seq-{step}-done")
                                }
                            }
                        }));
                    }
                    emit(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "stopReason": if ok { "end_turn" } else { "cancelled" } }
                    }));
                    continue;
                }

                let noting = prompt.contains(NOTE_FOR);
                let mut req_id = req_id;
                if prompt.contains(WAIT_FOR) {
                    let until = std::time::Instant::now() + WAIT;
                    while std::time::Instant::now() < until && !cancelled.load(Ordering::SeqCst) {
                        // A second prompt steers the turn, as `agy acp` takes one: the first is answered, and the
                        // turn carries on under the second, with no more to wait for.
                        if let Ok(steer) = rx.try_recv()
                            && steer["method"].as_str() == Some("session/prompt")
                            && let Some(id) = steer.get("id").cloned()
                        {
                            emit(&json!({ "jsonrpc": "2.0", "id": req_id, "result": { "stopReason": "end_turn" } }));
                            req_id = id;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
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
                let reply_text = if prompt.contains(TABLE_FOR) { TABLE_REPLY } else { REPLY };
                for word in reply_text.split_inclusive(' ') {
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

/// One request, passed on with `Host: <host>` and `Tailscale-User-Login` after its request line (matching real
/// Tailscale Serve, which preserves the node's `.ts.net` `Host` when proxying to loopback), and its answer passed back
/// as it comes; either side closing closes the other, so a reader that leaves a stream is gone for the daemon too.
/// Forces `connection: close` upstream so each request through this minimal stand-in gets fresh Serve headers.
fn pass_on(mut client: TcpStream, to: u16, login: &str, host: &str) -> std::io::Result<()> {
    let mut daemon = TcpStream::connect(("127.0.0.1", to))?;
    let mut reader = BufReader::new(client.try_clone()?);
    let mut first = String::new();
    if reader.read_line(&mut first)? == 0 {
        return Ok(());
    }
    daemon.write_all(first.as_bytes())?;
    daemon.write_all(format!("host: {host}\r\ntailscale-user-login: {login}\r\n").as_bytes())?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            daemon.write_all(b"connection: close\r\n\r\n")?;
            break;
        }
        let lower = line.to_ascii_lowercase();
        if !lower.starts_with("connection:") && !lower.starts_with("host:") {
            daemon.write_all(line.as_bytes())?;
        }
    }
    let mut asked = daemon.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut reader, &mut asked);
        let _ = asked.shutdown(Shutdown::Both);
    });
    let _ = std::io::copy(&mut daemon, &mut client);
    client.shutdown(Shutdown::Both)
}

fn serve(args: &[String]) {
    let (port, to, login, host) = match args {
        [port, to, login] => (port, to, login, "ghostbox.example.ts.net"),
        [port, to, login, host] => (port, to, login, host.as_str()),
        _ => panic!("serve <port> <to> <login> [host]"),
    };
    let (port, to): (u16, u16) = (port.parse().expect("a port"), to.parse().expect("a port"));
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("the port is free");
    for client in listener.incoming().flatten() {
        let (login, host) = (login.clone(), host.to_string());
        std::thread::spawn(move || pass_on(client, to, &login, &host));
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
            eprintln!("usage: stand_in agy [args...] | port | serve <port> <to> <login> [host]");
            std::process::exit(2);
        }
    }
}
