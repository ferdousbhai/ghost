//! Every verb but `say`: each asks the daemon one thing and prints the answer
//! as a table, a transcript, or one acknowledging sentence.
use super::common::{read_argument_file_or_stdin, typed_line};
use super::output::{Rendered, primary, relative_time, table};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::ghosts::{self, GhostAddress};
use serde_json::{Map, Value, json};

// ── The conversation ────────────────────────────────────────────────────

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn fenced_block(body: &str) -> String {
    let longest = body.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{body}\n{fence}")
}

fn render_transcript_part(part: &Value) -> String {
    let kind = part.get("type").and_then(Value::as_str);
    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
    let name = part.get("name").and_then(Value::as_str);
    let command = part.get("arguments").and_then(|arguments| arguments.get("command")).and_then(Value::as_str);
    let status_suffix = if part["failed"] == true {
        " ✗"
    } else if part["running"] == true {
        " (running)"
    } else {
        ""
    };
    match (kind, name, command) {
        (Some("thinking"), _, _) => text.trim().lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n"),
        // What the answer has cards for: each item's title, and who it is from or where it is.
        (Some("sources"), _, _) => {
            let named = |source: &Value| match (source["title"].as_str(), source["from"].as_str()) {
                (Some(title), Some(from)) => Some(format!("{title} ({from})")),
                (title, _) => title.map(str::to_string),
            };
            let cited: Vec<String> = items(part, "cited").iter().filter_map(named).collect();
            if cited.is_empty() { String::new() } else { format!("> Sources: {}", cited.join("; ")) }
        }
        // What the ghost asked and what the owner answered.
        (Some("toolCall"), Some("ask_question"), _) => {
            let output = part.get("output").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            match output {
                Some(answer) => format!("> ⚙ Asking you → {answer}"),
                None => format!("> ⚙ Asking you{status_suffix}"),
            }
        }
        (Some("toolCall"), Some("update_steps"), _) => {
            let args = part.get("arguments").unwrap_or(&Value::Null);
            let head = crate::turn::call_shown("update_steps", args);
            match crate::turn::steps_of("update_steps", args) {
                Some(steps) => {
                    let body = crate::turn::format_steps_lines(&steps).lines().map(|l| format!(">   {l}")).collect::<Vec<_>>().join("\n");
                    format!("> {head}\n{body}")
                }
                None => format!("> ⚙ {head}"),
            }
        }
        (Some("toolCall"), Some("bash"), Some(command)) => {
            let output = part.get("output").and_then(Value::as_str).map_or_else(String::new, |output| format!("\n{}", output.trim_end()));
            fenced_block(&format!("$ {command}{status_suffix}{output}"))
        }
        (Some("toolCall"), name, _) => {
            let args = part.get("arguments").unwrap_or(&Value::Null);
            let label = crate::turn::call_shown(name.unwrap_or("tool"), args);
            match part.get("output").and_then(Value::as_str).map(str::trim_end).filter(|s| !s.is_empty()) {
                Some(out) => format!("> ⚙ {label}{status_suffix}\n{}", fenced_block(out)),
                None => format!("> ⚙ {label}{status_suffix}"),
            }
        }
        (Some("notice"), _, _) => {
            let failed = if part["failed"] == true { " ✗" } else { "" };
            let label = text.trim();
            if label.is_empty() {
                String::new()
            } else {
                match part.get("detail").and_then(Value::as_str).map(str::trim_end).filter(|s| !s.is_empty()) {
                    Some(detail) => format!("> ▸ {label}{failed}\n{}", fenced_block(detail)),
                    None => format!("> ▸ {label}{failed}"),
                }
            }
        }
        _ => text.to_string(),
    }
}

fn active_lane_markdown(active: &Value, include_asked: bool) -> String {
    let mut sections = Vec::new();
    if include_asked && let Some(asked) = active["asked"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!("**you:**\n\n{asked}"));
    }
    let status =
        active["doing"].as_str().map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| "working".to_string(), |doing| format!("working — {doing}"));
    let mut lines: Vec<String> = items(active, "parts").iter().map(render_transcript_part).filter(|l| !l.is_empty()).collect();
    if lines.is_empty()
        && let Some(said) = active["said"].as_str().map(str::trim).filter(|s| !s.is_empty())
    {
        lines.push(said.to_string());
    }
    for draft in items(active, "drafts") {
        let app = draft["app"].as_str().unwrap_or("draft");
        let title = draft["title"].as_str().unwrap_or("");
        let head = if title.is_empty() { format!("> Draft ({app}):") } else { format!("> Draft ({app} · {title}):") };
        if let Some(body) = draft["text"].as_str().map(str::trim_end).filter(|s| !s.is_empty()) {
            lines.push(format!("{head}\n{}", fenced_block(body)));
        } else {
            lines.push(head);
        }
    }
    if let Some(question) = active.get("question").filter(|q| q.is_object()) {
        let qs = items(question, "questions");
        if !qs.is_empty() {
            for q in qs {
                let q_text = q["text"].as_str().unwrap_or("");
                if !q_text.is_empty() {
                    lines.push(format!("> ⚙ Open question: {q_text}"));
                }
                for (i, opt) in items(q, "options").iter().enumerate() {
                    if let Some(label) = opt["label"].as_str().filter(|s| !s.is_empty()) {
                        lines.push(format!(">   {}. {label}", i + 1));
                    }
                }
            }
        } else if let Some(q_text) = question["text"].as_str().filter(|s| !s.is_empty()) {
            lines.push(format!("> ⚙ Open question: {q_text}"));
        }
    }
    let queued: Vec<&str> = items(active, "followUp").iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect();
    if !queued.is_empty() {
        lines.push(format!("> Queued follow-ups: {}", queued.join(" | ")));
    }
    if lines.is_empty() {
        sections.push(format!("**ghost ({status}):**"));
    } else {
        sections.push(format!("**ghost ({status}):**\n\n{}", lines.join("\n")));
    }
    sections.join("\n\n")
}

fn transcript_markdown(body: &Value) -> String {
    let message = |message: &Value| {
        let heading = match message.get("role").and_then(Value::as_str) {
            Some("user") => "you",
            // What arrived while the owner was away, as the ghost was handed it.
            Some("inbox") => "Inbox",
            _ => "ghost",
        };
        // Everything the turn held, in order: reasoning quoted, a command with what it printed, then what was said.
        let lines: Vec<String> = items(message, "content").iter().map(render_transcript_part).filter(|line| !line.is_empty()).collect();
        format!("**{heading}:**\n\n{}", lines.join("\n"))
    };
    let msgs = items(body, "messages");
    let mut rendered: Vec<String> = msgs.iter().map(message).collect();
    if let Some(active) = body.get("active").filter(|v| v.is_object()) {
        rendered.push(active_lane_markdown(active, msgs.is_empty()));
    }
    rendered.join("\n\n")
}

fn pagination_summary(start: u64, count: u64, total: u64, singular: &str, plural: &str) -> String {
    if start > 0 {
        format!("showing {}-{} of {total} {plural}", start + 1, start + count)
    } else if total > count {
        format!("showing {count} of {total} {plural}")
    } else {
        format!("{total} {}", if total == 1 { singular } else { plural })
    }
}

fn percent_encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn emit_sessions(ctx: &mut Context) -> Result<i32, CliError> {
    let response = ctx.request("GET", "/api/conversation/sessions", None)?;
    ctx.emit(&response, || {
        let list = items(&response, "sessions");
        if list.is_empty() {
            return Rendered::Both { human: "No sessions.\n".to_string(), quiet: String::new() };
        }
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|s| {
                let id = s["id"].as_str().unwrap_or("");
                let tag = if s["current"] == true { format!("{id} (live)") } else { id.to_string() };
                let updated = s["updatedAt"].as_str().or_else(|| s["createdAt"].as_str()).unwrap_or("").get(..16).unwrap_or("").replace('T', " ");
                let count = s["messageCount"].as_u64().unwrap_or(0).to_string();
                let preview = s["preview"].as_str().unwrap_or("");
                vec![tag, updated, format!("{count} msgs"), preview.to_string()]
            })
            .collect();
        let quiet = list.iter().filter_map(|s| s["id"].as_str()).collect::<Vec<_>>().join("\n") + "\n";
        let human = format!(
            "{}\n(read a session with `ghost show --session <id> --limit 20`, or search all with `ghost show --search <q> --all`)\n",
            table(&rows, Some(&["SESSION", "UPDATED", "SIZE", "PREVIEW"]))
        );
        Rendered::Both { human, quiet }
    });
    Ok(EXIT_SUCCESS)
}

/// `ghost archive [list | delete <id|--all> --yes]`: list or permanently wipe archived sessions.
pub fn archive_command(ctx: &mut Context) -> Result<i32, CliError> {
    let pos = ctx.parsed.positionals.clone();
    match pos.first().map(String::as_str) {
        None | Some("list") if pos.len() <= 1 => {
            if ctx.parsed.boolean("yes") || ctx.parsed.boolean("all") {
                return Err(CliError::usage("`ghost archive list` takes no --all or --yes flags."));
            }
            emit_sessions(ctx)
        }
        Some("delete") => {
            if !ctx.parsed.boolean("yes") {
                let target_hint =
                    if ctx.parsed.boolean("all") { "--all".to_string() } else { pos.get(1).cloned().unwrap_or_else(|| "<id|--all>".to_string()) };
                return Err(CliError::usage(format!(
                    "Nothing was deleted: `ghost archive delete` permanently removes archived logs and requires --yes. Try: ghost archive delete {target_hint} --yes"
                )));
            }
            let all = ctx.parsed.boolean("all");
            let id = pos.get(1).map(String::as_str);
            let (path, label) = match (all, id) {
                (true, None) => ("/api/conversation/sessions".to_string(), "all archived sessions".to_string()),
                (false, Some(id)) => (format!("/api/conversation/sessions/{}", percent_encode_query(id)), format!("archived session {id}")),
                _ => return Err(CliError::usage("Use either `ghost archive delete <id> --yes` or `ghost archive delete --all --yes`.")),
            };
            let response = ctx.request("DELETE", &path, None)?;
            let count = response["deleted"].as_u64().unwrap_or(0);
            ctx.emit(&response, || {
                Rendered::Secondary(if all {
                    format!("Deleted {count} archived session{}.\n", if count == 1 { "" } else { "s" })
                } else {
                    format!("Deleted {label}.\n")
                })
            });
            Ok(EXIT_SUCCESS)
        }
        _ => Err(CliError::usage("ghost archive takes `list` or `delete <id|--all> --yes`. Try: ghost archive list")),
    }
}

/// `ghost show`: the conversation as Markdown, timeline/lane index (`--index`),
/// or ranked search/filter hits (`--search`, `--lane`, `--role`, `--since`, `--until`, `--all`).
/// Without --offset or --around, prints the newest page; `--around <n>` reads a verbatim window centered on message `n`.
pub fn show_command(ctx: &mut Context) -> Result<i32, CliError> {
    let (limit, offset, around) = (ctx.parsed.number("limit")?, ctx.parsed.number("offset")?, ctx.parsed.number("around")?);
    let index = ctx.parsed.boolean("index");
    let search = ctx.parsed.string("search").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let session = ctx.parsed.string("session").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let lane = ctx.parsed.string("lane").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let role = ctx.parsed.string("role").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let since = ctx.parsed.string("since").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let until = ctx.parsed.string("until").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let all = ctx.parsed.boolean("all");
    if around.is_some() && offset.is_some() {
        return Err(CliError::usage("Use either --offset or --around, not both."));
    }
    if all && session.is_some() {
        return Err(CliError::usage("Use either --all or --session <id>, not both."));
    }
    if index && (search.is_some() || role.is_some() || around.is_some()) {
        return Err(CliError::usage("`ghost show --index` cannot be combined with --search, --role, or --around."));
    }
    if let Some(r) = &role
        && !crate::conversation_log::is_valid_search_role(r)
    {
        return Err(CliError::usage("--role must be one of user, assistant, command, inbox."));
    }
    let push_scope_params = |pairs: &mut Vec<String>| {
        if all {
            pairs.push("all=1".to_string());
        } else if let Some(s) = &session {
            pairs.push(format!("session={}", percent_encode_query(s)));
        }
        if let Some(l) = &lane {
            pairs.push(format!("lane={}", percent_encode_query(l)));
        }
        if let Some(s) = &since {
            pairs.push(format!("since={}", percent_encode_query(s)));
        }
        if let Some(u) = &until {
            pairs.push(format!("until={}", percent_encode_query(u)));
        }
        if let Some(n) = offset {
            pairs.push(format!("offset={n}"));
        }
        if let Some(n) = limit {
            pairs.push(format!("limit={n}"));
        }
    };
    if index {
        let mut pairs = vec!["index=1".to_string()];
        push_scope_params(&mut pairs);
        let response = ctx.request("GET", &format!("/api/conversation/transcript?{}", pairs.join("&")), None)?;
        ctx.emit(&response, || {
            let buckets = items(&response, "buckets");
            let total_buckets = response["totalBuckets"].as_u64().unwrap_or(buckets.len() as u64);
            let total = response["total"].as_u64().unwrap_or(0);
            let start = response["offset"].as_u64().unwrap_or(offset.unwrap_or(0));
            if buckets.is_empty() {
                return Rendered::Both { human: format!("No matching timeline buckets ({total} messages).\n"), quiet: String::new() };
            }
            let lines: Vec<String> = buckets
                .iter()
                .map(|b| {
                    let date = b["date"].as_str().unwrap_or("undated");
                    let first = b["firstOffset"].as_u64().unwrap_or(0);
                    let last = b["lastOffset"].as_u64().unwrap_or(first);
                    let msgs = b["messages"].as_u64().unwrap_or(0);
                    let session_tag = b["session"].as_str().filter(|s| *s != "current").map(|s| format!(" ({s})")).unwrap_or_default();
                    let lane_tag = b["lane"].as_str().map(|l| format!(" [{l}]")).unwrap_or_default();
                    let preview = b["preview"].as_str().unwrap_or("");
                    format!("{date}{session_tag}{lane_tag}  #{first}..#{last} ({msgs} msgs)  {preview}")
                })
                .collect();
            let quiet = format!("{}\n", lines.join("\n"));
            let shown = pagination_summary(start, buckets.len() as u64, total_buckets, "bucket", "buckets");
            let hint =
                if all || session.is_some() { "ghost show [--session <id>] --offset <n> --limit <k>" } else { "ghost show --offset <n> --limit <k>" };
            let human = format!("{quiet}\n({shown} across {total} messages; inspect with `{hint}`)\n");
            Rendered::Both { human, quiet }
        });
        return Ok(EXIT_SUCCESS);
    }
    let lane_transcript = lane.is_some() && search.is_none() && role.is_none() && since.is_none() && until.is_none() && !all && around.is_none();
    if lane_transcript
        && let Some(ref l) = lane
        && !crate::lanes::is_valid_lane_id(l)
    {
        return Err(CliError::usage("--lane must be a valid lane identifier."));
    }
    if !lane_transcript && (search.is_some() || lane.is_some() || role.is_some() || since.is_some() || until.is_some() || all) {
        let mut pairs = Vec::new();
        if let Some(q) = &search {
            pairs.push(format!("q={}", percent_encode_query(q)));
        }
        if let Some(r) = &role {
            pairs.push(format!("role={}", percent_encode_query(r)));
        }
        push_scope_params(&mut pairs);
        let response = ctx.request("GET", &format!("/api/conversation/transcript?{}", pairs.join("&")), None)?;
        ctx.emit(&response, || {
            let matches = items(&response, "matches");
            let total_matches = response["totalMatches"].as_u64().unwrap_or(matches.len() as u64);
            let total = response["total"].as_u64().unwrap_or(0);
            let start = response["offset"].as_u64().unwrap_or(offset.unwrap_or(0));
            if matches.is_empty() {
                let what = search.as_deref().map(|q| format!(" for \"{q}\"")).unwrap_or_default();
                return Rendered::Both { human: format!("No matches{what} ({total} messages).\n"), quiet: String::new() };
            }
            let lines: Vec<String> = matches
                .iter()
                .map(|hit| {
                    let off = hit["offset"].as_u64().unwrap_or(0);
                    let at = hit["at"].as_str().unwrap_or("").get(..16).unwrap_or("").replace('T', " ");
                    let role = hit["role"].as_str().unwrap_or("message");
                    let session_tag = hit["session"].as_str().filter(|s| *s != "current").map(|s| format!(" ({s})")).unwrap_or_default();
                    let lane_tag = hit["lane"].as_str().map(|l| format!(" [{l}]")).unwrap_or_default();
                    let snippet = hit["snippet"].as_str().unwrap_or("");
                    format!("#{off}{session_tag}  {at}{lane_tag}  {role}: {snippet}")
                })
                .collect();
            let quiet = format!("{}\n", lines.join("\n"));
            let shown = pagination_summary(start, matches.len() as u64, total_matches, "match", "matches");
            let hint = if all || session.is_some() { "ghost show [--session <id>] --around <n>" } else { "ghost show --around <n>" };
            let human = format!("{quiet}\n({shown} across {total} messages; read context with `{hint}`)\n");
            Rendered::Both { human, quiet }
        });
        return Ok(EXIT_SUCCESS);
    }
    let (limit, offset) = match around {
        Some(center) => {
            let window = limit.unwrap_or(7).max(1);
            (Some(window), Some(center.saturating_sub(window / 2)))
        }
        None => (limit, offset),
    };
    let page = |ctx: &mut Context, from: Option<u64>, use_tail: bool| {
        let mut pairs: Vec<String> = Vec::new();
        if let Some(s) = &session {
            pairs.push(format!("session={}", percent_encode_query(s)));
        }
        if lane_transcript && let Some(l) = &lane {
            pairs.push(format!("lane={}", percent_encode_query(l)));
            pairs.push("view=messages".to_string());
            if use_tail {
                pairs.push("tail=1".to_string());
            }
        }
        for (key, value) in [("limit", limit), ("offset", from)] {
            if let Some(v) = value {
                pairs.push(format!("{key}={v}"));
            }
        }
        let query = if pairs.is_empty() { String::new() } else { format!("?{}", pairs.join("&")) };
        ctx.request("GET", &format!("/api/conversation/transcript{query}"), None)
    };
    let count = |body: &Value| items(body, "messages").len() as u64;
    let total = |body: &Value| body["total"].as_u64().unwrap_or(0);
    let mut response = page(ctx, offset, lane_transcript && offset.is_none())?;
    // The first message shown, counted from zero.
    let mut first = response.get("offset").and_then(Value::as_u64).or(offset).unwrap_or(0);
    if !lane_transcript && offset.is_none() && response["truncated"] == true {
        first = total(&response).saturating_sub(count(&response));
        response = page(ctx, Some(first), false)?;
    }
    ctx.emit(&response, || {
        let (total, count) = (total(&response), count(&response));
        let has_active = response.get("active").is_some_and(Value::is_object);
        if total == 0 && !has_active {
            return Rendered::Both { human: "No messages.\n".to_string(), quiet: String::new() };
        }
        if count == 0 && !has_active {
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

/// `ghost stop`: stop the running turn, one targeted lane, or all running turns.
pub fn stop_command(ctx: &mut Context) -> Result<i32, CliError> {
    let mut payload = Map::new();
    if ctx.parsed.boolean("all") {
        payload.insert("all".to_string(), Value::Bool(true));
    }
    if let Some(lane) = ctx.parsed.string("lane").map(str::trim).filter(|s| !s.is_empty()) {
        if !crate::lanes::is_valid_lane_id(lane) {
            return Err(CliError::usage("--lane must be a valid lane identifier."));
        }
        payload.insert("lane".to_string(), json!(lane));
    }
    let response = ctx.request("POST", "/api/conversation/stop", Some(&Value::Object(payload)))?;
    ctx.emit(&response, || Rendered::Secondary("Stopped.\n".to_string()));
    Ok(EXIT_SUCCESS)
}

/// `ghost lane [list [--all | --closed] | close <id> [--stop] [--reopen]]`: inspect working/open/closed threads,
/// or close/reopen one.
pub fn lane_command(ctx: &mut Context) -> Result<i32, CliError> {
    let action = ctx.parsed.positionals.first().cloned().unwrap_or_else(|| "list".to_string());
    let target = ctx.parsed.positionals.get(1).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let extra = ctx.parsed.positionals.len() > 1;
    let show_all = ctx.parsed.boolean("all");
    let show_closed = ctx.parsed.boolean("closed");
    match action.as_str() {
        "list" => {
            if extra {
                return Err(CliError::usage("ghost lane list takes no extra arguments."));
            }
            if ctx.parsed.boolean("reopen") || ctx.parsed.boolean("stop") {
                return Err(CliError::usage("--stop and --reopen are only valid with `ghost lane close`."));
            }
            if show_all && show_closed {
                return Err(CliError::usage("Use either --all or --closed, not both."));
            }
            let path = if show_all || show_closed { "/api/conversation?closed=1" } else { "/api/conversation" };
            let conv = ctx.request("GET", path, None)?;
            let active = conv["activeLanes"].as_array().cloned().unwrap_or_default();
            let open = conv["openLanes"].as_array().cloned().unwrap_or_default();
            let closed = conv["closedLanes"].as_array().cloned().unwrap_or_default();
            let mut payload = json!({ "activeLanes": active, "openLanes": open });
            if show_all || show_closed {
                payload["closedLanes"] = Value::Array(closed.clone());
            }
            ctx.emit(&payload, || {
                let mut rows = Vec::new();
                let mut quiet_lines = Vec::new();
                if !show_closed {
                    for lane in &active {
                        let id = lane["lane"].as_str().unwrap_or("main");
                        let asked = lane["asked"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                        let q_text = lane["question"]["text"].as_str().map(str::trim).filter(|s| !s.is_empty());
                        let (state, status) = match q_text {
                            Some(q) => ("asking", format!("Asking you: {q}")),
                            None => ("working", lane["doing"].as_str().filter(|s| !s.is_empty()).unwrap_or("Working").to_string()),
                        };
                        rows.push(vec![id.to_string(), state.to_string(), asked.to_string(), status]);
                        quiet_lines.push(id.to_string());
                    }
                    for lane in &open {
                        let id = lane["lane"].as_str().unwrap_or("main");
                        let state = if lane["failed"] == Value::Bool(true) {
                            "failed"
                        } else if lane["unread"] == Value::Bool(true) {
                            "unread"
                        } else {
                            "open"
                        };
                        let title = lane["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                        let preview = lane["preview"].as_str().unwrap_or("");
                        rows.push(vec![id.to_string(), state.to_string(), title.to_string(), preview.to_string()]);
                        quiet_lines.push(id.to_string());
                    }
                }
                if show_all || show_closed {
                    for lane in &closed {
                        let id = lane["lane"].as_str().unwrap_or("main");
                        let title = lane["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                        let preview = lane["preview"].as_str().unwrap_or("");
                        rows.push(vec![id.to_string(), "closed".to_string(), title.to_string(), preview.to_string()]);
                        quiet_lines.push(id.to_string());
                    }
                }
                if rows.is_empty() {
                    let msg = if show_closed { "No closed threads.\n" } else { "No working or open threads.\n" };
                    return Rendered::Both { human: msg.to_string(), quiet: String::new() };
                }
                Rendered::Both {
                    human: format!("{}\n", table(&rows, Some(&["LANE", "STATE", "THREAD", "STATUS"]))),
                    quiet: format!("{}\n", quiet_lines.join("\n")),
                }
            });
            Ok(EXIT_SUCCESS)
        }
        "close" => {
            if show_all || show_closed {
                return Err(CliError::usage("--all and --closed are only valid with `ghost lane list`."));
            }
            let Some(lane) = target else {
                return Err(CliError::usage("ghost lane close requires a lane id. Try: ghost lane list"));
            };
            if !crate::lanes::is_valid_lane_id(&lane) {
                return Err(CliError::usage("lane must be a valid lane identifier."));
            }
            let reopen = ctx.parsed.boolean("reopen");
            let stop = ctx.parsed.boolean("stop");
            if reopen && stop {
                return Err(CliError::usage("--reopen cannot be combined with --stop."));
            }
            let mut body = json!({ "lane": lane });
            if reopen {
                body["reopen"] = Value::Bool(true);
            } else if stop {
                body["stop"] = Value::Bool(true);
            }
            let response = ctx.request("POST", "/api/conversation/lanes/close", Some(&body))?;
            ctx.emit(&response, || {
                Rendered::Secondary(if reopen { format!("Reopened thread {lane}.\n") } else { format!("Closed thread {lane}.\n") })
            });
            Ok(EXIT_SUCCESS)
        }
        other => Err(CliError::usage(format!("Unknown lane action \"{other}\". Try: ghost lane list or ghost lane close <id>"))),
    }
}

/// `ghost new --yes`: start over, the conversation so far moved to recoverable Trash.
pub fn new_command(ctx: &mut Context) -> Result<i32, CliError> {
    if !ctx.parsed.boolean("yes") {
        return Err(CliError::usage("Nothing was changed: `ghost new` moves the conversation to Trash and requires --yes. Try: ghost new --yes"));
    }
    let response = ctx.request("DELETE", "/api/conversation", None)?;
    let there = ctx.elsewhere()?;
    ctx.emit(&response, || Rendered::Secondary(format!("Started over; the conversation so far is in Trash{there}.\n")));
    Ok(EXIT_SUCCESS)
}

/// `ghost answer [text...] [--id <id>] [--pick <val>] [--set <qid=val>] [--other <qid=text>] [--cancel]`:
/// reply to or cancel the active mid-turn `ask_question` elicitation.
pub fn answer_command(ctx: &mut Context) -> Result<i32, CliError> {
    let mut payload = Map::new();
    if let Some(id) = ctx.parsed.string("id").map(str::trim).filter(|s| !s.is_empty()) {
        payload.insert("id".to_string(), json!(id));
    }
    let cancel = ctx.parsed.boolean("cancel");
    let picks = ctx.parsed.strings("pick");
    let sets = ctx.parsed.strings("set");
    let others = ctx.parsed.strings("other");
    let positional = ctx.parsed.positionals.join(" ").trim().to_string();

    if cancel {
        if !picks.is_empty() || !sets.is_empty() || !others.is_empty() || !positional.is_empty() {
            return Err(CliError::usage("--cancel cannot be combined with an answer."));
        }
        payload.insert("cancel".to_string(), json!(true));
    } else if !sets.is_empty() || !others.is_empty() {
        if !picks.is_empty() || !positional.is_empty() {
            return Err(CliError::usage("Use either --set/--other or positional text / --pick, not both."));
        }
        let mut answers: Map<String, Value> = Map::new();
        for entry in sets {
            let Some((qid, val)) = entry.split_once('=') else {
                return Err(CliError::usage(format!("Invalid --set \"{entry}\": expected <question-id>=<value>.")));
            };
            let (qid, val) = (qid.trim(), val.trim());
            if qid.is_empty() || val.is_empty() {
                return Err(CliError::usage(format!("Invalid --set \"{entry}\": question id and value must not be empty.")));
            }
            let slot = answers.entry(qid.to_string()).or_insert_with(|| json!({ "selected": [] }));
            let list = slot.as_object_mut().and_then(|o| o.get_mut("selected")).and_then(Value::as_array_mut).expect("selected array");
            for token in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                list.push(json!(token));
            }
        }
        for entry in others {
            let Some((qid, text)) = entry.split_once('=') else {
                return Err(CliError::usage(format!("Invalid --other \"{entry}\": expected <question-id>=<text>.")));
            };
            let (qid, text) = (qid.trim(), text.trim());
            if qid.is_empty() || text.is_empty() {
                return Err(CliError::usage(format!("Invalid --other \"{entry}\": question id and text must not be empty.")));
            }
            let slot = answers.entry(qid.to_string()).or_insert_with(|| json!({}));
            slot.as_object_mut().expect("answer object").insert("other".to_string(), json!(text));
        }
        payload.insert("answers".to_string(), Value::Object(answers));
    } else if !picks.is_empty() {
        let mut selected = Vec::new();
        for entry in picks {
            for token in entry.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                selected.push(json!(token));
            }
        }
        if selected.is_empty() {
            return Err(CliError::usage("--pick must not be empty."));
        }
        payload.insert("selected".to_string(), Value::Array(selected));
        if !positional.is_empty() {
            payload.insert("other".to_string(), json!(positional));
        }
    } else if !positional.is_empty() {
        payload.insert("text".to_string(), json!(positional));
    } else {
        return Err(CliError::usage(
            "Provide an answer, --pick, --set/--other, or --cancel. Try: ghost answer \"<choice>\" or ghost answer --cancel",
        ));
    }

    let response = ctx.request("POST", "/api/conversation/answer", Some(&Value::Object(payload)))?;
    ctx.emit(&response, || Rendered::Secondary(if cancel { "Cancelled.\n".to_string() } else { "Answered.\n".to_string() }));
    Ok(EXIT_SUCCESS)
}

// ── The persona, remote access, status ──────────────────────────────────

/// A verb's optional action and the argument after it; an empty argument counts as none.
fn action_and_file(ctx: &Context, default: &str) -> (String, Option<String>) {
    let action = ctx.parsed.positionals.first().cloned().unwrap_or_else(|| default.to_string());
    (action, ctx.parsed.positionals.get(1).filter(|file| !file.is_empty()).cloned())
}

fn instructions_learn_subcommand(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() > 1 {
        return Err(CliError::usage("ghost instructions learn takes no extra arguments."));
    }
    let since_raw = ctx.parsed.string("since").map(str::to_string);
    let since_ms = match since_raw.as_deref() {
        Some(raw) => Some(
            crate::clock::parse_rfc3339(raw)
                .ok_or_else(|| CliError::usage(format!("Invalid --since timestamp \"{raw}\": expected ISO 8601 (e.g. 2026-12-01T00:00:00Z).")))?,
        ),
        None => None,
    };
    let max_opt = ctx.parsed.number("max")?;
    let max_signals = match max_opt {
        Some(0) => return Err(CliError::usage("--max must be at least 1.")),
        Some(n) => usize::try_from(n).map_err(|_| CliError::usage("--max is too large."))?,
        None => crate::learn::DEFAULT_MAX_SIGNALS,
    };
    let min_signals_opt = ctx.parsed.number("min-signals")?;
    let min_signals = match min_signals_opt {
        Some(0) => return Err(CliError::usage("--min-signals must be at least 1.")),
        Some(n) => usize::try_from(n).map_err(|_| CliError::usage("--min-signals is too large."))?,
        None => crate::learn::DEFAULT_MIN_SIGNALS,
    };
    let advance = ctx.parsed.boolean("advance");
    let raw_rejects: Vec<String> = ctx.parsed.strings("reject").into_iter().map(str::to_string).collect();
    for rule in &raw_rejects {
        if crate::learn::normalize_rule(rule).is_empty() {
            return Err(CliError::usage("--reject rule must not be empty."));
        }
    }

    let paths = crate::learn::LearnPaths::discover(ctx.runtime.env, ctx.runtime.home);
    let now_ms = crate::clock::now_ms();

    // Standalone `--reject` mode when no scan/cursor flags are combined with it.
    if !raw_rejects.is_empty() && since_ms.is_none() && !advance && max_opt.is_none() && min_signals_opt.is_none() {
        let report = crate::learn::record_rejected_rules(&paths.rejected_rules_file(), &raw_rejects, now_ms).map_err(CliError::failure)?;
        let payload = report.to_json();
        ctx.emit(&payload, || Rendered::Secondary(report.render_human()));
        return Ok(EXIT_SUCCESS);
    }

    if !raw_rejects.is_empty() {
        crate::learn::record_rejected_rules(&paths.rejected_rules_file(), &raw_rejects, now_ms).map_err(CliError::failure)?;
    }

    let options = crate::learn::LearnOptions { since_ms, advance, max_signals, min_signals, now_ms };
    let report = crate::learn::run_learn(&paths, &options).map_err(CliError::failure)?;
    let payload = report.to_json();
    let count = report.signals.len() + report.repeated_decisions.len();
    ctx.emit(&payload, || Rendered::Both { human: report.render_human(), quiet: format!("{count}\n") });
    Ok(EXIT_SUCCESS)
}

/// `ghost instructions [show | set <file> | learn ...]`: print or replace `instructions.md`, or mine feedback signals.
pub fn instructions_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.first().map(String::as_str) == Some("learn") {
        return instructions_learn_subcommand(ctx);
    }
    for flag in ["advance", "since", "reject", "max", "min-signals"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is only valid with `ghost instructions learn`.")));
        }
    }
    match action_and_file(ctx, "show") {
        (action, Some(_)) if action == "show" => Err(CliError::usage("ghost instructions show takes no further arguments")),
        (action, None) if action == "show" => {
            let body = ctx.request("GET", "/api/instructions", None)?;
            ctx.emit(&body, || primary(body.get("body").and_then(Value::as_str).unwrap_or("").to_string()));
            Ok(EXIT_SUCCESS)
        }
        (action, Some(file)) if action == "set" => {
            let text = read_argument_file_or_stdin(&file, &mut ctx.runtime.stdin)?;
            let body = ctx.request("PUT", "/api/instructions", Some(&json!({ "body": text })))?;
            ctx.emit(&body, || Rendered::Secondary("Instructions replaced.\n".to_string()));
            Ok(EXIT_SUCCESS)
        }
        _ => Err(CliError::usage("ghost instructions takes `show`, `set <file>`, or `learn`. Try: ghost instructions show")),
    }
}

/// `ghost learn [undo | instructions] [--now] [--undo] [--force] [--key <key>] [--overnight <on|off>]`.
/// Works both offline (directly on local files/SQLite) and via `ghostd` (`/api/learn`, which also appends
/// the quiet timeline notice and reloads the daemon's cached calibrator when running).
pub fn learn_command(ctx: &mut Context) -> Result<i32, CliError> {
    let sub = ctx.parsed.positionals.first().map(String::as_str);
    if sub == Some("instructions") {
        if ctx.parsed.boolean("now")
            || ctx.parsed.boolean("undo")
            || ctx.parsed.boolean("force")
            || ctx.parsed.string("key").is_some()
            || ctx.parsed.string("overnight").is_some()
        {
            return Err(CliError::usage("Use `ghost instructions learn` flags (`--since`, `--advance`, `--reject`) for symbolic rule mining."));
        }
        return instructions_learn_subcommand(ctx);
    }
    if let Some(other) = sub
        && other != "undo"
    {
        return Err(CliError::usage(format!("Unknown `ghost learn` action \"{other}\". Try: ghost learn, ghost learn --now, or ghost learn undo")));
    }

    let want_undo = sub == Some("undo") || ctx.parsed.boolean("undo");
    let want_now = ctx.parsed.boolean("now");
    let force = ctx.parsed.boolean("force");
    let key_opt = ctx.parsed.string("key").map(str::to_string);
    let overnight_opt = ctx.parsed.string("overnight").map(str::to_string);

    let actions_count = usize::from(want_undo) + usize::from(want_now) + usize::from(key_opt.is_some()) + usize::from(overnight_opt.is_some());
    if actions_count > 1 {
        return Err(CliError::usage("Choose one action at a time: `--now`, `undo`, `--key <key>`, or `--overnight <on|off>`."));
    }
    if force && !want_now {
        return Err(CliError::usage("`--force` is only valid with `ghost learn --now`."));
    }

    let is_remote = ctx.client().ok().and_then(|c| c.machine()).is_some();

    if let Some(raw_key) = key_opt {
        if is_remote {
            let body = ctx.request("POST", "/api/learn", Some(&json!({ "action": "key", "key": raw_key })))?;
            ctx.emit(&body, || Rendered::Secondary("Saved account key.\n".to_string()));
            return Ok(EXIT_SUCCESS);
        }
        let path = crate::learn_decision::save_summonghost_api_key(ctx.runtime.env, ctx.runtime.home, &raw_key).map_err(CliError::usage)?;
        let status = crate::learn_decision::learn_status(ctx.runtime.env, ctx.runtime.home);
        let payload = json!({ "ok": true, "path": path.display().to_string(), "status": status.to_json() });
        ctx.emit(&payload, || Rendered::Secondary(format!("Saved account key to {} (mode 0600).\n", path.display())));
        return Ok(EXIT_SUCCESS);
    }

    if let Some(raw_toggle) = overnight_opt {
        let enabled = match raw_toggle.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => true,
            "off" | "false" | "0" | "no" => false,
            _ => return Err(CliError::usage("--overnight must be `on` or `off`.")),
        };
        if is_remote {
            let body = ctx.request("POST", "/api/learn", Some(&json!({ "action": "overnight", "enabled": enabled })))?;
            ctx.emit(&body, || Rendered::Secondary(format!("Update overnight: {}.\n", if enabled { "on" } else { "off" })));
            return Ok(EXIT_SUCCESS);
        }
        let status = crate::learn_decision::set_update_overnight(ctx.runtime.env, ctx.runtime.home, enabled).map_err(CliError::failure)?;
        let payload = status.to_json();
        ctx.emit(&payload, || Rendered::Secondary(format!("Update overnight: {}.\n", if enabled { "on" } else { "off" })));
        return Ok(EXIT_SUCCESS);
    }

    if want_undo {
        if is_remote {
            let body = ctx.request("POST", "/api/learn", Some(&json!({ "action": "undo" })))?;
            ctx.emit(&body, || Rendered::Secondary("Restored previous For you memory.\n".to_string()));
            return Ok(EXIT_SUCCESS);
        }
        // Prefer local daemon when reachable so its in-memory calibrator reloads simultaneously.
        if let Ok(body) = ctx.request("POST", "/api/learn", Some(&json!({ "action": "undo" }))) {
            let msg = if body.get("restoredRunId").is_some_and(|v| !v.is_null()) {
                "Restored previous For you memory.\n"
            } else {
                "Reverted For you memory to base model.\n"
            };
            ctx.emit(&body, || Rendered::Secondary(msg.to_string()));
            return Ok(EXIT_SUCCESS);
        }
        let report =
            crate::learn_decision::undo_consolidation(ctx.runtime.env, ctx.runtime.home, crate::clock::now_ms()).map_err(CliError::failure)?;
        let payload = report.to_json();
        ctx.emit(&payload, || Rendered::Secondary(report.render_human()));
        return Ok(EXIT_SUCCESS);
    }

    if want_now {
        let prev_timeout = ctx.timeout;
        ctx.timeout = std::time::Duration::from_secs(45 * 60);
        let daemon_res = ctx.request("POST", "/api/learn", Some(&json!({ "action": "now", "force": force })));
        ctx.timeout = prev_timeout;
        match daemon_res {
            Ok(body) => {
                let headline = body["noticeHeadline"].as_str().unwrap_or("Updated For you");
                let receipts: Vec<&str> = body["receipts"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                let mut human = format!("{headline}\n");
                for r in &receipts {
                    human.push_str(&format!("  • {r}\n"));
                }
                human.push_str("Undo anytime: `ghost learn undo`\n");
                let run_id = body["runId"].as_str().unwrap_or("").to_string();
                ctx.emit(&body, || Rendered::Both { human, quiet: format!("{run_id}\n") });
                return Ok(EXIT_SUCCESS);
            }
            Err(err) if is_remote || err.exit_code != super::EXIT_UNREACHABLE => return Err(err),
            Err(_) => {}
        }
        let report =
            crate::learn_decision::run_consolidation(ctx.runtime.env, ctx.runtime.home, force, crate::clock::now_ms()).map_err(CliError::failure)?;
        // Also append the quiet collapsible notice to `.conversation.jsonl` if a conversation exists offline.
        let conv_dir = crate::home::resolve_home_dir(ctx.runtime.env, ctx.runtime.home).join("conversation");
        if conv_dir.join(crate::conversation_log::LOG_FILENAME).is_file() {
            let entry = crate::conversation_log::LogEntry::Assistant {
                at: crate::clock::now_iso(),
                content: vec![crate::conversation_log::AssistantPart::Notice {
                    text: report.notice_headline.clone(),
                    detail: Some(report.notice_detail.clone()),
                    failed: false,
                }],
                error: None,
                lane: None,
            };
            let _ = crate::conversation_log::append_log(&conv_dir, &[entry]);
        }
        let payload = report.to_json();
        let human = report.render_human();
        let quiet = format!("{}\n", report.run_id);
        ctx.emit(&payload, || Rendered::Both { human, quiet });
        return Ok(EXIT_SUCCESS);
    }

    if is_remote {
        let body = ctx.request("GET", "/api/learn", None)?;
        let pending = body["pendingOverrides"].as_u64().unwrap_or(0);
        let threshold = body["threshold"].as_u64().unwrap_or(25);
        ctx.emit(&body, || Rendered::Both { human: format!("Pending calls: {pending}/{threshold}\n"), quiet: format!("{pending}\n") });
        return Ok(EXIT_SUCCESS);
    }

    let status = crate::learn_decision::learn_status(ctx.runtime.env, ctx.runtime.home);
    let payload = status.to_json();
    let human = status.render_human();
    let quiet = format!("{}\n", status.pending_overrides);
    ctx.emit(&payload, || Rendered::Both { human, quiet });
    Ok(EXIT_SUCCESS)
}

/// Pass-through execution for `ghost world run <name> [args...]`, forwarding all skill flags unchanged.
pub fn world_run_passthrough(name: &str, args: &[String], runtime: &mut super::CliRuntime) -> Result<i32, CliError> {
    let world_dir = crate::world::resolve_world_dir(runtime.env, runtime.home);
    let cwd = std::env::current_dir().unwrap_or_else(|_| runtime.home.to_path_buf());
    crate::world::run_skill(&world_dir, name, args, runtime.env, &cwd, runtime.stdout, runtime.stderr)
        .map_err(|msg| if msg.starts_with("Invalid skill name") { CliError::usage(msg) } else { CliError::failure(msg) })
}

/// `ghost world [map [set <file>] | run <name> [args...] | verify | prune <name>]`.
pub fn world_command(ctx: &mut Context) -> Result<i32, CliError> {
    let world_dir = crate::world::resolve_world_dir(ctx.runtime.env, ctx.runtime.home);
    match ctx.parsed.positionals.first().map(String::as_str) {
        None => {
            let map = crate::world::read_map(&world_dir).map_err(CliError::failure)?;
            let skills = crate::world::list_skills(&world_dir).map_err(CliError::failure)?;
            let payload = json!({
                "dir": world_dir.display().to_string(),
                "mapPath": crate::world::map_path(&world_dir).display().to_string(),
                "map": map,
                "skills": skills.iter().map(crate::world::SkillInfo::to_json).collect::<Vec<_>>(),
            });
            let human = crate::world::render_overview(&world_dir, map.as_ref(), &skills);
            let quiet = skills.iter().map(|s| format!("{}\n", s.name)).collect::<String>();
            ctx.emit(&payload, || Rendered::Both { human, quiet });
            Ok(EXIT_SUCCESS)
        }
        Some("show") => Err(CliError::usage("Unknown `ghost world` action \"show\". Try: ghost world")),
        Some("map") => match ctx.parsed.positionals.get(1).map(String::as_str) {
            None => {
                let map = crate::world::read_map(&world_dir).map_err(CliError::failure)?.unwrap_or_else(|| json!({}));
                let pretty = format!("{}\n", serde_json::to_string_pretty(&map).expect("json"));
                ctx.emit(&map, || primary(pretty));
                Ok(EXIT_SUCCESS)
            }
            Some("set") => {
                if ctx.parsed.positionals.len() != 3 {
                    return Err(CliError::usage("Usage: ghost world map set <file>"));
                }
                let file = ctx.parsed.positionals[2].clone();
                let raw = read_argument_file_or_stdin(&file, &mut ctx.runtime.stdin)?;
                let saved = crate::world::write_map(&world_dir, &raw).map_err(CliError::failure)?;
                let body = json!({ "path": crate::world::map_path(&world_dir).display().to_string(), "map": saved });
                ctx.emit(&body, || Rendered::Secondary("World map updated.\n".to_string()));
                Ok(EXIT_SUCCESS)
            }
            Some(other) => Err(CliError::usage(format!("Unknown `ghost world map` action \"{other}\"; expected `set <file>`."))),
        },
        Some("run") => {
            let Some(name) = ctx.parsed.positionals.get(1).cloned() else {
                return Err(CliError::usage("Usage: ghost world run <name> [args...]"));
            };
            let args = &ctx.parsed.positionals[2..];
            world_run_passthrough(&name, args, ctx.runtime)
        }
        Some("verify") => {
            if ctx.parsed.positionals.len() > 1 {
                return Err(CliError::usage("ghost world verify takes no extra arguments."));
            }
            let report = crate::world::verify_world(&world_dir, ctx.runtime.env, ctx.runtime.home);
            let payload = report.to_json();
            let human = report.render_human();
            let quiet = if report.ok { "ok\n".to_string() } else { "failed\n".to_string() };
            ctx.emit(&payload, || Rendered::Both { human, quiet });
            Ok(if report.ok { EXIT_SUCCESS } else { super::EXIT_FAILURE })
        }
        Some("prune") => {
            if ctx.parsed.positionals.len() != 2 {
                return Err(CliError::usage("Usage: ghost world prune <name>"));
            }
            let name = ctx.parsed.positionals[1].clone();
            let trashed = crate::world::prune_skill(&world_dir, &name, ctx.runtime.env)
                .map_err(|msg| if msg.starts_with("Invalid skill name") { CliError::usage(msg) } else { CliError::failure(msg) })?;
            let body = json!({ "pruned": name, "path": trashed.display().to_string() });
            ctx.emit(&body, || Rendered::Secondary(format!("Moved skill `{name}` to Trash.\n")));
            Ok(EXIT_SUCCESS)
        }
        Some(other) => Err(CliError::usage(format!(
            "Unknown `ghost world` action \"{other}\". Try: ghost world, ghost world map, ghost world run <name>, ghost world verify, or ghost world prune <name>"
        ))),
    }
}

/// Parsed crash/restart counters from `systemctl --user show ghostd.service -p NRestarts,Result,ExecMainStatus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemdServiceState {
    pub restarts: u64,
    pub result: String,
    pub exec_main_status: i32,
}

impl SystemdServiceState {
    pub fn has_warning(&self) -> bool {
        self.restarts > 0 || self.result != "success" || self.exec_main_status != 0
    }

    pub fn warning_summary(&self) -> Option<String> {
        if !self.has_warning() {
            return None;
        }
        let mut parts = Vec::new();
        if self.restarts > 0 {
            parts.push(format!("{} {}", self.restarts, if self.restarts == 1 { "restart" } else { "restarts" }));
        }
        if self.result != "success" {
            parts.push(format!("result {}", self.result));
        }
        if self.exec_main_status != 0 {
            parts.push(format!("last exit {}", self.exec_main_status));
        }
        Some(format!("ghostd.service warning ({}); inspect `journalctl --user -t ghostd`", parts.join(", ")))
    }

    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("unit".to_string(), json!("ghostd.service"));
        obj.insert("restarts".to_string(), json!(self.restarts));
        obj.insert("result".to_string(), json!(self.result));
        obj.insert("execMainStatus".to_string(), json!(self.exec_main_status));
        obj.insert("warning".to_string(), json!(self.has_warning()));
        if let Some(message) = self.warning_summary() {
            obj.insert("message".to_string(), json!(message));
        }
        Value::Object(obj)
    }
}

/// Pure parser for `systemctl --user show ghostd.service -p LoadState,NRestarts,Result,ExecMainStatus` (`key=value` lines).
pub(crate) fn parse_systemd_show(output: &str) -> Option<SystemdServiceState> {
    let mut restarts = None;
    let mut result = None;
    let mut exec_main_status = None;
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        match key {
            "LoadState" if value == "not-found" => return None,
            "NRestarts" => restarts = Some(value.parse::<u64>().ok()?),
            "Result" if !value.is_empty() => result = Some(value.to_string()),
            "ExecMainStatus" => exec_main_status = Some(value.parse::<i32>().ok()?),
            _ => {}
        }
    }
    Some(SystemdServiceState { restarts: restarts?, result: result?, exec_main_status: exec_main_status? })
}

/// Best-effort local probe of `ghostd.service` crash/restart counters. Degrades silently to `None`
/// whenever `systemctl`, the unit, or a user systemd bus is unavailable (e.g. scratch/CI environments).
fn probe_systemd_service(env: &crate::env::Env) -> Option<SystemdServiceState> {
    let res = crate::process::run_command(
        "systemctl",
        &["--user", "show", "ghostd.service", "-p", "LoadState,NRestarts,Result,ExecMainStatus"],
        env,
        std::time::Duration::from_secs(2),
    )
    .ok()?;
    if res.code != 0 {
        return None;
    }
    parse_systemd_show(&res.stdout)
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Concise summary line for `GET /api/status`'s `clientErrors` field when `count > 0`.
pub(crate) fn format_client_errors(client_errors: &Value) -> Option<String> {
    let count = client_errors.get("count").and_then(Value::as_u64).unwrap_or(0);
    if count == 0 {
        return None;
    }
    let label = if count == 1 { "1 recent".to_string() } else { format!("{count} recent") };
    let newest = client_errors.get("recent").and_then(Value::as_array).and_then(|arr| {
        arr.iter()
            .enumerate()
            .max_by_key(|(idx, item)| {
                let ts = item.get("lastSeen").and_then(Value::as_str).and_then(crate::clock::parse_rfc3339).unwrap_or(i64::MIN);
                (ts, std::cmp::Reverse(*idx))
            })
            .map(|(_, item)| item)
    });
    let Some(err) = newest else {
        return Some(label);
    };
    let kind = err.get("kind").and_then(Value::as_str).map(single_line).filter(|s| !s.is_empty()).unwrap_or_else(|| "error".to_string());
    let message = err.get("message").and_then(Value::as_str).map(single_line).filter(|s| !s.is_empty());
    let frame = err.get("frame").and_then(Value::as_str).map(single_line).filter(|s| !s.is_empty());
    let mut detail = kind;
    if let Some(msg) = message {
        detail.push_str(": ");
        detail.push_str(&msg);
    }
    if let Some(frame) = frame {
        detail.push_str(" (");
        detail.push_str(&frame);
        detail.push(')');
    }
    Some(format!("{label}; newest: {detail}"))
}

fn conversation_summary_line(conversation: &Value, now: i64) -> String {
    let mut said = match conversation.get("messageCount").and_then(Value::as_u64).unwrap_or(0) {
        0 => vec!["empty".to_string()],
        1 => vec!["1 message".to_string()],
        count => vec![format!("{count} messages")],
    };
    if let Some(updated) = conversation.get("updatedAt").and_then(Value::as_str) {
        said.push(format!("updated {}", relative_time(updated, now)));
    }
    let states =
        [(conversation["running"] == true, "running"), (!conversation["question"].is_null(), "asking"), (conversation["unread"] == true, "unread")];
    said.extend(states.iter().filter(|(holds, _)| *holds).map(|(_, word)| word.to_string()));
    format!("conversation   {}", said.join(", "))
}

/// `ghost status`: that the daemon answers and accepts the token, what it
/// runs, whether the code on disk has changed under it, where the ghost's
/// notes are, and what the conversation is doing.
/// With `--conversation`, fetches only `GET /api/conversation` (skipping `/api/remote`,
/// `/api/ghost`, and `/api/status` — zero `tailscale` subprocess spawns).
/// Of a ghost on another machine it leads with the address, and every line
/// about that machine says so.
pub fn status_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.boolean("conversation") {
        let conversation = ctx.request("GET", "/api/conversation", None)?;
        let now = crate::clock::now_ms();
        let body = json!({ "conversation": conversation });
        ctx.emit(&body, || {
            let line = conversation_summary_line(&body["conversation"], now);
            Rendered::Both { human: format!("{line}\n"), quiet: "ok\n".to_string() }
        });
        return Ok(EXIT_SUCCESS);
    }
    let about = ctx.request("GET", "/api/ghost", None)?;
    // Whose ghost it is and where: it has no name of its own.
    let ghost = match (about["owner"].as_str(), about["machine"].as_str()) {
        (Some(owner), Some(machine)) => Some(json!({ "owner": owner, "machine": machine })),
        _ => None,
    };
    let (notes, model, model_order, runtimes, decision_model, usage) = (
        about.get("notes").cloned(),
        about.get("model").cloned(),
        about.get("modelOrder").cloned(),
        about.get("runtimes").cloned(),
        about.get("decisionModel").cloned(),
        about.get("usage").cloned(),
    );
    let remote = ctx.request("GET", "/api/remote", None)?;
    let daemon = ctx.request("GET", "/api/status", None)?;
    let conversation = ctx.request("GET", "/api/conversation", None)?;
    let now = crate::clock::now_ms();
    let client = ctx.client()?;
    let (base_url, token_file) = (client.base_url(), client.token_path().map(|path| path.display().to_string()));
    let machine = client.machine().map(str::to_string);
    let systemd = if machine.is_none() { probe_systemd_service(ctx.runtime.env) } else { None };
    let client_errors = daemon.get("clientErrors").cloned();
    let version = crate::VERSION;
    let mut result = Map::new();
    let fields = [
        ("daemon", Some(json!(base_url))),
        ("machine", machine.as_ref().map(|machine| json!(machine))),
        ("tokenFile", token_file.as_ref().map(|file| json!(file))),
        ("ghost", ghost.clone()),
        ("model", model.clone()),
        ("modelOrder", model_order.clone()),
        ("runtimes", runtimes.clone()),
        ("decisionModel", decision_model.clone()),
        ("notes", notes.clone()),
        ("usage", usage.clone()),
        ("version", Some(json!(version))),
        ("daemonVersion", daemon.get("version").cloned()),
        ("source", daemon.get("source").cloned()),
        ("daemonStartedAt", daemon.get("startedAt").cloned()),
        ("restartNeeded", daemon.get("restartNeeded").cloned()),
        ("systemd", systemd.as_ref().map(SystemdServiceState::to_json)),
        ("clientErrors", client_errors.clone()),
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
        ]);
        if let Some(order_line) = format_order_summary(model_order.as_ref(), runtimes.as_ref()) {
            lines.push(format!("model order    {order_line}"));
        }
        if let Some(decision_model) = &decision_model {
            lines.push(format!("decision model {}", super::decide::decision_summary(decision_model, machine.as_deref())));
        }
        lines.extend([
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
        if let Some(warning) = systemd.as_ref().and_then(SystemdServiceState::warning_summary) {
            lines.push(format!("systemd        {warning}"));
        }
        if let Some(summary) = client_errors.as_ref().and_then(format_client_errors) {
            lines.push(format!("client errors  {summary}{there}"));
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
        lines.push(conversation_summary_line(&conversation, now));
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

/// What the model was asked since ghostd started, in one line, from `usage` as `GET /api/ghost` gives it: the
/// requests, the tokens it read (and how many of them the provider had cached, which cost a fraction), the tokens
/// it wrote, and the cost where known.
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
    let mut details = Vec::new();
    if let Some(acct) = model["account"].as_str().filter(|s| !s.is_empty() && *s != "main")
        && model["auth"].as_str() != Some("api")
    {
        details.push(acct.to_string());
    }
    if let Some(tier) = model["tier"].as_str().filter(|s| !s.is_empty()) {
        details.push(tier.to_string());
    }
    let ctx = format_context(model["context"].as_u64());
    if !ctx.is_empty() {
        details.push(format!("{ctx} context"));
    }
    let detail = if details.is_empty() { String::new() } else { format!(" ({})", details.join(", ")) };
    match (model["where"].as_str(), model["name"].as_str()) {
        (Some("cloud"), name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A cloud model");
            format!("{shown}{detail} answers, a cloud model: every turn leaves {place}.")
        }
        _ if *model == Value::Bool(false) => {
            format!("No model answers on {place}: run `ghost setup` to sign in to Gemini, Claude, or ChatGPT or set up a local model.")
        }
        (_, name) => format!("{}{detail} answers, on {place}.", name.unwrap_or("A local model")),
    }
}

fn format_order_summary(order: Option<&Value>, runtimes: Option<&Value>) -> Option<String> {
    let list = order?.as_array()?;
    if list.is_empty() {
        return None;
    }
    let rt_list = runtimes.and_then(Value::as_array);
    let parts: Vec<String> = list
        .iter()
        .filter_map(Value::as_str)
        .map(|id| {
            let info = rt_list.and_then(|arr| arr.iter().find(|r| r["id"].as_str() == Some(id)));
            match info {
                Some(r) if r["signedOut"] == true => format!("{id} (signed out)"),
                Some(r) if r["exhausted"] == true => format!("{id} (0%)"),
                Some(r) if r["available"] == true => match r["remainingPercent"].as_u64() {
                    Some(pct) => format!("{id} ({pct}%)"),
                    None => id.to_string(),
                },
                _ => id.to_string(),
            }
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" → "))
}

pub(crate) fn format_context(tokens: Option<u64>) -> String {
    match tokens {
        Some(n) if n >= 1_048_576 && n.is_multiple_of(1_048_576) => format!("{}M", n / 1_048_576),
        Some(n) if n >= 1_000_000 && n.is_multiple_of(1_000_000) => format!("{}M", n / 1_000_000),
        Some(n) if n >= 1_000 => format!("{}K", n / 1_000),
        Some(n) if n > 0 => n.to_string(),
        _ => String::new(),
    }
}

/// `ghost model list [search...]`: available local, `agy`, `claude`, and `codex` models on this machine.
fn listed_models(ctx: &mut Context) -> Result<i32, CliError> {
    if let Some(machine) = ctx.client()?.machine() {
        return Err(CliError::usage(format!("The models are on {machine}: run this there.")));
    }
    let search = ctx.parsed.positionals[1..].to_vec();
    let listed = crate::answerer::list_all_models(ctx.runtime.env, ctx.runtime.home, &search).map_err(CliError::failure)?;
    let models: Vec<Value> = listed
        .iter()
        .map(|entry| {
            let mut obj = Map::new();
            obj.insert("id".to_string(), json!(entry.id));
            obj.insert("name".to_string(), json!(entry.name));
            obj.insert("where".to_string(), json!(if entry.cloud { "cloud" } else { "local" }));
            obj.insert("runtime".to_string(), json!(entry.runtime));
            obj.insert("auth".to_string(), json!(entry.auth));
            if let Some(ctx_tokens) = entry.context {
                obj.insert("context".to_string(), json!(ctx_tokens));
            }
            Value::Object(obj)
        })
        .collect();
    ctx.emit(&json!({ "models": models }), || {
        if listed.is_empty() {
            return Rendered::Both {
                human: "No models found. Run `ghost setup` to sign in to Gemini, Claude, or ChatGPT or set up a local model.\n".to_string(),
                quiet: String::new(),
            };
        }
        let rows: Vec<Vec<String>> = listed
            .iter()
            .map(|entry| {
                let place = if !entry.cloud {
                    "local".to_string()
                } else if entry.auth == "api" {
                    "cloud (api)".to_string()
                } else {
                    "cloud".to_string()
                };
                vec![entry.id.clone(), place, entry.name.clone()]
            })
            .collect();
        let quiet: String = listed.iter().map(|entry| format!("{}\n", entry.id)).collect();
        Rendered::Both { human: format!("{}\n", table(&rows, Some(&["MODEL", "WHERE", "NAME"]))), quiet }
    });
    Ok(EXIT_SUCCESS)
}

/// `ghost model order [default|<runtime>...]`: inspect or update the quota-aware automatic fallback order.
fn model_order_command(ctx: &mut Context) -> Result<i32, CliError> {
    let args = &ctx.parsed.positionals[1..];
    if args.is_empty() {
        let about = ctx.request("GET", "/api/ghost", None)?;
        let order = about.get("modelOrder").cloned().unwrap_or_else(|| json!(["agy", "claude", "codex", "local"]));
        let runtimes = about.get("runtimes").cloned().unwrap_or_else(|| json!([]));
        let accounts = about.get("accounts").cloned().unwrap_or_else(|| json!([]));
        let body = json!({
            "modelOrder": order,
            "runtimes": runtimes,
            "accounts": accounts,
            "model": about.get("model").cloned().unwrap_or(Value::Bool(false)),
        });
        ctx.emit(&body, || {
            let order_names: Vec<&str> = body["modelOrder"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let rt_arr = body["runtimes"].as_array();
            let acct_arr = body["accounts"].as_array();
            let rows: Vec<Vec<String>> = order_names
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    let info = rt_arr
                        .and_then(|arr| arr.iter().find(|r| r["id"].as_str() == Some(*id)))
                        .or_else(|| acct_arr.and_then(|arr| arr.iter().find(|a| a["target"].as_str() == Some(*id))));
                    let status = match info {
                        Some(r) => {
                            let mut tags = Vec::new();
                            if r["active"] == true {
                                tags.push("active".to_string());
                            }
                            let sign_in = crate::quota::RuntimeKind::parse(id).and_then(crate::quota::RuntimeKind::sign_in_command);
                            if r["available"] != true {
                                tags.push(match &sign_in {
                                    Some(command) => format!("not signed in: {command}"),
                                    None if id.starts_with("api:") => "key missing".to_string(),
                                    None => "not set up".to_string(),
                                });
                            } else if r["signedOut"] == true {
                                tags.push(format!("signed out: {}", sign_in.unwrap_or_default()));
                            } else if r["exhausted"] == true {
                                tags.push("quota exhausted".to_string());
                            } else if let Some(pct) = r["remainingPercent"].as_u64() {
                                tags.push(format!("{pct}% left"));
                            } else if *id == "local" || id.starts_with("api:") {
                                tags.push("ready".to_string());
                            } else {
                                tags.push("available".to_string());
                            }
                            if let Some(tier) = r["tier"].as_str().or_else(|| r["plan"].as_str()).filter(|s| !s.is_empty()) {
                                tags.push(tier.to_string());
                            }
                            tags.join(", ")
                        }
                        None => "—".to_string(),
                    };
                    vec![(i + 1).to_string(), (*id).to_string(), status]
                })
                .collect();
            let quiet: String = order_names.iter().map(|id| format!("{id}\n")).collect();
            Rendered::Both { human: format!("{}\n", table(&rows, Some(&["#", "RUNTIME", "STATUS"]))), quiet }
        });
        return Ok(EXIT_SUCCESS);
    }

    let payload = if args.len() == 1 && args[0] == "default" {
        json!({ "order": "default" })
    } else {
        // Accept both space-separated (`claude@summonghost agy api:anthropic local`) and comma-separated lists.
        let words: Vec<&str> = args.iter().flat_map(|a| a.split(',')).map(str::trim).filter(|s| !s.is_empty()).collect();
        let Some(parsed) = crate::config::parse_model_order_words(&words) else {
            return Err(CliError::usage(
                "ghost model order takes `default` or a unique list of targets (local, agy, claude, codex, <rt>@<account>, or api:<id>).",
            ));
        };
        let names: Vec<String> = parsed.iter().map(crate::quota::OrderEntry::as_string).collect();
        json!({ "order": names })
    };

    let response = ctx.request("PUT", "/api/ghost/model-order", Some(&payload))?;
    let there = ctx.elsewhere()?;
    let shown: Vec<&str> = response["modelOrder"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let sentence = format!("Model order set to {}{there}.\n", shown.join(" → "));
    ctx.emit(&response, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}

pub fn model_command(ctx: &mut Context) -> Result<i32, CliError> {
    let chosen = ctx.parsed.positionals.first().cloned();
    if matches!(chosen.as_deref(), Some("order")) {
        return model_order_command(ctx);
    }
    if ctx.parsed.positionals.len() > 1 && chosen.as_deref() != Some("list") {
        return Err(CliError::usage("ghost model takes extra words only after `list` or `order`."));
    }
    let body = match chosen.as_deref() {
        None => json!({ "model": ctx.request("GET", "/api/ghost", None)?.get("model").cloned().unwrap_or(Value::Bool(false)) }),
        Some("default") => ctx.request("PUT", "/api/ghost/model", Some(&json!({ "model": "default" })))?,
        Some("list") => return listed_models(ctx),
        Some(said) if crate::config::model_choice(said).is_some_and(|named| named.is_some()) => {
            ctx.request("PUT", "/api/ghost/model", Some(&json!({ "model": said })))?
        }
        Some(other) => {
            return Err(CliError::usage(format!(
                "ghost model does not know \"{other}\"; use default, local, agy, claude, codex, <rt>@<account>, api:<id>, a model id, list, or order. Try: `ghost model list`"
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{CliRuntime, Stdin, ghost_cli};
    use crate::env::Env;
    use crate::http::{Request, Responder, Server};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_systemd_show_output_and_detects_restart_or_crash_warnings() {
        let clean = parse_systemd_show("NRestarts=0\nResult=success\nExecMainStatus=0\n").unwrap();
        assert_eq!(clean, SystemdServiceState { restarts: 0, result: "success".into(), exec_main_status: 0 });
        assert!(!clean.has_warning());
        assert_eq!(clean.warning_summary(), None);
        assert_eq!(clean.to_json()["warning"], json!(false));
        assert!(clean.to_json().get("message").is_none());

        let restarted = parse_systemd_show("NRestarts=1\nResult=success\nExecMainStatus=0\n").unwrap();
        assert!(restarted.has_warning());
        assert_eq!(restarted.warning_summary().as_deref(), Some("ghostd.service warning (1 restart); inspect `journalctl --user -t ghostd`"));

        let crashed = parse_systemd_show("ExecMainStatus=139\nResult=core-dump\nNRestarts=3\n").unwrap();
        assert!(crashed.has_warning());
        let msg = crashed.warning_summary().unwrap();
        assert!(msg.contains("3 restarts") && msg.contains("result core-dump") && msg.contains("last exit 139"), "{msg}");
        assert_eq!(crashed.to_json()["warning"], json!(true));
        assert_eq!(crashed.to_json()["message"], json!(msg));

        let non_zero_exit = parse_systemd_show("NRestarts=0\nResult=exit-code\nExecMainStatus=2\n").unwrap();
        assert!(non_zero_exit.has_warning());
        let exit_msg = non_zero_exit.warning_summary().unwrap();
        assert!(exit_msg.contains("result exit-code") && exit_msg.contains("last exit 2"), "{exit_msg}");

        // Incomplete, unloaded, or malformed outputs degrade cleanly to `None`.
        for bad in [
            "",
            "LoadState=not-found\nNRestarts=0\nResult=success\nExecMainStatus=0\n",
            "NRestarts=0\nResult=success\n",
            "NRestarts=abc\nResult=success\nExecMainStatus=0\n",
            "Result=\nNRestarts=0\nExecMainStatus=0\n",
            "not kv",
        ] {
            assert_eq!(parse_systemd_show(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn formats_client_errors_picking_newest_by_last_seen_and_hiding_zero_count() {
        assert_eq!(format_client_errors(&json!({ "count": 0, "recent": [] })), None);
        assert_eq!(format_client_errors(&json!({})), None);
        assert_eq!(format_client_errors(&json!({ "count": 1, "recent": [] })).as_deref(), Some("1 recent"));

        let payload = json!({
            "count": 3,
            "recent": [
                {
                    "kind": "unhandledrejection",
                    "message": "Network timeout",
                    "frame": "at fetch (net.js:42:5)",
                    "count": 1,
                    "lastSeen": "2026-12-23T10:00:00Z"
                },
                {
                    "kind": "error",
                    "message": "TypeError: x is null\nextra line",
                    "frame": "at draw (app.js:990:12)",
                    "count": 2,
                    "lastSeen": "2026-12-23T10:05:00Z"
                },
                {
                    "kind": "error",
                    "message": "Older error",
                    "frame": "at boot (app.js:12:1)",
                    "count": 1,
                    "lastSeen": "2026-12-23T09:55:00Z"
                }
            ]
        });
        assert_eq!(
            format_client_errors(&payload).as_deref(),
            Some("3 recent; newest: error: TypeError: x is null extra line (at draw (app.js:990:12))")
        );

        // Contract check with `ClientErrorStore`: a single batch stamps identical `lastSeen` and
        // returns `recent` newest-first, so equal timestamps must keep `recent[0]` as newest.
        let store = crate::client_errors::ClientErrorStore::new();
        let batch_body = json!({
            "errors": [
                { "kind": "error", "message": "First in batch", "frame": "app.js:1:1", "count": 1 },
                { "kind": "unhandledrejection", "message": "Second in batch", "frame": "net.js:2:2", "stack": "net.js:2:2", "count": 2 }
            ]
        });
        let batch = crate::client_errors::parse_batch(batch_body.as_object().unwrap()).unwrap();
        assert_eq!(store.record(batch, &crate::log::Logger::silent()), 2);
        let snap = store.snapshot_json();
        assert_eq!(format_client_errors(&snap).as_deref(), Some("2 recent; newest: unhandledrejection: Second in batch (net.js:2:2)"));
    }

    #[test]
    fn status_surfaces_client_errors_and_systemd_warning_and_degrades_when_systemctl_unavailable() {
        let status_body = json!({
            "version": "0.24.0",
            "source": { "commit": "abc123", "root": null },
            "startedAt": "2026-12-23T10:00:00.000Z",
            "restartNeeded": false,
            "clientErrors": {
                "count": 2,
                "recent": [{
                    "kind": "error",
                    "message": "TypeError: boom",
                    "frame": "at render (app.js:10:2)",
                    "count": 2,
                    "lastSeen": "2026-12-23T10:05:00.000Z"
                }]
            }
        });
        let status_srv = status_body.clone();
        let server = Server::start("127.0.0.1:0".parse().unwrap(), move |req: Request, res: Responder| match req.path.as_str() {
            "/api/ghost" => res.json(200, &json!({ "owner": "dous", "machine": "casper", "model": { "where": "local", "name": "qwen" } })),
            "/api/remote" => res.json(200, &json!({ "state": "off", "app": { "origin": "https://summonghost.com", "url": null } })),
            "/api/status" => res.json(200, &status_srv),
            "/api/conversation" => res.json(200, &json!({ "messageCount": 0, "unread": false, "running": false, "question": null })),
            _ => res.json(404, &json!({ "error": { "code": "not_found", "message": "not found" } })),
        })
        .unwrap();

        let dir = std::env::temp_dir().join(format!("ghost-status-health-{}", crate::random::uuid()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let token_file = dir.join("api-token");
        std::fs::write(&token_file, format!("{}\n", "a".repeat(64))).unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let run_status = |args: &[&str], env: &Env| -> (i32, String, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let runtime = CliRuntime {
                env,
                home: &dir,
                stdout: &mut out,
                stderr: &mut err,
                stdin: Stdin { reader: Box::new(std::io::empty()), is_tty: true },
                stdout_is_tty: false,
            };
            let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let code = ghost_cli(&argv, runtime);
            (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        };

        let mut base_env = Env::new();
        base_env.insert("GHOSTD_PORT".into(), server.address.port().to_string());
        base_env.insert("GHOSTD_CONFIG".into(), dir.join("config.json").display().to_string());
        base_env.insert("GHOSTD_API_TOKEN_FILE".into(), token_file.display().to_string());
        base_env.insert("HOME".into(), dir.display().to_string());

        // 1. Missing `systemctl` (no PATH): succeeds, shows client errors, omits `systemd`.
        let (code, human, stderr) = run_status(&["status"], &base_env);
        assert_eq!((code, stderr.as_str()), (0, ""));
        assert!(human.contains("client errors  2 recent; newest: error: TypeError: boom (at render (app.js:10:2))\n"), "{human}");
        assert!(!human.contains("systemd        "), "{human}");
        let (jcode, jout, _) = run_status(&["status", "--json"], &base_env);
        assert_eq!(jcode, 0);
        let parsed: Value = serde_json::from_str(&jout).unwrap();
        assert_eq!(parsed["clientErrors"], status_body["clientErrors"]);
        assert!(parsed.get("systemd").is_none());

        // 2. Fake `systemctl` reporting restarts + crash surfaces warning in human & `--json`.
        let systemctl = bin.join("systemctl");
        std::fs::write(&systemctl, "#!/bin/sh\nprintf 'NRestarts=2\\nResult=exit-code\\nExecMainStatus=1\\n'\n").unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut with_bin = base_env.clone();
        with_bin.insert("PATH".into(), bin.display().to_string());

        let (code, human, stderr) = run_status(&["status"], &with_bin);
        assert_eq!((code, stderr.as_str()), (0, ""));
        assert!(
            human.contains(
                "systemd        ghostd.service warning (2 restarts, result exit-code, last exit 1); inspect `journalctl --user -t ghostd`\n"
            ),
            "{human}"
        );
        let (_, jout, _) = run_status(&["status", "--json"], &with_bin);
        let parsed: Value = serde_json::from_str(&jout).unwrap();
        assert_eq!(parsed["systemd"]["restarts"], json!(2));
        assert_eq!(parsed["systemd"]["result"], json!("exit-code"));
        assert_eq!(parsed["systemd"]["execMainStatus"], json!(1));
        assert_eq!(parsed["systemd"]["warning"], json!(true));
        assert!(parsed["systemd"]["message"].as_str().unwrap().contains("2 restarts"));

        // 3. Fake `systemctl` failing (e.g. no user systemd bus in CI) degrades silently to `None`.
        std::fs::write(&systemctl, "#!/bin/sh\necho 'Failed to connect to bus' >&2\nexit 1\n").unwrap();
        let (code, human, stderr) = run_status(&["status"], &with_bin);
        assert_eq!((code, stderr.as_str()), (0, ""));
        assert!(!human.contains("systemd        "), "{human}");
        let (_, jout, _) = run_status(&["status", "--json"], &with_bin);
        let parsed: Value = serde_json::from_str(&jout).unwrap();
        assert!(parsed.get("systemd").is_none());

        // 4. Healthy `systemctl` emits no human warning line, but keeps structured `warning: false` in `--json`.
        std::fs::write(&systemctl, "#!/bin/sh\nprintf 'LoadState=loaded\\nNRestarts=0\\nResult=success\\nExecMainStatus=0\\n'\n").unwrap();
        let (code, human, stderr) = run_status(&["status"], &with_bin);
        assert_eq!((code, stderr.as_str()), (0, ""));
        assert!(!human.contains("systemd        "), "{human}");
        let (_, jout, _) = run_status(&["status", "--json"], &with_bin);
        let parsed: Value = serde_json::from_str(&jout).unwrap();
        assert_eq!(parsed["systemd"]["warning"], json!(false));

        // 5. Remote ghost (`GHOST_AT`) skips local `systemctl` probe and qualifies `client errors` with machine name.
        std::fs::write(&systemctl, "#!/bin/sh\nprintf 'NRestarts=9\\nResult=exit-code\\nExecMainStatus=1\\n'\n").unwrap();
        let mut remote_env = with_bin.clone();
        remote_env.insert("GHOST_AT".into(), format!("http://127.0.0.1:{}", server.address.port()));
        let (code, human, stderr) = run_status(&["status"], &remote_env);
        assert_eq!((code, stderr.as_str()), (0, ""));
        assert!(human.contains("client errors  2 recent; newest: error: TypeError: boom (at render (app.js:10:2)) (on 127.0.0.1)\n"), "{human}");
        assert!(!human.contains("systemd        "), "{human}");
        let (_, jout, _) = run_status(&["status", "--json"], &remote_env);
        let parsed: Value = serde_json::from_str(&jout).unwrap();
        assert!(parsed.get("systemd").is_none());

        server.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
