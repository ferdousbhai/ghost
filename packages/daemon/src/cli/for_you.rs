//! `ghost for-you`: inspect, refresh, post to, or dismiss items from the
//! decision-filtered For you feed (CONTRACTS.md "For you").
use super::output::Rendered;
use super::{CliError, Context, EXIT_SUCCESS};
use serde_json::{Map, Value, json};
use std::time::Duration;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(120);

fn format_item_line(item: &Value) -> String {
    let kind = item["kind"].as_str().unwrap_or("item");
    let source = item["source"].as_str().unwrap_or("");
    let action = item["action"].as_str().unwrap_or("fyi");
    let due = item["due"].as_str();
    let tag = match kind {
        "inbox" => format!("{action} · {source}"),
        "reminder" => match due {
            Some(due) => format!("reminder · due {due} · {source}"),
            None => format!("reminder · {source}"),
        },
        _ => format!("{kind} · {source}"),
    };
    let from = item["from"].as_str().unwrap_or("");
    let who = if from.is_empty() { String::new() } else { format!("{from}: ") };
    let title = item["title"].as_str().unwrap_or("");
    let snippet = item["snippet"].as_str().unwrap_or("");
    let detail = if snippet.is_empty() { String::new() } else { format!(" — {snippet}") };
    let id = item["id"].as_str().unwrap_or("");
    format!("[{tag}] {who}{title}{detail}  ({id})")
}

pub fn for_you_command(ctx: &mut Context) -> Result<i32, CliError> {
    let sub = ctx.parsed.positionals.first().map(String::as_str);
    match sub {
        None => list_for_you(ctx),
        Some("add") => add_for_you(ctx),
        Some("dismiss") => dismiss_for_you(ctx),
        Some(other) => Err(CliError::usage(format!("ghost for-you does not know \"{other}\"; use no subcommand, add <title>, or dismiss <id>."))),
    }
}

fn list_for_you(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in ["undo", "source", "from", "snippet", "kind", "id"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid when listing `ghost for-you`.")));
        }
    }
    let refresh = ctx.parsed.boolean("refresh");
    let body = if refresh {
        let timeout = if ctx.timeout == crate::client::CONTROL_TIMEOUT { REFRESH_TIMEOUT } else { ctx.timeout };
        ctx.client()?.request("POST", "/api/for-you/refresh", Some(&json!({})), Some(timeout))?
    } else {
        ctx.request("GET", "/api/for-you", None)?
    };
    let items = body["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let filtered = body["filtered"].as_bool().unwrap_or(false);
    let filtered_count = body["filteredCount"].as_u64().unwrap_or(0);
    ctx.emit(&body, || {
        if items.is_empty() {
            let human = if !filtered {
                "Nothing in For you. Set a decision model (`ghost decide model list`) to filter incoming mail, messages, reminders, notes, and workers.\n".to_string()
            } else if filtered_count > 0 {
                format!("Nothing urgent in For you ({filtered_count} lower-priority items filtered).\n")
            } else {
                "Nothing in For you.\n".to_string()
            };
            return Rendered::Both { human, quiet: String::new() };
        }
        let mut lines: Vec<String> = items.iter().map(format_item_line).collect();
        let quiet = format!("{}\n", lines.join("\n"));
        if filtered_count > 0 {
            lines.push(format!("and {filtered_count} lower-priority items filtered"));
        }
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet }
    });
    Ok(EXIT_SUCCESS)
}

fn add_for_you(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in ["refresh", "undo"] {
        if ctx.parsed.boolean(flag) {
            return Err(CliError::usage(format!("--{flag} is not valid with `ghost for-you add`.")));
        }
    }
    let title = ctx.parsed.positionals[1..].join(" ").trim().to_string();
    if title.is_empty() {
        return Err(CliError::usage("ghost for-you add <title> [--source <name>] [--from <who>] [--snippet <text>] [--kind <kind>] [--id <id>]"));
    }
    let mut payload = Map::new();
    payload.insert("title".to_string(), Value::String(title));
    for key in ["source", "from", "snippet", "kind", "id"] {
        if let Some(value) = ctx.parsed.string(key) {
            payload.insert(key.to_string(), Value::String(value.to_string()));
        }
    }
    let body = ctx.request("POST", "/api/for-you", Some(&Value::Object(payload)))?;
    let id = body["item"]["id"].as_str().unwrap_or("");
    ctx.emit(&body, || Rendered::Secondary(format!("Added to For you ({id}).\n")));
    Ok(EXIT_SUCCESS)
}

fn dismiss_for_you(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in ["refresh", "source", "from", "snippet", "kind", "id"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid with `ghost for-you dismiss`.")));
        }
    }
    if ctx.parsed.positionals.len() != 2 {
        return Err(CliError::usage("ghost for-you dismiss <id> [--undo]"));
    }
    let id = ctx.parsed.positionals[1].clone();
    let undo = ctx.parsed.boolean("undo");
    let body = ctx.request("POST", "/api/for-you/dismiss", Some(&json!({ "id": id, "undo": undo })))?;
    let sentence = if undo { format!("Restored {id}.\n") } else { format!("Dismissed {id}.\n") };
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}
