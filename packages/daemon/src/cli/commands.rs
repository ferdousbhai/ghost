//! Every verb but `say`: each asks the daemon one thing and prints the answer
//! as a table, a transcript, or one acknowledging sentence.
use super::common::{read_argument_file, read_argument_json};
use super::output::{Rendered, primary, relative_time, table, truncate};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::ghosts::{self, GhostAddress};
use serde_json::{Map, Value, json};
use std::io::Read;

// ── The conversation ────────────────────────────────────────────────────

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn transcript_markdown(body: &Value) -> String {
    let message = |message: &Value| {
        let heading = match message.get("role").and_then(Value::as_str) {
            Some("user") => "you",
            Some("hook") => "Stop hook",
            // What arrived while the owner was away, as the ghost was handed it.
            Some("inbox") => "Inbox",
            _ => "ghost",
        };
        // Everything the turn held, in order: reasoning quoted, a command with what it printed, then what was said.
        let line = |part: &Value| {
            let kind = part.get("type").and_then(Value::as_str);
            let text = part.get("text").and_then(Value::as_str).unwrap_or("");
            let name = part.get("name").and_then(Value::as_str);
            let command = part.get("arguments").and_then(|arguments| arguments.get("command")).and_then(Value::as_str);
            match (kind, name, command) {
                (Some("thinking"), _, _) => text.trim().lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n"),
                // The note that stands for the conversation before it, in later turns.
                (Some("handoff"), _, _) => {
                    format!("> Handoff note\n>\n{}", text.trim().lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n"))
                }
                // What the answer has cards for: each item's title, and who it is from or where it is.
                (Some("sources"), _, _) => {
                    let named = |source: &Value| match (source["title"].as_str(), source["from"].as_str()) {
                        (Some(title), Some(from)) => Some(format!("{title} ({from})")),
                        (title, _) => title.map(str::to_string),
                    };
                    let cited: Vec<String> = items(part, "cited").iter().filter_map(named).collect();
                    if cited.is_empty() { String::new() } else { format!("> Sources: {}", cited.join("; ")) }
                }
                // The question and its answers are the text that follows.
                (Some("toolCall"), Some("question"), _) => "> ⚙ question".to_string(),
                (Some("toolCall"), Some("bash"), Some(command)) => {
                    let output = part.get("output").and_then(Value::as_str).map_or_else(String::new, |output| format!("\n{}", output.trim_end()));
                    let failed = if part["failed"] == true { " ✗" } else { "" };
                    format!("```\n$ {command}{failed}{output}\n```")
                }
                (Some("toolCall"), name, _) => {
                    let arguments = part.get("arguments").filter(|arguments| !arguments.is_null()).map_or_else(|| "{}".to_string(), Value::to_string);
                    format!("> ⚙ {}({})", name.unwrap_or("tool"), truncate(&arguments, 120))
                }
                _ => text.to_string(),
            }
        };
        let lines: Vec<String> = items(message, "content").iter().map(line).filter(|line| !line.is_empty()).collect();
        format!("**{heading}:**\n\n{}", lines.join("\n"))
    };
    items(body, "messages").iter().map(message).collect::<Vec<_>>().join("\n\n")
}

/// `ghost show`: the conversation as Markdown. Without --offset, the newest
/// page: the daemon pages from the oldest, so a conversation longer than one
/// page is fetched again from its last page.
pub fn show_command(ctx: &mut Context) -> Result<i32, CliError> {
    let (limit, offset) = (ctx.parsed.number("limit")?, ctx.parsed.number("offset")?);
    let page = |ctx: &mut Context, from: Option<u64>| {
        let pairs: Vec<String> =
            [("limit", limit), ("offset", from)].iter().filter_map(|(key, value)| Some(format!("{key}={}", (*value)?))).collect();
        let query = if pairs.is_empty() { String::new() } else { format!("?{}", pairs.join("&")) };
        ctx.request("GET", &format!("/api/conversation/transcript{query}"), None)
    };
    let count = |body: &Value| items(body, "messages").len() as u64;
    let total = |body: &Value| body["total"].as_u64().unwrap_or(0);
    let mut response = page(ctx, offset)?;
    // The first message shown, counted from zero.
    let mut first = offset.unwrap_or(0);
    if offset.is_none() && response["truncated"] == true {
        first = total(&response).saturating_sub(count(&response));
        response = page(ctx, Some(first))?;
    }
    ctx.emit(&response, || {
        let (total, count) = (total(&response), count(&response));
        if total == 0 {
            return Rendered::Both { human: "No messages.\n".to_string(), quiet: String::new() };
        }
        if count == 0 {
            return Rendered::Both { human: format!("(no messages from {}; {total} in all)\n", first + 1), quiet: String::new() };
        }
        let quiet = format!("{}\n", transcript_markdown(&response));
        let human = if response["truncated"] == true {
            format!("{quiet}\n(messages {}–{} of {total}; --offset/--limit for others)\n", first + 1, first + count)
        } else {
            quiet.clone()
        };
        Rendered::Both { human, quiet }
    });
    Ok(EXIT_SUCCESS)
}

/// `ghost stop`: stop the running turn, whichever client started it.
pub fn stop_command(ctx: &mut Context) -> Result<i32, CliError> {
    let response = ctx.request("POST", "/api/conversation/stop", Some(&json!({})))?;
    ctx.emit(&response, || Rendered::Secondary("Stopped.\n".to_string()));
    Ok(EXIT_SUCCESS)
}

/// `ghost new --yes`: start over, the conversation so far moved to recoverable Trash.
pub fn new_command(ctx: &mut Context) -> Result<i32, CliError> {
    if !ctx.parsed.boolean("yes") {
        return Err(CliError::usage("ghost new requires --yes"));
    }
    let response = ctx.request("DELETE", "/api/conversation", None)?;
    let there = ctx.elsewhere()?;
    ctx.emit(&response, || Rendered::Secondary(format!("Started over; the conversation so far is in Trash{there}.\n")));
    Ok(EXIT_SUCCESS)
}

/// `ghost handoff`: the notes brought up to date and a short note written in the background, which replaces the conversation.
pub fn handoff_command(ctx: &mut Context) -> Result<i32, CliError> {
    let response = ctx.request("POST", "/api/conversation/handoff", Some(&json!({})))?;
    let waits = response["handoff"] == "after_turn";
    ctx.emit(&response, || {
        Rendered::Secondary(if waits { "A handoff will be written when this turn ends.\n".to_string() } else { "Handing off.\n".to_string() })
    });
    Ok(EXIT_SUCCESS)
}

/// `ghost inbox`: what arrived for the owner and waits for their next message to the ghost. It takes nothing from
/// the inbox: only a turn does.
pub fn inbox_command(ctx: &mut Context) -> Result<i32, CliError> {
    let inbox = ctx.request("GET", "/api/inbox", None)?;
    ctx.emit(&inbox, || {
        let items = inbox["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        if inbox["watching"] != true {
            return primary("Nothing is watched: `events` in ~/.config/ghost/config.json names each app's watch command.\n".to_string());
        }
        if items.is_empty() {
            return primary("Nothing is waiting.\n".to_string());
        }
        let mut lines: Vec<String> = items
            .iter()
            .map(|item| {
                let from = item["from"].as_str().filter(|from| !from.is_empty()).map_or_else(String::new, |from| format!("{from}: "));
                let at = item["at"].as_i64().map(crate::clock::iso).unwrap_or_default();
                format!("{} · {at} · {from}{}", item["source"].as_str().unwrap_or("?"), item["line"].as_str().unwrap_or_default())
            })
            .collect();
        if let Some(dropped) = inbox["dropped"].as_u64().filter(|dropped| *dropped > 0) {
            lines.push(format!("and {dropped} older, not kept"));
        }
        primary(format!("{}\n", lines.join("\n")))
    });
    Ok(EXIT_SUCCESS)
}

// ── The persona, remote access, status ──────────────────────────────────

/// A verb's optional action and the argument after it; an empty argument counts as none.
fn action_and_file(ctx: &Context, default: &str) -> (String, Option<String>) {
    let action = ctx.parsed.positionals.first().cloned().unwrap_or_else(|| default.to_string());
    (action, ctx.parsed.positionals.get(1).filter(|file| !file.is_empty()).cloned())
}

/// `ghost instructions [set <file>]`: print or replace `instructions.md` through the daemon's validating writer.
pub fn instructions_command(ctx: &mut Context) -> Result<i32, CliError> {
    match action_and_file(ctx, "show") {
        (action, Some(_)) if action == "show" => Err(CliError::usage("ghost instructions show takes no further arguments")),
        (action, None) if action == "show" => {
            let body = ctx.request("GET", "/api/instructions", None)?;
            ctx.emit(&body, || primary(body.get("body").and_then(Value::as_str).unwrap_or("").to_string()));
            Ok(EXIT_SUCCESS)
        }
        (action, Some(file)) if action == "set" => {
            let text = read_argument_file(&file)?;
            let body = ctx.request("PUT", "/api/instructions", Some(&json!({ "body": text })))?;
            ctx.emit(&body, || Rendered::Secondary("Instructions replaced.\n".to_string()));
            Ok(EXIT_SUCCESS)
        }
        _ => Err(CliError::usage("ghost instructions takes `show` or `set <file>`")),
    }
}

/// `ghost status`: that the daemon answers and accepts the token, what it
/// runs, whether the code on disk has changed under it, where the ghost's
/// notes are, and what the conversation is doing.
/// Of a ghost on another machine it leads with the address, and every line
/// about that machine says so.
pub fn status_command(ctx: &mut Context) -> Result<i32, CliError> {
    let about = ctx.request("GET", "/api/ghost", None)?;
    // Whose ghost it is and where: it has no name of its own.
    let ghost = match (about["owner"].as_str(), about["machine"].as_str()) {
        (Some(owner), Some(machine)) => Some(json!({ "owner": owner, "machine": machine })),
        _ => None,
    };
    let (notes, model, usage) = (about.get("notes").cloned(), about.get("model").cloned(), about.get("usage").cloned());
    let workers = about.get("workers").cloned();
    let remote = ctx.request("GET", "/api/remote", None)?;
    let daemon = ctx.request("GET", "/api/status", None)?;
    let conversation = ctx.request("GET", "/api/conversation", None)?;
    let now = crate::clock::now_ms();
    let client = ctx.client()?;
    let (base_url, token_file) = (client.base_url(), client.token_path().map(|path| path.display().to_string()));
    let machine = client.machine().map(str::to_string);
    let version = crate::VERSION;
    let mut result = Map::new();
    let fields = [
        ("daemon", Some(json!(base_url))),
        ("machine", machine.as_ref().map(|machine| json!(machine))),
        ("tokenFile", token_file.as_ref().map(|file| json!(file))),
        ("ghost", ghost.clone()),
        ("model", model.clone()),
        ("notes", notes.clone()),
        ("usage", usage.clone()),
        ("workers", workers.clone()),
        ("version", Some(json!(version))),
        ("daemonVersion", daemon.get("version").cloned()),
        ("source", daemon.get("source").cloned()),
        ("daemonStartedAt", daemon.get("startedAt").cloned()),
        ("restartNeeded", daemon.get("restartNeeded").cloned()),
        ("remote", Some(remote.clone())),
        ("conversation", Some(conversation.clone())),
    ];
    for (key, value) in fields {
        if let Some(value) = value {
            result.insert(key.to_string(), value);
        }
    }
    ctx.emit(&Value::Object(result), || {
        // What the daemon left out or sent as null is a dash.
        let text = |value: &Value| value.as_str().unwrap_or("—").to_string();
        let notes = notes.as_ref().and_then(|notes| notes["path"].as_str()).map(str::to_string);
        // Where a line is about the ghost's machine and that is not this one, it says which.
        let there = machine.as_ref().map_or_else(String::new, |machine| format!(" (on {machine})"));
        let mut lines = match &token_file {
            Some(token_file) => vec![format!("daemon         {base_url}"), format!("token file     {token_file}")],
            None => vec![format!("ghost at       {base_url}")],
        };
        lines.extend([
            format!(
                "ghost          {}",
                ghost.as_ref().map_or_else(|| "—".to_string(), |ghost| format!("of {} on {}", text(&ghost["owner"]), text(&ghost["machine"])))
            ),
            // What answers its turns, and whether they leave the machine for it.
            format!("model          {}", model.as_ref().map_or_else(|| "—".to_string(), |model| answers(model, machine.as_deref()))),
            // The ghost's notes: plain files, the owner's to read, edit and delete.
            format!("notes          {}{there}", notes.unwrap_or_else(|| "—".to_string())),
            format!("usage          {}{there}", usage.as_ref().map_or_else(|| "—".to_string(), spent)),
            format!("version        {version}{}", if machine.is_some() { " (this machine)" } else { "" }),
            format!("daemon version {}{there}", text(&daemon["version"])),
            format!("daemon commit  {}{there}", daemon["source"]["commit"].as_str().unwrap_or("unknown")),
            format!("daemon source  {}{there}", daemon["source"]["root"].as_str().unwrap_or("packaged install")),
            format!("daemon started {}{there}", text(&daemon["startedAt"])),
        ]);
        // The code changed under a running daemon: what is on disk is not what answers.
        if daemon["restartNeeded"] == true {
            lines.push(format!("restart needed code on disk is newer than this daemon (ghost help self){there}"));
        }
        // Remote access is Tailscale Serve, the owner's to turn on: off names the command, on the app's link to this machine.
        let state = text(&remote["state"]);
        let mut line = format!("remote         {state}");
        if let Some(hostname) = remote["hostname"].as_str().filter(|_| state == "on") {
            line.push_str(&format!(" {hostname}"));
        }
        match (remote["problem"]["message"].as_str(), remote["command"].as_str()) {
            (Some(problem), _) => line.push_str(&format!(" ({problem})")),
            (None, Some(command)) if state == "off" => {
                let place = machine.as_ref().map_or_else(String::new, |machine| format!("on {machine}, "));
                line.push_str(&format!("; {place}turn on: {command}"));
            }
            _ => {}
        }
        lines.push(line);
        if let Some(url) = remote["app"]["url"].as_str().filter(|_| state == "on") {
            lines.push(format!("app            {url}"));
        }
        // The conversation: how long it is, when it last moved, and what it waits on.
        let mut said = match conversation.get("messageCount").and_then(Value::as_u64).unwrap_or(0) {
            0 => vec!["empty".to_string()],
            1 => vec!["1 message".to_string()],
            count => vec![format!("{count} messages")],
        };
        if let Some(updated) = conversation.get("updatedAt").and_then(Value::as_str) {
            said.push(format!("updated {}", relative_time(updated, now)));
        }
        let states = [
            (conversation["running"] == true, "running"),
            (!conversation["question"].is_null(), "asking"),
            (conversation["unread"] == true, "unread"),
        ];
        said.extend(states.iter().filter(|(holds, _)| *holds).map(|(_, word)| word.to_string()));
        lines.push(format!("conversation   {}", said.join(", ")));
        lines.extend(working(workers.as_ref(), u64::try_from(now / 1000).unwrap_or(0), &there));
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet: "ok\n".to_string() }
    });
    Ok(EXIT_SUCCESS)
}

// ── Which ghost answers here ────────────────────────────────────────────

/// Save which ghost answers here, once it has answered, and say so in a sentence.
fn using(ctx: &mut Context, address: Option<&GhostAddress>) -> Result<i32, CliError> {
    let sentence = ghosts::use_ghost(ctx.runtime.env, ctx.runtime.home, address)?;
    let body = json!({ "ghost": address.map(GhostAddress::origin), "machine": address.map(GhostAddress::machine) });
    ctx.emit(&body, || Rendered::Secondary(format!("{sentence}\n")));
    // The variable wins over what was just saved, for as long as this shell has it.
    if crate::env::var(ctx.runtime.env, "GHOST_AT").is_some() {
        ctx.err("ghost: GHOST_AT is set in this shell, and still says where the ghost is here.\n");
    }
    Ok(EXIT_SUCCESS)
}

/// One line typed at the terminal, without its end.
fn typed_line(reader: &mut dyn Read) -> String {
    let (mut line, mut byte) = (Vec::new(), [0u8; 1]);
    while reader.read(&mut byte).is_ok_and(|read| read == 1) && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    String::from_utf8_lossy(&line).trim().to_string()
}

/// `ghost use [machine|local]`: say which machine's ghost answers here. With
/// no machine, list the ghosts that answer on the tailnet, this machine's own
/// first; at a terminal one is then picked by its number.
pub fn use_command(ctx: &mut Context) -> Result<i32, CliError> {
    let run = ghosts::tailscale_runner(ctx.runtime.env.clone());
    if let Some(machine) = ctx.parsed.positionals.first().cloned() {
        let address = ghosts::resolve(&machine, &run)?;
        return using(ctx, address.as_ref());
    }
    let found = ghosts::find(ctx.runtime.env, ctx.runtime.home, &run).map_err(|error| match error {
        ghosts::NotFound::Tailnet(problem) => {
            CliError::failure(format!("{}, so the ghosts on your tailnet cannot be listed; `ghost use <address>` still works.", problem.clause()))
        }
        ghosts::NotFound::Config(message) => CliError::usage(format!("invalid daemon configuration: {message}")),
    })?;
    let listed: Vec<Value> = found
        .ghosts
        .iter()
        .map(|ghost| {
            json!({ "machine": ghost.machine, "address": ghost.address.as_ref().map(GhostAddress::origin), "here": ghost.address.is_none(), "inUse": ghost.in_use })
        })
        .collect();
    let body = json!({ "inUse": found.in_use.as_ref().map(GhostAddress::origin), "ghosts": listed });
    let rows: Vec<Vec<String>> = found
        .ghosts
        .iter()
        .enumerate()
        .map(|(index, ghost)| {
            let marks = [(ghost.address.is_none(), "this machine"), (ghost.in_use, "in use")];
            let marks: Vec<&str> = marks.iter().filter(|(holds, _)| *holds).map(|(_, mark)| *mark).collect();
            vec![(index + 1).to_string(), ghost.machine.clone(), marks.join(", ")]
        })
        .collect();
    let mut human = if rows.is_empty() { "No ghost answers on your tailnet.\n".to_string() } else { format!("{}\n", table(&rows, None)) };
    // The one in use is said even when it is not among those that answer.
    if !found.ghosts.iter().any(|ghost| ghost.in_use) {
        human.push_str(&match &found.in_use {
            Some(address) => format!("In use: the ghost at {}, which does not answer.\n", address.origin()),
            None => "In use: this machine's own ghost, which does not answer.\n".to_string(),
        });
    }
    ctx.emit(&body, || Rendered::Both { human, quiet: found.ghosts.iter().map(|ghost| format!("{}\n", ghost.machine)).collect() });
    // Someone is there to pick: a terminal on both sides, and a list that was printed for them.
    let asked = ctx.runtime.stdin.is_tty && ctx.runtime.stdout_is_tty && !ctx.parsed.boolean("json") && !ctx.parsed.boolean("quiet");
    if !asked || found.ghosts.is_empty() {
        return Ok(EXIT_SUCCESS);
    }
    ctx.out("Number to use (Enter changes nothing): ");
    let typed = typed_line(&mut ctx.runtime.stdin.reader);
    if typed.is_empty() {
        return Ok(EXIT_SUCCESS);
    }
    let picked = typed.parse::<usize>().ok().and_then(|number| found.ghosts.get(number.checked_sub(1)?));
    let ghost =
        picked.ok_or_else(|| CliError::usage(format!("\"{typed}\" is not a number from 1 to {}; nothing was changed.", found.ghosts.len())))?;
    using(ctx, ghost.address.as_ref())
}

// ── What answers ────────────────────────────────────────────────────────

/// A count with its thousands apart: "1,234,567".
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The ghost's workers (`ghost help background`), from `workers` as `GET /api/ghost` gives it: a line for each,
/// with what it is doing, its name, and how long it has run; "none" with none, and nothing from a ghost too old to say.
pub fn working(workers: Option<&Value>, now: u64, there: &str) -> Vec<String> {
    let Some(Value::Array(workers)) = workers else { return Vec::new() };
    if workers.is_empty() {
        return vec![format!("workers        none{there}")];
    }
    workers
        .iter()
        .map(|worker| {
            let name = worker["name"].as_str().unwrap_or("—");
            let task = worker["task"].as_str().unwrap_or(name);
            let age = match worker["since"].as_u64().map(|since| now.saturating_sub(since) / 60) {
                Some(0) => ", under a minute".to_string(),
                Some(minutes) if minutes < 120 => format!(", {minutes} min"),
                Some(minutes) => format!(", {} h", minutes / 60),
                None => String::new(),
            };
            format!("worker         {task} ({name}{age}){there}")
        })
        .collect()
}

/// What the model was asked since ghostd started, in one line, from `usage` as `GET /api/ghost` gives it: the
/// requests, the tokens it read (and how many of them the provider had cached, which cost a fraction), the tokens
/// it wrote, and the cost where pi knows the model's prices.
pub fn spent(usage: &Value) -> String {
    let count = |field: &str| usage[field].as_u64().unwrap_or(0);
    let requests = count("requests");
    if requests == 0 {
        return "nothing asked of the model since ghostd started".to_string();
    }
    let read = count("input") + count("cacheRead") + count("cacheWrite");
    let mut line = format!(
        "{} {} since ghostd started: {} tokens in ({} from cache), {} out",
        grouped(requests),
        if requests == 1 { "request" } else { "requests" },
        grouped(read),
        grouped(count("cacheRead")),
        grouped(count("output"))
    );
    if let Some(cost) = usage["cost"].as_f64().filter(|cost| *cost > 0.0) {
        line.push_str(&format!(", ${cost:.2}"));
    }
    line
}

/// What answers the ghost's turns, in one sentence, from `model` as `GET /api/ghost` gives it.
pub fn answers(model: &Value, machine: Option<&str>) -> String {
    let place = machine.unwrap_or("this machine");
    match (model["where"].as_str(), model["name"].as_str()) {
        (Some("cloud"), name) => format!("{} answers, a cloud model: every turn leaves {place}.", name.unwrap_or("The model pi is set to")),
        _ if *model == Value::Bool(false) => {
            format!("No model answers on {place}: run `omarchy models use best text`, or `ghost model cloud`.")
        }
        (_, name) => format!("{} answers, on {place}.", name.unwrap_or("A model")),
    }
}

/// pi, to run one of its own commands for the owner with what they typed: Ghost keeps no list of models and no
/// sign in of its own. It is pi on this machine, so it is refused for a ghost on another.
fn pi_for_owner(ctx: &mut Context, command: &[&str], words: &[String]) -> Result<std::process::Command, CliError> {
    if let Some(machine) = ctx.client()?.machine() {
        return Err(CliError::usage(format!("The models and the sign in are pi's on {machine}: run this there.")));
    }
    let pi = crate::env::which("pi", ctx.runtime.env).ok_or_else(|| CliError::failure("pi is not installed: `omarchy pkg add pi-coding-agent`."))?;
    let mut run = std::process::Command::new(pi);
    run.args(command).args(words).env_clear().envs(ctx.runtime.env.iter());
    Ok(run)
}

/// A pi provider name: starts with ASCII letter or digit, followed by ASCII letters, digits, dots, underscores, or hyphens, 1..=64 bytes.
fn valid_provider(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Parse `pi --list-models` output into `(provider, model)` pairs in pi's order.
/// Returns empty when pi prints a notice (e.g. no models available) instead of the table.
fn parse_model_table(table: &str) -> Vec<(String, String)> {
    let mut lines = table.lines();
    let Some(header) = lines.next() else { return Vec::new() };
    let mut columns = header.split_whitespace();
    if (columns.next(), columns.next()) != (Some("provider"), Some("model")) {
        return Vec::new();
    }
    lines
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (provider, model) = (words.next()?, words.next()?);
            crate::config::model_choice(&format!("{provider}/{model}")).map(|_| (provider.to_string(), model.to_string()))
        })
        .collect()
}

/// Ask pi for its signed-in models, returning both its raw table and the parsed `(provider, model)` pairs.
fn pi_models(ctx: &mut Context, search: &[String]) -> Result<(String, Vec<(String, String)>), CliError> {
    let ran = pi_for_owner(ctx, &["--list-models"], search)?
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| CliError::failure(format!("pi could not be run: {error}")))?;
    if !ran.status.success() {
        return Err(CliError::failure(format!("pi could not list its models: {}", String::from_utf8_lossy(&ran.stderr).trim())));
    }
    let table = String::from_utf8_lossy(&ran.stdout).into_owned();
    let pairs = parse_model_table(&table);
    Ok((table, pairs))
}

/// Extract pi's provider names from a `Providers: a, b, c` line.
fn parse_provider_list(output: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("Providers:") else { continue };
        for item in rest.split(',') {
            let name = item.trim();
            if valid_provider(name) && !found.iter().any(|seen| seen == name) {
                found.push(name.to_string());
            }
        }
    }
    found
}

/// Parse a future `pi auth providers` output (`Providers: ...` or one provider per line).
fn parse_providers_command(output: &str) -> Vec<String> {
    let labeled = parse_provider_list(output);
    if !labeled.is_empty() {
        return labeled;
    }
    let mut found = Vec::new();
    for line in output.lines() {
        let word = line.split_whitespace().next().unwrap_or_default();
        if !word.eq_ignore_ascii_case("provider") && valid_provider(word) && !found.iter().any(|seen| seen == word) {
            found.push(word.to_string());
        }
    }
    found
}

/// Valid providers known to pi, each paired with whether pi is currently signed in to it.
fn discover_providers(ctx: &mut Context) -> Result<Vec<(String, bool)>, CliError> {
    let mut list_cmd = pi_for_owner(ctx, &["--list-models"], &[])?;
    let mut probe_cmd = pi_for_owner(ctx, &["auth", "login", "__ghost_list_providers__"], &[])?;
    list_cmd.stdin(std::process::Stdio::null());
    probe_cmd.stdin(std::process::Stdio::null());
    // Run the two independent pi queries in parallel so provider discovery takes one cold start, not two.
    let (listed_out, probed_out) = std::thread::scope(|scope| {
        let list = scope.spawn(move || list_cmd.output());
        let probe = scope.spawn(move || probe_cmd.output());
        (list.join().expect("list models thread"), probe.join().expect("probe providers thread"))
    });
    let listed = listed_out.map_err(|error| CliError::failure(format!("pi could not be run: {error}")))?;
    if !listed.status.success() {
        return Err(CliError::failure(format!("pi could not list its models: {}", String::from_utf8_lossy(&listed.stderr).trim())));
    }
    let models = parse_model_table(&String::from_utf8_lossy(&listed.stdout));
    let mut signed_in: Vec<String> = Vec::new();
    for (provider, _) in &models {
        if !signed_in.iter().any(|seen| seen == provider) {
            signed_in.push(provider.clone());
        }
    }
    let probed = probed_out.map_err(|error| CliError::failure(format!("pi could not be run: {error}")))?;
    let combined = format!("{}\n{}", String::from_utf8_lossy(&probed.stdout), String::from_utf8_lossy(&probed.stderr));
    let mut known = parse_provider_list(&combined);
    if known.is_empty()
        && let Ok(listed) = pi_for_owner(ctx, &["auth", "providers"], &[])?.stdin(std::process::Stdio::null()).output()
        && listed.status.success()
    {
        known = parse_providers_command(&String::from_utf8_lossy(&listed.stdout));
    }
    let mut providers: Vec<(String, bool)> = known
        .into_iter()
        .map(|provider| {
            let ready = signed_in.iter().any(|seen| seen == &provider);
            (provider, ready)
        })
        .collect();
    for provider in signed_in {
        if !providers.iter().any(|(seen, _)| seen == &provider) {
            providers.push((provider, true));
        }
    }
    Ok(providers)
}

/// `ghost model list [search]`: pi's own list, as pi prints it; with `--json`, each line of it as
/// `{ provider, model }`, for the desktop's widget. pi lists the models of the providers it is signed in to.
fn listed_models(ctx: &mut Context) -> Result<i32, CliError> {
    let search = ctx.parsed.positionals[1..].to_vec();
    let (table, pairs) = pi_models(ctx, &search)?;
    if !ctx.parsed.boolean("json") {
        ctx.out(&table);
        return Ok(EXIT_SUCCESS);
    }
    // For the widget: each line of it, by provider and model, in pi's own order.
    let models: Vec<Value> = pairs.iter().map(|(provider, model)| json!({ "provider": provider, "model": model })).collect();
    // And the ones a short list offers: of each model, its latest version only.
    let latest: Vec<Value> = latest_versions(&pairs).into_iter().map(|(provider, model)| json!({ "provider": provider, "model": model })).collect();
    ctx.emit(&json!({ "models": models, "latest": latest }), || Rendered::Secondary(String::new()));
    Ok(EXIT_SUCCESS)
}

/// `ghost model providers [--json] [-q]`: valid pi providers and which are signed in.
fn providers_command(ctx: &mut Context) -> Result<i32, CliError> {
    let providers = discover_providers(ctx)?;
    let body = json!({
        "providers": providers.iter().map(|(provider, signed_in)| json!({ "provider": provider, "signedIn": signed_in })).collect::<Vec<_>>()
    });
    ctx.emit(&body, || {
        if providers.is_empty() {
            return Rendered::Both { human: "No providers found.\n".to_string(), quiet: String::new() };
        }
        let rows: Vec<Vec<String>> = providers
            .iter()
            .map(|(provider, signed_in)| vec![provider.clone(), if *signed_in { "signed in".to_string() } else { String::new() }])
            .collect();
        Rendered::Both { human: format!("{}\n", table(&rows, None)), quiet: providers.iter().map(|(provider, _)| format!("{provider}\n")).collect() }
    });
    Ok(EXIT_SUCCESS)
}

/// A model's name as the line it belongs to and its version in that line: `claude-fable-5-2` is `claude-fable` at
/// 5.2, `gpt-6.2-sol` is `gpt-sol` at 6.2, and a date at a name's end (`-20251001`, `-2024-08-06`) is the same
/// version of the same line, dated.
fn line_and_version(name: &str) -> (String, Vec<u64>) {
    let mut words: Vec<&str> = name.split('-').collect();
    let digits = |word: &str, count: usize| word.len() == count && word.bytes().all(|b| b.is_ascii_digit());
    if words.len() > 1 && words.last().is_some_and(|last| digits(last, 8)) {
        words.pop();
    } else if words.len() > 3 && digits(words[words.len() - 3], 4) && digits(words[words.len() - 2], 2) && digits(words[words.len() - 1], 2) {
        words.truncate(words.len() - 3);
    }
    let numeric = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let version = words.iter().filter(|word| numeric(word)).flat_map(|word| word.split('.')).filter_map(|part| part.parse().ok()).collect();
    (words.iter().filter(|word| !numeric(word)).copied().collect::<Vec<_>>().join("-"), version)
}

/// Of each provider's models, the latest version of each line, in the order they were listed: the higher version,
/// and of one version the shorter name, which is the plain one and not a dated copy of it.
pub(crate) fn latest_versions(models: &[(String, String)]) -> Vec<(String, String)> {
    let mut best: std::collections::HashMap<(String, String), (Vec<u64>, usize)> = std::collections::HashMap::with_capacity(models.len());
    for (at, (provider, model)) in models.iter().enumerate() {
        let (line, version) = line_and_version(model);
        match best.entry((provider.clone(), line)) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (holds, kept) = entry.get_mut();
                if version > *holds || (version == *holds && model.len() < models[*kept].1.len()) {
                    *holds = version;
                    *kept = at;
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((version, at));
            }
        }
    }
    let mut kept: Vec<usize> = best.into_values().map(|(_, at)| at).collect();
    kept.sort_unstable();
    kept.into_iter().map(|at| models[at].clone()).collect()
}

/// `ghost model login [provider] [--api-key] [--no-browser]`: pi's own sign in, which opens the browser or asks
/// for a key, so it is given the terminal. Without a provider, guides the owner through choosing one, signing in,
/// and optionally switching to one of its models.
fn sign_in(ctx: &mut Context) -> Result<i32, CliError> {
    if !(ctx.runtime.stdin.is_tty && ctx.runtime.stdout_is_tty) {
        return Err(CliError::usage("A sign in is done by its owner at a terminal: run `ghost model login [provider]` in one."));
    }
    if let Some(provider) = ctx.parsed.positionals.get(1).cloned() {
        if !valid_provider(&provider) {
            return Err(CliError::usage(format!("Invalid provider name \"{provider}\"; run `ghost model providers` to list valid providers.")));
        }
        let mut args = vec![provider];
        for flag in ["api-key", "no-browser"] {
            if ctx.parsed.boolean(flag) {
                args.push(format!("--{flag}"));
            }
        }
        let status =
            pi_for_owner(ctx, &["auth", "login"], &args)?.status().map_err(|error| CliError::failure(format!("pi could not be run: {error}")))?;
        return Ok(if status.success() { EXIT_SUCCESS } else { 1 });
    }
    let providers = discover_providers(ctx)?;
    if providers.is_empty() {
        return Err(CliError::failure("No providers found from pi; run `ghost model login <provider>` directly."));
    }
    let rows: Vec<Vec<String>> = providers
        .iter()
        .enumerate()
        .map(|(index, (provider, signed_in))| {
            vec![(index + 1).to_string(), provider.clone(), if *signed_in { "signed in".to_string() } else { String::new() }]
        })
        .collect();
    ctx.out(&format!("{}\n", table(&rows, None)));
    ctx.out("Provider number or name (Enter cancels): ");
    let typed = typed_line(&mut ctx.runtime.stdin.reader);
    if typed.is_empty() {
        return Ok(EXIT_SUCCESS);
    }
    let provider = typed
        .parse::<usize>()
        .ok()
        .and_then(|number| providers.get(number.checked_sub(1)?))
        .or_else(|| providers.iter().find(|(name, _)| name == &typed))
        .map(|(name, _)| name.clone())
        .ok_or_else(|| CliError::usage(format!("\"{typed}\" is not a listed provider; nothing was changed.")))?;
    let mut args = vec![provider.clone()];
    let mut has_flag = false;
    for flag in ["api-key", "no-browser"] {
        if ctx.parsed.boolean(flag) {
            args.push(format!("--{flag}"));
            has_flag = true;
        }
    }
    if !has_flag {
        ctx.out("Sign-in method — 1 default, 2 API key, 3 no browser [1]: ");
        match typed_line(&mut ctx.runtime.stdin.reader).as_str() {
            "" | "1" | "default" => {}
            "2" | "api-key" | "--api-key" => args.push("--api-key".to_string()),
            "3" | "no-browser" | "--no-browser" => args.push("--no-browser".to_string()),
            other => return Err(CliError::usage(format!("\"{other}\" is not 1, 2, or 3; nothing was changed."))),
        }
    }
    let status =
        pi_for_owner(ctx, &["auth", "login"], &args)?.status().map_err(|error| CliError::failure(format!("pi could not be run: {error}")))?;
    if !status.success() {
        return Ok(1);
    }
    // Offer the signed-in provider's latest models so the owner can switch immediately.
    let (_, models) = pi_models(ctx, &[])?;
    let offered: Vec<String> = latest_versions(&models).into_iter().filter(|(of, _)| of == &provider).map(|(_, model)| model).collect();
    if offered.is_empty() {
        return Ok(EXIT_SUCCESS);
    }
    let rows: Vec<Vec<String>> = offered.iter().enumerate().map(|(index, model)| vec![(index + 1).to_string(), model.clone()]).collect();
    ctx.out(&format!("\n{}\n", table(&rows, None)));
    ctx.out("Model to use (Enter keeps current): ");
    let typed = typed_line(&mut ctx.runtime.stdin.reader);
    if typed.is_empty() {
        return Ok(EXIT_SUCCESS);
    }
    let model = typed
        .parse::<usize>()
        .ok()
        .and_then(|number| offered.get(number.checked_sub(1)?))
        .or_else(|| offered.iter().find(|name| *name == &typed))
        .cloned()
        .ok_or_else(|| CliError::usage(format!("\"{typed}\" is not a number from 1 to {}; model was not changed.", offered.len())))?;
    let body = ctx.request("PUT", "/api/ghost/model", Some(&json!({ "model": format!("{provider}/{model}") })))?;
    let machine = ctx.client()?.machine().map(str::to_string);
    let sentence = format!("{}\n", answers(&body["model"], machine.as_deref()));
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}

/// `ghost model logout <provider>`: remove pi's stored credentials for `provider`.
fn sign_out(ctx: &mut Context) -> Result<i32, CliError> {
    let Some(provider) = ctx.parsed.positionals.get(1).cloned() else {
        return Err(CliError::usage("ghost model logout <provider>: name a signed-in provider to sign out of (`ghost model providers` lists them)."));
    };
    if !valid_provider(&provider) {
        return Err(CliError::usage(format!("Invalid provider name \"{provider}\"; run `ghost model providers` to list valid providers.")));
    }
    let ran = pi_for_owner(ctx, &["auth", "logout"], std::slice::from_ref(&provider))?
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| CliError::failure(format!("pi could not be run: {error}")))?;
    if !ran.status.success() {
        let stderr = String::from_utf8_lossy(&ran.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&ran.stdout).trim().to_string();
        let why = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("pi could not sign out of {provider}.")
        };
        return Err(CliError::failure(why));
    }
    ctx.emit(&json!({ "provider": provider, "loggedOut": true }), || Rendered::Secondary(format!("Signed out of {provider}.\n")));
    Ok(EXIT_SUCCESS)
}

pub fn model_command(ctx: &mut Context) -> Result<i32, CliError> {
    let chosen = ctx.parsed.positionals.first().cloned();
    if ctx.parsed.positionals.len() > 1 && !matches!(chosen.as_deref(), Some("list" | "login" | "logout")) {
        return Err(CliError::usage("ghost model takes a second word only after list, login, or logout."));
    }
    for flag in ["api-key", "no-browser"] {
        if ctx.parsed.boolean(flag) && chosen.as_deref() != Some("login") {
            return Err(CliError::usage(format!("--{flag} is only for `ghost model login`.")));
        }
    }
    let body = match chosen.as_deref() {
        None => json!({ "model": ctx.request("GET", "/api/ghost", None)?.get("model").cloned().unwrap_or(Value::Bool(false)) }),
        Some("local") => ctx.request("PUT", "/api/ghost/model", Some(&json!({ "model": "local" })))?,
        // A cloud model: `cloud` is the model pi is set to, and a name with a slash in it is that model, by pi's own
        // name for it. The choice is the owner's and is taken at their word: `ghost model` says what it means.
        Some(said) if said == "cloud" || crate::config::model_choice(said).is_some_and(|(_, named)| named.is_some()) => {
            ctx.request("PUT", "/api/ghost/model", Some(&json!({ "model": said })))?
        }
        // The models and the sign in are pi's: these are pi's own commands, run for the owner.
        Some("list") => return listed_models(ctx),
        Some("providers") => return providers_command(ctx),
        Some("login") => return sign_in(ctx),
        Some("logout") => return sign_out(ctx),
        Some(other) => {
            return Err(CliError::usage(format!(
                "ghost model does not know \"{other}\"; use local, cloud, a model as `ghost model list` names it (<provider>/<model>), list, providers, login, or logout."
            )));
        }
    };

    let machine = ctx.client()?.machine().map(str::to_string);
    let sentence = format!("{}\n", answers(&body["model"], machine.as_deref()));
    ctx.emit(&body, || match chosen {
        Some(_) => Rendered::Secondary(sentence),
        None => Rendered::Both { human: sentence, quiet: format!("{}\n", body["model"]["where"].as_str().unwrap_or("none")) },
    });
    Ok(EXIT_SUCCESS)
}

// ── Hooks ───────────────────────────────────────────────────────────────

/// The `(event, name, description)` of every hook in a `hooks.json` document,
/// admitted by the daemon's own rules and refusals, so `ghost hooks` never
/// lists what ghostd would not run.
fn hook_rows(document: &Value, path: &str) -> Result<Vec<Vec<String>>, CliError> {
    let hooks = crate::hooks::parse_hooks_document(document, path).map_err(CliError::failure)?;
    Ok(hooks.into_iter().map(|hook| vec![crate::hooks::SESSION_STOP.to_string(), hook.name, hook.description]).collect())
}

/// `ghost hooks [status|show|set <file>]` over the daemon's `hooks.json`.
pub fn hooks_command(ctx: &mut Context) -> Result<i32, CliError> {
    let (action, file) = action_and_file(ctx, "status");
    let body = match (action.as_str(), file) {
        ("status" | "show", Some(_)) => return Err(CliError::usage(format!("ghost hooks {action} takes no further arguments"))),
        ("status" | "show", None) => ctx.request("GET", "/api/hooks/config", None)?,
        ("set", None) => return Err(CliError::usage("ghost hooks set needs a JSON file path")),
        ("set", Some(file)) => {
            let document = read_argument_json(&file)?;
            ctx.request("PUT", "/api/hooks/config", Some(&document))?
        }
        _ => return Err(CliError::usage(format!("ghost hooks does not know \"{action}\"; use status, show, or set."))),
    };
    let there = ctx.elsewhere()?;
    let rendered = if ctx.parsed.boolean("json") {
        // --json prints the API body as it came, unexamined.
        Rendered::Secondary(String::new())
    } else if action == "show" {
        primary(format!("{}\n", serde_json::to_string_pretty(&body).unwrap_or_default()))
    } else {
        let path = body["path"].as_str().unwrap_or("hooks.json");
        let rows = hook_rows(&body["document"], path)?;
        if action == "set" {
            Rendered::Secondary(format!("Replaced {path}{there} ({} {}).\n", rows.len(), if rows.len() == 1 { "hook" } else { "hooks" }))
        } else {
            Rendered::Both {
                human: if rows.is_empty() {
                    "No hooks configured.\n".to_string()
                } else {
                    format!("{}\n", table(&rows, Some(&["EVENT", "NAME", "DESCRIPTION"])))
                },
                quiet: rows.iter().map(|row| format!("{}\n", row[1])).collect(),
            }
        }
    };
    ctx.emit(&body, || rendered);
    Ok(EXIT_SUCCESS)
}
