//! Stand-ins for the bar's scripted QA (`packages/bar/dev/stand-in.sh`):
//!
//!   stand_in agy [args...]               a fake `agy` CLI (`models` and `--output-format stream-json ... --print=<prompt>`)
//!                                        that reasons, runs one shell command and streams one short reply without calling
//!                                        any network model; told "Which pier?", it writes `$GHOST_QUESTION` to ask the owner
//!   stand_in port                        a loopback port that is free now
//!   stand_in serve <port> <to> <login>   what Tailscale Serve is to a daemon on loopback port <to>, but for the TLS:
//!                                        every request to <port> is passed on, stamped as that tailnet login's
use serde_json::json;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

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

fn emit(value: &serde_json::Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn agy(args: &[String]) {
    if args.first().map(String::as_str) == Some("models") {
        println!("stand-in\tStand-in");
        return;
    }
    let mut prompt = String::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(rest) = arg.strip_prefix("--print=") {
            prompt = rest.to_string();
        } else if (arg == "--print" || arg == "-p")
            && let Some(next) = iter.next()
        {
            prompt = next.clone();
        }
    }
    let slow = std::env::var("STAND_IN_SLOW").is_ok_and(|v| v == "1");
    let cid = "stand-in-conv";
    emit(&json!({ "event": "init", "conversation_id": cid }));

    if prompt.contains(ASK_FOR) {
        if let Ok(path) = std::env::var("GHOST_QUESTION") {
            let payload = json!({
                "text": QUESTION,
                "options": ANSWERS.map(|label| json!({ "label": label })),
            });
            let _ = std::fs::write(&path, payload.to_string());
        }
        emit(&json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": cid,
                "step_index": 1,
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "run_command",
                "tool_info": {
                    "name": "run_command",
                    "parameters": { "CommandLine": "ghost ask", "toolSummary": "Asking you" },
                    "output": "Question recorded."
                }
            }
        }));
        emit(&json!({ "event": "result", "result": { "conversation_id": cid, "status": "SUCCESS", "response": QUESTION } }));
        return;
    }

    let noting = prompt.contains(NOTE_FOR);
    let (command, description) = if noting { (NOTE, "Noting the trip") } else { (COMMAND, "Reading the timetable") };

    for thought in ["The ferry note should say. ", "I will read it."] {
        emit(&json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": cid,
                "step_index": 1,
                "state": "ACTIVE",
                "step_type": "agent_response",
                "thinking_delta": thought
            }
        }));
    }

    emit(&json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": cid,
            "step_index": 2,
            "state": "ACTIVE",
            "step_type": "tool",
            "tool_name": "run_command",
            "tool_info": {
                "name": "run_command",
                "parameters": { "CommandLine": command, "toolSummary": description }
            }
        }
    }));

    let ran = Command::new("sh").arg("-c").arg(command).stdin(Stdio::null()).output();
    let (output, is_error) = match ran {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.is_empty() {
                combined.push_str(&err);
            }
            (combined, !out.status.success())
        }
        Err(err) => (err.to_string(), true),
    };

    emit(&json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": cid,
            "step_index": 2,
            "state": "DONE",
            "step_type": "tool",
            "tool_name": "run_command",
            "tool_info": {
                "name": "run_command",
                "parameters": { "CommandLine": command, "toolSummary": description },
                "output": output,
                "is_error": is_error
            }
        }
    }));

    for word in REPLY.split_inclusive(' ') {
        emit(&json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": cid,
                "step_index": 3,
                "state": "ACTIVE",
                "step_type": "agent_response",
                "text_delta": word
            }
        }));
        if slow {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    emit(&json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": cid,
            "step_index": 3,
            "state": "DONE",
            "step_type": "agent_response",
            "usage": { "input_tokens": 120, "output_tokens": 30 }
        }
    }));
    emit(&json!({ "event": "result", "result": { "conversation_id": cid, "status": "SUCCESS", "response": REPLY } }));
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
